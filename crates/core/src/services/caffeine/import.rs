//! Importing a caffeine pack from a forge registry (RFC 0055 §4.3 "Import",
//! §5.1).
//!
//! ```text
//! import(registry, {from, repo, ref, subdir, name}, caller)
//!   ├─ shape: from ∈ import_from, repo is owner/repo and ∈ import_repos,
//!   │         ref and subdir path-safe, ref not a bare SHA      → 404 / 400
//!   ├─ rights: releases:publish + ownership on `name` here,
//!   │          source:read on `repo` and the allowlist in `from` → 403
//!   ├─ a slot of the replica's 4                                  → 429
//!   ├─ within 2 minutes: ref → commit (tag or branch, never both),
//!   │                    the commit's tarball, at most 64 MiB     → 404 / 400 / 502 / 504
//!   ├─ repack `subdir` as a deterministic .tar.zst (spawn_blocking)
//!   └─ the same `publish()` as a PUT, as the caller, provenance recorded
//! ```
//!
//! Every refusal before the first forge request is the point: the operator's
//! forge credential is never spent for a caller who could not read the repo
//! through the forge registry (T5), and a private repo's `pack.yaml` is never
//! described to one (T9) — rights come before any byte of it is read.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::entities::{
    is_commit_sha, Action, Identity, PackageId, RefKind, RegistryKind, ResolvedRef,
};
use crate::error::{CoreError, Denial};
use crate::ports::{PackArchiver, RegistryClient, IMPORT_CAPS};
use crate::services::local_registry::{
    validate_caffeine_coordinate, validate_path_safe, CaffeineValidator, LocalRegistryService,
    PublishRequest,
};

/// `[registries.caffeine]`'s import half (RFC 0055 §4.1). Present on
/// [`crate::services::hot_config::HotConfig`] only when both lists name
/// something.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaffeineImportConfig {
    pub import_from: Vec<String>,
    pub import_repos: Vec<String>,
}

/// One import, as the admin route takes it.
#[derive(Debug, Clone)]
pub struct CaffeineImportRequest {
    /// A forge registry named in `import_from`.
    pub from: String,
    /// `owner/repo` (GitLab: `group/…/project`).
    pub repo: String,
    /// A tag or a branch.
    pub git_ref: String,
    pub subdir: Option<String>,
    /// The pack name; required so the publish right is checked before any
    /// forge request (§15 r14).
    pub name: String,
}

/// What an import stored, or found already stored.
#[derive(Debug, Clone)]
pub struct CaffeineImported {
    pub version: String,
    pub commit: String,
    /// `false`: the version was already held with the same SHA-256.
    pub created: bool,
}

#[derive(Debug)]
pub enum CaffeineImportError {
    /// Answered as any [`CoreError`] is.
    Core(CoreError),
    /// Every slot of this replica is taken: `429` with `Retry-After`.
    Busy,
    /// The forge did not finish within [`IMPORT_DEADLINE`]: `504`.
    Timeout(String),
}

impl From<CoreError> for CaffeineImportError {
    fn from(e: CoreError) -> Self {
        Self::Core(e)
    }
}

impl std::fmt::Display for CaffeineImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Core(e) => write!(f, "{e}"),
            Self::Busy => f.write_str(BUSY),
            Self::Timeout(m) => f.write_str(m),
        }
    }
}

const BUSY: &str = "this replica is already running its imports; retry shortly";

/// Imports one replica runs at once (RFC 0055 §4.3 "Concurrency").
pub const IMPORT_SLOTS: usize = 4;

/// The forge part of an import — ref resolution and the tarball — ends by
/// then, or nothing is stored (§4.3 import step 4).
pub const IMPORT_DEADLINE: Duration = Duration::from_secs(120);

/// A replica's import slots. The server shares one per process; the web
/// layer takes an injected one when the app registers it (tests do).
#[derive(Clone)]
pub struct CaffeineImportSlots(pub Arc<Semaphore>);

impl CaffeineImportSlots {
    /// The process's own slots.
    pub fn process() -> Self {
        static SLOTS: LazyLock<Arc<Semaphore>> =
            LazyLock::new(|| Arc::new(Semaphore::new(IMPORT_SLOTS)));
        Self(Arc::clone(&SLOTS))
    }
}

