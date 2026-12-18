//! The Hugging Face Hub's read side (RFC 0058 §5.2), in the order the RFC
//! fixes: the canonical name (the one upstream call before the grant), the
//! grant on it, the ref, the commit's metadata through the documents' funnel
//! ([`ProxyService::resolve_metadata_for`]: grants, cache, rule chain), the
//! policy, then the answer. Files are streamed by [`ProxyService::handle`].

use std::sync::Arc;

use crate::entities::{
    Action, HfPathVerdict, HuggingfaceAccess, HuggingfacePolicy, Identity, PackageId, RegistryKind,
    ResolvedRef,
};
use crate::error::CoreError;
use crate::ports::{
    DocumentBody, DocumentKind, HfError, HfTreeEntry, HfUpstreamRefusal, HubOf,
    HuggingfaceUpstream, RegistryClient, VersionDocument,
};
use crate::services::protocols::huggingface::tree_index::TreeLookup;

use super::{ProxyRequest, ProxyService};

/// One `(code, message)` warning an answer carries in `X-HF-Warning`.
pub type HfWarning = (String, String);

/// Whether the Hub has a repository name, as a hybrid registry's creation
/// asks it (RFC 0058 §5.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HfPresence {
    /// The Hub has it, or holds it behind a gate or a `403`.
    Present,
    /// A `404`, or a `401` while `whoami-v2` vouches for the token.
    Absent,
    /// The Hub could not be asked, or its `401` cannot be read: why.
    Unknown(String),
}

/// How long `whoami-v2`'s good answer is believed (§14 q30).
const WHOAMI_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// A commit of a Hub repository the caller may read: resolved, judged by the
/// rule chain, `gated` and `private`.
pub struct HfCommit {
    pub registry: String,
    /// The canonical name: `org/name`, or `datasets/org/name`.
    pub name: String,
    pub resolved: ResolvedRef,
    /// The Hub could not be asked; `resolved` is the last resolution on
    /// record (`X-BatleHub-Ref-Stale`, RFC 0058 §4.2).
    pub stale: bool,
    pub policy: HuggingfacePolicy,
    /// The ref's warnings (`MUTABLE_REF`).
    pub warnings: Vec<HfWarning>,
    pub(super) client: Arc<dyn RegistryClient>,
}

impl HfCommit {
    pub fn commit(&self) -> &str {
        &self.resolved.sha
    }

    /// The Hub's documents, through the registry's client.
    pub fn hub(&self) -> Result<&dyn HuggingfaceUpstream, CoreError> {
        hub_of(self.client.as_ref())
    }
}

pub(super) fn hub_of(client: &dyn RegistryClient) -> Result<&dyn HuggingfaceUpstream, CoreError> {
    client.huggingface().ok_or_else(|| {
        CoreError::NotSupported("this registry's client does not speak the Hub".to_owned())
    })
}

/// `gated` and `private` on the flags the client put in a commit's
/// metadata (RFC 0058 §5.5).
fn visibility(
    policy: &HuggingfacePolicy,
    name: &str,
    extra: &serde_json::Value,
) -> Result<(), CoreError> {
    let flag = |key: &str| extra.get(key) == Some(&serde_json::Value::Bool(true));
    if policy.gated == HuggingfaceAccess::Deny && flag("gated") {
        return Err(CoreError::access_denied(format!(
            "'{name}' is gated on the Hub, and this registry does not serve gated \
             repositories (gated = \"deny\")"
        )));
    }
    if policy.private == HuggingfaceAccess::Deny && flag("private") {
        return Err(CoreError::access_denied(format!(
            "'{name}' is private on the Hub, and this registry does not serve private \
             repositories (private = \"deny\")"
        )));
    }
    Ok(())
}

/// The path policy on one file: `path_allow`, `pickle`, `remote_code`.
pub(super) fn judge_path(commit: &HfCommit, path: &str) -> Result<Vec<HfWarning>, CoreError> {
    match commit.policy.judge_path(path) {
        HfPathVerdict::Refuse(reason) => Err(CoreError::access_denied(reason)),
        HfPathVerdict::Serve(w) => Ok(w
            .into_iter()
            .map(|(code, message)| (code.to_owned(), message))
            .collect()),
    }
}

