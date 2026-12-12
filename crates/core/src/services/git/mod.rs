//! Git over smart HTTP from mirrored forge repositories (RFC 0056 §4.2,
//! §5.3, §6.2): the order of checks every git request runs, then the
//! mirror's answer.
//!
//! Every request runs every step — HTTP is stateless and a client may `POST`
//! with no `GET` before it — and steps 1–4 return before the mirror is asked
//! anything, so a caller without `source:read` or a repository outside
//! `repos` never starts a fetch.

mod carry;
mod refresh;
mod status;
mod warm;

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;

use futures::StreamExt;

use crate::entities::{
    Action, ForgeRefsPolicy, GitOid, GitRef, GitRepo, GitRepoError, GitSnapshot, Identity,
    PackageId, ReasonCode, RefAction, RefKind, RegistryKind, Verdict, VerdictState,
    FORGE_EXTRA_KEY, FORGE_PREVIOUS_COMMIT, FORGE_REF_KIND, FORGE_REQUESTED_REF,
    FORGE_RESOLVED_COMMIT,
};
use crate::error::CoreError;
use crate::ports::{
    ByteStream, GitAdvertisedRef, GitMirror, GitMirrorError, GitProtocol, GitRefView,
    GitRefreshPolicy, GitRequest, RefResolutionRepository, StoredRefResolution,
};
use crate::rules::RuleContext;
use crate::services::authz;
use crate::services::hot_config::{HotConfigLock, RegistryPolicy};

pub use carry::GitCarryError;
use refresh::Waited;
pub use refresh::{GitRefreshes, COLD_WAIT, HELD_WAIT};
pub use warm::GitWarmError;

/// A forge registry's `[git]` facet, as `HotConfig::git` holds it: present
/// only when `[git] enabled`.
pub struct GitFacet {
    pub kind: RegistryKind,
    pub mirror: Arc<dyn GitMirror>,
    /// `[git] repos`: the globs a repository must match.
    pub repos: Vec<String>,
    /// `[git] refs`: the ref patterns mirrored and advertised.
    pub refs: Vec<String>,
    pub max_repo_bytes: u64,
    /// The forge's git host (`https://github.com`): what a client's
    /// `insteadOf` rule rewrites (§4.1).
    pub remote: String,
}

impl GitFacet {
    /// Whether the lowercased `path` matches a `repos` glob: `*` is one
    /// segment, and a trailing `*` also covers nested GitLab subgroups, as
    /// `[registries.raw].repos`' `group/*` does.
    pub fn allows(&self, path: &str) -> bool {
        self.repos.iter().any(|p| repo_matches(p, path))
    }

    fn advertises(&self, name: &str) -> bool {
        self.refs.iter().any(|p| match p.split_once('*') {
            Some((pre, suf)) => {
                name.len() >= pre.len().saturating_add(suf.len())
                    && name.starts_with(pre)
                    && name.ends_with(suf)
            }
            None => name == p,
        })
    }
}

fn repo_matches(pattern: &str, path: &str) -> bool {
    let p: Vec<&str> = pattern.split('/').collect();
    let v: Vec<&str> = path.split('/').collect();
    let Some((last, init)) = p.split_last() else {
        return false;
    };
    let seg = |p: &str, v: &str| p == "*" || p.eq_ignore_ascii_case(v);
    let prefix_ok = init.len() < v.len() && init.iter().zip(&v).all(|(p, v)| seg(p, v));
    if !prefix_ok {
        return false;
    }
    if *last == "*" {
        true
    } else {
        v.len() == p.len() && v.last().is_some_and(|v| seg(last, v))
    }
}

/// Why a git request got no git answer.
#[derive(Debug)]
pub enum GitError {
    /// Not a git route here: no `[git]` facet, or a path that is not a
    /// repository (§4.2 step 1, and GitLab's `/-/`). The registry's `404`.
    NotServed,
    /// Refused by the grants (§4.2 steps 2–3): a credential-wanting `403`
    /// the middleware turns into the `401` challenge for an anonymous caller.
    Denied(CoreError),
}

impl From<GitRepoError> for GitError {
    fn from(_: GitRepoError) -> Self {
        Self::NotServed
    }
}

