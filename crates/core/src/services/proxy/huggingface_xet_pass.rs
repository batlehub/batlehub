//! The file pass of the Xet read side (RFC 0058 §5.4.2, I2): the instance
//! walks a file's reconstruction and computes the file's Xet hash from the
//! hash of every chunk, folded in order: the hashes a fill on this replica
//! computed while it checked the range (I1), else the range decompressed
//! and hashed again on every core; the
//! ranges of the file's last term are answered only once that hash equals
//! the file's own name. Behind it, a second walk audits the reconstructed
//! bytes' SHA-256 against the tree's `lfs.oid`, holding nothing (§14 q60).
//!
//! - The pass is a lease in `hf_file_passes`, so one replica runs it per
//!   file; its checkpoint (offset and the fold's state, then the audit's
//!   offset and SHA-256 state) is stored every [`CHECKPOINT_BYTES`] or
//!   [`CHECKPOINT_EVERY`], and when it stops on an error, so the next one
//!   resumes where it stopped.
//! - It walks [`PASS_BLOCK`] at a time, from stored terms when every range of
//!   the block is held, else from upstream, and fetches any range it lacks
//!   itself (single-flight with the clients' fetches).
//! - A mismatch of either hash purges every range the file's stored terms
//!   name and records the verdict; held requests answer `502`.
//! - §14 q40's residual stays: a read that ends before the final block, of a
//!   file whose first pass has not ended, gets bytes that passed I1 only;
//!   `batlehub_xet_unverified_partial_reads_total` counts them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::num::NonZero;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::StreamExt;
use sha2::digest::common::hazmat::{SerializableState, SerializedState};
use sha2::{Digest, Sha256};

use crate::entities::Identity;
use crate::error::CoreError;
use crate::ports::{
    HfCasToken, HfFilePass, HfPassOrigin, HfPassVerdict, HubOf, RegistryClient, XetChunkRange,
    XetHttpRange, XetReconstruction,
};
use crate::services::protocols::huggingface::chunk::RangeChecker;
use crate::services::protocols::huggingface::tree_index::TreeLookup;
use crate::services::protocols::huggingface::xet_hash::{self, XetFold, XetHash};

use super::huggingface::hub_of;
use super::huggingface_xet::{xorb_key, XetError};
use super::ProxyService;

/// How much of a file one upstream reconstruction of the pass covers.
const PASS_BLOCK: u64 = 4 * 1024 * 1024 * 1024;
/// The pass's lease, renewed at every checkpoint.
const PASS_LEASE: Duration = Duration::from_secs(10 * 60);
/// A checkpoint at least every this many bytes hashed…
const CHECKPOINT_BYTES: u64 = 256 * 1024 * 1024;
/// …or this long, whichever comes first.
const CHECKPOINT_EVERY: Duration = Duration::from_secs(30);
/// The format of the audit's stored SHA-256 state: `sha2` 0.11's
/// `SerializableState` of `Sha256`, as an upload's (RFC 0058 §5.6).
const HASH_STATE_VERSION: i16 = 1;
/// The format of the stored fold: [`XetFold::to_bytes`]. A pass checkpointed
/// as version 1 (a SHA-256 state, before §14 q60) starts again from 0.
const FOLD_STATE_VERSION: i16 = 2;
/// The identity the pass's own range fetches take transfer permits under.
const PASS_IDENTITY: &str = "hf-xet-file-pass";
/// A held request answers `503` after this, under `hf_xet`'s 300 s read
/// timeout, and the client retries it.
const HOLD_DEADLINE: Duration = Duration::from_secs(240);
/// How often the verdict of a held file is read, once for all its holds on
/// one replica.
const HOLD_POLL: Duration = Duration::from_millis(250);
/// How often the holds of a file make sure a pass runs (a dead replica's
/// lease expires, and someone has to take it over).
const HOLD_ENSURE: Duration = Duration::from_secs(15);
/// Held requests per identity, and per file, on one replica. The identity's
/// share binds only while another identity holds here: a hold costs no body
/// byte and no permit, and a lone high-performance `hf_xet` holds more than
/// 32 (case 26). The file's cap binds always.
const HOLDS_PER_IDENTITY: u32 = 32;
const HOLDS_PER_FILE: u32 = 256;
/// Files with held requests on one replica, each with its verdict watch.
const HELD_FILES: usize = 1024;
/// The chunk hashes kept per replica for the ranges it staged: 40 bytes per
/// chunk of about 64 KiB, so this covers some 50 GiB of staged ranges.
const STAGED_HASH_BYTES: usize = 32 * 1024 * 1024;

/// The Xet state of one process: the passes it runs and the requests it
/// holds. Counted per replica by guards released on drop (§14 q59).
#[derive(Default)]
pub(crate) struct XetLocal {
    state: Arc<Mutex<LocalState>>,
    staged: Mutex<StagedHashes>,
}

/// The hash and length of every chunk of the ranges this replica staged,
/// computed by the fill's own I1 decode, so the pass folds them rather than
/// decoding each range a second time. Oldest dropped first past
/// [`STAGED_HASH_BYTES`]; a range not here is decoded again.
#[derive(Default)]
struct StagedHashes {
    by_key: HashMap<String, Arc<StagedRange>>,
    order: VecDeque<String>,
    bytes: usize,
}

/// One staged range: its stored SHA-256, which ties the leaves to the bytes
/// held under its key, and its chunks' leaves in order.
pub(super) struct StagedRange {
    pub content_hash: String,
    pub leaves: Vec<(XetHash, u64)>,
}

impl StagedRange {
    fn cost(&self, key: &str) -> usize {
        key.len() + self.content_hash.len() + self.leaves.len() * 40 + 64
    }
}

#[derive(Default)]
struct LocalState {
    running: HashSet<(String, String)>,
    /// Holds per file, and the one verdict watch they share; the entry goes
    /// with the file's last hold.
    by_file: HashMap<(String, String), (u32, Arc<VerdictWatch>)>,
    by_identity: HashMap<String, u32>,
    by_registry: HashMap<String, u32>,
}

/// The verdict of one file as this replica's holds of it know it: a cache of
/// the `hf_file_passes` row (§14 q48), read once per [`HOLD_POLL`] by
/// whichever hold is due, and set directly by a pass that ends here.
struct VerdictWatch {
    verdict: tokio::sync::watch::Sender<Option<HfPassVerdict>>,
    /// When the verdict is next read, and when a pass is next ensured.
    due: Mutex<(tokio::time::Instant, tokio::time::Instant)>,
}