impl ProxyService {
    /// The size limit on a file known from the tree before any byte: refused
    /// here rather than after the fill streamed it up to the limit (RFC 0058
    /// phase 3).
    pub(super) async fn within_limit(
        &self,
        commit: &HfCommit,
        entry: &HfTreeEntry,
    ) -> Result<(), CoreError> {
        let registry = &commit.registry;
        let hot = self.hot.read().await;
        // A file read over Xet is stored as xorb ranges of at most 64 MiB,
        // never assembled whole: S3's part ceiling is not its limit.
        let xet = hot.signed_url.is_some()
            && entry.xet_hash.is_some()
            && hot
                .huggingface
                .get(registry.as_str())
                .is_some_and(|p| entry.size > p.xet_above_bytes);
        let limit = if xet {
            super::handle::configured_artifact_limit(&hot, registry)
        } else {
            super::handle::artifact_limit(&hot, registry)
        };
        drop(hot);
        if entry.size > limit {
            return Err(CoreError::access_denied(format!(
                "{} of {} is {} bytes, above the {limit}-byte limit of registry '{registry}'",
                entry.path, commit.name, entry.size
            )));
        }
        Ok(())
    }

    pub(super) async fn hf_client(
        &self,
        registry: &str,
    ) -> Result<(Arc<dyn RegistryClient>, HuggingfacePolicy), CoreError> {
        let hot = self.hot.read().await;
        let client = hot
            .registries
            .get(registry)
            .cloned()
            .ok_or_else(|| CoreError::NotFound(format!("unknown registry '{registry}'")))?;
        let policy = hot.huggingface.get(registry).cloned().ok_or_else(|| {
            CoreError::NotFound(format!(
                "registry '{registry}' is not a huggingface registry"
            ))
        })?;
        Ok((client, policy))
    }

    /// The grant on `name` for `action`, from the hot config alone: no
    /// upstream call precedes it but the canonicalisation.
    async fn hf_authorize(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
        action: Action,
    ) -> Result<(), CoreError> {
        let pkg = PackageId::new(registry, name, "*");
        crate::services::authz::authorize_grants_public(&self.hot, &pkg, identity, action).await?;
        crate::services::authz::authorize_name(&self.hot, &pkg, identity, action).await?;
        // RFC 0058 §5.7: a repository created on a hybrid registry never falls
        // through to the Hub, whichever way it is reached (a legacy alias, a
        // warm, the Explorer); its cached proxied copy is not served.
        let hosted = {
            let hot = self.hot.read().await;
            hot.huggingface_hybrid
                .contains(registry)
                .then(|| hot.huggingface_hosted.clone())
        };
        if let Some(store) = hosted {
            if store.owns_name(registry, name).await? {
                return Err(CoreError::access_denied(format!(
                    "'{name}' was created on registry '{registry}', so the Hub's repository of \
                     that name is not served through it; ask for '{name}' by that name"
                )));
            }
        }
        Ok(())
    }

    /// Whether the Hub has `name`, for a hybrid registry's creation (RFC
    /// 0058 §5.7). Fails toward [`HfPresence::Unknown`]: a `401` counts as
    /// absent only while `whoami-v2`, believed for five minutes, accepts the
    /// registry's token, so an expired token cannot make every name look free.
    pub async fn hf_upstream_presence(&self, registry: &str, name: &str) -> HfPresence {
        let client = match self.hf_client(registry).await {
            Ok((client, _)) => client,
            Err(e) => return HfPresence::Unknown(e.to_string()),
        };
        let hub = match hub_of(client.as_ref()) {
            Ok(hub) => hub,
            Err(e) => return HfPresence::Unknown(e.to_string()),
        };
        match hub.exists(name).await {
            Ok(()) => HfPresence::Present,
            Err(HfError::Upstream(r)) if r.status == 404 => HfPresence::Absent,
            Err(HfError::Upstream(r)) if r.status == 401 && !r.is_gated() => {
                self.hf_token_vouched(registry, hub).await
            }
            Err(HfError::Upstream(r)) if r.is_gated() || r.status == 403 => HfPresence::Present,
            Err(HfError::Upstream(r)) => {
                HfPresence::Unknown(format!("the Hub answered {}", r.status))
            }
            Err(HfError::Core(e)) => HfPresence::Unknown(e.to_string()),
        }
    }

