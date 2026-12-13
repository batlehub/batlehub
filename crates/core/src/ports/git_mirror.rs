//! The git mirror port (RFC 0056 §6.2): what `GitService` asks of a mirror.
//!
//! `core` stays free of gix: snapshots, refs and requests cross as plain data
//! ([`crate::entities::git_mirror`]), and the pack bytes come back as an
//! opaque [`ByteStream`]. The head, generation and publishing rows are
//! adapters-internal (`batlehub_adapters::git::head`) and have no port.
//! `import`/`export` carry mirrors across the air gap (§5.5).

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

use crate::entities::{GitHeadStatus, GitOid, GitRepo, GitSnapshot, GitWarmJob, RegistryKind};
use crate::error::CoreError;
use crate::ports::ByteStream;

/// The prefix of every git mirror's `fill_leases` key, `git:{registry}/{repo}`:
/// a lease that stages no segments, which the fill sweep reaps without
/// touching storage.
pub const GIT_LEASE_PREFIX: &str = "git:";

/// What one refresh may fetch, read from the registry's `[git]` block at the
/// time of the refresh (the block hot-reloads; the mirror is built once).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRefreshPolicy {
    /// `[git] refs`: the only refspecs fetched.
    pub refs: Vec<String>,
    /// `[git] max_repo_bytes`, checked while the pack streams.
    pub max_repo_bytes: u64,
    /// The instance is air-gapped: serve what is held as fresh, never fetch.
    pub frozen: bool,
    /// `[refs] branch_ttl_secs`: the first step of the backoff after a failed
    /// refresh, and how long a failed first fetch is remembered (§14 q24).
    pub branch_ttl: Duration,
    /// Started by the admin warm path: exempt from the hourly quota of first
    /// fetches (§14 q19, q24).
    pub warm: bool,
}

/// What a refresh that did not fail did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRefreshOutcome {
    /// A new generation was published and is now the head.
    Updated(GitSnapshot),
    /// Nothing new upstream: `fetched_at` moved, no generation was written.
    Unchanged(GitSnapshot),
}

/// Why a mirror operation failed. Every text is fixed (§7.3): an upstream or
/// gix error, which can carry a URL, is logged by the adapter and never
/// carried here.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitMirrorError {
    /// The repository's packs would cross `max_repo_bytes`, or its object
    /// count, delta depth, ref count or snapshot size a fixed bound (§14 q10,
    /// q25).
    #[error("repository exceeds max_repo_bytes")]
    TooLarge,
    /// The forge did not answer, or answered with an error.
    #[error("upstream unreachable")]
    Upstream,
    /// The forge answered with a redirect, which the fetch never follows (§14 q15).
    #[error("upstream redirected")]
    Redirected,
    /// The forge has no such repository, or the credential cannot read it.
    #[error("repository not found upstream")]
    NotFoundUpstream,
    /// Another holder has the refresh lease.
    #[error("a refresh of this repository is running")]
    RefreshRunning,
    /// A failed refresh is waiting out its backoff.
    #[error("refresh backing off")]
    BackingOff,
    /// A first fetch over the registry's quota of new mirrors an hour (§14
    /// q24): nothing was fetched.
    #[error("new mirrors are rate-limited")]
    RateLimited,
    /// The lease expired or was taken over before the head moved.
    #[error("refresh lease lost")]
    LeaseLost,
    /// The byte budget or the generation queue is full.
    #[error("server busy")]
    Busy,
    /// Storage or Postgres failed.
    #[error("storage unavailable")]
    Storage,
    /// A snapshot read from storage failed its checks.
    #[error("invalid snapshot")]
    InvalidSnapshot,
    /// A pack the snapshot lists is not in storage (a restore out of step):
    /// the caller falls back along `previous` (§5.4).
    #[error("a pack of the snapshot is missing")]
    PackMissing,
    /// The pack would carry a commit of [`GitRefView::withheld`]: a want of
    /// it, or of a descendant whose history above the cut holds it.
    #[error("a wanted commit is held by a security verdict")]
    Withheld(GitOid),
}

/// The protocol version a client spoke (`Git-Protocol: version=2`, or not).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitProtocol {
    V0,
    V2,
}

/// One git request, after the service has run steps 1–5 of §4.2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRequest {
    /// `GET info/refs?service=git-upload-pack`: the advertisement.
    InfoRefs { protocol: GitProtocol },
    /// `POST git-upload-pack`: `ls-refs`, `fetch` or a v0 negotiation; the
    /// body is already bounded and decompressed.
    UploadPack { protocol: GitProtocol, body: Bytes },
}

/// One advertised ref, after the advertisement has been filtered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitAdvertisedRef {
    /// `HEAD`, or a name under `refs/heads/` or `refs/tags/`.
    pub name: String,
    /// [`GitOid::null`] for an unborn `HEAD`: one naming a branch the
    /// repository does not have, listed as `unborn HEAD` in v2 and not in v0.
    pub target: GitOid,
    pub peeled: Option<GitOid>,
    /// For `HEAD`, the ref it points at.
    pub symref_target: Option<String>,
}