impl VerdictWatch {
    fn new() -> Self {
        let now = tokio::time::Instant::now();
        Self {
            verdict: tokio::sync::watch::channel(None).0,
            due: Mutex::new((now, now)),
        }
    }

    /// Whether the caller reads the verdict, and ensures a pass, now; each
    /// is granted to one caller per interval.
    fn due(&self, now: tokio::time::Instant) -> (bool, bool) {
        let mut d = self
            .due
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let poll = now >= d.0;
        if poll {
            d.0 = now + HOLD_POLL;
        }
        let ensure = now >= d.1;
        if ensure {
            d.1 = now + HOLD_ENSURE;
        }
        (poll, ensure)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One held request; its drop releases the counts.
struct Hold {
    state: Arc<Mutex<LocalState>>,
    file: (String, String),
    identity: String,
    watch: Arc<VerdictWatch>,
}

impl Hold {
    fn gauge(s: &LocalState, registry: &str) {
        let n = s.by_registry.get(registry).copied().unwrap_or(0);
        metrics::gauge!("batlehub_xet_held_requests", "registry" => registry.to_owned())
            .set(f64::from(n));
    }
}

impl Hold {
    /// Wait for the file's verdict: `poll` reads it and `ensure` makes sure
    /// a pass runs, each called by one hold of the file per interval on this
    /// replica, whatever the number of holds; [`XetLocal::publish`] wakes
    /// them all at once.
    async fn wait<P, E>(
        &self,
        mut poll: impl FnMut() -> P,
        mut ensure: impl FnMut() -> E,
    ) -> Result<HfPassVerdict, XetError>
    where
        P: std::future::Future<Output = Result<Option<HfPassVerdict>, XetError>>,
        E: std::future::Future<Output = ()>,
    {
        let mut rx = self.watch.verdict.subscribe();
        let deadline = tokio::time::Instant::now() + HOLD_DEADLINE;
        loop {
            if let Some(v) = *rx.borrow_and_update() {
                return Ok(v);
            }
            let now = tokio::time::Instant::now();
            let (poll_due, ensure_due) = self.watch.due(now);
            if poll_due {
                if let Some(v) = poll().await? {
                    self.watch.verdict.send_replace(Some(v));
                    return Ok(v);
                }
            }
            if ensure_due {
                ensure().await;
            }
            if now >= deadline {
                return Err(XetError::Core(CoreError::TransferBusy(
                    "this file is still being verified; retry shortly".to_owned(),
                )));
            }
            // Woken by a verdict, or due to check whether it is this hold's
            // turn to read it.
            let _ = tokio::time::timeout(HOLD_POLL, rx.changed()).await;
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut s = lock(&self.state);
        if let Some((n, _)) = s.by_file.get_mut(&self.file) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                s.by_file.remove(&self.file);
            }
        }
        if let Some(n) = s.by_identity.get_mut(&self.identity) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                s.by_identity.remove(&self.identity);
            }
        }
        if let Some(n) = s.by_registry.get_mut(&self.file.0) {
            *n = n.saturating_sub(1);
        }
        Hold::gauge(&s, &self.file.0);
    }
}

/// The running pass of this process for a file; its drop forgets it.
struct Running {
    state: Arc<Mutex<LocalState>>,
    file: (String, String),
}

impl Drop for Running {
    fn drop(&mut self) {
        lock(&self.state).running.remove(&self.file);
    }
}

impl XetLocal {
    fn hold(&self, registry: &str, file: &str, identity: &str) -> Result<Hold, XetError> {
        let key = (registry.to_owned(), file.to_owned());
        let mut s = lock(&self.state);
        let mine = s.by_identity.get(identity).copied().unwrap_or(0);
        let theirs = s.by_file.get(&key).map_or(0, |(n, _)| *n);
        let contended = s.by_identity.keys().any(|who| who != identity);
        let new_file = theirs == 0 && s.by_file.len() >= HELD_FILES;
        if (mine >= HOLDS_PER_IDENTITY && contended) || theirs >= HOLDS_PER_FILE || new_file {
            return Err(XetError::Core(CoreError::TransferBusy(
                "too many requests already wait for this file's verification; retry shortly"
                    .to_owned(),
            )));
        }
        *s.by_identity.entry(identity.to_owned()).or_default() += 1;
        let (n, watch) = s
            .by_file
            .entry(key.clone())
            .or_insert_with(|| (0, Arc::new(VerdictWatch::new())));
        *n += 1;
        let watch = Arc::clone(watch);
        *s.by_registry.entry(registry.to_owned()).or_default() += 1;
        Hold::gauge(&s, registry);
        Ok(Hold {
            state: Arc::clone(&self.state),
            file: key,
            identity: identity.to_owned(),
            watch,
        })
    }

    /// Hand a verdict reached here to the file's holds on this replica, with
    /// no database read.
    fn publish(&self, registry: &str, file: &str, verdict: HfPassVerdict) {
        let s = lock(&self.state);
        if let Some((_, watch)) = s.by_file.get(&(registry.to_owned(), file.to_owned())) {
            watch.verdict.send_replace(Some(verdict));
        }
    }

    /// Keep the leaves the fill computed for the range stored under `key`.
    pub(super) fn remember_staged(&self, key: &str, range: StagedRange) {
        let mut s = lock(&self.staged);
        let range = Arc::new(range);
        s.bytes += range.cost(key);
        match s.by_key.insert(key.to_owned(), Arc::clone(&range)) {
            Some(old) => s.bytes = s.bytes.saturating_sub(old.cost(key)),
            None => s.order.push_back(key.to_owned()),
        }
        while s.bytes > STAGED_HASH_BYTES {
            let Some(oldest) = s.order.pop_front() else {
                break;
            };
            if let Some(old) = s.by_key.remove(&oldest) {
                s.bytes = s.bytes.saturating_sub(old.cost(&oldest));
            }
        }
    }

    fn staged(&self, key: &str) -> Option<Arc<StagedRange>> {
        lock(&self.staged).by_key.get(key).cloned()
    }

