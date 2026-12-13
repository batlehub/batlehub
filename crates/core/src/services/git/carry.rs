//! Mirrors across the air gap (RFC 0056 §5.5, §14 q23): the export streamed as
//! an unsigned version-2 bundle, manifest last, which `batlehub-cli git
//! export` signs; and the import of its `git-mirror` entries.

use std::collections::HashSet;

use bytes::Bytes;
use futures::StreamExt;

use crate::entities::{GitRepo, GitSnapshot};
use crate::error::CoreError;
use crate::ports::{ByteStream, GitMirrorError, GitObject, GitObjectStream};
use crate::services::bundle::{
    tar_header, tar_padding, BundleEntry, BundleEntryKind, BundleManifest, BLOB_PREFIX,
    BUNDLE_VERSION_GIT, MANIFEST_PATH, TAR_END,
};

use super::{failure_text, GitService};

/// Why an export or an import of a registry's mirrors was refused.
#[derive(Debug, thiserror::Error)]
pub enum GitCarryError {
    #[error("registry '{0}' has no [git] facet")]
    NoFacet(String),
    #[error("{0}")]
    Refused(String),
}

/// The export as it streams: the mirror's objects, each a `blobs/{sha256}`
/// member, then the manifest that names them.
struct Streaming {
    registry: String,
    objects: GitObjectStream,
    entries: Vec<BundleEntry>,
    sent: HashSet<String>,
    done: bool,
}

impl Streaming {
    async fn next(mut self) -> Option<(Result<Bytes, CoreError>, Self)> {
        if self.done {
            return None;
        }
        match self.objects.next().await {
            Some(Ok((repo, object))) => Some((Ok(self.member(&repo, object)), self)),
            Some(Err(e)) => {
                self.done = true;
                tracing::warn!(registry = %self.registry, error = %e, "git export: stopped");
                Some((Err(CoreError::Storage(format!("git export: {e}"))), self))
            }
            None => {
                self.done = true;
                let item = self.manifest();
                Some((item, self))
            }
        }
    }

    fn member(&mut self, repo: &GitRepo, object: GitObject) -> Bytes {
        let digest = crate::services::integrity::sha256_hex(&object.bytes);
        let size = u64::try_from(object.bytes.len()).unwrap_or(u64::MAX);
        self.entries.push(BundleEntry {
            kind: BundleEntryKind::GitMirror,
            registry: self.registry.clone(),
            key: object.key,
            digest: digest.clone(),
            size,
            package_name: Some(repo.path().to_owned()),
            version: None,
            verdict: None,
            reason_codes: Vec::new(),
            verified_at: None,
            git_ref: None,
            facts: None,
        });
        if !self.sent.insert(digest.clone()) {
            return Bytes::new();
        }
        tar_bytes(&format!("{BLOB_PREFIX}{digest}"), &object.bytes)
    }

    fn manifest(&mut self) -> Result<Bytes, CoreError> {
        let now = chrono::Utc::now();
        let manifest = BundleManifest {
            bundle_version: BUNDLE_VERSION_GIT,
            bundle_id: format!("git-{}-{}", self.registry, now.format("%Y%m%dT%H%M%S%.3fZ")),
            created_at: now,
            source_plan: None,
            entries: std::mem::take(&mut self.entries),
        };
        let mut out = tar_bytes(MANIFEST_PATH, &manifest.to_signed_bytes()?).to_vec();
        out.extend_from_slice(&TAR_END);
        Ok(Bytes::from(out))
    }
}

/// One tar member. A pack is copied once more here; the export holds one
/// object at a time.
fn tar_bytes(name: &str, bytes: &[u8]) -> Bytes {
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let Ok(header) = tar_header(name, size) else {
        // The names are `blobs/{64 hex}` and `manifest.json`: always fit.
        return Bytes::new();
    };
    let mut out = Vec::with_capacity(bytes.len().saturating_add(1024));
    out.extend_from_slice(&header);
    out.extend_from_slice(bytes);
    out.extend_from_slice(tar_padding(size));
    Bytes::from(out)
}

impl GitService {
    /// `GET /api/v1/admin/registries/{registry}/git/export`: the head snapshot
    /// of every mirror of `registry` and the packs it lists, unsigned; the
    /// signature is the CLI's, whose key the server never holds (§5.5).
    pub async fn export(&self, registry: &str) -> Result<ByteStream, GitCarryError> {
        let facet = self
            .facet(registry)
            .await
            .ok_or_else(|| GitCarryError::NoFacet(registry.to_owned()))?;
        let objects = facet
            .mirror
            .export(registry, facet.kind)
            .await
            .map_err(|e| GitCarryError::Refused(format!("the mirrors could not be read: {e}")))?;
        let state = Streaming {
            registry: registry.to_owned(),
            objects,
            entries: Vec::new(),
            sent: HashSet::new(),
            done: false,
        };
        Ok(Box::pin(futures::stream::unfold(state, Streaming::next)))
    }

    /// The `git-mirror` entries a bundle carried for one repository, through
    /// the mirror's `import`: refused unless the registry serves git and lists
    /// the repository.
    pub async fn import(
        &self,
        registry: &str,
        path: &str,
        objects: Vec<GitObject>,
    ) -> Result<GitSnapshot, GitCarryError> {
        let facet = self
            .facet(registry)
            .await
            .ok_or_else(|| GitCarryError::NoFacet(registry.to_owned()))?;
        let repo = GitRepo::parse(facet.kind, registry, path)
            .map_err(|e| GitCarryError::Refused(e.to_string()))?;
        if !facet.allows(repo.path()) {
            return Err(GitCarryError::Refused(format!(
                "'{}' is not listed in [registries.git].repos of '{registry}'",
                repo.path()
            )));
        }
        facet
            .mirror
            .import(&repo, facet.max_repo_bytes, objects)
            .await
            .map_err(|e| {
                GitCarryError::Refused(match e {
                    GitMirrorError::InvalidSnapshot => {
                        "the bundled mirror is not a well-formed mirror of the repository".into()
                    }
                    e => failure_text(&e, &repo),
                })
            })
    }
}