    async fn hf_token_vouched(&self, registry: &str, hub: &dyn HuggingfaceUpstream) -> HfPresence {
        let key = format!("hf-whoami:{registry}");
        if let Ok(Some(entry)) = self.cache.get(&key).await {
            if !entry.is_expired() {
                return HfPresence::Absent;
            }
        }
        match hub.whoami().await {
            Ok(()) => {
                let now = chrono::Utc::now();
                let entry = crate::ports::CacheEntry {
                    metadata: crate::entities::PackageMetadata::minimal(
                        PackageId::new(registry, "whoami-v2", "*"),
                        serde_json::Value::Null,
                    ),
                    cached_at: now,
                    expires_at: chrono::Duration::from_std(WHOAMI_TTL).ok().map(|d| now + d),
                };
                if let Err(e) = self.cache.set(&key, entry, Some(WHOAMI_TTL)).await {
                    tracing::warn!(registry, error = %e, "huggingface: whoami-v2 not cached");
                }
                HfPresence::Absent
            }
            Err(HfError::Upstream(r)) => HfPresence::Unknown(format!(
                "the Hub answered 401, and whoami-v2 answered {} for the registry's token",
                r.status
            )),
            Err(HfError::Core(e)) => HfPresence::Unknown(e.to_string()),
        }
    }

    /// The canonical name of `name` (a legacy `gpt2` becomes
    /// `openai-community/gpt2`, the one upstream request before the grant),
    /// lower-cased as the Hub matches it,
    /// then the grant on that name, so a grant on `gpt2` never admits
    /// `openai-community/gpt2` (RFC 0058 §4.2). A caller refused on the name
    /// it asked gets that refusal whether the Hub knows the name or not.
    pub async fn hf_admit(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
        action: Action,
    ) -> Result<String, HfError> {
        let (client, _) = self.hf_client(registry).await?;
        let asked = name.to_ascii_lowercase();
        let canonical = match hub_of(client.as_ref())?.canonical_name(name).await {
            Ok(c) => c.to_ascii_lowercase(),
            Err(e) => {
                self.hf_authorize(registry, &asked, identity, action)
                    .await?;
                return Err(e);
            }
        };
        crate::services::validate_package_name(&canonical)?;
        if let Err(e) = self
            .hf_authorize(registry, &canonical, identity, action)
            .await
        {
            if canonical != asked {
                self.hf_authorize(registry, &asked, identity, action)
                    .await?;
            }
            return Err(e.into());
        }
        Ok(canonical)
    }

    /// The `refs` document of the admitted repository `name`, unfiltered,
    /// once `gated` and `private` admit the repository: judged on the
    /// metadata of its `main` (else first) branch or tag, read through the
    /// metadata cache and not the rule chain, which judges commits, not refs.
    /// `true` when the Hub was down and the copy is the last one cached.
    pub async fn hf_refs(&self, req: &ProxyRequest) -> Result<(serde_json::Value, bool), HfError> {
        let (registry, name) = (&req.package_id.registry, &req.package_id.name);
        let (client, policy) = self.hf_client(registry).await?;
        let hub = hub_of(client.as_ref())?;
        let (mut packed, stale) = self
            .hf_document(registry, name, "refs", async {
                let refs = hub.refs(name).await?;
                let head = refs
                    .branches
                    .iter()
                    .find(|r| r.name == "main")
                    .or_else(|| refs.branches.first())
                    .or_else(|| refs.tags.first())
                    .map(|r| r.target_commit.clone());
                Ok(serde_json::json!({ "document": refs.document, "head": head }))
            })
            .await?;
        if let Some(head) = packed["head"].as_str() {
            let mut at = req.clone();
            at.package_id = PackageId::new(registry, name, head);
            let prelude = self.request_prelude(&at).await?;
            let metadata = self
                .resolve_metadata_uncaptured(
                    &prelude.client,
                    &prelude.policy,
                    &at,
                    &prelude.cache_key,
                    prelude.ttl,
                    &prelude.registry_label,
                )
                .await?;
            visibility(&policy, name, &metadata.extra)?;
        }
        Ok((packed["document"].take(), stale))
    }