    /// `None` when this process already runs the pass of `file`.
    fn start(&self, registry: &str, file: &str) -> Option<Running> {
        let key = (registry.to_owned(), file.to_owned());
        lock(&self.state)
            .running
            .insert(key.clone())
            .then(|| Running {
                state: Arc::clone(&self.state),
                file: key,
            })
    }
}

/// What a pass needs to know about its file.
pub(super) struct PassJob {
    pub registry: String,
    pub repository: String,
    pub commit: String,
    pub file: String,
    pub path: String,
    pub size: u64,
    pub lfs_oid: String,
    pub client: Arc<dyn RegistryClient>,
}

impl PassJob {
    fn origin(&self) -> HfPassOrigin {
        HfPassOrigin {
            repository: self.repository.clone(),
            commit: self.commit.clone(),
            path: self.path.clone(),
            size: self.size,
        }
    }
}

/// `S-E` of a block, the key of its stored terms.
pub(super) fn block_key(range: Option<XetHttpRange>) -> String {
    range.map_or_else(|| "all".to_owned(), |r| format!("{}-{}", r.start, r.end))
}

fn load_state(stored: Option<&(Vec<u8>, i16)>) -> Result<Sha256, CoreError> {
    let Some((bytes, version)) = stored else {
        return Ok(Sha256::new());
    };
    let corrupt = || CoreError::Database("a file pass's hash state is unreadable".to_owned());
    if *version != HASH_STATE_VERSION {
        return Err(corrupt());
    }
    let state = SerializedState::<Sha256>::try_from(bytes.as_slice()).map_err(|_| corrupt())?;
    Sha256::deserialize(&state).map_err(|_| corrupt())
}

fn load_fold(stored: Option<&(Vec<u8>, i16)>, offset: u64) -> Result<(XetFold, u64), CoreError> {
    match stored {
        Some((bytes, FOLD_STATE_VERSION)) => XetFold::from_bytes(bytes)
            .map(|f| (f, offset))
            .ok_or_else(|| {
                CoreError::Database("a file pass's fold state is unreadable".to_owned())
            }),
        _ => Ok((XetFold::default(), 0)),
    }
}

pub(super) fn mismatch(file: &str) -> XetError {
    XetError::Core(CoreError::IntegrityFailure(format!(
        "the file with the Xet hash {file} does not hash to it, or not to the SHA-256 its \
         tree publishes; its cached ranges were purged"
    )))
}

/// A spawned task aborted when its handle is dropped: a pass that stops on
/// one term's error stops fetching the others.
struct Aborting<T>(tokio::task::JoinHandle<T>);

impl<T> Future for Aborting<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for Aborting<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How much of a range is decoded and hashed per blocking task.
const DECODE_BATCH: usize = 8 * 1024 * 1024;

/// Decode `stream`'s range (I1) and hand each chunk and its index in the
/// range to `sink`, with `state`, on the blocking pool: the pass is spawned
/// from an actix worker, whose runtime has one thread, so its decoding and
/// hashing there would run on one core and slow that worker's connections.
async fn decode_off_thread<S, F>(
    mut stream: crate::ports::ByteStream,
    mut state: S,
    sink: F,
) -> Result<S, XetError>
where
    S: Send + 'static,
    F: Fn(&mut S, usize, &[u8]) + Copy + Send + 'static,
{
    let bad = |e: String| XetError::Core(CoreError::IntegrityFailure(e));
    let mut checker = RangeChecker::default();
    let (mut batch, mut held) = (Vec::new(), 0usize);
    loop {
        let piece = stream.next().await.transpose().map_err(XetError::Core)?;
        let end = piece.is_none();
        if let Some(p) = piece {
            held += p.len();
            batch.push(p);
        }
        if held >= DECODE_BATCH || (end && !batch.is_empty()) {
            let pieces = std::mem::take(&mut batch);
            held = 0;
            let (c, s, fed) = tokio::task::spawn_blocking(move || {
                let fed = pieces
                    .iter()
                    .try_for_each(|p| checker.feed_each(p, |i, c| sink(&mut state, i, c)));
                (checker, state, fed)
            })
            .await
            .map_err(|e| {
                XetError::Core(CoreError::Registry(format!(
                    "a term's hashing stopped: {e}"
                )))
            })?;
            fed.map_err(|e| bad(e.to_string()))?;
            (checker, state) = (c, s);
        }
        if end {
            break;
        }
    }
    checker.finish().map_err(|e| bad(e.to_string()))?;
    Ok(state)
}

/// `chunks` of `staged`, when `stored` (the range's recorded SHA-256) says
/// the bytes under its key are still the ones the fill hashed.
fn usable_leaves(
    staged: &StagedRange,
    stored: Option<&str>,
    chunks: std::ops::Range<usize>,
) -> Option<Vec<(XetHash, u64)>> {
    if stored != Some(staged.content_hash.as_str()) {
        return None;
    }
    staged.leaves.get(chunks).map(<[_]>::to_vec)
}

/// Whether `leaves` (from chunk `first` of the xorb on) agree with every
/// recorded chunk hash they overlap, at least one of them.
fn released_matches(
    recorded: &HashMap<u32, [u8; 32]>,
    first: u32,
    leaves: &[(XetHash, u64)],
) -> bool {
    let mut seen = false;
    for (at, (hash, _)) in (first..).zip(leaves) {
        match recorded.get(&at) {
            Some(r) if r != hash => return false,
            Some(_) => seen = true,
            None => {}
        }
    }
    seen
}

/// The range of `doc` that holds `term`'s chunks, and the term's chunks'
/// indices in it.
fn term_range<'d>(
    doc: &'d XetReconstruction,
    term: &crate::ports::XetTerm,
) -> Result<(&'d crate::ports::XetRangeDescriptor, usize, usize), XetError> {
    let d = doc
        .xorbs
        .get(&term.hash)
        .into_iter()
        .flatten()
        .flat_map(|f| &f.ranges)
        .find(|d| d.chunks.start <= term.range.start && term.range.end <= d.chunks.end)
        .ok_or_else(|| {
            XetError::Core(CoreError::Registry(format!(
                "no range of xorb {} holds chunks {}..{}",
                term.hash, term.range.start, term.range.end
            )))
        })?;
    let first = (term.range.start - d.chunks.start) as usize;
    let last = (term.range.end - d.chunks.start) as usize;
    Ok((d, first, last))
}

