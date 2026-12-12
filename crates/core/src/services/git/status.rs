//! The console's mirror line and `git.too-large` warning (RFC 0056 §4.3,
//! §4.4): a registry's mirrors counted from their heads, cut to what the
//! caller may clone, as the Setup Guide's entries are (§14 q20).

use crate::entities::{Action, GitMirrorStatus, GitTooLarge, Identity, PackageId};
use crate::ports::GitMirrorError;
use crate::services::authz;

use super::GitService;

impl GitService {
    /// `None` when `[git]` is off on `registry`. A repository counts when a
    /// `repos` entry still lists it and the caller holds `source:read` on it.
    pub async fn mirror_status(
        &self,
        identity: &Identity,
        registry: &str,
    ) -> Result<Option<GitMirrorStatus>, GitMirrorError> {
        let Some(visible) = self.visibility(identity, registry).await else {
            return Ok(None);
        };
        let Some(facet) = self.facet(registry).await else {
            return Ok(None);
        };
        let mut status = GitMirrorStatus {
            registry: registry.to_owned(),
            entries: u32::try_from(visible.repos.len()).unwrap_or(u32::MAX),
            mirrored: 0,
            bytes: 0,
            refreshed_at: None,
            too_large: Vec::new(),
        };
        for head in facet.mirror.heads(registry, facet.kind).await? {
            let path = head.repo.path();
            if !facet.allows(path) {
                continue;
            }
            let pkg = PackageId::new(registry, path, "*");
            let reaches = crate::services::pulls::pullability::scoped(
                authz::authorize_grants_public(&self.hot, &pkg, identity, Action::SourceRead),
            )
            .await
            .is_ok();
            if !reaches {
                continue;
            }
            if let Some(at) = head.fetched_at {
                status.mirrored = status.mirrored.saturating_add(1);
                status.bytes = status.bytes.saturating_add(head.bytes);
                status.refreshed_at = status.refreshed_at.max(Some(at));
            }
            if head.too_large {
                status.too_large.push(GitTooLarge {
                    repo: path.to_owned(),
                    served_from: head.fetched_at,
                });
            }
        }
        Ok(Some(status))
    }
}