    /// A Hub document of `name`, asked upstream by `fetch` and cached as
    /// received, before any filter, under `asked` (which names the commit
    /// where the document has one, so the copy never goes out of date). A
    /// `404` is kept too: a directory a commit lacks, which `transformers`
    /// asks for, lacks it for good. While the Hub cannot be asked
    /// ([`HfError::is_outage`]) and the registry serves stale metadata, the
    /// last answer kept instead, and `true` (RFC 0058 §4.2). The caller
    /// filters every answer, cached or not, so a policy changed since applies
    /// to the copy too.
    pub async fn hf_document(
        &self,
        registry: &str,
        name: &str,
        asked: &str,
        fetch: impl std::future::Future<Output = Result<serde_json::Value, HfError>>,
    ) -> Result<(serde_json::Value, bool), HfError> {
        use sha2::Digest;
        // Hashed: a `paths-info` form names up to 1 000 paths.
        let key = format!(
            "hfdoc:{registry}:{name}:{}",
            hex::encode(sha2::Sha256::digest(asked.as_bytes()))
        );
        let (ttl, serve_stale) = {
            let hot = self.hot.read().await;
            let p = hot.policies.get(registry);
            (
                p.and_then(|p| p.metadata_ttl),
                p.is_some_and(|p| p.serve_stale_metadata),
            )
        };
        let error = match fetch.await {
            Ok(doc) => {
                let mut kept = serde_json::json!({ "ok": doc });
                self.hf_keep_document(&key, registry, name, &kept, ttl)
                    .await;
                return Ok((kept["ok"].take(), false));
            }
            Err(e) => e,
        };
        if let HfError::Upstream(r) = &error {
            if r.status == 404 {
                let kept = serde_json::json!({ "notFound": {
                    "code": r.error_code, "message": r.error_message,
                }});
                self.hf_keep_document(&key, registry, name, &kept, ttl)
                    .await;
            }
        }
        if !(serve_stale && error.is_outage()) {
            return Err(error);
        }
        let Ok(Some(mut held)) = self.cache.get_stale(&key).await else {
            return Err(error);
        };
        tracing::warn!(registry, name, error = %error, "the Hub is unreachable; answering its document as last kept");
        let held = &mut held.metadata.extra;
        if let Some(gone) = held.get("notFound") {
            let text = |k: &str| gone[k].as_str().map(str::to_owned);
            return Err(HfError::Upstream(HfUpstreamRefusal {
                status: 404,
                error_code: text("code"),
                error_message: text("message"),
                ..Default::default()
            }));
        }
        Ok((held["ok"].take(), true))
    }

    async fn hf_keep_document(
        &self,
        key: &str,
        registry: &str,
        name: &str,
        doc: &serde_json::Value,
        ttl: Option<std::time::Duration>,
    ) {
        // A page of `tree` is 1 000 entries, a few hundred KiB; a document
        // larger than this is answered and not kept (§14 q45).
        const KEPT_MAX: usize = 4 * 1024 * 1024;
        let bytes = serde_json::to_vec(doc).map_or(usize::MAX, |b| b.len());
        if bytes > KEPT_MAX {
            return;
        }
        let entry = crate::ports::CacheEntry {
            metadata: crate::entities::PackageMetadata::minimal(
                PackageId::new(registry, name, "document"),
                doc.clone(),
            ),
            cached_at: chrono::Utc::now(),
            expires_at: None,
        };
        if let Err(e) = self.cache.set(key, entry, ttl).await {
            tracing::warn!(key, error = %e, "caching a Hub document failed");
            return;
        }
        for old in self.fills.hf_doc_kept(key, bytes) {
            if let Err(e) = self.cache.invalidate(&old).await {
                tracing::warn!(key = old, error = %e, "dropping a Hub document past the budget failed");
            }
        }
    }