/// The ref view a request is answered from: the filtered advertisement of the
/// current generation, plus the filtered tips of its `previous` that a `want`
/// may still name (§14 q18).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitRefView {
    pub advertised: Vec<GitAdvertisedRef>,
    pub previous_tips: Vec<GitOid>,
    /// Commits held by an RFC 0018 verdict (§14 q4): a fetch whose pack would
    /// carry one is [`GitMirrorError::Withheld`], and a ref whose history
    /// holds one leaves the advertisement.
    pub withheld: Vec<GitOid>,
}

/// One stored object of a mirror — a pack, an index or the head snapshot —
/// by its storage key, as the git export carries it and an import receives
/// it (§5.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitObject {
    pub key: String,
    pub bytes: Bytes,
}

/// A mirror export: each repository's objects, packs and indexes before the
/// snapshot that lists them.
pub type GitObjectStream =
    futures::stream::BoxStream<'static, Result<(GitRepo, GitObject), GitMirrorError>>;

#[async_trait]
pub trait GitMirror: Send + Sync {
    /// The head snapshot, or `None` when the repository was never mirrored.
    async fn snapshot(&self, repo: &GitRepo) -> Result<Option<GitSnapshot>, GitMirrorError>;

    /// One generation's snapshot, for the `previous` of §14 q18 and the
    /// missing-pack fallback of §5.4.
    async fn snapshot_at(
        &self,
        repo: &GitRepo,
        generation: u64,
    ) -> Result<Option<GitSnapshot>, GitMirrorError>;

    /// Fetch from the forge under the `git:{registry}/{repo}` lease and
    /// publish a new generation when something changed. The caller decides
    /// when a refresh is due and runs it off the request (§4.2 Freshness).
    async fn refresh(
        &self,
        repo: &GitRepo,
        policy: &GitRefreshPolicy,
    ) -> Result<GitRefreshOutcome, GitMirrorError>;

    /// Answer `request` from `snapshot`'s packs, offering only `refs`. A
    /// protocol refusal (`ERR not our ref …`) is part of the stream, not an
    /// error.
    async fn upload_pack(
        &self,
        snapshot: &GitSnapshot,
        refs: &GitRefView,
        request: GitRequest,
    ) -> Result<ByteStream, GitMirrorError>;

    /// The head snapshot of every repository of `registry` held, with the
    /// packs and indexes it lists, read one object at a time (§5.5).
    async fn export(
        &self,
        registry: &str,
        kind: RegistryKind,
    ) -> Result<GitObjectStream, GitMirrorError>;

    /// Publish what a bundle carried for `repo` as a new generation, under
    /// the refresh lease: every key checked to be one of `repo`'s, every pack
    /// re-indexed and every tag's date, peeled commit and pack size
    /// recomputed from the packs, never taken from the snapshot (§5.5).
    async fn import(
        &self,
        repo: &GitRepo,
        max_repo_bytes: u64,
        objects: Vec<GitObject>,
    ) -> Result<GitSnapshot, GitMirrorError>;

    /// Every repository of `registry` attempted, by its head: the console's
    /// mirror line (§4.4). A mirror that keeps no heads reports none.
    async fn heads(
        &self,
        _registry: &str,
        _kind: RegistryKind,
    ) -> Result<Vec<GitHeadStatus>, GitMirrorError> {
        Ok(Vec::new())
    }
}

/// Where warm jobs live (§6.5): Postgres, so a poll that lands on another
/// replica, or after a restart, finds the job.
#[async_trait]
pub trait GitWarmJobs: Send + Sync {
    /// Write `job` whole, created or updated.
    async fn save(&self, job: &GitWarmJob) -> Result<(), CoreError>;
    async fn get(&self, id: &str) -> Result<Option<GitWarmJob>, CoreError>;
}

/// Warm jobs held by this process: the default on an instance with no
/// database, and in the route tests.
#[derive(Default)]
pub struct InProcessGitWarmJobs(std::sync::Mutex<std::collections::HashMap<String, GitWarmJob>>);

/// The most jobs [`InProcessGitWarmJobs`] keeps; the oldest goes first.
const IN_PROCESS_WARM_JOBS: usize = 64;

#[async_trait]
impl GitWarmJobs for InProcessGitWarmJobs {
    async fn save(&self, job: &GitWarmJob) -> Result<(), CoreError> {
        let mut jobs = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !jobs.contains_key(&job.id) && jobs.len() >= IN_PROCESS_WARM_JOBS {
            if let Some(oldest) = jobs
                .values()
                .min_by_key(|j| j.created_at)
                .map(|j| j.id.clone())
            {
                jobs.remove(&oldest);
            }
        }
        jobs.insert(job.id.clone(), job.clone());
        Ok(())
    }

    async fn get(&self, id: &str) -> Result<Option<GitWarmJob>, CoreError> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned())
    }
}
