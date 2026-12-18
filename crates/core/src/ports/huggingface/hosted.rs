//! The hosted half of [`super::HuggingfaceRepoStore`] (RFC 0058 §5.6, §6.3):
//! the repositories, commits, git trees, refs, upload tokens and publisher
//! pseudonyms of a `local` or `hybrid` registry, and its in-memory store.
//!
//! Only hashes are kept: a commit row holds everything its git object is
//! rebuilt from, a tree row is one directory, content-addressed by its SHA-1
//! and shared by every repository of the registry (§5.6 P4, §14 q45).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::error::CoreError;

/// An upload token dies after this long without an accepted part (§14 q39).
pub const UPLOAD_TOKEN_IDLE: Duration = Duration::from_secs(6 * 3600);
/// …and this long after it was issued, whatever it received.
pub const UPLOAD_TOKEN_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// A hosted repository. `repository` is the package name, as on the read
/// side: `org/name`, or `datasets/org/name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfRepository {
    pub repository: String,
    /// `model` or `dataset`.
    pub repo_type: String,
    pub private: bool,
    pub created_at: DateTime<Utc>,
}

/// What a tree entry that is a file says about its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfGitFile {
    /// The SHA-256 of the content, bare hex: its content key.
    pub sha256: String,
    pub size: u64,
    /// Stored as an LFS pointer blob, not as its bytes.
    pub lfs: bool,
}

/// One entry of a git tree: a file (mode `100644`) when `file` is set, a
/// subtree (mode `40000`) otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfGitEntry {
    pub name: String,
    /// The blob SHA-1 of a file (of its pointer for LFS), the tree SHA-1 of a
    /// directory; 40 hex.
    pub oid: String,
    pub file: Option<HfGitFile>,
}

/// One git tree object, its entries in git's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfGitTree {
    pub sha: String,
    pub entries: Vec<HfGitEntry>,
}

/// A commit row: everything its git object is rebuilt from (§5.6 P4). The
/// author line's address is `<pseudonym>@<registry>`, the registry being the
/// row's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfCommit {
    pub sha: String,
    pub parent: Option<String>,
    pub tree: String,
    pub pseudonym: String,
    /// Seconds since the epoch, `+0000`.
    pub committed_at: i64,
    /// The exact message bytes the id hashes.
    pub message: Vec<u8>,
}

/// Content a commit makes part of the repository, by SHA-256: what `batch`
/// answers "already held" for and what the unreferenced sweep keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfHeldObject {
    pub sha256: String,
    pub size: u64,
}

/// One commit transaction: the commit row, the trees it adds (those already
/// present are skipped) and the content it references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfCommitWrite {
    pub commit: HfCommit,
    pub trees: Vec<HfGitTree>,
    pub objects: Vec<HfHeldObject>,
    /// Unique per repository: a retry of the same (branch, parent, header,
    /// operations) finds the commit it made (§14 q34).
    pub idempotency_key: String,
    /// The committer: one of its completed uploads per object is converted
    /// (§14 q56); another publisher's are left to the sweep, which refunds them.
    pub publisher: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HfCommitOutcome {
    Created,
    /// The idempotency key was already used: this is the commit it made.
    Replayed(String),
    /// The branch is no longer at the expected parent; nothing was written.
    StaleParent {
        head: String,
    },
    /// No such branch; nothing was written.
    NoBranch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HfRefKind {
    Branch,
    Tag,
}

impl HfRefKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Branch => "branch",
            Self::Tag => "tag",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "branch" => Some(Self::Branch),
            "tag" => Some(Self::Tag),
            _ => None,
        }
    }
}

/// A branch or a tag of a hosted repository. A name is one or the other,
/// never both, so a revision resolves without an order of preference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfHostedRef {
    pub kind: HfRefKind,
    pub name: String,
    pub commit: String,
}

/// What a `batch` issues for one object (§5.6 P1, P2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfUploadIssue {
    /// [`hash_upload_token`] of the token handed out; the token itself is
    /// never stored.
    pub token_hash: String,
    pub repository: String,
    pub oid: String,
    pub size: u64,
    /// The principal, for the per-publisher cap and the quota refund.
    pub publisher: String,
    pub staging_key: String,
    /// Quota reserved for it at the batch, refunded if it expires.
    pub reserved_bytes: u64,
}

