//! Many versions of one package judged in one request — a git advertisement
//! runs the chain once per tag (RFC 0056 §4.2). Inside [`batched`], every
//! gate that reads a store per version — the block list, the flags, the CVE
//! and licence gates, the verdict gate and the exemption read on a refusal —
//! reads it once for every version, on the first version judged; each
//! version's verdict is the one its own read would have given.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use tokio::sync::OnceCell;

use crate::entities::{ArtifactVulnerability, PackageFlag, PackageId, Verdict};
use crate::error::CoreError;
use crate::ports::{
    AdvisoryRepository, PackageRepository, PolicyRepository, SbomRepository, StoredPolicy,
    VerdictRepository, VulnerabilityRepository,
};

/// One read for the whole batch: by version, or the store's error text.
type PerVersion<T> = OnceCell<Result<HashMap<String, T>, String>>;

pub struct VersionBatch {
    registry: String,
    name: String,
    /// Sorted.
    versions: Vec<String>,
    /// The covering block of each version, or the store's error text.
    blocks: OnceCell<Result<HashMap<String, Option<String>>, String>>,
    flags: OnceCell<Result<Vec<PackageFlag>, String>>,
    vulnerabilities: PerVersion<Vec<ArtifactVulnerability>>,
    licenses: PerVersion<Option<String>>,
    verdicts: PerVersion<Verdict>,
    policies: PerVersion<Vec<StoredPolicy>>,
}

tokio::task_local! {
    static BATCH: Arc<VersionBatch>;
}

/// Run `f` with `versions` of `registry`/`name` read as one batch.
pub async fn batched<F: Future>(
    registry: &str,
    name: &str,
    mut versions: Vec<String>,
    f: F,
) -> F::Output {
    versions.sort();
    versions.dedup();
    let batch = Arc::new(VersionBatch {
        registry: registry.to_owned(),
        name: name.to_owned(),
        versions,
        blocks: OnceCell::new(),
        flags: OnceCell::new(),
        vulnerabilities: OnceCell::new(),
        licenses: OnceCell::new(),
        verdicts: OnceCell::new(),
        policies: OnceCell::new(),
    });
    BATCH.scope(batch, f).await
}

/// The batch `id` belongs to, when the current task runs one.
pub(crate) fn of(id: &PackageId) -> Option<Arc<VersionBatch>> {
    BATCH
        .try_with(|b| {
            (b.registry == id.registry
                && b.name == id.name
                && id.artifact.is_none()
                && b.versions.binary_search(&id.version).is_ok())
            .then(|| Arc::clone(b))
        })
        .ok()
        .flatten()
}

impl VersionBatch {
    /// [`PackageRepository::covering_block`] of `id`, from one read of every
    /// version in the batch.
    pub(crate) async fn covering_block(
        &self,
        repo: &dyn PackageRepository,
        id: &PackageId,
    ) -> Result<Option<String>, CoreError> {
        let blocks = self
            .blocks
            .get_or_init(|| async {
                let ids: Vec<PackageId> = self
                    .versions
                    .iter()
                    .map(|v| PackageId::new(&self.registry, &self.name, v))
                    .collect();
                repo.covering_blocks(&ids)
                    .await
                    .map(|reasons| self.versions.iter().cloned().zip(reasons).collect())
                    .map_err(|e| e.to_string())
            })
            .await;
        match blocks {
            Ok(m) => Ok(m.get(&id.version).cloned().flatten()),
            Err(e) => Err(CoreError::Database(e.clone())),
        }
    }

    /// [`AdvisoryRepository::live_flags_for_package`], read once for the
    /// batch's package.
    pub(crate) async fn live_flags(
        &self,
        repo: &dyn AdvisoryRepository,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<PackageFlag>, CoreError> {
        let flags = self
            .flags
            .get_or_init(|| async {
                repo.live_flags_for_package(&self.registry, &self.name, now)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await;
        flags.clone().map_err(CoreError::Database)
    }

    fn ids(&self) -> Vec<PackageId> {
        self.versions
            .iter()
            .map(|v| PackageId::new(&self.registry, &self.name, v))
            .collect()
    }

    /// [`VulnerabilityRepository::list_for_coordinate`] of `id`, from one
    /// read of every version.
    pub(crate) async fn vulnerabilities(
        &self,
        repo: &dyn VulnerabilityRepository,
        id: &PackageId,
    ) -> Result<Vec<ArtifactVulnerability>, CoreError> {
        let read = self
            .vulnerabilities
            .get_or_init(|| async {
                repo.list_for_coordinates(&self.ids())
                    .await
                    .map(|rows| rows.into_iter().map(|(p, f)| (p.version, f)).collect())
                    .map_err(|e| e.to_string())
            })
            .await;
        version_of(read, id).map(Option::unwrap_or_default)
    }

    /// [`SbomRepository::get_license_for_coordinate`] of `id`, from one read
    /// of every version.
    pub(crate) async fn license(
        &self,
        repo: &dyn SbomRepository,
        id: &PackageId,
    ) -> Result<Option<String>, CoreError> {
        let read = self
            .licenses
            .get_or_init(|| async {
                repo.sbom_facts_for_versions(&self.registry, &self.name, &self.versions)
                    .await
                    .map(|facts| facts.into_iter().map(|(v, f)| (v, f.license)).collect())
                    .map_err(|e| e.to_string())
            })
            .await;
        version_of(read, id).map(Option::flatten)
    }

    /// [`VerdictRepository::get`] of `id`, findings included, from one read
    /// of every version.
    pub(crate) async fn verdict(
        &self,
        repo: &dyn VerdictRepository,
        id: &PackageId,
    ) -> Result<Option<Verdict>, CoreError> {
        let read = self
            .verdicts
            .get_or_init(|| async {
                repo.get_many_with_findings(&self.ids())
                    .await
                    .map(|found| {
                        self.versions
                            .iter()
                            .cloned()
                            .zip(found)
                            .filter_map(|(v, f)| Some((v, f?)))
                            .collect()
                    })
                    .map_err(|e| e.to_string())
            })
            .await;
        version_of(read, id)
    }

    /// [`PolicyRepository::policy_for`] of `id`, from one read of every
    /// version.
    pub(crate) async fn policy(
        &self,
        repo: &dyn PolicyRepository,
        id: &PackageId,
    ) -> Result<Vec<StoredPolicy>, CoreError> {
        let read = self
            .policies
            .get_or_init(|| async {
                repo.policy_for_versions(&self.registry, &self.name, &self.versions)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await;
        version_of(read, id).map(Option::unwrap_or_default)
    }
}

/// `id`'s entry of a batch read, or the read's error.
fn version_of<T: Clone>(
    read: &Result<HashMap<String, T>, String>,
    id: &PackageId,
) -> Result<Option<T>, CoreError> {
    match read {
        Ok(m) => Ok(m.get(&id.version).cloned()),
        Err(e) => Err(CoreError::Database(e.clone())),
    }
}
