//! The Hugging Face Hub ports (RFC 0058 §6.1): what the upstream client
//! answers beyond `RegistryClient`, and the per-path tree index of a proxied
//! commit (§5.2, §14 q38, q45, q57).
//!
//! Only the tree-index half of `HuggingfaceRepoStore` exists yet: the
//! repositories, commits, refs and tokens of the write side land with the
//! phases that read them.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use tokio::sync::RwLock;

use crate::error::CoreError;

/// One file of a commit's tree, as the Hub lists it in `tree` and
/// `paths-info`, and as one row of the tree index stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfTreeEntry {
    pub path: String,
    /// The real size: `lfs.size` for an LFS file, `size` otherwise.
    pub size: u64,
    /// The git blob SHA-1 (`oid`), 40 hex.
    pub git_oid: String,
    /// The LFS object id, a SHA-256 in bare hex; `None` for a file in git.
    pub lfs_oid: Option<String>,
    pub xet_hash: Option<String>,
}

impl HfTreeEntry {
    /// `PackageMetadata::checksum` for this file: the LFS SHA-256 as bare hex,
    /// or `gitsha1-<base64>` built from the git blob id. Never the blob id as
    /// bare 40 hex: `integrity` reads that as a plain SHA-1 of the content,
    /// which a git blob id is not (RFC 0058 §6.1).
    pub fn checksum(&self) -> Option<String> {
        if let Some(oid) = &self.lfs_oid {
            return Some(oid.to_ascii_lowercase());
        }
        let raw = hex::decode(&self.git_oid).ok().filter(|b| b.len() == 20)?;
        Some(format!("gitsha1-{}", STANDARD.encode(raw)))
    }
}

/// Upstream's answer when it was not a success: its status, and the
/// `X-Error-Code` / `X-Error-Message` the client keys its own errors on
/// (`RepoNotFound`, `RevisionNotFound`, `GatedRepo`), kept so a handler can
/// relay them exactly (RFC 0058 §4.2 *Refusals*).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfUpstreamRefusal {
    pub status: u16,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

impl HfUpstreamRefusal {
    /// `401 GatedRepo`: the repository exists, its files need an accepted
    /// licence the configured token does not carry.
    pub fn is_gated(&self) -> bool {
        self.error_code.as_deref() == Some("GatedRepo")
    }

    /// The repository, revision or file does not exist. The Hub answers a
    /// missing repository `401` with no code (probed 2026-12-13), so a `401`
    /// that is not `GatedRepo` counts too.
    pub fn is_not_found(&self) -> bool {
        matches!(
            self.error_code.as_deref(),
            Some("RepoNotFound" | "RevisionNotFound" | "EntryNotFound")
        ) || self.status == 404
            || (self.status == 401 && !self.is_gated())
    }

    fn describe(&self) -> String {
        format!(
            "the Hub answered {}{}{}",
            self.status,
            self.error_code
                .as_deref()
                .map(|c| format!(" {c}"))
                .unwrap_or_default(),
            self.error_message
                .as_deref()
                .map(|m| format!(": {m}"))
                .unwrap_or_default(),
        )
    }
}

/// A Hub call's failure: upstream's own refusal, kept whole, or anything else.
#[derive(Debug, thiserror::Error)]
pub enum HfError {
    #[error("{}", .0.describe())]
    Upstream(HfUpstreamRefusal),
    #[error(transparent)]
    Core(#[from] CoreError),
}

impl From<HfError> for CoreError {
    fn from(e: HfError) -> Self {
        match e {
            HfError::Core(e) => e,
            HfError::Upstream(r) if r.is_not_found() => CoreError::NotFound(r.describe()),
            // A refusal, never an outage: as `Registry` it would be served
            // stale at the ref's last commit (RFC 0058 §4.2).
            HfError::Upstream(r) if matches!(r.status, 401 | 403) => {
                CoreError::access_denied(r.describe())
            }
            HfError::Upstream(r) => CoreError::Registry(r.describe()),
        }
    }
}

/// What a `tree` request forwards upstream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HfTreeQuery {
    /// A directory of the commit; `None` is the root.
    pub path: Option<String>,
    pub recursive: bool,
    pub expand: bool,
    /// The opaque cursor of a previous page's `next_cursor`.
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

/// One page of `tree`, or a `paths-info` answer (which has no next page).
#[derive(Debug, Clone, PartialEq)]
pub struct HfTreePage {
    /// The upstream JSON array, as received.
    pub document: serde_json::Value,
    /// Its files, typed; directories are not listed here.
    pub entries: Vec<HfTreeEntry>,
    /// The `cursor` of upstream's `Link: rel="next"`. The link itself is
    /// absolute and names the Hub, so only the cursor leaves the client.
    pub next_cursor: Option<String>,
}

/// The `revision` document, with what the instance reads of it.
#[derive(Debug, Clone, PartialEq)]
pub struct HfRevision {
    pub sha: String,
    pub last_modified: Option<DateTime<Utc>>,
    pub document: serde_json::Value,
}

/// One branch, tag or pull request of `refs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfRef {
    pub name: String,
    /// The full ref, `refs/heads/main`, `refs/tags/v1`, `refs/pr/1`.
    pub git_ref: String,
    pub target_commit: String,
}