pub struct CaffeineImportService {
    local: Arc<LocalRegistryService>,
    archiver: Arc<dyn PackArchiver>,
    slots: Arc<Semaphore>,
    deadline: Duration,
    fetch_cap: u64,
}

/// The longest `repo` accepted, well past any forge's own limit.
const REPO_MAX: usize = 255;

impl CaffeineImportService {
    pub fn new(
        local: Arc<LocalRegistryService>,
        archiver: Arc<dyn PackArchiver>,
        slots: CaffeineImportSlots,
    ) -> Self {
        Self {
            local,
            archiver,
            slots: slots.0,
            deadline: IMPORT_DEADLINE,
            fetch_cap: IMPORT_CAPS.compressed_bytes,
        }
    }

    /// Import `req` into `registry` as `caller`; counts the outcome and logs
    /// every failure with its reason (there is no publish access event to
    /// carry it, §18.2).
    pub async fn import(
        &self,
        registry: &str,
        req: &CaffeineImportRequest,
        caller: &Identity,
    ) -> Result<CaffeineImported, CaffeineImportError> {
        let outcome = self.run(registry, req, caller).await;
        let label = match &outcome {
            Ok(i) if i.created => "ok",
            Ok(_) => "same",
            Err(CaffeineImportError::Timeout(_)) => "timeout",
            Err(CaffeineImportError::Core(CoreError::Registry(_))) => "forge_error",
            Err(_) => "refused",
        };
        metrics::counter!(
            "batlehub_caffeine_imports_total",
            "registry" => registry.to_owned(),
            "outcome" => label,
        )
        .increment(1);
        match &outcome {
            Ok(i) => tracing::info!(
                registry,
                pack = %req.name,
                version = %i.version,
                from = %req.from,
                repo = %req.repo,
                git_ref = %req.git_ref,
                commit = %i.commit,
                by = ?caller.user_id,
                outcome = label,
                "caffeine import"
            ),
            Err(e) => tracing::warn!(
                registry,
                pack = %req.name,
                from = %req.from,
                repo = %req.repo,
                git_ref = %req.git_ref,
                by = ?caller.user_id,
                outcome = label,
                reason = %e,
                "caffeine import refused"
            ),
        }
        outcome
    }