/// What `RegistryInfo` shows of a registry's `[git]` facet (§14 q20).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitVisibility {
    pub enabled: bool,
    /// The `repos` entries the caller's grants reach; empty for a caller who
    /// reaches none.
    pub repos: Vec<String>,
    /// The forge's git host the client rules rewrite.
    pub remote: String,
}

/// The git funnel. Stateless: everything it reads is on `HotConfig`.
pub struct GitService {
    hot: HotConfigLock,
}

impl GitService {
    pub fn new(hot: HotConfigLock) -> Self {
        Self { hot }
    }

    /// The facet of `registry`, `None` when `[git]` is off there.
    pub async fn facet(&self, registry: &str) -> Option<Arc<GitFacet>> {
        self.hot.read().await.git.get(registry).cloned()
    }

    /// `GET info/refs?service=git-upload-pack`.
    pub async fn advertise(
        &self,
        identity: &Identity,
        registry: &str,
        path: &str,
        protocol: GitProtocol,
    ) -> Result<ByteStream, GitError> {
        self.serve(identity, registry, path, GitRequest::InfoRefs { protocol })
            .await
    }

    /// `POST git-upload-pack`: `body` already bounded and decompressed.
    pub async fn fetch(
        &self,
        identity: &Identity,
        registry: &str,
        path: &str,
        protocol: GitProtocol,
        body: Bytes,
    ) -> Result<ByteStream, GitError> {
        self.serve(
            identity,
            registry,
            path,
            GitRequest::UploadPack { protocol, body },
        )
        .await
    }

    async fn serve(
        &self,
        identity: &Identity,
        registry: &str,
        path: &str,
        request: GitRequest,
    ) -> Result<ByteStream, GitError> {
        let command = command_label(&request);
        let start = std::time::Instant::now();
        let result = self.steps(identity, registry, path, request).await;
        let label = match &result {
            Ok((_, true)) => "ok",
            Ok((_, false)) => "refused",
            Err(GitError::NotServed) => return result.map(|(s, _)| s),
            Err(GitError::Denied(_)) => "denied",
        };
        metrics::counter!("batlehub_git_requests_total", "registry" => registry.to_owned(), "command" => command, "result" => label)
            .increment(1);
        // The proxy funnel's per-registry pair, which the soak's accounting
        // and the dashboards read: without it a git registry costs nothing.
        let outcome = if label == "ok" { "allowed" } else { "denied" };
        metrics::counter!("batlehub_requests_total", "registry" => registry.to_owned(), "outcome" => outcome)
            .increment(1);
        metrics::histogram!("batlehub_request_duration_seconds", "registry" => registry.to_owned())
            .record(start.elapsed().as_secs_f64());
        result.map(|(s, _)| s)
    }

    /// Steps 1–6 of §4.2; the flag is false when the answer is an `ERR`.
    async fn steps(
        &self,
        identity: &Identity,
        registry: &str,
        path: &str,
        request: GitRequest,
    ) -> Result<(ByteStream, bool), GitError> {
        let facet = self.facet(registry).await.ok_or(GitError::NotServed)?;
        let path = path.strip_suffix(".git").unwrap_or(path);
        let repo = GitRepo::parse(facet.kind, registry, path)?;
        let pkg = PackageId::new(registry, repo.path(), "*");
        authz::authorize_grants_public(&self.hot, &pkg, identity, Action::SourceRead)
            .await
            .map_err(GitError::Denied)?;
        authz::authorize_name(&self.hot, &pkg, identity, Action::SourceRead)
            .await
            .map_err(GitError::Denied)?;
        if !facet.allows(repo.path()) {
            return Ok(refused(format!(
                "repository allowlist: '{}' is not listed for registry '{registry}'; ask an \
                 administrator to add it to [registries.git].repos",
                repo.path()
            )));
        }
        let snapshot = match self.current(&facet, &repo).await {
            Ok(s) => s,
            Err(text) => return Ok(refused(text)),
        };
        let held = match self.held(&repo, &request).await {
            Ok(held) => held,
            Err(text) => return Ok(refused(text)),
        };
        let view = self.view(&facet, &snapshot, identity, &held).await;
        let refusal = |e: &GitMirrorError| match e {
            GitMirrorError::Withheld(oid) => held
                .get(oid)
                .cloned()
                .unwrap_or_else(|| failure_text(e, &repo)),
            e => failure_text(e, &repo),
        };
        match facet
            .mirror
            .upload_pack(&snapshot, &view, request.clone())
            .await
        {
            Ok(stream) => Ok((stream, true)),
            // §5.4: a restore out of step; the generation before still serves.
            Err(GitMirrorError::PackMissing) => match self.previous(&facet, &snapshot).await {
                Some(prev) => {
                    let view = GitRefView {
                        advertised: self
                            .filtered(&facet, &[&prev], identity, false, &held)
                            .await
                            .into_iter()
                            .next()
                            .unwrap_or_default(),
                        previous_tips: Vec::new(),
                        withheld: view.withheld,
                    };
                    match facet.mirror.upload_pack(&prev, &view, request).await {
                        Ok(stream) => Ok((stream, true)),
                        Err(e) => Ok(refused(refusal(&e))),
                    }
                }
                None => Ok(refused(failure_text(&GitMirrorError::PackMissing, &repo))),
            },
            Err(e) => Ok(refused(refusal(&e))),
        }
    }