/// The `refs` document (asked with `include_prs=1`).
#[derive(Debug, Clone, PartialEq)]
pub struct HfRefs {
    pub branches: Vec<HfRef>,
    pub tags: Vec<HfRef>,
    pub pull_requests: Vec<HfRef>,
    pub document: serde_json::Value,
}

/// The Hub's documents, which a `huggingface` client answers beyond
/// `RegistryClient` (RFC 0058 §5.1). Reached through
/// `RegistryClient::huggingface`. `repo` is the package name: `org/name` for
/// a model, `datasets/org/name` for a dataset. A revision is already
/// percent-decoded; the client encodes it again.
///
/// Every method defaults to refusing, as `ForgeRegistry`'s optional ones do.
#[async_trait]
pub trait HuggingfaceUpstream: Send + Sync {
    /// The name every grant and rule sees: a legacy name with no organisation
    /// (`gpt2`) as upstream's `307` names it (`openai-community/gpt2`); any
    /// other name unchanged, without a request.
    async fn canonical_name(&self, repo: &str) -> Result<String, HfError> {
        let _ = repo;
        Err(not_supported())
    }

    /// `revision/{rev}`, read under 32 MiB.
    async fn revision(&self, repo: &str, rev: &str) -> Result<HfRevision, HfError> {
        let _ = (repo, rev);
        Err(not_supported())
    }

    /// One page of `tree/{rev}[/{path}]`.
    async fn tree_page(
        &self,
        repo: &str,
        rev: &str,
        query: &HfTreeQuery,
    ) -> Result<HfTreePage, HfError> {
        let _ = (repo, rev, query);
        Err(not_supported())
    }

    /// `paths-info/{rev}` for `paths`.
    async fn paths_info(
        &self,
        repo: &str,
        rev: &str,
        paths: &[String],
        expand: bool,
    ) -> Result<HfTreePage, HfError> {
        let _ = (repo, rev, paths, expand);
        Err(not_supported())
    }

    /// `refs`, pull requests included.
    async fn refs(&self, repo: &str) -> Result<HfRefs, HfError> {
        let _ = repo;
        Err(not_supported())
    }
}

/// A registry client's Hub half, owned, for what outlives the request that
/// found it: the tree index's background walk holds one.
pub struct HubOf(pub std::sync::Arc<dyn super::RegistryClient>);

impl HubOf {
    fn hub(&self) -> Result<&dyn HuggingfaceUpstream, HfError> {
        self.0.huggingface().ok_or_else(not_supported)
    }
}

#[async_trait]
impl HuggingfaceUpstream for HubOf {
    async fn canonical_name(&self, repo: &str) -> Result<String, HfError> {
        self.hub()?.canonical_name(repo).await
    }

    async fn revision(&self, repo: &str, rev: &str) -> Result<HfRevision, HfError> {
        self.hub()?.revision(repo, rev).await
    }

    async fn tree_page(
        &self,
        repo: &str,
        rev: &str,
        query: &HfTreeQuery,
    ) -> Result<HfTreePage, HfError> {
        self.hub()?.tree_page(repo, rev, query).await
    }

    async fn paths_info(
        &self,
        repo: &str,
        rev: &str,
        paths: &[String],
        expand: bool,
    ) -> Result<HfTreePage, HfError> {
        self.hub()?.paths_info(repo, rev, paths, expand).await
    }

    async fn refs(&self, repo: &str) -> Result<HfRefs, HfError> {
        self.hub()?.refs(repo).await
    }
}

fn not_supported() -> HfError {
    HfError::Core(CoreError::NotSupported(
        "this client does not speak the Hugging Face Hub".to_owned(),
    ))
}

/// The tree index's state for one commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HfTreeWalk {
    /// Every page is in: a missing row is an absence.
    pub complete: bool,
    /// The commit has more entries than the index takes; its rows are gone.
    pub refused: bool,
    /// Where a walk taking over continues.
    pub cursor: Option<String>,
    pub entries: u64,
}

