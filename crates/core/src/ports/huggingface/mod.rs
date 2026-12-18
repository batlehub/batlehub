//! The Hugging Face Hub ports (RFC 0058 §6.1): what the upstream client
//! answers beyond `RegistryClient`, and the per-path tree index of a proxied
//! commit (§5.2, §14 q38, q45, q57).
//!
//! `HuggingfaceRepoStore` holds both the proxied tree index and the hosted
//! side of a `local` registry (`hosted.rs`, §5.6, §6.3).

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use tokio::sync::RwLock;

use crate::error::CoreError;
use crate::ports::ByteStream;

mod hosted;
pub use hosted::*;
mod xet;
pub use xet::*;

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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HfUpstreamRefusal {
    pub status: u16,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// A `429`'s `Retry-After`, `RateLimit` and `RateLimit-Policy`, relayed
    /// as received (RFC 0058 §10.2): `huggingface_hub` waits on them.
    pub rate_limit: Vec<(String, String)>,
}

impl HfUpstreamRefusal {
    /// `401 GatedRepo`: the repository exists, its files need an accepted
    /// licence the configured token does not carry.
    pub fn is_gated(&self) -> bool {
        self.error_code.as_deref() == Some("GatedRepo")
    }

    /// `401 Invalid credentials in Authorization header`: the Hub refuses
    /// this registry's token itself (revoked, mistyped), whatever was asked.
    /// `huggingface_hub` keys on the same message to tell it from a missing
    /// repository.
    pub fn is_bad_token(&self) -> bool {
        self.status == 401
            && self.error_message.as_deref() == Some("Invalid credentials in Authorization header")
    }

