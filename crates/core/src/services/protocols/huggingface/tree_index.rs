//! The proxied tree index's walk (RFC 0058 §5.2, §14 q38, q45, q57).
//!
//! A commit's recursive tree is walked once, cluster-wide under the store's
//! lease, page by page; each page becomes rows of
//! [`HuggingfaceRepoStore`] and is dropped, so the tree is never held whole.
//! Until the commit's `complete` marker is set a missing row is not an
//! absence, and [`TreeIndex::lookup`] asks `paths-info` for its one path,
//! which is what answers a cold `HEAD` inside the client's 10 s.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::CoreError;
use crate::ports::{HfError, HfTreeEntry, HfTreeQuery, HuggingfaceRepoStore, HuggingfaceUpstream};

/// The most entries one commit's index takes; a larger commit is refused
/// with its reason (§14 q45).
pub const MAX_ENTRIES: u64 = 1_000_000;
/// Walks one process runs at once (§14 q57).
pub const WALKS_PER_PROCESS: usize = 2;
/// How long a walk's lease lasts without a page; every page renews it.
const LEASE_TTL: Duration = Duration::from_secs(60);

/// What the index says about one path of a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeLookup {
    Entry(HfTreeEntry),
    /// Not a file of the commit.
    Missing,
    /// The commit has more than [`MAX_ENTRIES`] entries and is refused.
    TooLarge,
}

/// How a walk ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkOutcome {
    /// Every page is in.
    Complete { entries: u64 },
    /// Past [`MAX_ENTRIES`]: its rows were deleted, the commit marked.
    Refused { entries: u64 },
    /// Another walk holds the lease, or the commit is already done.
    NotNeeded,
    /// The lease was taken over mid-walk; the new holder continues.
    LostLease,
}

/// One process's walker over the shared index.
pub struct TreeIndex {
    store: Arc<dyn HuggingfaceRepoStore>,
    /// This process, in every lease it takes (`{replica}:{n}`).
    replica: String,
    next_walk: AtomicU64,
    walks: Arc<Semaphore>,
    /// The identities with a walk running here: one each.
    walking: Arc<Mutex<HashSet<String>>>,
    max_entries: u64,
}

/// Frees an identity's walk slot when its walk ends, however it ends.
struct IdentitySlot {
    walking: Arc<Mutex<HashSet<String>>>,
    identity: String,
}

impl Drop for IdentitySlot {
    fn drop(&mut self) {
        self.walking
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.identity);
    }
}

impl TreeIndex {
    pub fn new(store: Arc<dyn HuggingfaceRepoStore>, replica: impl Into<String>) -> Self {
        Self {
            store,
            replica: replica.into(),
            next_walk: AtomicU64::new(0),
            walks: Arc::new(Semaphore::new(WALKS_PER_PROCESS)),
            walking: Arc::default(),
            max_entries: MAX_ENTRIES,
        }
    }

    /// Forget every commit of `registry` unread for `idle_days` and not
    /// being walked (§14 q57); returns how many.
    pub async fn evict_idle(&self, registry: &str, idle_days: u32) -> Result<u64, CoreError> {
        self.store.evict_idle(registry, idle_days).await
    }

    #[cfg(test)]
    fn with_max_entries(mut self, max: u64) -> Self {
        self.max_entries = max;
        self
    }

    /// One path of `commit`: the index's row, or, while the index is not
    /// complete, upstream's `paths-info` for that path alone.
    pub async fn lookup(
        &self,
        upstream: &dyn HuggingfaceUpstream,
        registry: &str,
        repo: &str,
        commit: &str,
        path: &str,
    ) -> Result<TreeLookup, HfError> {
        let state = self.store.state(registry, repo, commit).await?;
        if state.as_ref().is_some_and(|s| s.refused) {
            return Ok(TreeLookup::TooLarge);
        }
        if let Some(entry) = self.store.lookup(registry, repo, commit, path).await? {
            return Ok(TreeLookup::Entry(entry));
        }
        if state.is_some_and(|s| s.complete) {
            return Ok(TreeLookup::Missing);
        }
        let page = upstream
            .paths_info(repo, commit, &[path.to_owned()], false)
            .await?;
        Ok(page
            .entries
            .into_iter()
            .find(|e| e.path == path)
            .map_or(TreeLookup::Missing, TreeLookup::Entry))
    }