/// The proxied tree index of RFC 0058 §5.2: one row per file of a commit,
/// written page by page by the one walk that holds the commit's lease, so the
/// tree is never held whole (§14 q45, q57).
///
/// Every write of a walk is fenced on its `holder` and a live lease: a walk
/// whose lease expired and was taken over writes nothing.
#[async_trait]
pub trait HuggingfaceRepoStore: Send + Sync {
    /// Take the commit's walk lease, or renew it for the same `holder`.
    /// `None` when another holder's lease is live, or the commit is complete
    /// or refused: nothing to walk.
    async fn acquire_walk(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<HfTreeWalk>, CoreError>;

    /// Upsert one page's rows and the cursor of the next, renewing the lease;
    /// the commit's entry count after it. `None`, and nothing written, when
    /// `holder` no longer holds the lease.
    #[allow(clippy::too_many_arguments)]
    async fn put_page(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
        ttl: Duration,
        entries: &[HfTreeEntry],
        next_cursor: Option<&str>,
    ) -> Result<Option<u64>, CoreError>;

    /// Set the `complete` marker and release the lease.
    async fn mark_complete(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
    ) -> Result<bool, CoreError>;

    /// Refuse the commit for its size: its rows are deleted, the marker kept
    /// so no walk starts again until it is evicted.
    async fn mark_refused(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
    ) -> Result<bool, CoreError>;

    async fn state(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
    ) -> Result<Option<HfTreeWalk>, CoreError>;

    /// One row, recording the commit's last access.
    async fn lookup(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        path: &str,
    ) -> Result<Option<HfTreeEntry>, CoreError>;

    /// How many rows the commit has.
    async fn count(&self, registry: &str, repo: &str, commit: &str) -> Result<u64, CoreError>;

    /// Forget the commit: rows and state.
    async fn delete_commit(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
    ) -> Result<(), CoreError>;

    /// Forget every commit of `registry` unread for `idle_days` and not being
    /// walked; returns how many.
    async fn evict_idle(&self, registry: &str, idle_days: u32) -> Result<u64, CoreError>;
}

type CommitKey = (String, String, String);

#[derive(Debug, Default)]
struct MemCommit {
    walk: HfTreeWalk,
    lease: Option<(String, DateTime<Utc>)>,
    last_access: DateTime<Utc>,
    rows: BTreeMap<String, HfTreeEntry>,
}

impl MemCommit {
    fn held_by(&self, holder: &str, now: DateTime<Utc>) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|(h, until)| h == holder && *until > now)
    }
}

/// [`HuggingfaceRepoStore`] in memory: one replica, for a `memory` cache and
/// for tests.
#[derive(Debug, Default)]
pub struct InMemoryHuggingfaceRepoStore {
    commits: RwLock<HashMap<CommitKey, MemCommit>>,
}

fn key(registry: &str, repo: &str, commit: &str) -> CommitKey {
    (registry.to_owned(), repo.to_owned(), commit.to_owned())
}

fn until(ttl: Duration) -> DateTime<Utc> {
    Utc::now() + chrono::Duration::from_std(ttl).unwrap_or(chrono::Duration::MAX)
}