    /// The commits of `repo` an RFC 0018 verdict holds (§14 q4), each with the
    /// verdict's one-line refusal: one read of the repository's verdicts per
    /// request, keyed on the commit as the tarball route keys them (RFC 0019
    /// §4.2). Empty without `[registries.security]`, and for a v2 `info/refs`,
    /// which lists no ref. Fails closed, as the verdict gate does.
    async fn held(
        &self,
        repo: &GitRepo,
        request: &GitRequest,
    ) -> Result<HashMap<GitOid, String>, String> {
        if matches!(
            request,
            GitRequest::InfoRefs {
                protocol: GitProtocol::V2
            }
        ) {
            return Ok(HashMap::new());
        }
        let store = {
            let hot = self.hot.read().await;
            if !hot.security.contains_key(repo.registry()) {
                return Ok(HashMap::new());
            }
            hot.verdicts.clone()
        };
        let Some(store) = store else {
            return Ok(HashMap::new());
        };
        let verdicts = store
            .list_for_package_any_case(repo.registry(), repo.path())
            .await
            .map_err(|e| {
                tracing::error!(%repo, error = %e, "git: verdict store unavailable; refusing");
                format!(
                    "{} cannot be served: the verdict store is unavailable",
                    repo.path()
                )
            })?;
        let now = chrono::Utc::now();
        Ok(verdicts
            .into_iter()
            .filter(|v| holds(v, now))
            .filter_map(|v| Some((GitOid::parse(&v.package.version).ok()?, v.short_message())))
            .collect())
    }

    /// The snapshot to answer from: the head when fresh, else what a refresh
    /// brings within its bound, else the stale head when `serve_stale` allows.
    async fn current(&self, facet: &GitFacet, repo: &GitRepo) -> Result<GitSnapshot, String> {
        let (policy, serve_stale, refreshes) = self.refresh_policy(facet, repo).await;
        let held = match facet.mirror.snapshot(repo).await {
            Ok(held) => held,
            Err(e) => return Err(failure_text(&e, repo)),
        };
        if let Some(s) = &held {
            let age = (chrono::Utc::now() - s.fetched_at)
                .to_std()
                .unwrap_or_default();
            if policy.frozen || age < policy.branch_ttl {
                metrics::counter!("batlehub_git_mirror_refresh_total", "registry" => repo.registry().to_owned(), "result" => "fresh")
                    .increment(1);
                return Ok(s.clone());
            }
        }
        let bound = refreshes.bound(held.is_some());
        let since = held.as_ref().map(|s| s.fetched_at);
        let waited = refreshes
            .wait(&facet.mirror, repo, &policy, bound, since)
            .await;
        let stale = |held: GitSnapshot| {
            metrics::counter!("batlehub_git_mirror_refresh_total", "registry" => repo.registry().to_owned(), "result" => "stale")
                .increment(1);
            tracing::info!(%repo, generation = held.generation, "git: answered from a stale mirror");
            held
        };
        match (waited, held) {
            (Waited::Snapshot(s), _) => Ok(s),
            (Waited::TimedOut, Some(held)) => Ok(stale(held)),
            (Waited::TimedOut, None) => {
                Err(format!("mirror of {} is being fetched, retry", repo.path()))
            }
            (Waited::Failed(_), Some(held)) if serve_stale => Ok(stale(held)),
            (
                Waited::Failed(
                    GitMirrorError::Upstream
                    | GitMirrorError::BackingOff
                    | GitMirrorError::LeaseLost,
                ),
                Some(_),
            ) => Err(format!(
                "upstream unreachable for {}, and [registries.cache] serve_stale is off",
                repo.path()
            )),
            (Waited::Failed(e), _) => Err(failure_text(&e, repo)),
        }
    }