/// An upload token's row. `expired` is computed with the store's clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfUploadToken {
    pub token_hash: String,
    pub registry: String,
    pub repository: String,
    pub oid: String,
    pub size: u64,
    pub publisher: String,
    pub staging_key: String,
    pub reserved_bytes: u64,
    /// The next part the in-flight SHA-256 expects, from 1.
    pub next_part: u32,
    /// The serialised SHA-256 state after `next_part - 1` parts, with its
    /// format version; `None` before the first part.
    pub hash_state: Option<(Vec<u8>, i16)>,
    pub completed: bool,
    pub expired: bool,
}

/// [`super::HuggingfaceRepoStore::lease_upload`]'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HfUploadLease {
    /// The lease is the caller's until `ttl`: write a part, or complete.
    Granted(HfUploadToken),
    /// Another request holds the lease: `503` with `Retry-After`.
    Busy,
    /// Already completed: no byte may land, completion answers again.
    Completed(HfUploadToken),
    /// Unknown or expired.
    Gone,
}

/// A completed upload older than the sweep's age, no other upload of its
/// `oid` open or younger; `referenced` when a commit of the registry
/// references the `oid`, so its content key must stay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfSweepItem {
    pub token: HfUploadToken,
    pub referenced: bool,
}

/// The token row a deleted repository's object is released to the sweep
/// under: no token hashes to it (a token's key is 64 hex), and a deleted name
/// is never created again in its registry, so it is unique.
pub fn released_token_hash(registry: &str, repository: &str, sha256: &str) -> String {
    format!("deleted:{registry}:{repository}:{sha256}")
}

/// The quota packages a reservation row holds: a commit's header row (no
/// `oid`) reserved its commit's package, an upload token bytes alone.
pub fn reservation_packages(t: &HfUploadToken) -> u32 {
    u32::from(t.oid.is_empty())
}

/// The key an upload token is stored under: its SHA-256, hex.
pub fn hash_upload_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// An upload or CAS token: 256 bits drawn from three UUIDv4 (366 random
/// bits) through SHA-256, as 64 hex.
pub fn new_secret_token() -> String {
    let mut h = Sha256::new();
    for _ in 0..3 {
        h.update(uuid::Uuid::new_v4().as_bytes());
    }
    hex::encode(h.finalize())
}

/// A fresh pseudonym for a publisher's author line: 64 random bits, named
/// after nothing (§9, §14 q26).
pub fn new_pseudonym() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("hf-{}", id.get(..16).unwrap_or(&id))
}

#[derive(Debug)]
struct MemToken {
    token: HfUploadToken,
    issued_at: DateTime<Utc>,
    last_part_at: DateTime<Utc>,
    completed_at: Option<DateTime<Utc>>,
    lease: Option<(String, DateTime<Utc>)>,
}

impl MemToken {
    fn expired(&self, now: DateTime<Utc>) -> bool {
        self.completed_at.is_none()
            && (self.last_part_at + dur(UPLOAD_TOKEN_IDLE) <= now
                || self.issued_at + dur(UPLOAD_TOKEN_MAX_AGE) <= now)
    }

    fn view(&self, now: DateTime<Utc>) -> HfUploadToken {
        HfUploadToken {
            completed: self.completed_at.is_some(),
            expired: self.expired(now),
            ..self.token.clone()
        }
    }

    fn held_by(&self, holder: &str, now: DateTime<Utc>) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|(h, until)| h == holder && *until > now)
    }
}

fn dur(d: Duration) -> chrono::Duration {
    chrono::Duration::from_std(d).unwrap_or(chrono::Duration::MAX)
}

type RepoKey = (String, String);

/// The in-memory state behind the hosted methods of
/// [`super::InMemoryHuggingfaceRepoStore`], one lock for all of it.
#[derive(Debug, Default)]
pub(super) struct MemHosted {
    repos: HashMap<RepoKey, HfRepository>,
    commits: HashMap<(String, String, String), HfCommit>,
    idempotency: HashMap<(String, String, String), String>,
    trees: HashMap<(String, String, String), Vec<HfGitEntry>>,
    refs: BTreeMap<(String, String, String), (HfRefKind, String)>,
    objects: HashSet<(String, String, String)>,
    tokens: HashMap<String, MemToken>,
    publishers: HashMap<String, String>,
    deleted: HashSet<RepoKey>,
}

fn rk(registry: &str, repo: &str) -> RepoKey {
    (registry.to_owned(), repo.to_owned())
}

fn k3(a: &str, b: &str, c: &str) -> (String, String, String) {
    (a.to_owned(), b.to_owned(), c.to_owned())
}