    /// The repository, revision or file does not exist. The Hub answers a
    /// missing repository `401` with no code (probed 2026-12-13), so a `401`
    /// that is neither `GatedRepo` nor a refused token counts too.
    pub fn is_not_found(&self) -> bool {
        matches!(
            self.error_code.as_deref(),
            Some("RepoNotFound" | "RevisionNotFound" | "EntryNotFound")
        ) || self.status == 404
            || (self.status == 401 && !self.is_gated() && !self.is_bad_token())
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

impl HfError {
    /// The Hub could not be asked: transport, `5xx`, `429`, or this
    /// registry's own token refused. Only this is served stale; a refusal of
    /// the request or a `404` never is (RFC 0058 §4.2).
    pub fn is_outage(&self) -> bool {
        match self {
            HfError::Core(e) => matches!(e, CoreError::Registry(_)),
            HfError::Upstream(r) => r.status >= 500 || r.status == 429 || r.is_bad_token(),
        }
    }
}

impl From<HfError> for CoreError {
    fn from(e: HfError) -> Self {
        match e {
            HfError::Core(e) => e,
            HfError::Upstream(r) if r.is_not_found() => CoreError::NotFound(r.describe()),
            // This instance's configuration failed, not the request: `502`.
            HfError::Upstream(r) if r.is_bad_token() => CoreError::Registry(format!(
                "the Hub refused this registry's upstream token: {}",
                r.describe()
            )),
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
    /// `refs/convert/parquet` and its kin, the Hub's own conversions.
    pub converts: Vec<HfRef>,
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

    /// The repository's info document (`model_info`), read for its status
    /// only: `Ok` when the Hub has `repo` (a renamed one included, through
    /// its redirect). A hybrid registry's claim check (RFC 0058 §5.7).
    async fn exists(&self, repo: &str) -> Result<(), HfError> {
        let _ = repo;
        Err(not_supported())
    }

    /// `/api/whoami-v2` with the registry's own token: `Ok` when the Hub
    /// accepts it, so its `401` on a repository means "absent" (§14 q30).
    async fn whoami(&self) -> Result<(), HfError> {
        Err(not_supported())
    }

    /// `v2/reconstructions/{file_hash}` for the file of `repo` at `commit`,
    /// one `range` block of the file (RFC 0058 §5.4.2), validated
    /// ([`XetReconstruction::validate`]). The CAS token behind it is the
    /// client's own business: asked with the registry's credential from the
    /// Hub's `xet-read-token/{commit}`, reused until it nears expiry, and
    /// asked again once on a `401`/`403`. `None` when `range` starts past the
    /// file's end (upstream's `416`).
    async fn xet_reconstruction(
        &self,
        repo: &str,
        commit: &str,
        file_hash: &str,
        range: Option<XetHttpRange>,
    ) -> Result<Option<XetReconstruction>, HfError> {
        let _ = (repo, commit, file_hash, range);
        Err(not_supported())
    }

    /// `range` of a xorb from its signed `url`, a URL of a reconstruction, as
    /// a stream of exactly `range.length()` bytes; no credential is sent. A
    /// `403` (`HfError::Upstream`) means the URL expired: ask the
    /// reconstruction again for a fresh one.
    async fn xet_xorb_range(&self, url: &str, range: XetHttpRange) -> Result<ByteStream, HfError> {
        let _ = (url, range);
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

    async fn exists(&self, repo: &str) -> Result<(), HfError> {
        self.hub()?.exists(repo).await
    }

    async fn whoami(&self) -> Result<(), HfError> {
        self.hub()?.whoami().await
    }

    async fn xet_reconstruction(
        &self,
        repo: &str,
        commit: &str,
        file_hash: &str,
        range: Option<XetHttpRange>,
    ) -> Result<Option<XetReconstruction>, HfError> {
        self.hub()?
            .xet_reconstruction(repo, commit, file_hash, range)
            .await
    }

    async fn xet_xorb_range(&self, url: &str, range: XetHttpRange) -> Result<ByteStream, HfError> {
        self.hub()?.xet_xorb_range(url, range).await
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

    // The hosted side (§5.6, §6.3). Every key is scoped by `registry`.

    /// Create the repository with its initial commit (`initial`, whose
    /// parent is `None`) on branch `main`, in one transaction. `false`, and
    /// nothing written, when the repository exists.
    async fn create_repository(
        &self,
        registry: &str,
        repo: &HfRepository,
        initial: &HfCommitWrite,
    ) -> Result<bool, CoreError>;

    async fn repository(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Option<HfRepository>, CoreError>;

    /// Whether `repository` is this registry's: created here, or created and
    /// deleted (RFC 0016: a deleted repository's name stays spent). On a
    /// hybrid registry such a name is never asked of the Hub (§5.7).
    async fn owns_name(&self, registry: &str, repository: &str) -> Result<bool, CoreError>;

    /// Delete the repository in one transaction: its commits, refs and
    /// object rows go, each object it referenced gets a completed upload row
    /// with no publisher and no reservation, so the unreferenced sweep drops
    /// the content no other repository holds, and the name is recorded as
    /// deleted, so [`Self::create_repository`] refuses it. Returns its open
    /// upload tokens, deleted, for their staging and refund; `None` when
    /// there was no such repository.
    async fn delete_repository(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Option<Vec<HfUploadToken>>, CoreError>;

    /// The commit transaction of §5.6 P3: with `branch`'s row locked, a used
    /// idempotency key answers `Replayed`; a head other than
    /// `expected_parent` answers `StaleParent`; a commit already made (on
    /// another branch) moves the branch to it and answers `Replayed`;
    /// otherwise the commit row, the trees not yet present, the referenced
    /// objects and the branch move are written together, and one completed
    /// upload of `write.publisher` per object in this repository is deleted
    /// (its reservation is converted).
    async fn commit(
        &self,
        registry: &str,
        repository: &str,
        branch: &str,
        expected_parent: &str,
        write: &HfCommitWrite,
    ) -> Result<HfCommitOutcome, CoreError>;

    async fn get_commit(
        &self,
        registry: &str,
        repository: &str,
        sha: &str,
    ) -> Result<Option<HfCommit>, CoreError>;

    /// One tree of `repository`'s, its entries in git's order; empty when
    /// the tree is unknown, so a reader that needs it whole checks it against
    /// its id (`git::tree_id`). A tree is the repository's own: a git tree id
    /// does not fix its files' SHA-256, size or LFS flag (an LFS file and a
    /// regular file holding its pointer share a blob id), so another
    /// repository's tree of the same id is not this one's.
    async fn get_tree(
        &self,
        registry: &str,
        repository: &str,
        sha: &str,
    ) -> Result<Vec<HfGitEntry>, CoreError>;

    /// One entry of one tree: a path is resolved a segment at a time.
    async fn get_tree_entry(
        &self,
        registry: &str,
        repository: &str,
        tree: &str,
        name: &str,
    ) -> Result<Option<HfGitEntry>, CoreError>;

    /// Every branch and tag, by name.
    async fn list_refs(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Vec<HfHostedRef>, CoreError>;

    /// Create a branch or a tag at `commit`, which must be a commit of the
    /// repository (`NotFound` otherwise). `false` when the name is taken by
    /// either kind. A tag never moves: no method updates one.
    async fn create_ref(
        &self,
        registry: &str,
        repository: &str,
        kind: HfRefKind,
        name: &str,
        commit: &str,
    ) -> Result<bool, CoreError>;

    async fn resolve_ref(
        &self,
        registry: &str,
        repository: &str,
        name: &str,
    ) -> Result<Option<HfHostedRef>, CoreError>;

    /// Issue a batch's tokens, all or none: `false` when a publisher holds
    /// `max_open` open tokens with staged bytes or a part in flight already
    /// (§14 q56); a token not yet written to, this batch's included, does not
    /// count.
    async fn issue_upload_tokens(
        &self,
        registry: &str,
        issues: &[HfUploadIssue],
        max_open: u32,
    ) -> Result<bool, CoreError>;

    /// Record an upload completed on arrival: a regular file a commit wrote
    /// to its content key, so the unreferenced sweep reclaims it (and refunds
    /// `reserved_bytes`) if no commit ever references it.
    async fn record_completed_upload(
        &self,
        registry: &str,
        issue: &HfUploadIssue,
    ) -> Result<(), CoreError>;

    /// The size of `oid` as a completed upload of `publisher` for
    /// `repository`, not yet converted by a commit.
    async fn completed_upload(
        &self,
        registry: &str,
        repository: &str,
        publisher: &str,
        oid: &str,
    ) -> Result<Option<u64>, CoreError>;

    /// The publisher's tokens neither completed nor expired, every registry.
    /// The cap counts only those holding staged bytes or a part in flight.
    async fn open_upload_tokens(&self, publisher: &str) -> Result<u64, CoreError>;

    async fn upload_token(&self, token_hash: &str) -> Result<Option<HfUploadToken>, CoreError>;

    /// Take the token's one lease, for a part or for the completion.
    async fn lease_upload(
        &self,
        token_hash: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<HfUploadLease, CoreError>;

    /// Record an accepted part, fenced on the lease: the next expected part,
    /// the SHA-256 state after it (with its format version), the sliding
    /// expiry renewed, the lease released.
    async fn record_part(
        &self,
        token_hash: &str,
        holder: &str,
        next_part: u32,
        hash_state: Option<(&[u8], i16)>,
    ) -> Result<bool, CoreError>;

    /// Mark the upload completed and release the lease, fenced on it.
    async fn complete_upload(&self, token_hash: &str, holder: &str) -> Result<bool, CoreError>;

    /// Give the lease back after a failed part or completion.
    async fn release_upload(&self, token_hash: &str, holder: &str) -> Result<(), CoreError>;

    /// Delete up to `limit` expired, uncompleted tokens of the registry and
    /// return them, so their reservation is refunded and staging dropped.
    async fn expire_upload_tokens(
        &self,
        registry: &str,
        limit: u32,
    ) -> Result<Vec<HfUploadToken>, CoreError>;

    /// Completed uploads older than `older_than` with no other upload of
    /// their `oid` open or younger, for the unreferenced content sweep (§5.6
    /// P3); the row goes with `delete_upload_token`.
    async fn sweepable_uploads(
        &self,
        registry: &str,
        older_than: Duration,
        limit: u32,
    ) -> Result<Vec<HfSweepItem>, CoreError>;

    /// `false` when the row was gone already: whoever deleted it settled its
    /// reservation.
    async fn delete_upload_token(&self, token_hash: &str) -> Result<bool, CoreError>;

    /// The principal's pseudonym, drawn on first use (§9, §14 q26).
    async fn publisher_pseudonym(&self, principal: &str) -> Result<String, CoreError>;

    /// RFC 0036 erasure: forget who the pseudonym stood for.
    async fn erase_publisher(&self, principal: &str) -> Result<bool, CoreError>;

    /// Whether a commit of one of `repositories` references `sha256` (§14 q22).
    async fn held_in(
        &self,
        registry: &str,
        sha256: &str,
        repositories: &[String],
    ) -> Result<bool, CoreError>;

    /// Up to `limit` repositories of the registry a commit of which
    /// references `sha256`, by name: the caller keeps those it may read
    /// (§14 q22).
    async fn holders(
        &self,
        registry: &str,
        sha256: &str,
        limit: u32,
    ) -> Result<Vec<String>, CoreError>;

    // The Xet read side (§5.4.2).

    /// The row of the commit's tree index whose Xet hash is `xet_hash`, if
    /// any; a commit still being walked may not have it yet.
    async fn lookup_xet(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        xet_hash: &str,
    ) -> Result<Option<HfTreeEntry>, CoreError>;

    /// Keep a CAS token, and forget those expired more than
    /// [`XORB_URL_TTL`](super::XORB_URL_TTL) ago.
    async fn issue_cas_token(&self, token: &HfCasToken) -> Result<(), CoreError>;

    /// The token whose SHA-256 is `token_hash`, unless it expired more than
    /// `grace` ago (zero for the token itself, `XORB_URL_TTL` for a xorb URL
    /// signed under it).
    async fn cas_token(
        &self,
        token_hash: &str,
        grace: std::time::Duration,
    ) -> Result<Option<HfCasToken>, CoreError>;

    /// The file pass of `file_hash`, if one ever started.
    async fn file_pass(
        &self,
        registry: &str,
        file_hash: &str,
    ) -> Result<Option<HfFilePass>, CoreError>;

    /// Take the pass's lease for `holder` for `ttl`, creating the row: its
    /// checkpoint, or `None` when it is not [`HfFilePass::open`] or another
    /// holder's lease is live.
    async fn take_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        ttl: Duration,
        origin: &HfPassOrigin,
    ) -> Result<Option<HfFilePass>, CoreError>;

    /// The passes of the Xet files of `repositories`' indexed commits, one
    /// row per (commit, file), the origin naming that commit and path.
    async fn commit_integrity(
        &self,
        registry: &str,
        repositories: &[String],
    ) -> Result<Vec<HfIntegrityRow>, CoreError>;

    /// The passes of `registries` still open, and those failed less than
    /// `failed_within` ago, most recently updated first, at most `limit`.
    async fn integrity_passes(
        &self,
        registries: &[String],
        failed_within: Duration,
        limit: u32,
    ) -> Result<Vec<HfIntegrityRow>, CoreError>;

    /// Store the checkpoint (`offset`, `state`) and renew the lease for
    /// `ttl` (zero releases it); `false` when the lease is not `holder`'s.
    async fn checkpoint_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        ttl: Duration,
        checkpoint: (u64, &[u8], i16),
    ) -> Result<bool, CoreError>;

    /// Record the verdict and release the lease; `false` when the lease is
    /// not `holder`'s.
    async fn finish_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        verdict: HfPassVerdict,
    ) -> Result<bool, CoreError>;

    /// [`Self::checkpoint_file_pass`] for the SHA-256 audit, which runs once
    /// the Xet verdict is `verified`.
    async fn checkpoint_file_audit(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        ttl: Duration,
        checkpoint: (u64, &[u8], i16),
    ) -> Result<bool, CoreError>;

    /// Record the audit's verdict and release the lease; a `Mismatch` marks
    /// the file failed (its Xet verdict too). `false` when the lease is not
    /// `holder`'s.
    async fn finish_file_audit(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        verdict: HfPassVerdict,
    ) -> Result<bool, CoreError>;

    /// Forget a Xet-hash `mismatch` verdict recorded more than `after` ago,
    /// so the next read runs a new pass against upstream; `true` when one
    /// was. A failed SHA-256 audit is never forgotten (§14 q62): the bytes
    /// matched their Xet hash, so a new pass would only serve them again.
    async fn retry_mismatched_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        after: Duration,
    ) -> Result<bool, CoreError>;

    /// Keep the terms (`XetReconstruction` JSON, no URL) of one block of a
    /// file; they never change, so a second write is a no-op, and a file
    /// past [`MAX_TERM_BLOCKS`] blocks keeps no more.
    async fn put_xet_terms(
        &self,
        registry: &str,
        file_hash: &str,
        block: &str,
        terms: &str,
    ) -> Result<(), CoreError>;

    /// The terms of one block of a file, if kept.
    async fn xet_terms(
        &self,
        registry: &str,
        file_hash: &str,
        block: &str,
    ) -> Result<Option<String>, CoreError>;

    /// Every block's terms of a file kept: what a mismatch purges.
    async fn xet_terms_of(&self, registry: &str, file_hash: &str)
        -> Result<Vec<String>, CoreError>;

    /// Keep the Xet hashes (32 bytes each) of chunks `first..` of `xorb`, as
    /// `file_hash`'s pass computed them (§14 q63); kept through eviction.
    async fn put_xet_chunk_hashes(
        &self,
        registry: &str,
        file_hash: &str,
        (xorb, first): (&str, u32),
        hashes: &[u8],
    ) -> Result<(), CoreError>;

    /// The recorded hash of each chunk of `xorb` in `chunks`, by index,
    /// whichever file's pass recorded it.
    async fn xet_chunk_hashes(
        &self,
        registry: &str,
        xorb: &str,
        chunks: XetChunkRange,
    ) -> Result<HashMap<u32, [u8; 32]>, CoreError>;

    /// Forget the chunk hashes `file_hash`'s pass recorded: it failed.
    async fn delete_xet_chunk_hashes(
        &self,
        registry: &str,
        file_hash: &str,
    ) -> Result<(), CoreError>;
}

type CommitKey = (String, String, String);
/// `(registry, xorb, first chunk, file)` of a term's chunk hashes.
type ChunkHashKey = (String, String, u32, String);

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
    hosted: RwLock<hosted::MemHosted>,
    cas: RwLock<HashMap<String, HfCasToken>>,
    passes: RwLock<HashMap<(String, String), MemPass>>,
    terms: RwLock<BTreeMap<(String, String, String), String>>,
    chunk_hashes: RwLock<BTreeMap<ChunkHashKey, Vec<u8>>>,
}

#[derive(Debug, Default)]
struct MemPass {
    pass: HfFilePass,
    origin: HfPassOrigin,
    lease: Option<(String, DateTime<Utc>)>,
    finished_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
}

impl MemPass {
    fn row(
        &self,
        (registry, file_hash): &(String, String),
        origin: HfPassOrigin,
    ) -> HfIntegrityRow {
        HfIntegrityRow {
            registry: registry.clone(),
            file_hash: file_hash.clone(),
            origin,
            pass: self.pass.clone(),
            updated_at: self.updated_at.unwrap_or_default(),
        }
    }
}

impl MemPass {
    fn held_by(&self, holder: &str, now: DateTime<Utc>) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|(h, until)| h == holder && *until > now)
    }
}

fn key(registry: &str, repo: &str, commit: &str) -> CommitKey {
    (registry.to_owned(), repo.to_owned(), commit.to_owned())
}

fn until_from(t: DateTime<Utc>, ttl: Duration) -> DateTime<Utc> {
    t + chrono::Duration::from_std(ttl).unwrap_or(chrono::Duration::MAX)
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

    async fn create_repository(
        &self,
        registry: &str,
        repo: &HfRepository,
        initial: &HfCommitWrite,
    ) -> Result<bool, CoreError> {
        Ok(self
            .hosted
            .write()
            .await
            .create_repository(registry, repo, initial))
    }

    async fn repository(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Option<HfRepository>, CoreError> {
        Ok(self.hosted.read().await.repository(registry, repository))
    }

    async fn owns_name(&self, registry: &str, repository: &str) -> Result<bool, CoreError> {
        Ok(self.hosted.read().await.owns_name(registry, repository))
    }

    async fn delete_repository(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Option<Vec<HfUploadToken>>, CoreError> {
        Ok(self
            .hosted
            .write()
            .await
            .delete_repository(registry, repository))
    }

    async fn commit(
        &self,
        registry: &str,
        repository: &str,
        branch: &str,
        expected_parent: &str,
        write: &HfCommitWrite,
    ) -> Result<HfCommitOutcome, CoreError> {
        Ok(self
            .hosted
            .write()
            .await
            .commit(registry, repository, branch, expected_parent, write))
    }

    async fn get_commit(
        &self,
        registry: &str,
        repository: &str,
        sha: &str,
    ) -> Result<Option<HfCommit>, CoreError> {
        Ok(self
            .hosted
            .read()
            .await
            .get_commit(registry, repository, sha))
    }

    async fn get_tree(
        &self,
        registry: &str,
        repository: &str,
        sha: &str,
    ) -> Result<Vec<HfGitEntry>, CoreError> {
        Ok(self.hosted.read().await.get_tree(registry, repository, sha))
    }

    async fn get_tree_entry(
        &self,
        registry: &str,
        repository: &str,
        tree: &str,
        name: &str,
    ) -> Result<Option<HfGitEntry>, CoreError> {
        Ok(self
            .hosted
            .read()
            .await
            .get_tree_entry(registry, repository, tree, name))
    }

    async fn list_refs(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Vec<HfHostedRef>, CoreError> {
        Ok(self.hosted.read().await.list_refs(registry, repository))
    }

    async fn create_ref(
        &self,
        registry: &str,
        repository: &str,
        kind: HfRefKind,
        name: &str,
        commit: &str,
    ) -> Result<bool, CoreError> {
        self.hosted
            .write()
            .await
            .create_ref(registry, repository, kind, name, commit)
    }

    async fn resolve_ref(
        &self,
        registry: &str,
        repository: &str,
        name: &str,
    ) -> Result<Option<HfHostedRef>, CoreError> {
        Ok(self
            .hosted
            .read()
            .await
            .resolve_ref(registry, repository, name))
    }

    async fn issue_upload_tokens(
        &self,
        registry: &str,
        issues: &[HfUploadIssue],
        max_open: u32,
    ) -> Result<bool, CoreError> {
        Ok(self
            .hosted
            .write()
            .await
            .issue_upload_tokens(registry, issues, max_open))
    }

    async fn record_completed_upload(
        &self,
        registry: &str,
        issue: &HfUploadIssue,
    ) -> Result<(), CoreError> {
        self.hosted
            .write()
            .await
            .record_completed_upload(registry, issue);
        Ok(())
    }

    async fn completed_upload(
        &self,
        registry: &str,
        repository: &str,
        publisher: &str,
        oid: &str,
    ) -> Result<Option<u64>, CoreError> {
        Ok(self
            .hosted
            .read()
            .await
            .completed_upload(registry, repository, publisher, oid))
    }

    async fn open_upload_tokens(&self, publisher: &str) -> Result<u64, CoreError> {
        Ok(self.hosted.read().await.open_upload_tokens(publisher))
    }

    async fn upload_token(&self, token_hash: &str) -> Result<Option<HfUploadToken>, CoreError> {
        Ok(self.hosted.read().await.upload_token(token_hash))
    }

    async fn lease_upload(
        &self,
        token_hash: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<HfUploadLease, CoreError> {
        Ok(self
            .hosted
            .write()
            .await
            .lease_upload(token_hash, holder, ttl))
    }

    async fn record_part(
        &self,
        token_hash: &str,
        holder: &str,
        next_part: u32,
        hash_state: Option<(&[u8], i16)>,
    ) -> Result<bool, CoreError> {
        Ok(self
            .hosted
            .write()
            .await
            .record_part(token_hash, holder, next_part, hash_state))
    }

    async fn complete_upload(&self, token_hash: &str, holder: &str) -> Result<bool, CoreError> {
        Ok(self
            .hosted
            .write()
            .await
            .complete_upload(token_hash, holder))
    }

    async fn release_upload(&self, token_hash: &str, holder: &str) -> Result<(), CoreError> {
        self.hosted.write().await.release_upload(token_hash, holder);
        Ok(())
    }

    async fn expire_upload_tokens(
        &self,
        registry: &str,
        limit: u32,
    ) -> Result<Vec<HfUploadToken>, CoreError> {
        Ok(self
            .hosted
            .write()
            .await
            .expire_upload_tokens(registry, limit))
    }

    async fn sweepable_uploads(
        &self,
        registry: &str,
        older_than: Duration,
        limit: u32,
    ) -> Result<Vec<HfSweepItem>, CoreError> {
        Ok(self
            .hosted
            .read()
            .await
            .sweepable_uploads(registry, older_than, limit))
    }

    async fn delete_upload_token(&self, token_hash: &str) -> Result<bool, CoreError> {
        Ok(self.hosted.write().await.delete_upload_token(token_hash))
    }

    async fn publisher_pseudonym(&self, principal: &str) -> Result<String, CoreError> {
        Ok(self.hosted.write().await.publisher_pseudonym(principal))
    }

    async fn erase_publisher(&self, principal: &str) -> Result<bool, CoreError> {
        Ok(self.hosted.write().await.erase_publisher(principal))
    }

    async fn held_in(
        &self,
        registry: &str,
        sha256: &str,
        repositories: &[String],
    ) -> Result<bool, CoreError> {
        Ok(self
            .hosted
            .read()
            .await
            .held_in(registry, sha256, repositories))
    }

    async fn holders(
        &self,
        registry: &str,
        sha256: &str,
        limit: u32,
    ) -> Result<Vec<String>, CoreError> {
        Ok(self.hosted.read().await.holders(registry, sha256, limit))
    }

    async fn lookup_xet(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        xet_hash: &str,
    ) -> Result<Option<HfTreeEntry>, CoreError> {
        Ok(self
            .commits
            .read()
            .await
            .get(&key(registry, repo, commit))
            .and_then(|c| {
                c.rows
                    .values()
                    .find(|e| e.xet_hash.as_deref() == Some(xet_hash))
                    .cloned()
            }))
    }

    async fn issue_cas_token(&self, token: &HfCasToken) -> Result<(), CoreError> {
        let mut cas = self.cas.write().await;
        let since =
            Utc::now() - chrono::Duration::from_std(super::XORB_URL_TTL).unwrap_or_default();
        cas.retain(|_, t| t.expires_at > since);
        cas.insert(token.token_hash.clone(), token.clone());
        Ok(())
    }

    async fn cas_token(
        &self,
        token_hash: &str,
        grace: std::time::Duration,
    ) -> Result<Option<HfCasToken>, CoreError> {
        let since = Utc::now() - chrono::Duration::from_std(grace).unwrap_or_default();
        Ok(self
            .cas
            .read()
            .await
            .get(token_hash)
            .filter(|t| t.expires_at > since)
            .cloned())
    }

    async fn file_pass(
        &self,
        registry: &str,
        file_hash: &str,
    ) -> Result<Option<HfFilePass>, CoreError> {
        Ok(self
            .passes
            .read()
            .await
            .get(&(registry.to_owned(), file_hash.to_owned()))
            .map(|p| p.pass.clone()))
    }

    async fn take_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        ttl: Duration,
        origin: &HfPassOrigin,
    ) -> Result<Option<HfFilePass>, CoreError> {
        let now = Utc::now();
        let mut passes = self.passes.write().await;
        let p = passes
            .entry((registry.to_owned(), file_hash.to_owned()))
            .or_default();
        let free = p
            .lease
            .as_ref()
            .is_none_or(|(h, until)| h == holder || *until <= now);
        if !p.pass.open() || !free {
            return Ok(None);
        }
        p.lease = Some((holder.to_owned(), until(ttl)));
        p.origin = origin.clone();
        p.updated_at = Some(now);
        Ok(Some(p.pass.clone()))
    }

    async fn commit_integrity(
        &self,
        registry: &str,
        repositories: &[String],
    ) -> Result<Vec<HfIntegrityRow>, CoreError> {
        let commits = self.commits.read().await;
        let passes = self.passes.read().await;
        let mut rows = Vec::new();
        for ((reg, repo, commit), c) in commits.iter() {
            if reg != registry || !repositories.contains(repo) {
                continue;
            }
            for e in c.rows.values() {
                let Some(hash) = e.xet_hash.clone() else {
                    continue;
                };
                let key = (reg.clone(), hash);
                if let Some(p) = passes.get(&key) {
                    let origin = HfPassOrigin {
                        repository: repo.clone(),
                        commit: commit.clone(),
                        path: e.path.clone(),
                        size: e.size,
                    };
                    rows.push(p.row(&key, origin));
                }
            }
        }
        Ok(rows)
    }

    async fn integrity_passes(
        &self,
        registries: &[String],
        failed_within: Duration,
        limit: u32,
    ) -> Result<Vec<HfIntegrityRow>, CoreError> {
        let since = Utc::now() - chrono::Duration::from_std(failed_within).unwrap_or_default();
        let mut rows: Vec<HfIntegrityRow> = self
            .passes
            .read()
            .await
            .iter()
            .filter(|((reg, _), p)| {
                registries.contains(reg)
                    && (p.pass.open()
                        || (p.pass.verdict == Some(HfPassVerdict::Mismatch)
                            && p.finished_at.is_some_and(|t| t > since)))
            })
            .map(|(k, p)| p.row(k, p.origin.clone()))
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
        rows.truncate(limit as usize);
        Ok(rows)
    }

    async fn checkpoint_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        ttl: Duration,
        (offset, state, version): (u64, &[u8], i16),
    ) -> Result<bool, CoreError> {
        let now = Utc::now();
        let mut passes = self.passes.write().await;
        let Some(p) = passes.get_mut(&(registry.to_owned(), file_hash.to_owned())) else {
            return Ok(false);
        };
        if !p.held_by(holder, now) || p.pass.verdict.is_some() {
            return Ok(false);
        }
        p.pass.offset = offset;
        p.pass.sha_state = Some((state.to_vec(), version));
        p.lease = Some((holder.to_owned(), until(ttl)));
        p.updated_at = Some(now);
        Ok(true)
    }

    async fn checkpoint_file_audit(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        ttl: Duration,
        (offset, state, version): (u64, &[u8], i16),
    ) -> Result<bool, CoreError> {
        let now = Utc::now();
        let mut passes = self.passes.write().await;
        let Some(p) = passes.get_mut(&(registry.to_owned(), file_hash.to_owned())) else {
            return Ok(false);
        };
        if !p.held_by(holder, now) || p.pass.verdict != Some(HfPassVerdict::Verified) {
            return Ok(false);
        }
        p.pass.audit_offset = offset;
        p.pass.audit_state = Some((state.to_vec(), version));
        p.lease = Some((holder.to_owned(), until(ttl)));
        p.updated_at = Some(now);
        Ok(true)
    }

    async fn finish_file_audit(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        verdict: HfPassVerdict,
    ) -> Result<bool, CoreError> {
        let now = Utc::now();
        let mut passes = self.passes.write().await;
        let Some(p) = passes.get_mut(&(registry.to_owned(), file_hash.to_owned())) else {
            return Ok(false);
        };
        if !p.held_by(holder, now) || !p.pass.open() || p.pass.verdict.is_none() {
            return Ok(false);
        }
        p.pass.audit_verdict = Some(verdict);
        if verdict == HfPassVerdict::Mismatch {
            p.pass.verdict = Some(verdict);
        }
        p.lease = None;
        p.finished_at = Some(now);
        p.updated_at = Some(now);
        Ok(true)
    }

    async fn finish_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        verdict: HfPassVerdict,
    ) -> Result<bool, CoreError> {
        let now = Utc::now();
        let mut passes = self.passes.write().await;
        let Some(p) = passes.get_mut(&(registry.to_owned(), file_hash.to_owned())) else {
            return Ok(false);
        };
        if !p.held_by(holder, now) || p.pass.verdict.is_some() {
            return Ok(false);
        }
        p.pass.verdict = Some(verdict);
        p.lease = None;
        p.finished_at = Some(now);
        p.updated_at = Some(now);
        Ok(true)
    }

    async fn retry_mismatched_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        after: Duration,
    ) -> Result<bool, CoreError> {
        let key = (registry.to_owned(), file_hash.to_owned());
        let mut passes = self.passes.write().await;
        let stale = passes.get(&key).is_some_and(|p| {
            p.pass.verdict == Some(HfPassVerdict::Mismatch)
                && p.pass.audit_verdict != Some(HfPassVerdict::Mismatch)
                && p.finished_at
                    .is_some_and(|t| until_from(t, after) <= Utc::now())
        });
        if stale {
            passes.remove(&key);
        }
        Ok(stale)
    }

    async fn put_xet_terms(
        &self,
        registry: &str,
        file_hash: &str,
        block: &str,
        terms: &str,
    ) -> Result<(), CoreError> {
        let mut all = self.terms.write().await;
        let kept = all
            .keys()
            .filter(|(r, f, _)| r == registry && f == file_hash)
            .count();
        if kept < MAX_TERM_BLOCKS as usize {
            all.entry((registry.to_owned(), file_hash.to_owned(), block.to_owned()))
                .or_insert_with(|| terms.to_owned());
        }
        Ok(())
    }

    async fn xet_terms(
        &self,
        registry: &str,
        file_hash: &str,
        block: &str,
    ) -> Result<Option<String>, CoreError> {
        Ok(self
            .terms
            .read()
            .await
            .get(&(registry.to_owned(), file_hash.to_owned(), block.to_owned()))
            .cloned())
    }

    async fn xet_terms_of(
        &self,
        registry: &str,
        file_hash: &str,
    ) -> Result<Vec<String>, CoreError> {
        Ok(self
            .terms
            .read()
            .await
            .iter()
            .filter(|((r, f, _), _)| r == registry && f == file_hash)
            .map(|(_, t)| t.clone())
            .collect())
    }

    async fn put_xet_chunk_hashes(
        &self,
        registry: &str,
        file_hash: &str,
        (xorb, first): (&str, u32),
        hashes: &[u8],
    ) -> Result<(), CoreError> {
        let key = (
            registry.to_owned(),
            xorb.to_owned(),
            first,
            file_hash.to_owned(),
        );
        let mut all = self.chunk_hashes.write().await;
        let row = all.entry(key).or_default();
        if hashes.len() > row.len() {
            *row = hashes.to_vec();
        }
        Ok(())
    }

    async fn xet_chunk_hashes(
        &self,
        registry: &str,
        xorb: &str,
        chunks: XetChunkRange,
    ) -> Result<HashMap<u32, [u8; 32]>, CoreError> {
        let all = self.chunk_hashes.read().await;
        let rows = all
            .iter()
            .filter(|((r, x, _, _), _)| r == registry && x == xorb)
            .map(|((_, _, first, _), h)| (*first, h.clone()));
        Ok(chunk_hashes_in(rows, chunks))
    }

    async fn delete_xet_chunk_hashes(
        &self,
        registry: &str,
        file_hash: &str,
    ) -> Result<(), CoreError> {
        self.chunk_hashes
            .write()
            .await
            .retain(|(r, _, _, f), _| !(r == registry && f == file_hash));
        Ok(())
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
                ..Default::default()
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

    #[test]
    fn a_refused_upstream_token_is_a_bad_gateway_never_a_missing_repository() {
        let refusal = HfUpstreamRefusal {
            status: 401,
            error_code: None,
            error_message: Some("Invalid credentials in Authorization header".to_owned()),
            ..Default::default()
        };
        assert!(!refusal.is_not_found());
        assert!(matches!(
            CoreError::from(HfError::Upstream(refusal)),
            CoreError::Registry(m) if m.contains("upstream token")
        ));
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