    /// What a refresh of `repo` may do now, whether a stale snapshot may be
    /// served (`[registries.cache] serve_stale`), and the running refreshes.
    /// On an air-gapped instance the mirror is frozen: what a bundle carried
    /// is served as fresh, and nothing is fetched (§5.5).
    async fn refresh_policy(
        &self,
        facet: &GitFacet,
        repo: &GitRepo,
    ) -> (GitRefreshPolicy, bool, Arc<GitRefreshes>) {
        let hot = self.hot.read().await;
        let refs = hot
            .forge_refs
            .get(repo.registry())
            .cloned()
            .unwrap_or_default();
        let serve_stale = hot
            .policies
            .get(repo.registry())
            .is_none_or(|p| p.serve_stale_metadata);
        (
            GitRefreshPolicy {
                refs: facet.refs.clone(),
                max_repo_bytes: facet.max_repo_bytes,
                frozen: refs.frozen || hot.air_gap.enabled,
                branch_ttl: refs.branch_ttl,
                warm: false,
            },
            serve_stale,
            Arc::clone(&hot.git_refreshes),
        )
    }

    /// The filtered advertisement, and the filtered tips of the generation
    /// before (§14 q18), which a `want` may still name.
    async fn view(
        &self,
        facet: &GitFacet,
        snapshot: &GitSnapshot,
        identity: &Identity,
        held: &HashMap<GitOid, String>,
    ) -> GitRefView {
        let prev = self.previous(facet, snapshot).await;
        let snapshots: Vec<&GitSnapshot> = std::iter::once(snapshot).chain(prev.as_ref()).collect();
        let mut lists = self
            .filtered(facet, &snapshots, identity, true, held)
            .await
            .into_iter();
        let advertised = lists.next().unwrap_or_default();
        let previous_tips = lists
            .next()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.symref_target.is_none())
            .flat_map(|r| std::iter::once(r.target).chain(r.peeled))
            .collect::<Vec<GitOid>>();
        GitRefView {
            advertised,
            previous_tips,
            withheld: held.keys().cloned().collect(),
        }
    }

    /// The advertisement of each of `snapshots`, all of one repository (§4.2
    /// *The advertisement*): `[git] refs`, less every branch under
    /// `mutable_refs = "deny"`, every tag whose commit is `held` and every tag
    /// the registry's rule chain refuses, `HEAD` first as a symref when the
    /// ref it names is left.
    ///
    /// The ref table, and the stores of the chain that answer per package,
    /// are read once for all of them, whatever the number of tags. With
    /// `record`, the first snapshot's tag commits are written to RFC 0019's
    /// ref table once per generation, so a move is detected as the tarball
    /// route detects it.
    async fn filtered(
        &self,
        facet: &GitFacet,
        snapshots: &[&GitSnapshot],
        identity: &Identity,
        record: bool,
        held: &HashMap<GitOid, String>,
    ) -> Vec<Vec<GitAdvertisedRef>> {
        let Some(first) = snapshots.first() else {
            return Vec::new();
        };
        let repo = &first.repo;
        let (refs, chain, store, refreshes) = {
            let hot = self.hot.read().await;
            (
                hot.forge_refs
                    .get(repo.registry())
                    .copied()
                    .unwrap_or_default(),
                authz::policy_in(&hot, repo.registry(), repo.path()),
                hot.ref_resolutions.clone(),
                Arc::clone(&hot.git_refreshes),
            )
        };
        let mut tags: Vec<String> = snapshots
            .iter()
            .flat_map(|s| advertised_tags(facet, s))
            .map(|(tag, _)| tag.to_owned())
            .collect();
        tags.sort();
        tags.dedup();
        let stored = match &store {
            Some(store) => match store.get_many(repo.registry(), repo.path(), &tags).await {
                Ok(rows) => Some(rows),
                Err(e) => {
                    // Nothing is invented and nothing overwritten: an
                    // unreadable table is judged as a first sight, as
                    // `resolve_ref` judges it.
                    tracing::warn!(%repo, error = %e, "git: the ref table is unreadable");
                    None
                }
            },
            None => None,
        };
        if let (true, Some(store), Some(stored)) = (record, &store, &stored) {
            record_tags(store.as_ref(), &refreshes, facet, first, stored).await;
        }
        let judge = Judge {
            refs,
            chain,
            stored,
            held,
        };
        // Every per-version store the chain reads, exemptions included, is
        // read once for all the tags (`rules::batch`).
        crate::rules::batch::batched(repo.registry(), repo.path(), tags, async {
            let mut out = Vec::with_capacity(snapshots.len());
            for snapshot in snapshots {
                out.push(self.advertised(facet, snapshot, identity, &judge).await);
            }
            out
        })
        .await
    }

    async fn advertised(
        &self,
        facet: &GitFacet,
        snapshot: &GitSnapshot,
        identity: &Identity,
        judge: &Judge<'_>,
    ) -> Vec<GitAdvertisedRef> {
        let repo = &snapshot.repo;
        let kept: Vec<&GitRef> =
            futures::stream::iter(snapshot.refs.iter().filter(|r| facet.advertises(&r.name)))
                .map(|r| async move {
                    let keep = if r.name.starts_with("refs/heads/") {
                        judge.refs.mutable_refs != RefAction::Deny
                    } else if let Some(tag) = r.name.strip_prefix("refs/tags/") {
                        !judge
                            .held
                            .contains_key(r.peeled.as_ref().unwrap_or(&r.target))
                            && self.tag_allowed(judge, repo, tag, r, identity).await
                    } else {
                        true
                    };
                    keep.then_some(r)
                })
                .buffered(16)
                .filter_map(std::future::ready)
                .collect()
                .await;
        // A HEAD naming a branch the snapshot does not hold at all is unborn;
        // one naming a branch the filter left out is not advertised.
        let head = snapshot.head.as_ref().and_then(|head| {
            let target = match kept.iter().find(|r| &r.name == head) {
                Some(r) => r.target.clone(),
                None if !snapshot.refs.iter().any(|r| &r.name == head) => GitOid::null(),
                None => return None,
            };
            Some(GitAdvertisedRef {
                name: "HEAD".into(),
                target,
                peeled: None,
                symref_target: Some(head.clone()),
            })
        });
        head.into_iter()
            .chain(kept.into_iter().map(|r| GitAdvertisedRef {
                name: r.name.clone(),
                target: r.target.clone(),
                peeled: r.peeled.clone(),
                symref_target: None,
            }))
            .collect()
    }

    /// Whether the rule chain serves `tag` to `identity`, judged as the proxy
    /// funnel judges a download of it: the coordinate RFC 0019 gives a tag,
    /// dated by the snapshot (§14 q9), with the ref facts `forge_ref` reads.
    /// Evaluate-only, as a pullability answer is: an advertisement queues no
    /// scan and writes no hold for the tags it lists.
    async fn tag_allowed(
        &self,
        judge: &Judge<'_>,
        repo: &GitRepo,
        tag: &str,
        r: &GitRef,
        identity: &Identity,
    ) -> bool {
        let Some(chain) = &judge.chain else {
            return true;
        };
        let commit = tag_commit(r);
        let previous = judge
            .stored
            .as_ref()
            .and_then(|rows| previous_commit(rows.get(tag), commit));
        let mut metadata =
            authz::synthetic_metadata(&PackageId::new(repo.registry(), repo.path(), tag));
        metadata.published_at = r.date;
        metadata.extra = serde_json::json!({
            FORGE_EXTRA_KEY: {
                FORGE_REF_KIND: RefKind::Tag.as_str(),
                FORGE_RESOLVED_COMMIT: commit,
                FORGE_PREVIOUS_COMMIT: previous,
                FORGE_REQUESTED_REF: tag,
            }
        });
        let ctx = RuleContext {
            identity,
            package: &metadata,
            action: Action::SourceRead,
            cache_entry: None,
            requested_version: Some(tag),
        };
        let (decision, rule) = crate::services::pulls::pullability::scoped(authz::evaluate_chain(
            &self.hot,
            &chain.rules,
            &metadata.id,
            &ctx,
        ))
        .await;
        if decision.is_deny() {
            tracing::debug!(%repo, tag, rule = rule.as_deref().unwrap_or(""), "git: tag withheld from the advertisement");
        }
        !decision.is_deny()
    }

    async fn previous(&self, facet: &GitFacet, snapshot: &GitSnapshot) -> Option<GitSnapshot> {
        let generation = snapshot.previous?;
        match facet.mirror.snapshot_at(&snapshot.repo, generation).await {
            Ok(prev) => prev,
            Err(e) => {
                tracing::warn!(repo = %snapshot.repo, error = %e, "git: the previous generation is unreadable");
                None
            }
        }
    }

    /// What `RegistryInfo` shows of `registry`'s git facet to `identity`:
    /// `None` when `[git]` is off; `repos` cut to the entries the caller may
    /// clone (§14 q20).
    pub async fn visibility(&self, identity: &Identity, registry: &str) -> Option<GitVisibility> {
        let facet = self.facet(registry).await?;
        let mut repos = Vec::new();
        for entry in &facet.repos {
            let pkg = PackageId::new(registry, entry.to_ascii_lowercase(), "*");
            // Asking is not traffic: a shadowed grant records nothing here.
            let reaches = crate::services::pulls::pullability::scoped(
                authz::authorize_grants_public(&self.hot, &pkg, identity, Action::SourceRead),
            )
            .await
            .is_ok();
            if reaches {
                repos.push(entry.clone());
            }
        }
        Some(GitVisibility {
            enabled: true,
            repos,
            remote: facet.remote.clone(),
        })
    }
}