    /// The file of `commit` whose Xet hash is `xet_hash`, walking the commit
    /// first when no walk has settled it (§5.4.2: a reconstruction names a
    /// hash, not a path, so only the whole tree can answer). `Missing` while
    /// another walk still holds the commit, or this process or `identity`
    /// already runs its share of walks, with `false`: the caller asks again
    /// later.
    pub async fn lookup_xet(
        &self,
        upstream: &dyn HuggingfaceUpstream,
        (registry, repo, commit): (&str, &str, &str),
        xet_hash: &str,
        identity: &str,
    ) -> Result<(TreeLookup, bool), HfError> {
        if let Some(entry) = self
            .store
            .lookup_xet(registry, repo, commit, xet_hash)
            .await?
        {
            return Ok((TreeLookup::Entry(entry), true));
        }
        if !self.settled(registry, repo, commit).await? {
            let Some(_held) = self.slot(identity) else {
                return Ok((TreeLookup::Missing, false));
            };
            self.walk(upstream, registry, repo, commit).await?;
        }
        let state = self.store.state(registry, repo, commit).await?;
        if state.as_ref().is_some_and(|s| s.refused) {
            return Ok((TreeLookup::TooLarge, true));
        }
        let found = self
            .store
            .lookup_xet(registry, repo, commit, xet_hash)
            .await?
            .map_or(TreeLookup::Missing, TreeLookup::Entry);
        Ok((found, state.is_some_and(|s| s.complete)))
    }

    /// Whether `commit` needs no walk: complete, or refused for its size.
    pub async fn settled(&self, registry: &str, repo: &str, commit: &str) -> Result<bool, HfError> {
        Ok(self
            .store
            .state(registry, repo, commit)
            .await?
            .is_some_and(|s| s.complete || s.refused))
    }

    /// Start `commit`'s walk in the background for `identity`, unless this
    /// process already runs [`WALKS_PER_PROCESS`] or `identity` runs one.
    /// `false` when it did not start: a later request asks again.
    pub fn spawn_walk(
        self: &Arc<Self>,
        upstream: Arc<dyn HuggingfaceUpstream>,
        registry: &str,
        repo: &str,
        commit: &str,
        identity: &str,
    ) -> bool {
        let Some(held) = self.slot(identity) else {
            return false;
        };
        let this = Arc::clone(self);
        let (registry, repo, commit) = (registry.to_owned(), repo.to_owned(), commit.to_owned());
        tokio::spawn(async move {
            let _held = held;
            match this
                .walk(upstream.as_ref(), &registry, &repo, &commit)
                .await
            {
                Ok(outcome) => {
                    tracing::debug!(
                        registry,
                        repo,
                        commit,
                        ?outcome,
                        "huggingface tree walk ended"
                    );
                }
                Err(e) => {
                    tracing::warn!(registry, repo, commit, error = %e, "huggingface tree walk failed");
                }
            }
        });
        true
    }

    /// One of this process's [`WALKS_PER_PROCESS`] walks, and `identity`'s
    /// one, held until dropped; `None` when either is taken.
    fn slot(&self, identity: &str) -> Option<(OwnedSemaphorePermit, IdentitySlot)> {
        let permit = Arc::clone(&self.walks).try_acquire_owned().ok()?;
        self.walking
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(identity.to_owned())
            .then(|| {
                let slot = IdentitySlot {
                    walking: Arc::clone(&self.walking),
                    identity: identity.to_owned(),
                };
                (permit, slot)
            })
    }