    async fn run(
        &self,
        registry: &str,
        req: &CaffeineImportRequest,
        caller: &Identity,
    ) -> Result<CaffeineImported, CaffeineImportError> {
        let from = req.from.as_str();
        // ── 1. the request's shape and the registry's lists: nothing sent ──
        let (cfg, client, forge_policy, refs_store, refs_policy) = {
            let hot = self.local.hot.read().await;
            let cfg = hot.caffeine_imports.get(registry).cloned().ok_or_else(|| {
                CoreError::NotFound(format!(
                    "no import is configured into registry '{registry}'"
                ))
            })?;
            let client = cfg
                .import_from
                .iter()
                .any(|f| f == from)
                .then(|| hot.registries.get(from).cloned())
                .flatten()
                .ok_or_else(|| {
                    CoreError::NotFound(format!(
                        "{registry} does not import from {from} (import_from = {})",
                        list(&cfg.import_from)
                    ))
                })?;
            let mut refs_policy = hot.forge_refs.get(from).copied().unwrap_or_default();
            refs_policy.frozen = hot.air_gap.enabled;
            (
                cfg,
                client,
                crate::services::authz::policy_in(&hot, from, &req.repo),
                hot.ref_resolutions.clone(),
                refs_policy,
            )
        };
        let kind: Option<RegistryKind> = client.registry_type().parse().ok();
        check_repo(kind, &req.repo)?;
        if !cfg.import_repos.iter().any(|p| repo_matches(p, &req.repo)) {
            return Err(CoreError::NotFound(format!(
                "{registry} does not import from {from}:{} (import_repos = {})",
                req.repo,
                list(&cfg.import_repos)
            ))
            .into());
        }
        validate_path_safe("ref", &req.git_ref)?;
        if is_commit_sha(&req.git_ref) || is_sha256_hex(&req.git_ref) {
            return Err(CoreError::InvalidInput(format!(
                "ref '{}' is a commit; an import takes a tag or a branch",
                req.git_ref
            ))
            .into());
        }
        if let Some(subdir) = &req.subdir {
            validate_path_safe("subdir", subdir)?;
            for segment in subdir.split('/') {
                validate_path_safe("subdir segment", segment)?;
            }
        }
        validate_caffeine_coordinate(&req.name, "0.0.0")?;

        // ── 2. rights, here and through the forge registry: nothing sent ──
        let nothing_fetched = |e: CoreError, what: Option<String>| match e {
            CoreError::AccessDenied(d) => CoreError::AccessDenied(Denial {
                message: format!(
                    "{}; nothing was fetched from {from}",
                    what.unwrap_or(d.message)
                ),
                credential: d.credential,
            }),
            other => other,
        };
        crate::services::authz::authorize_grants_public(
            &self.local.hot,
            &PackageId::new(registry, &req.name, ""),
            caller,
            Action::ReleasesPublish,
        )
        .await
        .map_err(|e| {
            nothing_fetched(
                e,
                Some(format!("releases:publish on {} is required", req.name)),
            )
        })?;
        self.local
            .check_name_publishable(registry, &req.name, caller)
            .await
            .map_err(|e| nothing_fetched(e, None))?;
        let source = PackageId::new(from, &req.repo, &req.git_ref);
        crate::services::authz::authorize_grants_public(
            &self.local.hot,
            &source,
            caller,
            Action::SourceRead,
        )
        .await
        .map_err(|e| {
            nothing_fetched(
                e,
                Some(format!("source:read on {} in {from} is required", req.repo)),
            )
        })?;
        crate::services::authz::judge_name_in(
            forge_policy.as_deref(),
            &source,
            caller,
            Action::SourceRead,
        )
        .map_err(|e| nothing_fetched(e, None))?;

        // ── 3–4. the forge, bounded in slots, time and bytes ──────────────
        let _slot = Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| CaffeineImportError::Busy)?;
        let fetch = self.fetch(&client, kind, req, refs_store.as_ref(), refs_policy);
        let (resolved, tarball) =
            tokio::time::timeout(self.deadline, fetch)
                .await
                .map_err(|_| {
                    CaffeineImportError::Timeout(format!(
                        "{from} did not answer within {} seconds; nothing was stored",
                        self.deadline.as_secs()
                    ))
                })??;

        // ── 5–6. repack the subdir, deterministically ────────────────────
        let (archiver, subdir, name) = (
            Arc::clone(&self.archiver),
            req.subdir.clone(),
            req.name.clone(),
        );
        let pack = tokio::task::spawn_blocking(move || {
            archiver.repack(&tarball, subdir.as_deref(), &name)
        })
        .await
        .map_err(|e| CoreError::Other(anyhow::anyhow!("repacking the pack: {e}")))?
        .map_err(CoreError::from)?;