#[async_trait]
impl HuggingfaceRepoStore for InMemoryHuggingfaceRepoStore {
    async fn acquire_walk(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<HfTreeWalk>, CoreError> {
        let now = Utc::now();
        let mut commits = self.commits.write().await;
        let c = commits
            .entry(key(registry, repo, commit))
            .or_insert_with(|| MemCommit {
                last_access: now,
                ..MemCommit::default()
            });
        let free = c
            .lease
            .as_ref()
            .is_none_or(|(h, until)| h == holder || *until <= now);
        if c.walk.complete || c.walk.refused || !free {
            return Ok(None);
        }
        c.lease = Some((holder.to_owned(), until(ttl)));
        Ok(Some(c.walk.clone()))
    }

    async fn put_page(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
        ttl: Duration,
        entries: &[HfTreeEntry],
        next_cursor: Option<&str>,
    ) -> Result<Option<u64>, CoreError> {
        let mut commits = self.commits.write().await;
        let Some(c) = commits.get_mut(&key(registry, repo, commit)) else {
            return Ok(None);
        };
        if !c.held_by(holder, Utc::now()) || c.walk.complete || c.walk.refused {
            return Ok(None);
        }
        for e in entries {
            if c.rows.insert(e.path.clone(), e.clone()).is_none() {
                c.walk.entries += 1;
            }
        }
        c.walk.cursor = next_cursor.map(str::to_owned);
        c.lease = Some((holder.to_owned(), until(ttl)));
        Ok(Some(c.walk.entries))
    }

    async fn mark_complete(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
    ) -> Result<bool, CoreError> {
        let mut commits = self.commits.write().await;
        let Some(c) = commits.get_mut(&key(registry, repo, commit)) else {
            return Ok(false);
        };
        if !c.held_by(holder, Utc::now()) {
            return Ok(false);
        }
        c.walk.complete = true;
        c.walk.cursor = None;
        c.lease = None;
        Ok(true)
    }

    async fn mark_refused(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
    ) -> Result<bool, CoreError> {
        let mut commits = self.commits.write().await;
        let Some(c) = commits.get_mut(&key(registry, repo, commit)) else {
            return Ok(false);
        };
        if !c.held_by(holder, Utc::now()) {
            return Ok(false);
        }
        c.walk.refused = true;
        c.walk.cursor = None;
        c.lease = None;
        c.rows.clear();
        Ok(true)
    }

    async fn state(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
    ) -> Result<Option<HfTreeWalk>, CoreError> {
        Ok(self
            .commits
            .read()
            .await
            .get(&key(registry, repo, commit))
            .map(|c| c.walk.clone()))
    }

    async fn lookup(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        path: &str,
    ) -> Result<Option<HfTreeEntry>, CoreError> {
        let mut commits = self.commits.write().await;
        Ok(commits.get_mut(&key(registry, repo, commit)).and_then(|c| {
            c.last_access = Utc::now();
            c.rows.get(path).cloned()
        }))
    }

    async fn count(&self, registry: &str, repo: &str, commit: &str) -> Result<u64, CoreError> {
        Ok(self
            .commits
            .read()
            .await
            .get(&key(registry, repo, commit))
            .map_or(0, |c| c.rows.len() as u64))
    }

    async fn delete_commit(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
    ) -> Result<(), CoreError> {
        self.commits
            .write()
            .await
            .remove(&key(registry, repo, commit));
        Ok(())
    }

    async fn evict_idle(&self, registry: &str, idle_days: u32) -> Result<u64, CoreError> {
        let now = Utc::now();
        let cutoff = now - chrono::Duration::days(i64::from(idle_days));
        let mut commits = self.commits.write().await;
        let before = commits.len();
        commits.retain(|(r, _, _), c| {
            let walking = c.lease.as_ref().is_some_and(|(_, until)| *until > now);
            r != registry || c.last_access >= cutoff || walking
        });
        Ok((before - commits.len()) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> HfTreeEntry {
        HfTreeEntry {
            path: path.to_owned(),
            size: 6,
            git_oid: "ce013625030ba8dba906f756967f9e9ca394464a".to_owned(),
            lfs_oid: None,
            xet_hash: None,
        }
    }

    const TTL: Duration = Duration::from_secs(60);

    #[test]
    fn a_git_file_checksum_is_the_sri_token_never_bare_hex() {
        let git = entry("config.json");
        let sum = git.checksum().expect("checksum");
        assert!(sum.starts_with("gitsha1-"), "{sum}");
        assert_ne!(sum, git.git_oid);
        // It verifies the blob it names: `printf 'hello\n' | git hash-object --stdin`.
        let mut v = crate::services::integrity::StreamingVerifier::with_len(&sum, 6).expect("v");
        v.update(b"hello\n");
        assert!(matches!(
            v.finish(),
            crate::services::integrity::IntegrityOutcome::Verified { .. }
        ));

        let lfs = HfTreeEntry {
            lfs_oid: Some("AB".repeat(32)),
            ..git
        };
        assert_eq!(lfs.checksum(), Some("ab".repeat(32)));
    }

    #[test]
    fn an_upstream_refusal_maps_onto_core_errors() {
        let r = |status, code: Option<&str>| {
            CoreError::from(HfError::Upstream(HfUpstreamRefusal {
                status,
                error_code: code.map(str::to_owned),
                error_message: None,
            }))
        };
        assert!(matches!(
            r(404, Some("RepoNotFound")),
            CoreError::NotFound(_)
        ));
        assert!(matches!(
            r(404, Some("RevisionNotFound")),
            CoreError::NotFound(_)
        ));
        assert!(matches!(r(401, None), CoreError::NotFound(_)));
        // A refusal is never an outage, which `serve_stale` would mask.
        assert!(matches!(
            r(401, Some("GatedRepo")),
            CoreError::AccessDenied(_)
        ));
        assert!(matches!(r(403, None), CoreError::AccessDenied(_)));
        assert!(matches!(r(500, None), CoreError::Registry(_)));
    }

    #[tokio::test]
    async fn one_holder_walks_and_its_writes_are_fenced() {
        let s = InMemoryHuggingfaceRepoStore::default();
        let walk = s.acquire_walk("hf", "o/r", "c", "a", TTL).await.unwrap();
        assert_eq!(walk, Some(HfTreeWalk::default()));
        // Held: another holder gets nothing and writes nothing.
        assert_eq!(
            s.acquire_walk("hf", "o/r", "c", "b", TTL).await.unwrap(),
            None
        );
        assert_eq!(
            s.put_page("hf", "o/r", "c", "b", TTL, &[entry("x")], None)
                .await
                .unwrap(),
            None
        );
        // The holder renews by asking again, and its pages count once each.
        assert!(s
            .acquire_walk("hf", "o/r", "c", "a", TTL)
            .await
            .unwrap()
            .is_some());
        let page = [entry("a"), entry("b")];
        let put = |cursor| s.put_page("hf", "o/r", "c", "a", TTL, &page, Some(cursor));
        assert_eq!(put("k1").await.unwrap(), Some(2));
        assert_eq!(put("k2").await.unwrap(), Some(2));
        let st = s.state("hf", "o/r", "c").await.unwrap().unwrap();
        assert_eq!((st.entries, st.cursor.as_deref()), (2, Some("k2")));
        assert_eq!(s.count("hf", "o/r", "c").await.unwrap(), 2);
        assert_eq!(
            s.lookup("hf", "o/r", "c", "a").await.unwrap(),
            Some(entry("a"))
        );
        assert_eq!(s.lookup("hf", "o/r", "c", "zz").await.unwrap(), None);

        assert!(!s.mark_complete("hf", "o/r", "c", "b").await.unwrap());
        assert!(s.mark_complete("hf", "o/r", "c", "a").await.unwrap());
        let st = s.state("hf", "o/r", "c").await.unwrap().unwrap();
        assert!(st.complete);
        // Complete: nothing more to walk.
        assert_eq!(
            s.acquire_walk("hf", "o/r", "c", "b", TTL).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn an_expired_lease_is_taken_over_at_its_cursor() {
        let s = InMemoryHuggingfaceRepoStore::default();
        s.acquire_walk("hf", "o/r", "c", "a", Duration::ZERO)
            .await
            .unwrap();
        // `a`'s lease is already over: its page is refused, `b` takes over.
        assert_eq!(
            s.put_page("hf", "o/r", "c", "a", Duration::ZERO, &[entry("x")], None)
                .await
                .unwrap(),
            None
        );
        s.acquire_walk("hf", "o/r", "c", "b", TTL).await.unwrap();
        let x = [entry("x")];
        let put = s.put_page("hf", "o/r", "c", "b", TTL, &x, Some("k"));
        assert_eq!(put.await.unwrap(), Some(1));
        let walk = s
            .acquire_walk("hf", "o/r", "c", "b", TTL)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(walk.cursor.as_deref(), Some("k"));
    }

    #[tokio::test]
    async fn a_refused_commit_keeps_no_rows_and_idle_commits_are_evicted() {
        let s = InMemoryHuggingfaceRepoStore::default();
        s.acquire_walk("hf", "o/r", "c", "a", TTL).await.unwrap();
        s.put_page("hf", "o/r", "c", "a", TTL, &[entry("x")], None)
            .await
            .unwrap();
        assert!(s.mark_refused("hf", "o/r", "c", "a").await.unwrap());
        assert_eq!(s.count("hf", "o/r", "c").await.unwrap(), 0);
        assert!(s.state("hf", "o/r", "c").await.unwrap().unwrap().refused);
        assert_eq!(
            s.acquire_walk("hf", "o/r", "c", "a", TTL).await.unwrap(),
            None
        );

        // `c` is not walked any more and `d` is: only `c` goes, and only for `hf`.
        s.acquire_walk("hf", "o/r", "d", "a", TTL).await.unwrap();
        s.acquire_walk("other", "o/r", "c", "a", Duration::ZERO)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(s.evict_idle("hf", 0).await.unwrap(), 1);
        assert!(s.state("hf", "o/r", "c").await.unwrap().is_none());
        assert!(s.state("hf", "o/r", "d").await.unwrap().is_some());
        assert!(s.state("other", "o/r", "c").await.unwrap().is_some());

        s.delete_commit("hf", "o/r", "d").await.unwrap();
        assert!(s.state("hf", "o/r", "d").await.unwrap().is_none());
    }
}