impl MemHosted {
    fn write_commit(&mut self, registry: &str, repo: &str, w: &HfCommitWrite) {
        for t in &w.trees {
            self.trees
                .entry(k3(registry, repo, &t.sha))
                .or_insert_with(|| t.entries.clone());
        }
        for o in &w.objects {
            self.objects.insert(k3(registry, repo, &o.sha256));
        }
        // The content is now referenced: one of the committer's uploads of
        // each object is converted, the least reserved, so its row goes (§14 q56).
        let objects: HashSet<&str> = w.objects.iter().map(|o| o.sha256.as_str()).collect();
        let mut converted: HashMap<&str, (u64, &str)> = HashMap::new();
        for (h, t) in &self.tokens {
            if t.completed_at.is_some()
                && t.token.registry == registry
                && t.token.repository == repo
                && t.token.publisher == w.publisher
                && objects.contains(t.token.oid.as_str())
            {
                let row = (t.token.reserved_bytes, h.as_str());
                let best = converted.entry(&t.token.oid).or_insert(row);
                *best = (*best).min(row);
            }
        }
        let gone: Vec<String> = converted.into_values().map(|(_, h)| h.to_owned()).collect();
        for h in gone {
            self.tokens.remove(&h);
        }
        self.commits
            .insert(k3(registry, repo, &w.commit.sha), w.commit.clone());
        self.idempotency
            .insert(k3(registry, repo, &w.idempotency_key), w.commit.sha.clone());
    }

    pub(super) fn create_repository(
        &mut self,
        registry: &str,
        repo: &HfRepository,
        initial: &HfCommitWrite,
    ) -> bool {
        let key = rk(registry, &repo.repository);
        if self.repos.contains_key(&key) || self.deleted.contains(&key) {
            return false;
        }
        self.repos.insert(key, repo.clone());
        self.write_commit(registry, &repo.repository, initial);
        self.refs.insert(
            k3(registry, &repo.repository, "main"),
            (HfRefKind::Branch, initial.commit.sha.clone()),
        );
        true
    }

    pub(super) fn repository(&self, registry: &str, repo: &str) -> Option<HfRepository> {
        self.repos.get(&rk(registry, repo)).cloned()
    }

    pub(super) fn owns_name(&self, registry: &str, repo: &str) -> bool {
        let key = rk(registry, repo);
        self.repos.contains_key(&key) || self.deleted.contains(&key)
    }

    pub(super) fn delete_repository(
        &mut self,
        registry: &str,
        repo: &str,
    ) -> Option<Vec<HfUploadToken>> {
        let key = rk(registry, repo);
        self.repos.remove(&key)?;
        self.deleted.insert(key);
        let now = Utc::now();
        let mine = |r: &str, p: &str| r == registry && p == repo;
        self.commits.retain(|(r, p, _), _| !mine(r, p));
        self.idempotency.retain(|(r, p, _), _| !mine(r, p));
        self.refs.retain(|(r, p, _), _| !mine(r, p));
        self.trees.retain(|(r, p, _), _| !mine(r, p));
        let objects: Vec<String> = self
            .objects
            .iter()
            .filter(|(r, p, _)| mine(r, p))
            .map(|(_, _, sha)| sha.clone())
            .collect();
        self.objects.retain(|(r, p, _)| !mine(r, p));
        let open: Vec<String> = self
            .tokens
            .iter()
            .filter(|(_, t)| {
                mine(&t.token.registry, &t.token.repository) && t.completed_at.is_none()
            })
            .map(|(h, _)| h.clone())
            .collect();
        let open = open
            .iter()
            .filter_map(|h| self.tokens.remove(h))
            .map(|t| t.view(now))
            .collect();
        for sha in objects {
            let hash = released_token_hash(registry, repo, &sha);
            self.record_completed_upload(
                registry,
                &HfUploadIssue {
                    token_hash: hash,
                    repository: repo.to_owned(),
                    oid: sha,
                    size: 0,
                    publisher: String::new(),
                    staging_key: String::new(),
                    reserved_bytes: 0,
                },
            );
        }
        Some(open)
    }