/// What the advertisement of one repository is filtered by, read once per
/// request.
struct Judge<'a> {
    refs: ForgeRefsPolicy,
    chain: Option<Arc<RegistryPolicy>>,
    /// The ref table's rows for every tag judged; `None` without a table, or
    /// when it could not be read.
    stored: Option<HashMap<String, StoredRefResolution>>,
    /// The commits a verdict holds.
    held: &'a HashMap<GitOid, String>,
}

/// Whether a stored verdict refuses its commit now. The verdict gate
/// re-judges a row on every read; this reads rows no tarball request has
/// re-judged, so the one hold that lifts by the clock alone, an age gate
/// with its `available_at` passed, is lifted here as that read would.
fn holds(v: &Verdict, now: chrono::DateTime<chrono::Utc>) -> bool {
    match v.state {
        VerdictState::Allowed | VerdictState::Warned => false,
        VerdictState::Denied => true,
        VerdictState::Quarantined => {
            let age_only = !v.reason_codes.is_empty()
                && v.reason_codes
                    .iter()
                    .all(|c| *c == ReasonCode::MinAgeNotMet);
            !(age_only && v.available_at.is_some_and(|at| at <= now))
        }
    }
}

/// The advertised tags of `snapshot`, each with the commit it names.
fn advertised_tags<'a>(
    facet: &'a GitFacet,
    snapshot: &'a GitSnapshot,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    snapshot
        .refs
        .iter()
        .filter(|r| facet.advertises(&r.name))
        .filter_map(|r| Some((r.name.strip_prefix("refs/tags/")?, tag_commit(r))))
}

