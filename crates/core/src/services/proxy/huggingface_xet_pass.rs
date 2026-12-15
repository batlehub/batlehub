//! The file pass of the Xet read side (RFC 0058 §5.4.2, I2): the instance
//! walks a file's reconstruction term by term, decompresses every chunk and
//! hashes the reconstructed bytes with SHA-256; the ranges of the file's final
//! block are answered only once that digest equals the tree's `lfs.oid`.
//!
//! - The pass is a lease in `hf_file_passes`, so one replica runs it per
//!   file; its checkpoint (offset and the serialised SHA-256 state) is stored
//!   every [`CHECKPOINT_BYTES`] or [`CHECKPOINT_EVERY`], and when it stops on
//!   an error, so the next one resumes where it stopped.
//! - It walks [`PASS_BLOCK`] at a time, from stored terms when every range of
//!   the block is held, else from upstream, and fetches any range it lacks
//!   itself (single-flight with the clients' fetches).
//! - A mismatch purges every range the file's stored terms name and records
//!   the verdict; held requests answer `502`.
//! - §14 q40's residual stays: a read that ends before the final block, of a
//!   file whose first pass has not ended, gets bytes that passed I1 only;
//!   `batlehub_xet_unverified_partial_reads_total` counts them.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use sha2::digest::common::hazmat::{SerializableState, SerializedState};
use sha2::{Digest, Sha256};

use crate::entities::Identity;
use crate::error::CoreError;
use crate::ports::{
    HfCasToken, HfPassVerdict, HubOf, RegistryClient, XetHttpRange, XetReconstruction,
};
use crate::services::protocols::huggingface::chunk::RangeChecker;
use crate::services::protocols::huggingface::tree_index::TreeLookup;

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
/// The format of the stored SHA-256 state: `sha2` 0.11's `SerializableState`
/// of `Sha256`, as an upload's (RFC 0058 §5.6).
const HASH_STATE_VERSION: i16 = 1;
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

/// The Xet state of one process: the passes it runs and the requests it
/// holds. Counted per replica by guards released on drop (§14 q59).
#[derive(Default)]
pub(crate) struct XetLocal {
    state: Arc<Mutex<LocalState>>,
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

fn lock(m: &Mutex<LocalState>) -> std::sync::MutexGuard<'_, LocalState> {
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
    pub size: u64,
    pub lfs_oid: String,
    pub client: Arc<dyn RegistryClient>,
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

pub(super) fn mismatch(file: &str) -> XetError {
    XetError::Core(CoreError::IntegrityFailure(format!(
        "the file with the Xet hash {file} does not hash to the SHA-256 its tree publishes; \
         its cached ranges were purged"
    )))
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
            .lookup_xet(&hub, registry, repository, commit, file)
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
        let Some(cp) = store
            .take_file_pass(&job.registry, &job.file, &holder, PASS_LEASE)
            .await
            .map_err(XetError::Core)?
        else {
            return Ok(None);
        };
        let mut sha = load_state(cp.sha_state.as_ref()).map_err(XetError::Core)?;
        let mut offset = cp.offset;
        let kept = match self.walk(job, &holder, &mut sha, &mut offset).await {
            Ok(kept) => kept,
            // A range upstream served malformed (I1), or a held one that no
            // longer decodes: retrying cannot verify this file, so it fails
            // like a digest mismatch and its held requests are answered.
            Err(XetError::Core(CoreError::IntegrityFailure(why))) => {
                tracing::warn!(
                    registry = job.registry,
                    repository = job.repository,
                    file = job.file,
                    why,
                    "xet: a range of the file is malformed; its ranges are purged"
                );
                return self.end_pass(job, &holder, HfPassVerdict::Mismatch).await;
            }
            Err(e) => {
                // Keep what was hashed and let the next request take over.
                let state = sha.serialize().to_vec();
                if let Err(c) = store
                    .checkpoint_file_pass(
                        &job.registry,
                        &job.file,
                        &holder,
                        Duration::ZERO,
                        (offset, &state, HASH_STATE_VERSION),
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
        let computed = hex::encode(sha.finalize());
        let verdict = if offset == job.size && computed == job.lfs_oid {
            HfPassVerdict::Verified
        } else {
            HfPassVerdict::Mismatch
        };
        if verdict == HfPassVerdict::Mismatch {
            tracing::warn!(
                registry = job.registry,
                repository = job.repository,
                file = job.file,
                expected = job.lfs_oid,
                computed,
                hashed = offset,
                size = job.size,
                "xet: the file does not hash to its lfs.oid; its ranges are purged"
            );
        }
        self.end_pass(job, &holder, verdict).await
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

    /// Hash the file from `offset` to its end; `Ok(false)` when the lease
    /// was lost to another holder.
    async fn walk(
        &self,
        job: &PassJob,
        holder: &str,
        sha: &mut Sha256,
        offset: &mut u64,
    ) -> Result<bool, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        let (mut since, mut at) = (0u64, tokio::time::Instant::now());
        while *offset < job.size {
            let end = offset.saturating_add(PASS_BLOCK).min(job.size) - 1;
            let block = XetHttpRange {
                start: *offset,
                end,
            };
            let doc = self
                .hf_xet_doc(
                    &job.registry,
                    job.client.as_ref(),
                    (&job.repository, &job.commit, &job.file),
                    Some(block),
                )
                .await?;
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
                        .checkpoint_file_pass(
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
    /// bytes hashed.
    async fn hash_term(
        &self,
        registry: &str,
        doc: &XetReconstruction,
        term: &crate::ports::XetTerm,
        skip: &mut u64,
        sha: &mut Sha256,
    ) -> Result<u64, XetError> {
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
        let key = xorb_key(registry, &term.hash, d.bytes);
        let mut stream = self
            .hf_xet_range_stream(registry, (&term.hash, d.bytes), &key, PASS_IDENTITY, 0)
            .await?;
        let first = (term.range.start - d.chunks.start) as usize;
        let last = (term.range.end - d.chunks.start) as usize;
        let mut checker = RangeChecker::default();
        let mut hashed = 0u64;
        let bad = |e: String| XetError::Core(CoreError::IntegrityFailure(e));
        while let Some(piece) = stream.next().await {
            let piece = piece.map_err(XetError::Core)?;
            checker
                .feed_each(&piece, |idx, chunk| {
                    if (first..last).contains(&idx) {
                        let from = (*skip).min(chunk.len() as u64) as usize;
                        *skip -= from as u64;
                        let rest = chunk.get(from..).unwrap_or_default();
                        sha.update(rest);
                        hashed += rest.len() as u64;
                    }
                })
                .map_err(|e| bad(e.to_string()))?;
        }
        checker.finish().map_err(|e| bad(e.to_string()))?;
        Ok(hashed)
    }

    /// Delete every range the stored terms of `file` name.
    ///
    /// shortcut: a range also named by another, verified file is purged too
    /// and fetched again on its next read (same bytes, content-addressed);
    /// keep a per-range verified mark if that refetch ever costs.
    async fn purge_file(&self, registry: &str, file: &str) {
        let store = self.hot.read().await.huggingface_hosted.clone();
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
}