        // ── 7. the publish a PUT takes, as the caller ────────────────────
        let version = pack.meta.version.clone();
        let artifact = Bytes::from(pack.archive);
        let checksum = hex::encode(Sha256::digest(&artifact));
        let created = !self
            .local
            .get_version_meta(registry, &req.name, &version)
            .await?
            .is_some_and(|p| p.checksum.eq_ignore_ascii_case(&checksum));
        let provenance = serde_json::json!({
            "kind": "import",
            "from": from,
            "url": client.forge().and_then(|f| f.repo_web_url(&req.repo)),
            "ref": req.git_ref,
            "commit": resolved.sha,
            "subdir": req.subdir,
        });
        let validator = CaffeineValidator::with_provenance(
            Arc::clone(&self.local),
            Arc::clone(&self.archiver),
            caller.clone(),
            provenance,
        );
        self.local
            .publish(PublishRequest {
                registry: registry.to_owned(),
                name: req.name.clone(),
                version: version.clone(),
                artifact,
                checksum,
                index_metadata: serde_json::Value::Null,
                unlisted: false,
                publisher: caller.clone(),
                signature_bytes: None,
                signature_type: None,
                validator: Some(validator),
            })
            .await?;
        Ok(CaffeineImported {
            version,
            commit: resolved.sha,
            created,
        })
    }

    /// The ref's commit and its source tarball, through `client` — the forge
    /// registry's own credential, trusted origins and redirect guard.
    async fn fetch(
        &self,
        client: &Arc<dyn RegistryClient>,
        kind: Option<RegistryKind>,
        req: &CaffeineImportRequest,
        refs_store: Option<&Arc<dyn crate::ports::RefResolutionRepository>>,
        refs_policy: crate::entities::ForgeRefsPolicy,
    ) -> Result<(ResolvedRef, Bytes), CoreError> {
        let (from, repo, git_ref) = (req.from.as_str(), req.repo.as_str(), req.git_ref.as_str());
        let forge = client
            .forge()
            .ok_or_else(|| CoreError::InvalidInput(format!("{from} is not a forge registry")))?;
        let resolved = crate::services::forge::forge_refs::resolve_ref(
            from,
            forge,
            refs_store,
            refs_policy,
            repo,
            git_ref,
        )
        .await
        .map_err(|e| match e {
            CoreError::NotFound(_) => {
                CoreError::NotFound(format!("{from}: {repo} has no tag or branch '{git_ref}'"))
            }
            other => forge_error(from, other),
        })?;
        if resolved.kind == RefKind::Tag
            && forge
                .has_branch(repo, git_ref)
                .await
                .map_err(|e| forge_error(from, e))?
        {
            return Err(CoreError::InvalidInput(format!(
                "'{git_ref}' is both a tag and a branch of {from}:{repo}; name one that is only one"
            )));
        }
        let artifact = match kind {
            Some(RegistryKind::Gitlab) => "source/tar.gz".to_owned(),
            _ => format!("tarball/{}", resolved.sha),
        };
        let pkg = PackageId::new(from, repo, &resolved.sha).with_artifact(artifact);
        let fetched = client
            .fetch_artifact(&pkg)
            .await
            .map_err(|e| forge_error(from, e))?;
        let mut stream = fetched.stream;
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| forge_error(from, e))?;
            if (body.len() + chunk.len()) as u64 > self.fetch_cap {
                return Err(CoreError::PayloadTooLarge(format!(
                    "the source tarball of {from}:{repo} @ {} is above {} MiB; nothing was stored",
                    short(&resolved.sha),
                    self.fetch_cap / (1024 * 1024)
                )));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((resolved, Bytes::from(body)))
    }
}

/// What the forge said, for the log; what the caller reads is §4.6's line.
/// The detail can name an upstream URL, never the credential, which rides
/// in a header.
fn forge_error(from: &str, e: CoreError) -> CoreError {
    match e {
        CoreError::Registry(detail) | CoreError::IntegrityFailure(detail) => {
            tracing::warn!(from, %detail, "caffeine import: the forge failed");
            CoreError::Registry(format!("{from} did not answer (502); nothing was stored"))
        }
        other => other,
    }
}

fn list(items: &[String]) -> String {
    serde_json::to_string(items).unwrap_or_default()
}

fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `repo` as the forge names a repository: exactly `owner/repo` on GitHub
/// and Forgejo, `group/…/project` on GitLab. The forge clients do not check
/// it, and `percent_encode_path` keeps `/`, so `a/b/contents/x` would
/// otherwise lengthen an API path that carries the token (§7.3).
fn check_repo(kind: Option<RegistryKind>, repo: &str) -> Result<(), CoreError> {
    let segments: Vec<&str> = repo.split('/').collect();
    let count_ok = match kind {
        Some(RegistryKind::Gitlab) => segments.len() >= 2,
        _ => segments.len() == 2,
    };
    let segment_ok = |s: &&str| {
        !s.is_empty()
            && *s != "."
            && *s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if repo.len() <= REPO_MAX && count_ok && segments.iter().all(segment_ok) {
        return Ok(());
    }
    Err(CoreError::InvalidInput(match kind {
        Some(RegistryKind::Gitlab) => format!("'{repo}' is not a GitLab project path"),
        _ => format!("'{repo}' is not an owner/repo"),
    }))
}

/// `import_repos` glob, as written: segment by segment, `*` within one
/// segment, so `acme/*` never reaches `acme/sub/project`.
fn repo_matches(pattern: &str, repo: &str) -> bool {
    let (p, r): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), repo.split('/').collect());
    p.len() == r.len()
        && p.iter()
            .zip(&r)
            .all(|(p, r)| crate::services::release_import::glob_matches(p, r))
}

#[cfg(test)]
mod tests;