    pub(super) fn commit(
        &mut self,
        registry: &str,
        repo: &str,
        branch: &str,
        expected_parent: &str,
        w: &HfCommitWrite,
    ) -> HfCommitOutcome {
        if let Some(sha) = self
            .idempotency
            .get(&k3(registry, repo, &w.idempotency_key))
        {
            return HfCommitOutcome::Replayed(sha.clone());
        }
        let head = match self.refs.get(&k3(registry, repo, branch)) {
            Some((HfRefKind::Branch, head)) => head.clone(),
            _ => return HfCommitOutcome::NoBranch,
        };
        if head != expected_parent {
            return HfCommitOutcome::StaleParent { head };
        }
        if self
            .commits
            .contains_key(&k3(registry, repo, &w.commit.sha))
        {
            // The same commit, made on another branch this second: its
            // parent is this branch's head, so the branch moves to it.
            self.refs.insert(
                k3(registry, repo, branch),
                (HfRefKind::Branch, w.commit.sha.clone()),
            );
            return HfCommitOutcome::Replayed(w.commit.sha.clone());
        }
        self.write_commit(registry, repo, w);
        self.refs.insert(
            k3(registry, repo, branch),
            (HfRefKind::Branch, w.commit.sha.clone()),
        );
        HfCommitOutcome::Created
    }

    pub(super) fn get_commit(&self, registry: &str, repo: &str, sha: &str) -> Option<HfCommit> {
        self.commits.get(&k3(registry, repo, sha)).cloned()
    }