    /// Whether the README `extra` links to stays unread: a repository
    /// `gated` or `private` refuses is refused to the Explorer too, so its
    /// model card is neither recorded on a resolve nor fetched on a page view.
    pub(super) async fn hf_withholds_readme(
        &self,
        registry: &str,
        name: &str,
        extra: &serde_json::Value,
    ) -> bool {
        let policy = self.hot.read().await.huggingface.get(registry).cloned();
        policy.is_some_and(|p| visibility(&p, name, extra).is_err())
    }

    /// `rev` of the admitted repository `req.package_id.name`, resolved and
    /// judged: a block on the ref's name, `[registries.refs]` on the ref, the
    /// rule chain on the commit's metadata, then `gated` and `private` from
    /// the `revision` document.
    pub async fn hf_commit(&self, req: &ProxyRequest) -> Result<HfCommit, CoreError> {
        let registry = req.package_id.registry.clone();
        let name = req.package_id.name.clone();
        let (client, policy) = self.hf_client(&registry).await?;
        // Before the ref is asked about: `resolve_ref` is an upstream call.
        self.hf_authorize(&registry, &name, &req.identity, req.action)
            .await?;
        let (store, refs_policy, serve_stale) = {
            let hot = self.hot.read().await;
            let mut p = hot.forge_refs.get(&registry).copied().unwrap_or_default();
            p.frozen = hot.air_gap.enabled;
            let serve_stale = hot
                .policies
                .get(&registry)
                .is_some_and(|p| p.serve_stale_metadata);
            (hot.ref_resolutions.clone(), p, serve_stale)
        };
        // A ref blocked by its name (`v1.0`, `main`) is refused before it is
        // resolved; a blocked commit is the rule chain's, below.
        let rev = crate::services::protocols::huggingface::canonical_ref(&req.package_id.version);
        if self
            .blocked_versions_for(&registry, &name, RegistryKind::Huggingface)
            .await
            .contains(rev)
        {
            return Err(CoreError::access_denied(format!(
                "blocked: ref '{rev}' of {name} is blocked on registry '{registry}'"
            )));
        }
        let forge = client.forge().ok_or_else(|| {
            CoreError::NotSupported("this registry's client resolves no ref".to_owned())
        })?;
        let (resolved, stale) = crate::services::forge::forge_refs::resolve_ref_or_stale(
            &registry,
            forge,
            store.as_ref(),
            refs_policy,
            &name,
            rev,
            serve_stale,
        )
        .await
        .map_err(|e| match e {
            CoreError::Registry(e) if serve_stale => CoreError::Registry(format!(
                "upstream unreachable and nothing cached for {name} at {rev}: {e}"
            )),
            e => e,
        })?;

        let mut at_commit = req.clone();
        at_commit.package_id = PackageId::new(&registry, &name, &resolved.sha);
        let metadata = self.resolve_metadata_for(&at_commit).await?;
        visibility(&policy, &name, &metadata.extra)?;

        let overlaid = super::handle::overlay_forge_metadata(metadata, &resolved);
        let mut warnings = Vec::new();
        for finding in
            crate::services::forge::forge_refs::ref_findings(refs_policy, &overlaid, None)
        {
            if finding.denies() {
                return Err(CoreError::access_denied(finding.message));
            }
            warnings.push((finding.code.as_str().to_owned(), finding.message));
        }
        Ok(HfCommit {
            registry,
            name,
            resolved,
            stale,
            policy,
            warnings,
            client,
        })
    }