fn tag_commit(r: &GitRef) -> &str {
    r.peeled.as_ref().unwrap_or(&r.target).as_str()
}

/// The commit a tag resolved to before, when it now names another one: the
/// `previous` RFC 0019's ref table keeps, read as `resolve_ref` reads it.
fn previous_commit(stored: Option<&StoredRefResolution>, commit: &str) -> Option<String> {
    match stored {
        Some(s) if s.sha != commit => Some(s.sha.clone()),
        Some(s) => s.previous.clone(),
        None => None,
    }
}

/// Write the commit of every tag of `snapshot` first seen or moved since
/// `stored` was read, keeping `previous` as `resolve_ref` does, so the
/// tarball route and the console's moving-refs panel see it too. Once per
/// generation per process: a request after the first writes nothing.
async fn record_tags(
    store: &dyn RefResolutionRepository,
    refreshes: &GitRefreshes,
    facet: &GitFacet,
    snapshot: &GitSnapshot,
    stored: &HashMap<String, StoredRefResolution>,
) {
    let repo = &snapshot.repo;
    if !refreshes.claim_record(repo, snapshot.generation) {
        return;
    }
    let now = chrono::Utc::now();
    let rows: Vec<(String, StoredRefResolution)> = advertised_tags(facet, snapshot)
        .filter_map(|(tag, commit)| {
            let before = stored.get(tag);
            before.is_none_or(|s| s.sha != commit).then(|| {
                (
                    tag.to_owned(),
                    StoredRefResolution {
                        kind: RefKind::Tag,
                        sha: commit.to_owned(),
                        resolved_at: now,
                        previous: previous_commit(before, commit),
                    },
                )
            })
        })
        .collect();
    if let Err(e) = store.upsert_many(repo.registry(), repo.path(), &rows).await {
        tracing::warn!(%repo, error = %e, "git: could not record the tags' commits");
        refreshes.unclaim(repo, snapshot.generation);
    }
}

