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

/// A commit of a Hub repository the caller may read: resolved, judged by the
/// rule chain, `gated` and `private`.
pub struct HfCommit {
    pub registry: String,
    /// The canonical name: `org/name`, or `datasets/org/name`.
    pub name: String,
    pub resolved: ResolvedRef,
    pub policy: HuggingfacePolicy,
    /// The ref's warnings (`MUTABLE_REF`).
    pub warnings: Vec<HfWarning>,
    client: Arc<dyn RegistryClient>,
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

fn hub_of(client: &dyn RegistryClient) -> Result<&dyn HuggingfaceUpstream, CoreError> {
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

impl ProxyService {
    async fn hf_client(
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
        crate::services::authz::authorize_name(&self.hot, &pkg, identity, action).await
    }

    /// The canonical name of `name` (a legacy `gpt2` becomes
    /// `openai-community/gpt2`, the one upstream request before the grant),
    /// then the grant on that name, so a grant on `gpt2` never admits
    /// `openai-community/gpt2` (RFC 0058 §4.2).
    pub async fn hf_admit(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
        action: Action,
    ) -> Result<String, HfError> {
        let (client, _) = self.hf_client(registry).await?;
        let canonical = hub_of(client.as_ref())?.canonical_name(name).await?;
        crate::services::validate_package_name(&canonical)?;
        self.hf_authorize(registry, &canonical, identity, action)
            .await?;
        Ok(canonical)
    }

    /// The `refs` document of the admitted repository `name`, unfiltered,
    /// once `gated` and `private` admit the repository: judged on the
    /// metadata of its `main` (else first) branch or tag, read through the
    /// metadata cache and not the rule chain, which judges commits, not refs.
    pub async fn hf_refs(&self, req: &ProxyRequest) -> Result<serde_json::Value, HfError> {
        let (registry, name) = (&req.package_id.registry, &req.package_id.name);
        let (client, policy) = self.hf_client(registry).await?;
        let refs = hub_of(client.as_ref())?.refs(name).await?;
        let head = refs
            .branches
            .iter()
            .find(|r| r.name == "main")
            .or_else(|| refs.branches.first())
            .or_else(|| refs.tags.first());
        if let Some(head) = head {
            let mut at = req.clone();
            at.package_id = PackageId::new(registry, name, &head.target_commit);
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
        Ok(refs.document)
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
        let (store, refs_policy) = {
            let hot = self.hot.read().await;
            let mut p = hot.forge_refs.get(&registry).copied().unwrap_or_default();
            p.frozen = hot.air_gap.enabled;
            (hot.ref_resolutions.clone(), p)
        };
        // A ref blocked by its name (`v1.0`, `main`) is refused before it is
        // resolved; a blocked commit is the rule chain's, below.
        let rev = &req.package_id.version;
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
        let resolved = crate::services::forge::forge_refs::resolve_ref(
            &registry,
            forge,
            store.as_ref(),
            refs_policy,
            &name,
            &req.package_id.version,
        )
        .await?;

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
        let warnings = match commit.policy.judge_path(path) {
            HfPathVerdict::Refuse(reason) => return Err(CoreError::access_denied(reason).into()),
            HfPathVerdict::Serve(w) => w
                .into_iter()
                .map(|(code, message)| (code.to_owned(), message))
                .collect(),
        };
        let index = self.hot.read().await.huggingface_tree_index.clone();
        let hub = HubOf(Arc::clone(&commit.client));
        let (registry, name, sha) = (&commit.registry, &commit.name, commit.commit());
        let found = index.lookup(&hub, registry, name, sha, path).await?;
        if !index.settled(registry, name, sha).await? {
            let who = identity.user_id.as_deref().unwrap_or("anonymous");
            index.spawn_walk(Arc::new(hub), registry, name, sha, who);
        }
        match found {
            // Known from the tree before any byte: refused here rather than
            // after the fill streamed it up to the limit (RFC 0058 phase 3).
            TreeLookup::Entry(entry) => {
                let limit = super::handle::artifact_limit(&*self.hot.read().await, registry);
                if entry.size > limit {
                    return Err(CoreError::access_denied(format!(
                        "{path} of {name} is {} bytes, above the {limit}-byte limit of \
                         registry '{registry}'",
                        entry.size
                    ))
                    .into());
                }
                Ok((entry, warnings))
            }
            TreeLookup::Missing => Err(HfError::Upstream(HfUpstreamRefusal {
                status: 404,
                error_code: Some("EntryNotFound".to_owned()),
                error_message: Some(format!("{name} has no file '{path}' at {sha}")),
            })),
            TreeLookup::TooLarge => Err(CoreError::access_denied(format!(
                "{name} at {sha} has more than {} files, more than this instance indexes",
                crate::services::protocols::huggingface::tree_index::MAX_ENTRIES
            ))
            .into()),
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