    /// One file of `commit`: the path policy first, then the tree index's row
    /// — or, while the commit's walk has not finished, `paths-info` for this
    /// one path, the walk started in the background for `identity` (§14 q38).
    /// The warnings returned are the file's own (`PICKLE_WEIGHTS`,
    /// `REMOTE_CODE`).
    pub async fn hf_file(
        &self,
        commit: &HfCommit,
        path: &str,
        identity: &Identity,
    ) -> Result<(HfTreeEntry, Vec<HfWarning>), HfError> {
        let warnings = judge_path(commit, path)?;
        let index = self.hot.read().await.huggingface_tree_index.clone();
        let hub = HubOf(Arc::clone(&commit.client));
        let (registry, name, sha) = (&commit.registry, &commit.name, commit.commit());
        let found = index.lookup(&hub, registry, name, sha, path).await?;
        if !index.settled(registry, name, sha).await? {
            let who = identity.user_id.as_deref().unwrap_or("anonymous");
            index.spawn_walk(Arc::new(hub), registry, name, sha, who);
        }
        match found {
            TreeLookup::Entry(entry) => {
                self.within_limit(commit, &entry).await?;
                Ok((entry, warnings))
            }
            TreeLookup::Missing => Err(HfError::Upstream(HfUpstreamRefusal {
                status: 404,
                error_code: Some("EntryNotFound".to_owned()),
                error_message: Some(format!("{name} has no file '{path}' at {sha}")),
                ..Default::default()
            })),
            // §4.5: a size refusal, `413`, not a policy one.
            TreeLookup::TooLarge => {
                let max = crate::services::protocols::huggingface::tree_index::MAX_ENTRIES;
                Err(CoreError::PayloadTooLarge(format!(
                    "{name} at {sha} has more than {max} files; this instance serves at most \
                     {max} per commit"
                ))
                .into())
            }
        }
    }

    /// Warm `spec` (`repo[@rev]`, `@main` when bare; `datasets/org/name` for
    /// a dataset): every file of the commit a client could read, each driven
    /// through [`Self::handle`] and drained, so it is stored by the fill under
    /// the key, lease and `blob/<sha256>` link a client read uses (RFC 0058
    /// §4.1, §14 q49). Run as [`Identity::system`]: warming is the operator's
    /// act, and the grants still apply to it.
    pub async fn hf_warm(
        &self,
        registry: &str,
        spec: &str,
        concurrency: usize,
    ) -> crate::services::WarmingReport {
        use futures::StreamExt;
        let (asked, rev) = spec.split_once('@').unwrap_or((spec, "main"));
        let failed = |e: &dyn std::fmt::Display| {
            tracing::warn!(registry, repo = asked, rev, error = %e, "warming: huggingface repository failed");
            crate::services::WarmingReport::failed(asked, Some(rev.to_owned()), e)
        };
        let commit = match self.hf_warm_commit(registry, asked, rev).await {
            Ok(c) => c,
            Err(e) => return failed(&e),
        };
        let entries = match self.hf_warm_tree(&commit).await {
            Ok(e) => e,
            Err(e) => return failed(&e),
        };
        if commit.policy.path_allow.is_empty() {
            let bytes: u64 = entries.iter().map(|e| e.size).sum();
            tracing::warn!(
                registry, repo = %commit.name, commit = commit.commit(), files = entries.len(), bytes,
                code = "huggingface.unbounded-warm",
                "warming: no path_allow on this registry, so every file of the commit is warmed"
            );
        }
        futures::stream::iter(entries)
            .map(|entry| self.hf_warm_file(&commit, entry))
            .buffer_unordered(concurrency.max(1))
            .fold(
                crate::services::WarmingReport::default(),
                |mut total, r| async move {
                    total += r;
                    total
                },
            )
            .await
    }