    pub(super) fn get_tree(&self, registry: &str, repo: &str, sha: &str) -> Vec<HfGitEntry> {
        self.trees
            .get(&k3(registry, repo, sha))
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn get_tree_entry(
        &self,
        registry: &str,
        repo: &str,
        tree: &str,
        name: &str,
    ) -> Option<HfGitEntry> {
        self.trees
            .get(&k3(registry, repo, tree))?
            .iter()
            .find(|e| e.name == name)
            .cloned()
    }

    pub(super) fn list_refs(&self, registry: &str, repo: &str) -> Vec<HfHostedRef> {
        self.refs
            .iter()
            .filter(|((r, p, _), _)| r == registry && p == repo)
            .map(|((_, _, name), (kind, commit))| HfHostedRef {
                kind: *kind,
                name: name.clone(),
                commit: commit.clone(),
            })
            .collect()
    }

    pub(super) fn create_ref(
        &mut self,
        registry: &str,
        repo: &str,
        kind: HfRefKind,
        name: &str,
        commit: &str,
    ) -> Result<bool, CoreError> {
        if !self.commits.contains_key(&k3(registry, repo, commit)) {
            return Err(unknown_commit(repo, commit));
        }
        let key = k3(registry, repo, name);
        if self.refs.contains_key(&key) {
            return Ok(false);
        }
        self.refs.insert(key, (kind, commit.to_owned()));
        Ok(true)
    }

    pub(super) fn resolve_ref(
        &self,
        registry: &str,
        repo: &str,
        name: &str,
    ) -> Option<HfHostedRef> {
        self.refs
            .get(&k3(registry, repo, name))
            .map(|(kind, commit)| HfHostedRef {
                kind: *kind,
                name: name.to_owned(),
                commit: commit.clone(),
            })
    }

    /// Open tokens holding staged bytes or a part in flight: a client asks
    /// for every batch before its first part (`lfs.py:_upload_lfs_files`).
    fn open_count(&self, publisher: &str, now: DateTime<Utc>) -> u64 {
        self.tokens
            .values()
            .filter(|t| {
                t.token.publisher == publisher
                    && t.completed_at.is_none()
                    && !t.expired(now)
                    && (t.token.next_part > 1 || t.lease.as_ref().is_some_and(|(_, u)| *u > now))
            })
            .count() as u64
    }

    pub(super) fn issue_upload_tokens(
        &mut self,
        registry: &str,
        issues: &[HfUploadIssue],
        max_open: u32,
    ) -> bool {
        let now = Utc::now();
        if issues
            .iter()
            .any(|i| self.open_count(&i.publisher, now) >= u64::from(max_open))
        {
            return false;
        }
        for i in issues {
            self.tokens.insert(
                i.token_hash.clone(),
                MemToken {
                    token: HfUploadToken {
                        token_hash: i.token_hash.clone(),
                        registry: registry.to_owned(),
                        repository: i.repository.clone(),
                        oid: i.oid.clone(),
                        size: i.size,
                        publisher: i.publisher.clone(),
                        staging_key: i.staging_key.clone(),
                        reserved_bytes: i.reserved_bytes,
                        next_part: 1,
                        hash_state: None,
                        completed: false,
                        expired: false,
                    },
                    issued_at: now,
                    last_part_at: now,
                    completed_at: None,
                    lease: None,
                },
            );
        }
        true
    }

    pub(super) fn record_completed_upload(&mut self, registry: &str, i: &HfUploadIssue) {
        let now = Utc::now();
        self.tokens.insert(
            i.token_hash.clone(),
            MemToken {
                token: HfUploadToken {
                    token_hash: i.token_hash.clone(),
                    registry: registry.to_owned(),
                    repository: i.repository.clone(),
                    oid: i.oid.clone(),
                    size: i.size,
                    publisher: i.publisher.clone(),
                    staging_key: i.staging_key.clone(),
                    reserved_bytes: i.reserved_bytes,
                    next_part: 1,
                    hash_state: None,
                    completed: false,
                    expired: false,
                },
                issued_at: now,
                last_part_at: now,
                completed_at: Some(now),
                lease: None,
            },
        );
    }

    pub(super) fn completed_upload(
        &self,
        registry: &str,
        repository: &str,
        publisher: &str,
        oid: &str,
    ) -> Option<u64> {
        self.tokens
            .values()
            .find(|t| {
                t.completed_at.is_some()
                    && t.token.registry == registry
                    && t.token.repository == repository
                    && t.token.publisher == publisher
                    && t.token.oid == oid
            })
            .map(|t| t.token.size)
    }

    pub(super) fn open_upload_tokens(&self, publisher: &str) -> u64 {
        let now = Utc::now();
        self.tokens
            .values()
            .filter(|t| {
                t.token.publisher == publisher && t.completed_at.is_none() && !t.expired(now)
            })
            .count() as u64
    }

    pub(super) fn upload_token(&self, token_hash: &str) -> Option<HfUploadToken> {
        let now = Utc::now();
        self.tokens.get(token_hash).map(|t| t.view(now))
    }

    pub(super) fn lease_upload(
        &mut self,
        token_hash: &str,
        holder: &str,
        ttl: Duration,
    ) -> HfUploadLease {
        let now = Utc::now();
        let Some(t) = self.tokens.get_mut(token_hash) else {
            return HfUploadLease::Gone;
        };
        if t.completed_at.is_some() {
            return HfUploadLease::Completed(t.view(now));
        }
        if t.expired(now) {
            return HfUploadLease::Gone;
        }
        if t.lease
            .as_ref()
            .is_some_and(|(h, until)| h != holder && *until > now)
        {
            return HfUploadLease::Busy;
        }
        t.lease = Some((holder.to_owned(), now + dur(ttl)));
        HfUploadLease::Granted(t.view(now))
    }

    pub(super) fn record_part(
        &mut self,
        token_hash: &str,
        holder: &str,
        next_part: u32,
        hash_state: Option<(&[u8], i16)>,
    ) -> bool {
        let now = Utc::now();
        let Some(t) = self.tokens.get_mut(token_hash) else {
            return false;
        };
        if !t.held_by(holder, now) || t.completed_at.is_some() {
            return false;
        }
        t.token.next_part = next_part;
        t.token.hash_state = hash_state.map(|(s, v)| (s.to_vec(), v));
        t.last_part_at = now;
        t.lease = None;
        true
    }

    pub(super) fn complete_upload(&mut self, token_hash: &str, holder: &str) -> bool {
        let now = Utc::now();
        let Some(t) = self.tokens.get_mut(token_hash) else {
            return false;
        };
        if !t.held_by(holder, now) || t.completed_at.is_some() {
            return false;
        }
        t.completed_at = Some(now);
        t.lease = None;
        true
    }

    pub(super) fn release_upload(&mut self, token_hash: &str, holder: &str) {
        if let Some(t) = self.tokens.get_mut(token_hash) {
            if t.lease.as_ref().is_some_and(|(h, _)| h == holder) {
                t.lease = None;
            }
        }
    }

    pub(super) fn expire_upload_tokens(
        &mut self,
        registry: &str,
        limit: u32,
    ) -> Vec<HfUploadToken> {
        let now = Utc::now();
        let gone: Vec<String> = self
            .tokens
            .iter()
            .filter(|(_, t)| t.token.registry == registry && t.expired(now))
            .map(|(h, _)| h.clone())
            .take(limit as usize)
            .collect();
        gone.iter()
            .filter_map(|h| self.tokens.remove(h))
            .map(|t| t.view(now))
            .collect()
    }

    pub(super) fn sweepable_uploads(
        &self,
        registry: &str,
        older_than: Duration,
        limit: u32,
    ) -> Vec<HfSweepItem> {
        let now = Utc::now();
        let cutoff = now - dur(older_than);
        let pending = |me: &str, oid: &str| {
            self.tokens.iter().any(|(h, t)| {
                h != me
                    && t.token.registry == registry
                    && t.token.oid == oid
                    && t.completed_at.is_none_or(|c| c >= cutoff)
                    && !t.expired(now)
            })
        };
        let mut items: Vec<HfSweepItem> = self
            .tokens
            .iter()
            .filter(|(h, t)| {
                t.token.registry == registry
                    && t.completed_at.is_some_and(|c| c < cutoff)
                    && !pending(h, &t.token.oid)
            })
            .map(|(_, t)| HfSweepItem {
                token: t.view(now),
                referenced: self
                    .objects
                    .iter()
                    .any(|(r, _, o)| r == registry && *o == t.token.oid),
            })
            .collect();
        items.sort_by(|a, b| a.token.token_hash.cmp(&b.token.token_hash));
        items.truncate(limit as usize);
        items
    }

    pub(super) fn delete_upload_token(&mut self, token_hash: &str) -> bool {
        self.tokens.remove(token_hash).is_some()
    }

    pub(super) fn publisher_pseudonym(&mut self, principal: &str) -> String {
        self.publishers
            .entry(principal.to_owned())
            .or_insert_with(new_pseudonym)
            .clone()
    }

    pub(super) fn erase_publisher(&mut self, principal: &str) -> bool {
        self.publishers.remove(principal).is_some()
    }

    pub(super) fn held_in(&self, registry: &str, sha256: &str, repositories: &[String]) -> bool {
        repositories
            .iter()
            .any(|r| self.objects.contains(&k3(registry, r, sha256)))
    }

    pub(super) fn holders(&self, registry: &str, sha256: &str, limit: u32) -> Vec<String> {
        let mut out: Vec<String> = self
            .objects
            .iter()
            .filter(|(reg, _, sha)| reg == registry && sha == sha256)
            .map(|(_, repo, _)| repo.clone())
            .collect();
        out.sort();
        out.truncate(limit as usize);
        out
    }
}

pub(crate) fn unknown_commit(repo: &str, commit: &str) -> CoreError {
    CoreError::NotFound(format!("{repo}: no commit {commit}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(hash: &str) -> HfUploadIssue {
        HfUploadIssue {
            token_hash: hash.to_owned(),
            repository: "o/r".to_owned(),
            oid: "aa".repeat(32),
            size: 1,
            publisher: "alice".to_owned(),
            staging_key: String::new(),
            reserved_bytes: 1,
        }
    }

    #[test]
    fn a_token_expires_idle_or_old_and_is_handed_back_for_its_refund() {
        let mut m = MemHosted::default();
        assert!(m.issue_upload_tokens("hf", &[issue("idle"), issue("old"), issue("live")], 64));
        let now = Utc::now();
        assert_eq!(m.open_upload_tokens("alice"), 3);
        assert_eq!(m.open_count("alice", now), 0, "no token was written to");
        if let Some(t) = m.tokens.get_mut("live") {
            t.token.next_part = 2;
        }
        if let Some(t) = m.tokens.get_mut("idle") {
            t.last_part_at = now - dur(UPLOAD_TOKEN_IDLE);
        }
        if let Some(t) = m.tokens.get_mut("old") {
            t.issued_at = now - dur(UPLOAD_TOKEN_MAX_AGE);
        }
        assert_eq!(
            m.lease_upload("idle", "w", Duration::from_secs(5)),
            HfUploadLease::Gone
        );
        assert_eq!(m.open_count("alice", Utc::now()), 1);
        let mut gone: Vec<_> = m
            .expire_upload_tokens("hf", 10)
            .into_iter()
            .map(|t| (t.token_hash, t.expired))
            .collect();
        gone.sort();
        assert_eq!(gone, [("idle".to_owned(), true), ("old".to_owned(), true)]);
        assert!(m.upload_token("live").is_some());
        assert!(m.expire_upload_tokens("hf", 10).is_empty());
    }

    #[test]
    fn a_token_is_stored_by_its_sha256() {
        // printf 'secret' | sha256sum
        assert_eq!(
            hash_upload_token("secret"),
            "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
        );
        let p = new_pseudonym();
        assert!(p.len() == 19 && p.starts_with("hf-"), "{p}");
    }
}