impl ProxyService {
    /// The reconstruction of one block of `job`'s file: from the stored terms
    /// when every range they name is held, else from upstream, whose terms
    /// are stored and whose signed URLs are kept for the range fills.
    pub(super) async fn hf_xet_doc(
        &self,
        registry: &str,
        client: &dyn RegistryClient,
        (repository, commit, file): (&str, &str, &str),
        range: Option<XetHttpRange>,
    ) -> Result<XetReconstruction, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        let block = block_key(range);
        let stored = store
            .xet_terms(registry, file, &block)
            .await
            .map_err(XetError::Core)?
            .and_then(|json| serde_json::from_str::<XetReconstruction>(&json).ok());
        if let Some(doc) = stored {
            if self.all_held(registry, &doc).await? {
                return Ok(doc);
            }
        }
        let doc = hub_of(client)?
            .xet_reconstruction(repository, commit, file, range)
            .await?
            .ok_or(XetError::Unsatisfiable)?;
        let mut bare = doc.clone();
        for f in bare.xorbs.values_mut().flatten() {
            f.url.clear();
        }
        let json = serde_json::to_string(&bare)
            .map_err(|e| XetError::Core(CoreError::Cache(e.to_string())))?;
        store
            .put_xet_terms(registry, file, &block, &json)
            .await
            .map_err(XetError::Core)?;
        self.remember_xorb_urls(registry, &doc).await?;
        Ok(doc)
    }

    async fn all_held(&self, registry: &str, doc: &XetReconstruction) -> Result<bool, XetError> {
        for (xorb, fetches) in &doc.xorbs {
            for d in fetches.iter().flat_map(|f| &f.ranges) {
                if !self
                    .storage
                    .exists(&xorb_key(registry, xorb, d.bytes))
                    .await
                    .map_err(XetError::Core)?
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// The pass's job for `file` of the token's commit.
    pub(super) async fn hf_xet_pass_job(
        &self,
        registry: &str,
        (repository, commit): (&str, &str),
        file: &str,
    ) -> Result<PassJob, XetError> {
        let (client, _) = self.hf_client(registry).await?;
        let index = self.hot.read().await.huggingface_tree_index.clone();
        let hub = HubOf(Arc::clone(&client));
        let (found, _) = index
            .lookup_xet(&hub, (registry, repository, commit), file, PASS_IDENTITY)
            .await?;
        let TreeLookup::Entry(entry) = found else {
            return Err(XetError::Forbidden(format!(
                "no file of {repository} at {commit} has the Xet hash {file}"
            )));
        };
        let lfs_oid = entry.lfs_oid.ok_or_else(|| {
            XetError::Forbidden(format!(
                "{} has no lfs.oid to verify it against",
                entry.path
            ))
        })?;
        Ok(PassJob {
            registry: registry.to_owned(),
            repository: repository.to_owned(),
            commit: commit.to_owned(),
            file: file.to_owned(),
            path: entry.path,
            size: entry.size,
            lfs_oid: lfs_oid.to_ascii_lowercase(),
            client,
        })
    }

    /// Start the pass of `job`'s file in the background, unless this process
    /// already runs it; the lease decides between replicas.
    pub(super) fn hf_xet_spawn_pass(&self, job: PassJob) {
        let Some(running) = self.fills.xet().start(&job.registry, &job.file) else {
            return;
        };
        let svc = self.clone();
        let pass = async move {
            let _running = running;
            if let Err(e) = svc.hf_xet_run_pass(&job).await {
                tracing::warn!(
                    registry = job.registry,
                    file = job.file,
                    error = ?e,
                    "xet: the file pass stopped; the next request resumes it"
                );
            }
        };
        tokio::spawn(pass);
    }

    /// Run the pass of `file` (of `repository` at `commit`) here, to its end
    /// or its first error: the verdict, or `None` when another holder runs it
    /// or it already ended.
    pub async fn hf_xet_file_pass(
        &self,
        registry: &str,
        (repository, commit): (&str, &str),
        file: &str,
    ) -> Result<Option<HfPassVerdict>, XetError> {
        let job = self
            .hf_xet_pass_job(registry, (repository, commit), file)
            .await?;
        self.hf_xet_run_pass(&job).await
    }

    async fn hf_xet_run_pass(&self, job: &PassJob) -> Result<Option<HfPassVerdict>, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        let holder = self.fills.holder().to_owned();
        let Some(mut cp) = store
            .take_file_pass(&job.registry, &job.file, &holder, PASS_LEASE, &job.origin())
            .await
            .map_err(XetError::Core)?
        else {
            return Ok(None);
        };
        if cp.verdict.is_none() {
            let verdict = self.xet_stage(job, &holder, &cp).await?;
            if verdict != Some(HfPassVerdict::Verified) {
                return Ok(verdict);
            }
            // The audit follows under a lease of its own: another replica
            // may take it if this one stops.
            let Some(again) = store
                .take_file_pass(&job.registry, &job.file, &holder, PASS_LEASE, &job.origin())
                .await
                .map_err(XetError::Core)?
            else {
                return Ok(verdict);
            };
            cp = again;
        }
        self.audit_stage(job, &holder, &cp).await
    }

    /// I2: the Xet hash, from the checkpoint to the file's end; its verdict
    /// releases the held requests.
    async fn xet_stage(
        &self,
        job: &PassJob,
        holder: &str,
        cp: &HfFilePass,
    ) -> Result<Option<HfPassVerdict>, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        let (mut fold, mut offset) =
            load_fold(cp.sha_state.as_ref(), cp.offset).map_err(XetError::Core)?;
        let kept = match self.walk_xet(job, holder, &mut fold, &mut offset).await {
            Ok(kept) => kept,
            // A range upstream served malformed (I1), or a held one that no
            // longer decodes: retrying cannot verify this file, so it fails
            // like a hash mismatch and its held requests are answered.
            Err(XetError::Core(CoreError::IntegrityFailure(why))) => {
                tracing::warn!(
                    registry = job.registry,
                    repository = job.repository,
                    file = job.file,
                    why,
                    "xet: a range of the file is malformed; its ranges are purged"
                );
                return self.end_pass(job, holder, HfPassVerdict::Mismatch).await;
            }
            Err(e) => {
                // Keep what was folded and let the next request take over.
                let state = fold.to_bytes();
                if let Err(c) = store
                    .checkpoint_file_pass(
                        &job.registry,
                        &job.file,
                        holder,
                        Duration::ZERO,
                        (offset, &state, FOLD_STATE_VERSION),
                    )
                    .await
                {
                    tracing::warn!(error = %c, "xet: a stopped pass's checkpoint was not stored");
                }
                return Err(e);
            }
        };
        if !kept {
            return Ok(None);
        }
        let computed = xet_hash::to_hex(&fold.file_hash());
        let verdict = if offset == job.size && computed == job.file {
            HfPassVerdict::Verified
        } else {
            HfPassVerdict::Mismatch
        };
        if verdict == HfPassVerdict::Mismatch {
            tracing::warn!(
                registry = job.registry,
                repository = job.repository,
                file = job.file,
                computed,
                hashed = offset,
                size = job.size,
                "xet: the file does not hash to its Xet hash; its ranges are purged"
            );
        }
        self.end_pass(job, holder, verdict).await
    }

    /// §14 q60: the SHA-256 against `lfs.oid`, behind a verified Xet hash.
    /// Its mismatch fails the file for every later read.
    async fn audit_stage(
        &self,
        job: &PassJob,
        holder: &str,
        cp: &HfFilePass,
    ) -> Result<Option<HfPassVerdict>, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        let mut sha = load_state(cp.audit_state.as_ref()).map_err(XetError::Core)?;
        let mut offset = cp.audit_offset;
        // A range that fails I1 here (re-staged after an eviction, or a CDN
        // read gone wrong) stops the audit like any other error: it resumes
        // from its checkpoint, the bad range deleted.
        match self.walk_audit(job, holder, &mut sha, &mut offset).await {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(e) => {
                let state = sha.serialize().to_vec();
                if let Err(c) = store
                    .checkpoint_file_audit(
                        &job.registry,
                        &job.file,
                        holder,
                        Duration::ZERO,
                        (offset, &state, HASH_STATE_VERSION),
                    )
                    .await
                {
                    tracing::warn!(error = %c, "xet: a stopped audit's checkpoint was not stored");
                }
                return Err(e);
            }
        };
        let computed = hex::encode(sha.finalize());
        if offset == job.size && computed == job.lfs_oid {
            if !store
                .finish_file_audit(&job.registry, &job.file, holder, HfPassVerdict::Verified)
                .await
                .map_err(XetError::Core)?
            {
                return Ok(None);
            }
            tracing::info!(
                registry = job.registry,
                repository = job.repository,
                file = job.file,
                "xet: the file's SHA-256 matches its lfs.oid"
            );
            return Ok(Some(HfPassVerdict::Verified));
        }
        tracing::warn!(
            registry = job.registry,
            repository = job.repository,
            file = job.file,
            expected = job.lfs_oid,
            computed,
            hashed = offset,
            size = job.size,
            "xet: the file hashes to its Xet hash but not to its lfs.oid; its ranges are purged"
        );
        self.purge_file(&job.registry, &job.file).await;
        if !store
            .finish_file_audit(&job.registry, &job.file, holder, HfPassVerdict::Mismatch)
            .await
            .map_err(XetError::Core)?
        {
            return Ok(None);
        }
        self.fills
            .xet()
            .publish(&job.registry, &job.file, HfPassVerdict::Mismatch);
        metrics::counter!("batlehub_xet_file_pass_total",
            "registry" => job.registry.clone(), "outcome" => "sha256_mismatch")
        .increment(1);
        Ok(Some(HfPassVerdict::Mismatch))
    }

    /// Record `verdict` under `holder`'s lease, purging the file's ranges
    /// first on a mismatch.
    async fn end_pass(
        &self,
        job: &PassJob,
        holder: &str,
        verdict: HfPassVerdict,
    ) -> Result<Option<HfPassVerdict>, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        if verdict == HfPassVerdict::Mismatch {
            self.purge_file(&job.registry, &job.file).await;
        }
        if !store
            .finish_file_pass(&job.registry, &job.file, holder, verdict)
            .await
            .map_err(XetError::Core)?
        {
            return Ok(None);
        }
        self.fills.xet().publish(&job.registry, &job.file, verdict);
        metrics::counter!("batlehub_xet_file_pass_total",
            "registry" => job.registry.clone(), "outcome" => verdict.as_str())
        .increment(1);
        tracing::info!(
            registry = job.registry,
            repository = job.repository,
            file = job.file,
            outcome = verdict.as_str(),
            "xet: file pass ended"
        );
        Ok(Some(verdict))
    }

    /// The reconstruction of the block of `job`'s file that starts at
    /// `offset`.
    async fn block_at(
        &self,
        job: &PassJob,
        offset: u64,
    ) -> Result<(XetHttpRange, XetReconstruction), XetError> {
        let block = XetHttpRange {
            start: offset,
            end: offset.saturating_add(PASS_BLOCK).min(job.size) - 1,
        };
        let doc = self
            .hf_xet_doc(
                &job.registry,
                job.client.as_ref(),
                (&job.repository, &job.commit, &job.file),
                Some(block),
            )
            .await?;
        Ok((block, doc))
    }

    /// Fold the file from `offset` to its end; `Ok(false)` when the lease
    /// was lost to another holder. Terms are read and hashed on up to every
    /// core at once, and folded in order as they come back.
    async fn walk_xet(
        &self,
        job: &PassJob,
        holder: &str,
        fold: &mut XetFold,
        offset: &mut u64,
    ) -> Result<bool, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        let width = std::thread::available_parallelism().map_or(1, NonZero::get);
        let (mut since, mut at) = (0u64, tokio::time::Instant::now());
        while *offset < job.size {
            let (block, doc) = self.block_at(job, *offset).await?;
            // Every block after the first starts where a chunk ended, and
            // the fold takes whole chunks.
            if doc.offset_into_first_range != 0 {
                return Err(XetError::Core(CoreError::Registry(format!(
                    "the reconstruction of {} at {} starts inside a chunk",
                    job.file, block.start
                ))));
            }
            let before = *offset;
            let doc = Arc::new(doc);
            let mut terms = futures::stream::iter(doc.terms.clone())
                .map(|term| {
                    let (svc, doc) = (self.clone(), Arc::clone(&doc));
                    let (registry, file) = (job.registry.clone(), job.file.clone());
                    Aborting(tokio::spawn(async move {
                        svc.term_leaves((&registry, &file), &doc, &term).await
                    }))
                })
                .buffered(width);
            while let Some(joined) = terms.next().await {
                let leaves = joined.map_err(|e| {
                    XetError::Core(CoreError::Registry(format!(
                        "a term's hashing stopped: {e}"
                    )))
                })??;
                for (hash, len) in leaves {
                    fold.push(hash, len);
                    *offset += len;
                    since += len;
                }
                if since >= CHECKPOINT_BYTES || at.elapsed() >= CHECKPOINT_EVERY {
                    if !store
                        .checkpoint_file_pass(
                            &job.registry,
                            &job.file,
                            holder,
                            PASS_LEASE,
                            (*offset, &fold.to_bytes(), FOLD_STATE_VERSION),
                        )
                        .await
                        .map_err(XetError::Core)?
                    {
                        return Ok(false);
                    }
                    (since, at) = (0, tokio::time::Instant::now());
                }
            }
            if *offset == before {
                return Err(XetError::Core(CoreError::Registry(format!(
                    "the reconstruction of {} at {} named no byte",
                    job.file, block.start
                ))));
            }
        }
        Ok(true)
    }

    /// The hash and length of each chunk of one term, kept by chunk index
    /// in the xorb for the ranges staged later (§14 q63).
    async fn term_leaves(
        &self,
        (registry, file): (&str, &str),
        doc: &XetReconstruction,
        term: &crate::ports::XetTerm,
    ) -> Result<Vec<(XetHash, u64)>, XetError> {
        let (d, first, last) = term_range(doc, term)?;
        let key = xorb_key(registry, &term.hash, d.bytes);
        if !self.storage.exists(&key).await.map_err(XetError::Core)? {
            self.hf_xet_stage(registry, (&term.hash, d.bytes), &key, PASS_IDENTITY)
                .await?;
        }
        let leaves = match self.staged_leaves(&key, first..last).await {
            Some(leaves) => leaves,
            None => {
                let stream = self
                    .hf_xet_range_stream(registry, (&term.hash, d.bytes), &key, PASS_IDENTITY, 0)
                    .await?;
                let leaves = Vec::with_capacity(last.saturating_sub(first));
                decode_off_thread(stream, leaves, move |leaves, idx, chunk| {
                    if (first..last).contains(&idx) {
                        leaves.push((xet_hash::chunk_hash(chunk), chunk.len() as u64));
                    }
                })
                .await?
            }
        };
        let hashes: Vec<u8> = leaves.iter().flat_map(|(h, _)| *h).collect();
        let store = self.hot.read().await.huggingface_hosted.clone();
        store
            .put_xet_chunk_hashes(registry, file, (&term.hash, term.range.start), &hashes)
            .await
            .map_err(XetError::Core)?;
        Ok(leaves)
    }

    /// A released last-term range against the chunk hashes its file's pass
    /// recorded (§14 q63): `IntegrityFailure` when one differs, or when none
    /// is recorded, since the pass then never saw this range's chunks.
    pub(super) async fn hf_xet_check_released(
        &self,
        registry: &str,
        (xorb, range): (&str, XetHttpRange),
        chunks: XetChunkRange,
        key: &str,
    ) -> Result<(), XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        let recorded = store
            .xet_chunk_hashes(registry, xorb, chunks)
            .await
            .map_err(XetError::Core)?;
        let n = chunks.end.saturating_sub(chunks.start) as usize;
        let leaves = match self.staged_leaves(key, 0..n).await {
            Some(leaves) => leaves,
            None => {
                let stream = self
                    .hf_xet_range_stream(registry, (xorb, range), key, PASS_IDENTITY, 0)
                    .await?;
                decode_off_thread(stream, Vec::with_capacity(n), |leaves, _, chunk| {
                    leaves.push((xet_hash::chunk_hash(chunk), chunk.len() as u64));
                })
                .await?
            }
        };
        if released_matches(&recorded, chunks.start, &leaves) {
            return Ok(());
        }
        Err(XetError::Core(CoreError::IntegrityFailure(format!(
            "xorb {xorb} range {}-{}: its chunks are not the ones the file pass verified",
            range.start, range.end
        ))))
    }

    /// The leaves `chunks` of the range under `key`, as this replica's fill
    /// computed them, when the bytes stored there are still the ones it
    /// hashed: same SHA-256 in the range's cache row, and still held. A
    /// failed lookup is `None`: the range is decoded again, not the pass
    /// stopped.
    async fn staged_leaves(
        &self,
        key: &str,
        chunks: std::ops::Range<usize>,
    ) -> Option<Vec<(XetHash, u64)>> {
        let staged = self.fills.xet().staged(key)?;
        let stored = self.artifact_meta.get_artifact_checksum(key).await.ok()?;
        let leaves = usable_leaves(&staged, stored.as_deref(), chunks)?;
        self.storage
            .exists(key)
            .await
            .unwrap_or(false)
            .then_some(leaves)
    }

    /// Hash the file with SHA-256 from `offset` to its end, in order;
    /// `Ok(false)` when the lease was lost to another holder.
    async fn walk_audit(
        &self,
        job: &PassJob,
        holder: &str,
        sha: &mut Sha256,
        offset: &mut u64,
    ) -> Result<bool, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        let (mut since, mut at) = (0u64, tokio::time::Instant::now());
        while *offset < job.size {
            let (block, doc) = self.block_at(job, *offset).await?;
            let before = *offset;
            let mut skip = doc.offset_into_first_range;
            for term in &doc.terms {
                // Into a copy: a term that fails half-way must leave the
                // checkpoint's state at the term's start.
                let mut next = sha.clone();
                let n = self
                    .hash_term(&job.registry, &doc, term, &mut skip, &mut next)
                    .await?;
                *sha = next;
                *offset += n;
                since += n;
                if since >= CHECKPOINT_BYTES || at.elapsed() >= CHECKPOINT_EVERY {
                    let state = sha.serialize().to_vec();
                    if !store
                        .checkpoint_file_audit(
                            &job.registry,
                            &job.file,
                            holder,
                            PASS_LEASE,
                            (*offset, &state, HASH_STATE_VERSION),
                        )
                        .await
                        .map_err(XetError::Core)?
                    {
                        return Ok(false);
                    }
                    (since, at) = (0, tokio::time::Instant::now());
                }
            }
            if *offset == before {
                return Err(XetError::Core(CoreError::Registry(format!(
                    "the reconstruction of {} at {} named no byte",
                    job.file, block.start
                ))));
            }
        }
        Ok(true)
    }

    /// Hash one term's bytes, after the first `skip` of them; the number of
    /// bytes hashed. A stored range that no longer decodes is deleted, to be
    /// staged again by the next attempt.
    async fn hash_term(
        &self,
        registry: &str,
        doc: &XetReconstruction,
        term: &crate::ports::XetTerm,
        skip: &mut u64,
        sha: &mut Sha256,
    ) -> Result<u64, XetError> {
        let (d, first, last) = term_range(doc, term)?;
        let key = xorb_key(registry, &term.hash, d.bytes);
        let stream = self
            .hf_xet_range_stream(registry, (&term.hash, d.bytes), &key, PASS_IDENTITY, 0)
            .await?;
        let state = (*skip, sha.clone(), 0u64);
        let fed = decode_off_thread(stream, state, move |(skip, sha, hashed), idx, chunk| {
            if (first..last).contains(&idx) {
                let from = (*skip).min(chunk.len() as u64) as usize;
                *skip -= from as u64;
                let rest = chunk.get(from..).unwrap_or_default();
                sha.update(rest);
                *hashed += rest.len() as u64;
            }
        })
        .await;
        let (left, next, hashed) = match fed {
            Ok(state) => state,
            Err(e @ XetError::Core(CoreError::IntegrityFailure(_))) => {
                let _ = self.storage.delete(&key).await;
                let _ = self.artifact_meta.delete_artifact_meta(&key).await;
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        (*skip, *sha) = (left, next);
        Ok(hashed)
    }

    /// Delete every range the stored terms of `file` name.
    ///
    /// shortcut: a range also named by another, verified file is purged too
    /// and fetched again on its next read (same bytes, content-addressed);
    /// keep a per-range verified mark if that refetch ever costs.
    async fn purge_file(&self, registry: &str, file: &str) {
        let store = self.hot.read().await.huggingface_hosted.clone();
        if let Err(e) = store.delete_xet_chunk_hashes(registry, file).await {
            tracing::warn!(registry, file, error = %e, "xet: a failed file's chunk hashes stayed");
        }
        let docs = match store.xet_terms_of(registry, file).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(registry, file, error = %e, "xet: the purge found no terms");
                return;
            }
        };
        let mut keys = HashSet::new();
        for doc in docs
            .iter()
            .filter_map(|j| serde_json::from_str::<XetReconstruction>(j).ok())
        {
            for (xorb, fetches) in &doc.xorbs {
                for d in fetches.iter().flat_map(|f| &f.ranges) {
                    keys.insert(xorb_key(registry, xorb, d.bytes));
                }
            }
        }
        for key in keys {
            if let Err(e) = self.storage.delete(&key).await {
                tracing::warn!(key, error = %e, "xet: a range of a mismatched file was not purged");
                continue;
            }
            if let Err(e) = self.artifact_meta.delete_artifact_meta(&key).await {
                tracing::warn!(key, error = %e, "xet: a purged range's cache row was not deleted");
            }
        }
    }

    /// Hold a request for a range of `file`'s final block until the file's
    /// pass ends: `Ok` once verified, `502` on a mismatch, `503` after
    /// [`HOLD_DEADLINE`] or above the hold caps.
    pub(super) async fn hf_xet_hold(
        &self,
        row: &HfCasToken,
        file: &str,
        who: &Identity,
    ) -> Result<(), XetError> {
        let registry = row.registry.as_str();
        let who = who.user_id.as_deref().unwrap_or("anonymous");
        let hold = self.fills.xet().hold(registry, file, who)?;
        let store = self.hot.read().await.huggingface_hosted.clone();
        let store = &store;
        let poll = move || async move {
            Ok(store
                .file_pass(registry, file)
                .await
                .map_err(XetError::Core)?
                .and_then(|p| p.verdict))
        };
        let ensure = move || async move {
            match self
                .hf_xet_pass_job(registry, (&row.repository, &row.commit), file)
                .await
            {
                Ok(job) => self.hf_xet_spawn_pass(job),
                Err(e) => tracing::warn!(registry, file, error = ?e, "xet: no pass to hold for"),
            }
        };
        match hold.wait(poll, ensure).await? {
            HfPassVerdict::Verified => Ok(()),
            HfPassVerdict::Mismatch => Err(mismatch(file)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged(sha: &str, n: u8) -> StagedRange {
        StagedRange {
            content_hash: sha.to_owned(),
            leaves: (0..n).map(|i| ([i; 32], u64::from(i) + 1)).collect(),
        }
    }

    #[test]
    fn staged_leaves_are_used_only_for_the_bytes_they_were_computed_from() {
        let range = staged("aa", 4);
        assert_eq!(
            usable_leaves(&range, Some("aa"), 1..3),
            Some(vec![([1; 32], 2), ([2; 32], 3)])
        );
        assert_eq!(usable_leaves(&range, Some("bb"), 1..3), None, "restaged");
        assert_eq!(usable_leaves(&range, None, 1..3), None, "no cache row");
        assert_eq!(
            usable_leaves(&range, Some("aa"), 2..5),
            None,
            "past the range"
        );
    }

    #[test]
    fn a_released_range_must_agree_with_the_hashes_the_pass_recorded() {
        let recorded: HashMap<u32, [u8; 32]> = [(10, [1; 32]), (11, [2; 32])].into();
        let leaves = |a: u8, b: u8| vec![([a; 32], 1), ([b; 32], 1)];
        assert!(released_matches(&recorded, 10, &leaves(1, 2)));
        assert!(
            !released_matches(&recorded, 10, &leaves(1, 9)),
            "one differs"
        );
        assert!(
            !released_matches(&recorded, 20, &leaves(1, 2)),
            "none recorded"
        );
        assert!(
            released_matches(&recorded, 9, &leaves(7, 1)),
            "overlap only"
        );
    }

    #[test]
    fn staged_hashes_are_bounded_oldest_first() {
        let local = XetLocal::default();
        let per = staged("aa", 255).cost("k0");
        let fits = STAGED_HASH_BYTES / per;
        for i in 0..=fits {
            local.remember_staged(&format!("k{i}"), staged("aa", 255));
        }
        assert!(local.staged("k0").is_none(), "oldest dropped");
        assert!(local.staged(&format!("k{fits}")).is_some());
        local.remember_staged("k1", staged("bb", 1));
        assert_eq!(
            local.staged("k1").map(|r| r.leaves.len()),
            Some(1),
            "replaced"
        );
        assert!(lock(&local.staged).bytes <= STAGED_HASH_BYTES);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_range_is_decoded_off_the_runtime_thread() {
        let mut range = vec![0u8, 3, 0, 0, 0, 3, 0, 0];
        range.extend(b"abc");
        let stream: crate::ports::ByteStream = Box::pin(futures::stream::once(async move {
            Ok(bytes::Bytes::from(range))
        }));
        let seen = decode_off_thread(stream, Vec::new(), |seen: &mut Vec<_>, _, chunk| {
            seen.push((std::thread::current().id(), chunk.to_vec()));
        })
        .await
        .unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, b"abc");
        assert_ne!(seen[0].0, std::thread::current().id());
    }

    #[test]
    fn holds_are_capped_per_identity_under_contention_and_released_on_drop() {
        let local = XetLocal::default();
        // Alone, alice holds past her share, up to the file's cap.
        let held: Vec<_> = (0..HOLDS_PER_IDENTITY + 8)
            .map(|_| local.hold("hf", "f", "alice").expect("alone"))
            .collect();
        let bob = local
            .hold("hf", "f", "bob")
            .expect("bob is under his share");
        assert!(local.hold("hf", "f", "alice").is_err(), "contended now");
        drop(bob);
        assert!(local.hold("hf", "f", "alice").is_ok());
        drop(held);
        let all: Vec<_> = (0..HOLDS_PER_FILE)
            .map(|_| {
                local
                    .hold("hf", "g", "alice")
                    .expect("under the file's cap")
            })
            .collect();
        assert!(local.hold("hf", "g", "alice").is_err());
        assert!(
            local.hold("hf", "g", "bob").is_err(),
            "the file's cap binds everyone"
        );
        drop(all);
        let s = lock(&local.state);
        assert!(
            s.by_file.is_empty() && s.by_identity.is_empty(),
            "entries leave with their last hold"
        );
    }

    #[test]
    fn held_files_are_bounded() {
        let local = XetLocal::default();
        let held: Vec<_> = (0..HELD_FILES)
            .map(|i| {
                local
                    .hold("hf", &i.to_string(), "a")
                    .expect("under the bound")
            })
            .collect();
        assert!(local.hold("hf", "new", "a").is_err());
        assert!(local.hold("hf", "0", "a").is_ok(), "a held file takes more");
        drop(held);
        assert!(local.hold("hf", "new", "a").is_ok());
    }

    /// `n` holds of one file waiting with a poll that counts its calls and
    /// answers `None` until `after` calls.
    fn waiters(
        local: &XetLocal,
        n: usize,
        polls: &Arc<std::sync::atomic::AtomicUsize>,
        after: usize,
    ) -> Vec<tokio::task::JoinHandle<Result<HfPassVerdict, XetError>>> {
        use std::sync::atomic::Ordering;
        (0..n)
            .map(|i| {
                let hold = local
                    .hold("hf", "f", &format!("id{}", i % 2))
                    .expect("held");
                let polls = Arc::clone(polls);
                tokio::spawn(async move {
                    hold.wait(
                        || {
                            let k = polls.fetch_add(1, Ordering::SeqCst) + 1;
                            async move { Ok((k > after).then_some(HfPassVerdict::Verified)) }
                        },
                        || async {},
                    )
                    .await
                })
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn the_holds_of_a_file_read_its_verdict_once_per_interval() {
        use std::sync::atomic::Ordering;
        let local = XetLocal::default();
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let start = tokio::time::Instant::now();
        let all = waiters(&local, 30, &polls, 4);
        for h in all {
            assert_eq!(h.await.expect("joined").ok(), Some(HfPassVerdict::Verified));
        }
        // Read at 0, 250, 500, 750 ms with no verdict, then found at 1 s:
        // five reads for thirty holds, not thirty a tick.
        assert_eq!(polls.load(Ordering::SeqCst), 5);
        assert_eq!(start.elapsed(), HOLD_POLL * 4);
        assert!(
            lock(&local.state).by_file.is_empty(),
            "the watch left with its holds"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_verdict_reached_here_wakes_every_hold_with_no_read() {
        use std::sync::atomic::Ordering;
        let local = XetLocal::default();
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let all = waiters(&local, 30, &polls, usize::MAX);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let before = polls.load(Ordering::SeqCst);
        assert_eq!(before, 1, "the first hold read the verdict once");
        local.publish("hf", "f", HfPassVerdict::Mismatch);
        for h in all {
            assert_eq!(h.await.expect("joined").ok(), Some(HfPassVerdict::Mismatch));
        }
        assert_eq!(
            polls.load(Ordering::SeqCst),
            before,
            "no read after the publish"
        );
    }

    #[test]
    fn a_pass_runs_once_per_process_until_it_ends() {
        let local = XetLocal::default();
        let running = local.start("hf", "f").expect("first");
        assert!(local.start("hf", "f").is_none());
        assert!(local.start("hf", "g").is_some());
        drop(running);
        assert!(local.start("hf", "f").is_some());
    }

    #[test]
    fn a_stored_state_resumes_the_digest() {
        let mut a = Sha256::new();
        a.update(b"hello ");
        let stored = (a.serialize().to_vec(), HASH_STATE_VERSION);
        let mut b = load_state(Some(&stored)).expect("loads");
        b.update(b"world");
        assert_eq!(b.finalize(), Sha256::digest(b"hello world"));
        assert!(load_state(Some(&(stored.0, 2))).is_err());
    }

    #[test]
    fn a_fold_resumes_and_a_sha256_checkpoint_starts_again() {
        let mut fold = XetFold::default();
        fold.push([7; 32], 10);
        let stored = (fold.to_bytes(), FOLD_STATE_VERSION);
        assert_eq!(load_fold(Some(&stored), 10).expect("loads"), (fold, 10));
        let legacy = (Sha256::new().serialize().to_vec(), HASH_STATE_VERSION);
        assert_eq!(
            load_fold(Some(&legacy), 99).expect("restarts"),
            (XetFold::default(), 0)
        );
        assert!(load_fold(Some(&(vec![1], FOLD_STATE_VERSION)), 1).is_err());
    }
}