    /// The commit a warm entry names, admitted as a client's read would be.
    async fn hf_warm_commit(
        &self,
        registry: &str,
        asked: &str,
        rev: &str,
    ) -> Result<HfCommit, HfError> {
        let kind = match asked.starts_with("datasets/") {
            true => crate::entities::HuggingfaceRepoType::Dataset,
            false => crate::entities::HuggingfaceRepoType::Model,
        };
        let (_, policy) = self.hf_client(registry).await?;
        if !policy.repo_types.contains(&kind) {
            return Err(CoreError::InvalidInput(format!(
                "registry '{registry}' does not serve this repository type (repo_types)"
            ))
            .into());
        }
        crate::services::validate_path_safe("revision", rev)?;
        crate::services::reject_url_delimiters("huggingface", "", rev, None)?;
        let system = Identity::system();
        let name = self
            .hf_admit(registry, asked, &system, Action::ReleasesRead)
            .await?;
        let req = ProxyRequest {
            package_id: PackageId::new(registry, name, rev),
            identity: system,
            action: Action::ReleasesRead,
            ip_address: None,
            user_agent: None,
        };
        Ok(self.hf_commit(&req).await?)
    }

    /// Every file of `commit`, from the Hub's recursive `tree`, capped as the
    /// tree index is.
    async fn hf_warm_tree(&self, commit: &HfCommit) -> Result<Vec<HfTreeEntry>, HfError> {
        // shortcut: holds the whole listing (up to MAX_ENTRIES rows) in memory and
        // bypasses the tree index; walk the index instead if large datasets are warmed.
        let max = crate::services::protocols::huggingface::tree_index::MAX_ENTRIES;
        let mut entries = Vec::new();
        let mut cursor = None;
        loop {
            let query = crate::ports::HfTreeQuery {
                recursive: true,
                cursor,
                ..Default::default()
            };
            let page = commit
                .hub()?
                .tree_page(&commit.name, commit.commit(), &query)
                .await?;
            entries.extend(page.entries);
            if entries.len() as u64 > max {
                return Err(CoreError::access_denied(format!(
                    "{} at {} has more than {max} files, more than this instance indexes",
                    commit.name,
                    commit.commit()
                ))
                .into());
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    /// One file: refused by the policy or the limit, or already held, is
    /// `skipped`; otherwise read through [`Self::handle`] to the last byte.
    async fn hf_warm_file(
        &self,
        commit: &HfCommit,
        entry: HfTreeEntry,
    ) -> crate::services::WarmingReport {
        use futures::StreamExt;
        let skipped = |reason: &dyn std::fmt::Display| {
            tracing::info!(
                registry = %commit.registry, repo = %commit.name, path = %entry.path,
                reason = %reason, "warming: huggingface file skipped"
            );
            crate::services::WarmingReport {
                skipped: 1,
                ..Default::default()
            }
        };
        let failed = |e: &dyn std::fmt::Display| {
            tracing::warn!(
                registry = %commit.registry, repo = %commit.name, path = %entry.path,
                error = %e, "warming: huggingface file failed"
            );
            crate::services::WarmingReport::failed(
                format!("{}/{}", commit.name, entry.path),
                Some(commit.commit().to_owned()),
                e,
            )
        };
        if let Err(e) = judge_path(commit, &entry.path) {
            return skipped(&e);
        }
        if let Err(e) = self.within_limit(commit, &entry).await {
            return skipped(&e);
        }
        let pkg = PackageId::new(&commit.registry, &commit.name, commit.commit())
            .with_artifact(&entry.path);
        match self.storage.exists(&super::proxy_artifact_key(&pkg)).await {
            Ok(true) => return skipped(&"already in cache"),
            Ok(false) => {}
            Err(e) => return failed(&e),
        }
        let req = ProxyRequest {
            package_id: pkg,
            identity: Identity::system(),
            action: Action::ReleasesRead,
            ip_address: None,
            user_agent: None,
        };
        let mut stream = match self
            .handle(req)
            .await
            .map(super::ProxyResponse::into_stream)
        {
            Ok(Ok(s)) => s,
            Ok(Err((reason, _))) => return skipped(&reason),
            Err(CoreError::AccessDenied(d)) => return skipped(&&*d),
            Err(e) => return failed(&e),
        };
        // Draining is what lets the fill finish and store the file.
        while let Some(chunk) = stream.next().await {
            if let Err(e) = chunk {
                return failed(&e);
            }
        }
        crate::services::WarmingReport {
            warmed: 1,
            ..Default::default()
        }
    }

    /// A Hub document of `name`, filtered by the registry's policy: refused
    /// paths and blocked commits removed, `xetHash` stripped (§5.5).
    pub async fn hf_filter(
        &self,
        registry: &str,
        name: &str,
        document: DocumentKind,
        public_base: &str,
        json: serde_json::Value,
    ) -> serde_json::Value {
        let policy = self.huggingface_policy(registry).await;
        let blocked = self
            .blocked_versions_for(registry, name, RegistryKind::Huggingface)
            .await;
        let ctx = crate::services::blocking::ListingContext {
            registry,
            kind: RegistryKind::Huggingface,
            document,
            package: name,
            public_base,
            huggingface: policy.as_ref(),
        };
        let mut doc = VersionDocument::json(json);
        crate::services::blocking::dispatch(&ctx, &mut doc, &blocked);
        match doc.body {
            DocumentBody::Json(v) => v,
            DocumentBody::Text(_) => serde_json::Value::Null,
        }
    }

    /// The namespaces of `registry` where `identity` may publish: the `orgs`
    /// of `whoami-v2` (§14 q41).
    pub async fn hf_publish_namespaces(&self, registry: &str, identity: &Identity) -> Vec<String> {
        crate::services::authz::namespaces_holding(
            &self.hot,
            registry,
            identity,
            Action::ReleasesPublish,
        )
        .await
    }
}

/// The Hub documents kept in the metadata cache, oldest stored first, held
/// under a total of bytes and of entries: their keys follow what requesters
/// ask, so nothing else bounds them (RFC 0058 §14 q45).
#[derive(Debug, Default)]
pub(crate) struct HfDocBudget {
    order: std::collections::VecDeque<String>,
    sizes: std::collections::HashMap<String, usize>,
    total: usize,
}

impl HfDocBudget {
    pub(crate) const MAX_BYTES: usize = 256 * 1024 * 1024;
    pub(crate) const MAX_ENTRIES: usize = 50_000;

    /// Count `key` at `bytes` (a key kept again replaces its old size and
    /// keeps its place); the oldest keys over either bound, which leave.
    pub(crate) fn admit(&mut self, key: &str, bytes: usize) -> Vec<String> {
        let bytes = bytes.saturating_add(key.len());
        match self.sizes.insert(key.to_owned(), bytes) {
            Some(old) => self.total = self.total.saturating_sub(old),
            None => self.order.push_back(key.to_owned()),
        }
        self.total = self.total.saturating_add(bytes);
        let mut out = Vec::new();
        while self.order.len() > 1
            && (self.total > Self::MAX_BYTES || self.order.len() > Self::MAX_ENTRIES)
        {
            let Some(k) = self.order.pop_front() else {
                break;
            };
            let b = self.sizes.remove(&k).unwrap_or_default();
            self.total = self.total.saturating_sub(b);
            out.push(k);
        }
        out
    }
}

#[cfg(test)]
mod doc_budget_tests {
    use super::HfDocBudget;

    #[test]
    fn the_oldest_documents_leave_past_the_byte_budget_and_a_rekept_key_counts_once() {
        let mut budget = HfDocBudget::default();
        let half = HfDocBudget::MAX_BYTES / 2;
        assert!(budget.admit("a", half).is_empty());
        assert!(budget.admit("a", half).is_empty());
        assert!(budget.admit("b", half - 16).is_empty());
        assert_eq!(budget.admit("c", 64), vec!["a".to_owned()]);
    }

    #[test]
    fn the_oldest_documents_leave_past_the_entry_budget() {
        let mut budget = HfDocBudget::default();
        for i in 0..HfDocBudget::MAX_ENTRIES {
            assert!(budget.admit(&i.to_string(), 2).is_empty());
        }
        assert_eq!(budget.admit("last", 2), vec!["0".to_owned()]);
    }
}