    /// Walk `commit` to the end, from the cursor a previous holder left.
    pub async fn walk(
        &self,
        upstream: &dyn HuggingfaceUpstream,
        registry: &str,
        repo: &str,
        commit: &str,
    ) -> Result<WalkOutcome, HfError> {
        // Per walk, not per process: two walks of one commit here must not
        // share a lease.
        let holder = format!(
            "{}:{}",
            self.replica,
            self.next_walk.fetch_add(1, Ordering::Relaxed)
        );
        let Some(state) = self
            .store
            .acquire_walk(registry, repo, commit, &holder, LEASE_TTL)
            .await?
        else {
            return Ok(WalkOutcome::NotNeeded);
        };
        let mut cursor = state.cursor;
        let mut known = state.entries;
        loop {
            let query = HfTreeQuery {
                recursive: true,
                cursor: cursor.take(),
                ..HfTreeQuery::default()
            };
            let page = upstream.tree_page(repo, commit, &query).await?;
            let Some(entries) = self
                .store
                .put_page(
                    registry,
                    repo,
                    commit,
                    &holder,
                    LEASE_TTL,
                    &page.entries,
                    page.next_cursor.as_deref(),
                )
                .await?
            else {
                return Ok(WalkOutcome::LostLease);
            };
            // A page that adds no entry and names a next one is a cursor
            // that cycles: the walk would never end.
            if entries == known && page.next_cursor.is_some() {
                return Err(HfError::Core(CoreError::Registry(format!(
                    "the Hub's tree of {repo} at {commit} pages in a cycle"
                ))));
            }
            known = entries;
            if entries > self.max_entries {
                return Ok(
                    if self
                        .store
                        .mark_refused(registry, repo, commit, &holder)
                        .await?
                    {
                        WalkOutcome::Refused { entries }
                    } else {
                        WalkOutcome::LostLease
                    },
                );
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => {
                    return Ok(
                        if self
                            .store
                            .mark_complete(registry, repo, commit, &holder)
                            .await?
                        {
                            WalkOutcome::Complete { entries }
                        } else {
                            WalkOutcome::LostLease
                        },
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{HfTreePage, InMemoryHuggingfaceRepoStore};
    use async_trait::async_trait;
    use std::sync::atomic::AtomicUsize;

    fn entry(path: &str) -> HfTreeEntry {
        HfTreeEntry {
            path: path.to_owned(),
            size: 1,
            git_oid: "ce013625030ba8dba906f756967f9e9ca394464a".to_owned(),
            lfs_oid: None,
            xet_hash: None,
        }
    }

    /// `pages` pages of two files each, chained by cursor; counts its calls.
    #[derive(Default)]
    struct FakeHub {
        pages: usize,
        tree_calls: AtomicUsize,
        paths_info_calls: AtomicUsize,
        /// Hold every `tree_page` until released, to keep a walk running.
        gate: Option<Arc<tokio::sync::Notify>>,
        /// The last page names the first again.
        cycle: bool,
    }

    #[async_trait]
    impl HuggingfaceUpstream for FakeHub {
        async fn tree_page(
            &self,
            _: &str,
            _: &str,
            q: &HfTreeQuery,
        ) -> Result<HfTreePage, HfError> {
            if let Some(g) = &self.gate {
                g.notified().await;
            }
            self.tree_calls.fetch_add(1, Ordering::SeqCst);
            let n: usize = q.cursor.as_deref().map_or(0, |c| c.parse().unwrap_or(0));
            Ok(HfTreePage {
                document: serde_json::Value::Null,
                entries: vec![entry(&format!("f{n}a")), entry(&format!("f{n}b"))],
                next_cursor: (n + 1 < self.pages)
                    .then(|| (n + 1).to_string())
                    .or_else(|| self.cycle.then(|| "0".to_owned())),
            })
        }

        async fn paths_info(
            &self,
            _: &str,
            _: &str,
            paths: &[String],
            _: bool,
        ) -> Result<HfTreePage, HfError> {
            self.paths_info_calls.fetch_add(1, Ordering::SeqCst);
            Ok(HfTreePage {
                document: serde_json::Value::Null,
                entries: paths
                    .iter()
                    .filter(|p| p.starts_with('f'))
                    .map(|p| entry(p))
                    .collect(),
                next_cursor: None,
            })
        }
    }

    fn index() -> (Arc<InMemoryHuggingfaceRepoStore>, TreeIndex) {
        let store = Arc::new(InMemoryHuggingfaceRepoStore::default());
        let index = TreeIndex::new(store.clone(), "r1");
        (store, index)
    }

    #[tokio::test]
    async fn a_walk_indexes_every_page_then_answers_from_rows_alone() {
        let (store, index) = index();
        let hub = FakeHub {
            pages: 3,
            ..FakeHub::default()
        };
        // Before the walk: a lookup asks `paths-info` for its one path.
        assert_eq!(
            index.lookup(&hub, "hf", "o/r", "c", "f2a").await.unwrap(),
            TreeLookup::Entry(entry("f2a"))
        );
        assert_eq!(hub.paths_info_calls.load(Ordering::SeqCst), 1);

        assert_eq!(
            index.walk(&hub, "hf", "o/r", "c").await.unwrap(),
            WalkOutcome::Complete { entries: 6 }
        );
        assert_eq!(hub.tree_calls.load(Ordering::SeqCst), 3);
        assert_eq!(store.count("hf", "o/r", "c").await.unwrap(), 6);
        // Complete: a row answers, a missing row is an absence, upstream unasked.
        assert_eq!(
            index.lookup(&hub, "hf", "o/r", "c", "f1b").await.unwrap(),
            TreeLookup::Entry(entry("f1b"))
        );
        assert_eq!(
            index.lookup(&hub, "hf", "o/r", "c", "f9a").await.unwrap(),
            TreeLookup::Missing
        );
        assert_eq!(hub.paths_info_calls.load(Ordering::SeqCst), 1);
        // A second walk of a complete commit does nothing.
        assert_eq!(
            index.walk(&hub, "hf", "o/r", "c").await.unwrap(),
            WalkOutcome::NotNeeded
        );
    }

    #[tokio::test]
    async fn a_commit_past_the_cap_is_refused_and_keeps_no_rows() {
        let store = Arc::new(InMemoryHuggingfaceRepoStore::default());
        let index = TreeIndex::new(store.clone(), "r1").with_max_entries(3);
        let hub = FakeHub {
            pages: 5,
            ..FakeHub::default()
        };
        assert_eq!(
            index.walk(&hub, "hf", "o/r", "c").await.unwrap(),
            WalkOutcome::Refused { entries: 4 }
        );
        // It stopped at the page that passed the cap.
        assert_eq!(hub.tree_calls.load(Ordering::SeqCst), 2);
        assert_eq!(store.count("hf", "o/r", "c").await.unwrap(), 0);
        assert_eq!(
            index.lookup(&hub, "hf", "o/r", "c", "f0a").await.unwrap(),
            TreeLookup::TooLarge
        );
        assert_eq!(
            index.walk(&hub, "hf", "o/r", "c").await.unwrap(),
            WalkOutcome::NotNeeded
        );
    }

    #[tokio::test]
    async fn a_takeover_continues_at_the_persisted_cursor() {
        let (store, index) = index();
        // A previous holder wrote the first page and died with its lease.
        store
            .acquire_walk("hf", "o/r", "c", "dead", LEASE_TTL)
            .await
            .unwrap();
        store
            .put_page(
                "hf",
                "o/r",
                "c",
                "dead",
                Duration::ZERO,
                &[entry("f0a"), entry("f0b")],
                Some("1"),
            )
            .await
            .unwrap();
        let hub = FakeHub {
            pages: 3,
            ..FakeHub::default()
        };
        assert_eq!(
            index.walk(&hub, "hf", "o/r", "c").await.unwrap(),
            WalkOutcome::Complete { entries: 6 }
        );
        // Pages 1 and 2 only: page 0 was not asked again.
        assert_eq!(hub.tree_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn walks_are_capped_per_process_and_per_identity() {
        let (_, index) = index();
        let index = Arc::new(index);
        let gate = Arc::new(tokio::sync::Notify::new());
        let hub: Arc<dyn HuggingfaceUpstream> = Arc::new(FakeHub {
            pages: 1,
            gate: Some(gate.clone()),
            ..FakeHub::default()
        });
        assert!(index.spawn_walk(hub.clone(), "hf", "o/r", "c1", "alice"));
        // One per identity.
        assert!(!index.spawn_walk(hub.clone(), "hf", "o/r", "c2", "alice"));
        assert!(index.spawn_walk(hub.clone(), "hf", "o/r", "c2", "bob"));
        // Two per process.
        assert!(!index.spawn_walk(hub.clone(), "hf", "o/r", "c3", "carol"));

        // Released, both walks end and give their slots back.
        for _ in 0..100 {
            gate.notify_waiters();
            tokio::task::yield_now().await;
            if index.walks.available_permits() == WALKS_PER_PROCESS {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(index.walks.available_permits(), WALKS_PER_PROCESS);
        assert!(index.spawn_walk(hub, "hf", "o/r", "c3", "alice"));
    }

    #[tokio::test]
    async fn a_xet_lookup_walks_inline_only_within_the_walk_caps() {
        let (_, index) = index();
        let index = Arc::new(index);
        let gate = Arc::new(tokio::sync::Notify::new());
        let held: Arc<dyn HuggingfaceUpstream> = Arc::new(FakeHub {
            pages: 1,
            gate: Some(gate),
            ..FakeHub::default()
        });
        assert!(index.spawn_walk(held, "hf", "o/r", "c1", "alice"));
        let hub = FakeHub {
            pages: 1,
            ..FakeHub::default()
        };
        let found = index
            .lookup_xet(&hub, ("hf", "o/r", "c2"), "x", "alice")
            .await
            .unwrap();
        assert_eq!(found, (TreeLookup::Missing, false), "alice's one walk runs");
        assert_eq!(hub.tree_calls.load(Ordering::SeqCst), 0);
        let found = index
            .lookup_xet(&hub, ("hf", "o/r", "c2"), "x", "bob")
            .await
            .unwrap();
        assert_eq!(found, (TreeLookup::Missing, true));
        assert_eq!(hub.tree_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_tree_cursor_that_cycles_ends_the_walk() {
        let (_, index) = index();
        let hub = FakeHub {
            pages: 2,
            cycle: true,
            ..FakeHub::default()
        };
        assert!(index.walk(&hub, "hf", "o/r", "c").await.is_err());
        assert_eq!(hub.tree_calls.load(Ordering::SeqCst), 3);
    }
}
