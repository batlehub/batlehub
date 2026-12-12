//! Many versions of one package judged in one request — a git advertisement
//! runs the chain once per tag (RFC 0056 §4.2). Inside [`batched`], the gates
//! whose store can answer for the whole package read it once, on the first
//! version judged, rather than once per version; each version's verdict is
//! the one its own read would have given.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use tokio::sync::OnceCell;

use crate::entities::{PackageFlag, PackageId};
use crate::error::CoreError;
use crate::ports::{AdvisoryRepository, PackageRepository};

pub struct VersionBatch {
    registry: String,
    name: String,
    /// Sorted.
    versions: Vec<String>,
    /// The covering block of each version, or the store's error text.
    blocks: OnceCell<Result<HashMap<String, Option<String>>, String>>,
    flags: OnceCell<Result<Vec<PackageFlag>, String>>,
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
}