fn command_label(request: &GitRequest) -> &'static str {
    match request {
        GitRequest::InfoRefs {
            protocol: GitProtocol::V0,
        }
        | GitRequest::UploadPack {
            protocol: GitProtocol::V0,
            ..
        } => "v0",
        GitRequest::InfoRefs { .. } => "info-refs",
        GitRequest::UploadPack { body, .. } => {
            if body.windows(13).any(|w| w == b"command=fetch") {
                "fetch"
            } else {
                "ls-refs"
            }
        }
    }
}

/// The fixed `ERR` text for a mirror failure (§4.4); never the error's own
/// upstream detail, which the adapter logged.
fn failure_text(e: &GitMirrorError, repo: &GitRepo) -> String {
    let path = repo.path();
    match e {
        GitMirrorError::TooLarge => format!(
            "{path} exceeds max_repo_bytes for registry '{}'",
            repo.registry()
        ),
        GitMirrorError::Redirected => format!(
            "upstream redirected the mirror fetch of {path}; it was probably renamed, update \
             [registries.git].repos"
        ),
        GitMirrorError::NotFoundUpstream => {
            format!("{path} was not found upstream, or the registry's credential cannot read it")
        }
        GitMirrorError::Busy => "server busy, retry".to_owned(),
        GitMirrorError::RateLimited => format!(
            "new mirrors for registry '{}' are rate-limited, retry later",
            repo.registry()
        ),
        GitMirrorError::RefreshRunning => format!("mirror of {path} is being fetched, retry"),
        GitMirrorError::Storage | GitMirrorError::InvalidSnapshot | GitMirrorError::PackMissing => {
            format!("the mirror of {path} is unavailable, retry")
        }
        GitMirrorError::Upstream | GitMirrorError::BackingOff | GitMirrorError::LeaseLost => {
            format!("upstream unreachable and no mirror of {path} is held")
        }
        GitMirrorError::Withheld(oid) => {
            format!("commit {oid} of {path} is held by a security verdict")
        }
    }
}

/// One `ERR` pkt-line as the whole answer.
fn refused(text: String) -> (ByteStream, bool) {
    let line = format!("ERR {text}\n");
    // A pkt-line carries at most 65516 bytes of data.
    let payload = line.as_bytes();
    let payload = payload.get(..65516).unwrap_or(payload);
    let mut out = format!("{:04x}", payload.len().saturating_add(4)).into_bytes();
    out.extend_from_slice(payload);
    let chunk: Result<Bytes, CoreError> = Ok(Bytes::from(out));
    (Box::pin(futures::stream::iter([chunk])), false)
}

#[cfg(test)]
mod tests;
