//! RFC 0048 §15 Q9 — the detached single-flight cold fill — with its bytes
//! in storage (RFC 0048-bis).
//!
//! A cold miss used to store the whole upstream body before serving a byte,
//! so a 475 MB archive behind a slow vendor link outlived the client's read
//! timeout, and each retry started another upstream fetch. Now the fill is a
//! task keyed on the storage key, spawned detached from the request:
//!
//! - the first miss starts it; every concurrent or retried request for the
//!   same key **joins** it and is served the bytes already received, then the
//!   rest as they arrive;
//! - a client that disconnects drops its subscription, never the fill;
//! - on a mismatch, an oversize body or an upstream error the stream ends in
//!   an error instead (the response is reset) and nothing is promoted.
//!
//! The bytes go to storage as [`FILL_SEGMENT_BYTES`] segments of the fill's
//! staging key, then are promoted onto the artifact key once the digest is
//! verified. Readers read committed segments back from storage and the open
//! one from the filler's memory, so a 1 GB fill holds one segment in RAM and
//! writes nothing to local disk. What a reader may see (RFC 0048-bis R6, T3):
//!
//! - in the open segment, every chunk but the **newest**;
//! - segment n only once it is in storage and a byte of segment n+1 arrived
//!   (it is then *committed*); so the last segment — even a full one — is
//!   withheld until the digest is verified, and a client that sees a complete
//!   body saw one whose digest was checked.
//!
//! Who fills a key is a lease ([`FillLeases`]); this process's map of running
//! fills makes every request of one replica share one [`Fill`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::StreamExt;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::error::CoreError;
use crate::ports::storage::skip_bytes;
use crate::ports::{fill_staging_key, segment_key};
use crate::ports::{
    heartbeat_every, ByteStream, FillError, FillId, FillLeases, InMemoryFillLeases, LeaseState,
    Phase, StorageBackend, StoreOutcome, Taken, FILL_SEGMENT_BYTES,
};
use crate::services::transfer_budget::{permits_for, TransferBudget, TransferPermit};

/// A lease call that takes longer is treated as the lease store being down
/// (R10): the fill goes on rather than waiting out a pool's acquire timeout.
const LEASE_CALL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(super) struct Progress {
    /// Segments `0..committed` are in storage and may be read.
    committed: u32,
    /// The chunks of segment `committed`, still being filled; every one but
    /// the newest may be read.
    open: Vec<Bytes>,
    pub(super) phase: Phase,
    /// Set once the fill was seen `Verified`: every segment is committed. A
    /// follower can see `Done` without it, and then reads the rest from the
    /// artifact rather than trusting a count it may have missed.
    verified: bool,
}

/// One running fill, shared by every request of this process for its key.
pub(super) struct Fill {
    /// The artifact key the fill promotes onto.
    key: String,
    /// `staging:<fill id>/<key>`, set once the lease is taken and before any
    /// segment is committed.
    staged: OnceLock<String>,
    storage: Arc<dyn StorageBackend>,
    progress: watch::Sender<Progress>,
    /// Fed by a follower of another replica's fill, for the metrics' `scope`.
    remote: AtomicBool,
}

/// The running fills of one process, keyed on the artifact's storage key,
/// and the lease that says which process fills a key.
pub struct FillCoordinator {
    inflight: Mutex<HashMap<String, Arc<Fill>>>,
    leases: Arc<dyn FillLeases>,
    /// This replica's name in a lease, for logs only.
    holder: String,
    /// The process's transfer budget (RFC 0058 §5.3 L5), which the fills of
    /// the kinds that take permits draw from.
    budget: Arc<TransferBudget>,
    /// The Xet file passes this process runs and the requests it holds for
    /// them (RFC 0058 §5.4.2 I2): counted per replica, never shared.
    xet: super::huggingface_xet_pass::XetLocal,
    /// The Hub documents this process put in the metadata cache (RFC 0058
    /// §14 q45), bounded in bytes.
    hf_docs: std::sync::Mutex<super::huggingface::HfDocBudget>,
}

impl Default for FillCoordinator {
    /// The in-process lease of a single replica (RFC 0048-bis R1).
    fn default() -> Self {
        Self::new(Arc::new(InMemoryFillLeases::default()), "local".to_owned())
    }
}

pub(super) enum Joined {
    /// This request starts the fill and must drive the writer to its end.
    Started(Box<FillWriter>),
    /// A fill for the key is already running.
    Joined(Arc<Fill>),
}

impl FillCoordinator {
    /// `leases`, held under `holder`, this replica's name (the server's
    /// `replica_name`).
    pub fn new(leases: Arc<dyn FillLeases>, holder: String) -> Self {
        Self {
            inflight: Mutex::default(),
            leases,
            holder,
            budget: TransferBudget::new(permits_for(None, None)),
            xet: super::huggingface_xet_pass::XetLocal::default(),
            hf_docs: std::sync::Mutex::default(),
        }
    }

    /// The same coordinator drawing from `budget`, the one the process built.
    #[must_use]
    pub fn with_budget(mut self, budget: Arc<TransferBudget>) -> Self {
        self.budget = budget;
        self
    }

    pub fn budget(&self) -> &Arc<TransferBudget> {
        &self.budget
    }

    /// The lease a xorb range's staging takes, as a fill's (RFC 0058 §5.4.2).
    pub(super) fn leases(&self) -> &Arc<dyn FillLeases> {
        &self.leases
    }

    pub(super) fn holder(&self) -> &str {
        &self.holder
    }

    pub(super) fn xet(&self) -> &super::huggingface_xet_pass::XetLocal {
        &self.xet
    }

    /// Count `key`'s `bytes` against the Hub document budget; the keys it
    /// pushes out, for the caller to invalidate.
    pub(super) fn hf_doc_kept(&self, key: &str, bytes: usize) -> Vec<String> {
        self.hf_docs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .admit(key, bytes)
    }

    /// Whether a fill for `key` runs in this process: a request that would
    /// join it takes no permit.
    pub(super) fn is_running(&self, key: &str) -> bool {
        self.inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(key)
    }

    pub(super) fn join_or_start(
        self: &Arc<Self>,
        key: &str,
        storage: &Arc<dyn StorageBackend>,
    ) -> Joined {
        let mut inflight = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(fill) = inflight.get(key) {
            return Joined::Joined(Arc::clone(fill));
        }
        let (progress, _) = watch::channel(Progress {
            committed: 0,
            open: Vec::new(),
            phase: Phase::Filling,
            verified: false,
        });
        let fill = Arc::new(Fill {
            key: key.to_owned(),
            staged: OnceLock::new(),
            storage: Arc::clone(storage),
            progress,
            remote: AtomicBool::new(false),
        });
        inflight.insert(key.to_owned(), Arc::clone(&fill));
        Joined::Started(Box::new(FillWriter {
            fill,
            coordinator: Arc::clone(self),
            lease: None,
            registry: Arc::from(""),
            active: false,
            staged: String::new(),
            written: 0,
            open_len: 0,
            hasher: Sha256::new(),
            size: 0,
            lease_down_until: None,
            lost: Arc::new(AtomicBool::new(false)),
            beat: None,
            ended: false,
            permit: None,
        }))
    }

    #[cfg(test)]
    pub(super) fn is_idle(&self) -> bool {
        self.inflight.lock().map(|m| m.is_empty()).unwrap_or(false)
    }

    fn release(&self, key: &str, fill: &Arc<Fill>) {
        let mut inflight = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        if inflight.get(key).is_some_and(|f| Arc::ptr_eq(f, fill)) {
            inflight.remove(key);
        }
    }
}

/// The advisory lock that elects the one replica running [`sweep_fills`].
pub const FILL_SWEEP_LEADER_KEY: i64 = 0x0048_b15e_e000;

/// Staging older than this is an orphan no live fill can still read.
const STALE_STAGING: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// RFC 0048-bis T6: delete what dead fills left — the segments of every lease
/// that expired, and its row — then any staging a day old, which no lease
/// names (a process killed between a segment's `PUT` and its commit, a
/// crashed single replica, the router's own staging). Returns how many
/// segments and staging entries went; one replica runs it at a time.
/// `lease_ttl` is the leases' ([`LEASE_TTL`](crate::ports::LEASE_TTL) but in tests).
pub async fn sweep_fills(
    leases: &dyn FillLeases,
    storage: &dyn StorageBackend,
    lease_ttl: std::time::Duration,
) -> usize {
    let mut deleted = 0usize;
    // An in-process lease dies with its process, so every lease it lists
    // belongs to a live fill; the staging half below cleans up after a crash.
    let listed = if leases.shared() {
        leases.expired(lease_ttl).await
    } else {
        Ok(Vec::new())
    };
    match listed {
        Ok(expired) => {
            for (key, fill, _) in expired {
                // Claim first: a holder that heartbeated since the listing
                // keeps its row and its segments.
                let written = match leases.reap(&key, fill).await {
                    Ok(Some(written)) => written,
                    Ok(None) => continue,
                    Err(e) => {
                        tracing::warn!(%key, error = %e, "fill sweep: claiming an expired lease failed");
                        continue;
                    }
                };
                // A git mirror's lease stages no segments: its leftovers are
                // packs, which the git sweep reclaims (RFC 0056 §14 q12).
                if key.starts_with(crate::ports::GIT_LEASE_PREFIX) {
                    continue;
                }
                let staged = fill_staging_key(fill, &key);
                match storage.delete_segments(&staged, written).await {
                    Ok(()) => deleted += written as usize,
                    Err(e) => {
                        tracing::warn!(%key, %fill, error = %e, "fill sweep: deleting segments failed")
                    }
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "fill sweep: listing expired leases failed"),
    }
    match storage.delete_stale_staging(STALE_STAGING).await {
        Ok(n) => deleted += n,
        Err(e) => tracing::warn!(error = %e, "fill sweep: deleting stale staging failed"),
    }
    if deleted > 0 {
        metrics::counter!("batlehub_proxy_fill_orphans_deleted_total").increment(deleted as u64);
        tracing::info!(
            deleted,
            "fill sweep: deleted the leftovers of dead cold fills"
        );
    }
    deleted
}

/// The starting request's handle on its fill: cuts what upstream sends into
/// segments, commits them, then says how the fill ended. Dropped without an
/// end, the fill fails rather than leaving its readers waiting forever.
pub(super) struct FillWriter {
    fill: Arc<Fill>,
    coordinator: Arc<FillCoordinator>,
    /// The lease this fill holds; `None` when it fills without one (the lease
    /// store failed, R10, or another holder has it and nothing follows it yet).
    lease: Option<FillId>,
    /// The registry label of the metrics this fill moves.
    registry: Arc<str>,
    /// Counted in `batlehub_proxy_fill_active`.
    active: bool,
    staged: String,
    /// Segments that may exist in storage, the ones to delete on failure.
    written: u32,
    /// Bytes in the open segment.
    open_len: usize,
    hasher: Sha256,
    size: u64,
    /// After a lease store error, lease calls are skipped until then (R10):
    /// an outage costs one timed-out call per heartbeat period, not one per
    /// segment.
    lease_down_until: Option<Instant>,
    /// Set by the heartbeat when the lease was found taken over.
    lost: Arc<AtomicBool>,
    /// The heartbeat task, stopped when the fill ends.
    beat: Option<tokio::task::AbortHandle>,
    ended: bool,
    /// The transfer-budget permit this fill's open segment holds, returned
    /// after the last `put_segment` or, as a field, on every other way out.
    permit: Option<TransferPermit>,
}

/// Extend `fill`'s lease every [`heartbeat_every`] until aborted, whatever
/// the upstream and the assembly are doing; a lease found taken over sets
/// `lost` and stops.
pub(super) fn spawn_heartbeat(
    leases: Arc<dyn FillLeases>,
    key: String,
    fill: FillId,
    lost: Arc<AtomicBool>,
) -> tokio::task::AbortHandle {
    let every = heartbeat_every(leases.ttl());
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tick.tick().await;
            match tokio::time::timeout(LEASE_CALL_TIMEOUT.min(every), leases.heartbeat(&key, fill))
                .await
            {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    lost.store(true, Ordering::Relaxed);
                    return;
                }
                Ok(Err(e)) => {
                    metrics::counter!("batlehub_proxy_fill_lease_errors_total").increment(1);
                    tracing::warn!(%key, error = %e, "fill lease heartbeat failed; continuing");
                }
                Err(_) => {
                    metrics::counter!("batlehub_proxy_fill_lease_errors_total").increment(1);
                    tracing::warn!(%key, "fill lease heartbeat timed out; continuing");
                }
            }
        }
    })
    .abort_handle()
}

impl FillWriter {
    pub(super) fn fill(&self) -> Arc<Fill> {
        Arc::clone(&self.fill)
    }

    /// Hold `permit` until the last segment is put.
    pub(super) fn hold(&mut self, permit: Option<TransferPermit>) {
        self.permit = permit;
    }

    /// Whether this fill holds a transfer-budget permit.
    pub(super) fn holds_permit(&self) -> bool {
        self.permit.is_some()
    }

    /// The staging key the segments are written under.
    pub(super) fn staged(&self) -> &str {
        &self.staged
    }

    /// Take the lease and name the fill. Called once, before any byte.
    /// `refresh` is a request that found the artifact in storage and wants it
    /// fetched again (a revalidated path, an expired TTL): R5 must not answer
    /// it with the copy it is replacing.
    pub(super) async fn start(&mut self, registry: Arc<str>, refresh: bool) -> Start {
        self.registry = registry;
        let key = self.fill.key.clone();
        let leases = Arc::clone(&self.coordinator.leases);
        let id = match leases.take(&key, &self.coordinator.holder).await {
            Ok(Taken::Started { fill, previous }) => {
                self.lease = Some(fill);
                self.beat = Some(spawn_heartbeat(
                    Arc::clone(&leases),
                    key.clone(),
                    fill,
                    Arc::clone(&self.lost),
                ));
                self.active = true;
                metrics::gauge!("batlehub_proxy_fill_active", "registry" => Arc::clone(&self.registry))
                    .increment(1.0);
                if let Some((old, written)) = previous {
                    // R4: restart from zero; nothing of the dead fill is read again.
                    let old_staged = fill_staging_key(old, &key);
                    let deleted = self
                        .fill
                        .storage
                        .delete_segments(&old_staged, written)
                        .await;
                    metrics::counter!("batlehub_proxy_fill_takeovers_total", "registry" => Arc::clone(&self.registry)).increment(1);
                    tracing::warn!(%key, previous_fill = %old, fill = %fill, deleted_segments = written, ok = deleted.is_ok(), "cold fill taken over");
                }
                // R5: a fill that ended on another replica between this
                // request's storage miss and its lease left the artifact.
                if leases.shared() && !refresh {
                    match self.fill.storage.exists(&key).await {
                        Ok(true) => {
                            self.permit = None;
                            return Start::Cached;
                        }
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!(%key, error = %e, "storage check under the fill lease failed; filling")
                        }
                    }
                }
                fill
            }
            Ok(Taken::Running(state)) => {
                // Another replica won the lease: this one holds no bytes.
                self.permit = None;
                return Start::Follow(state);
            }
            Err(e) => {
                metrics::counter!("batlehub_proxy_fill_lease_errors_total").increment(1);
                tracing::warn!(%key, error = %e, "fill lease unavailable; filling without it");
                FillId::new_v4()
            }
        };
        self.staged = fill_staging_key(id, &key);
        let _ = self.fill.staged.set(self.staged.clone());
        Start::Fill
    }

    /// Feed this replica's [`Fill`] from the fill another replica holds (R3):
    /// its readers read the committed segments from storage, and nothing is
    /// fetched here. Ends as that fill ends; a holder that stopped without an
    /// end resets the readers (R7), and the next request takes the lease over
    /// (R4) and fills from zero.
    pub(super) async fn follow(mut self, state: LeaseState) {
        let key = self.fill.key.clone();
        self.staged = fill_staging_key(state.fill, &key);
        let _ = self.fill.staged.set(self.staged.clone());
        self.fill.remote.store(true, Ordering::Relaxed);
        metrics::counter!("batlehub_proxy_fill_joined_total", "registry" => Arc::clone(&self.registry), "scope" => "remote").increment(1);
        tracing::debug!(%key, holder = %state.holder, fill = %state.fill, "following the cold fill of another replica");
        let mut updates = self.coordinator.leases.follow(&key, state.fill);
        let mut last = state;
        let end = loop {
            if last.phase.is_terminal() {
                break last.phase;
            }
            let verified = matches!(last.phase, Phase::Verified { .. });
            self.fill.progress.send_modify(|p| {
                p.committed = p.committed.max(last.committed);
                if verified {
                    p.phase = last.phase.clone();
                    p.verified = true;
                }
            });
            match updates.next().await {
                Some(Ok(s)) if s.fill == last.fill => last = s,
                Some(Err(e)) => {
                    tracing::warn!(%key, error = %e, "following a cold fill failed");
                    break self.vanished().await;
                }
                Some(Ok(_)) | None => break self.vanished().await,
            }
        };
        self.finish(end).await;
    }

    /// How a followed fill whose lease went without a word ended. The
    /// artifact in storage may be another fill's (a takeover promoted it), so
    /// it finishes the body only when no byte of this fill was handed out,
    /// or every byte was and was verified: never a prefix of one fill spliced
    /// onto the rest of another (R7, T3).
    async fn vanished(&self) -> Phase {
        let safe = {
            let p = self.fill.progress.borrow();
            p.verified || (p.committed == 0 && p.open.is_empty())
        };
        if safe && matches!(self.fill.storage.exists(&self.fill.key).await, Ok(true)) {
            return Phase::Done;
        }
        Phase::Failed(FillError::other(
            "the cold fill stopped on the replica filling it",
        ))
    }

    /// Add `chunk` to the fill: hashed, counted, appended to the open segment,
    /// which is put and committed first if it is full (R6: a full segment is
    /// committed only once the next one has a byte).
    pub(super) async fn push(&mut self, mut chunk: Bytes) -> Result<(), CoreError> {
        self.hasher.update(&chunk);
        self.size += chunk.len() as u64;
        if self.lease.is_some() && self.lost.load(Ordering::Relaxed) {
            return Err(self.lease_lost());
        }
        while !chunk.is_empty() {
            if self.open_len == FILL_SEGMENT_BYTES {
                self.commit_open().await?;
            }
            let part = chunk.split_to((FILL_SEGMENT_BYTES - self.open_len).min(chunk.len()));
            self.open_len += part.len();
            self.fill.progress.send_modify(|p| p.open.push(part));
        }
        Ok(())
    }

    /// Put the open segment as segment `committed`; returns its number.
    /// The chunks are handed over as they are — reference counts, never a
    /// joined copy — so a fill holds one segment of RAM, not two.
    async fn put_open(&mut self) -> Result<u32, CoreError> {
        let (n, parts) = {
            let p = self.fill.progress.borrow();
            (p.committed, p.open.clone())
        };
        self.written = n + 1;
        self.fill
            .storage
            .put_segment_parts(&self.staged, n, parts)
            .await?;
        metrics::counter!("batlehub_proxy_fill_segments_total", "registry" => Arc::clone(&self.registry)).increment(1);
        Ok(n)
    }

    async fn commit_open(&mut self) -> Result<(), CoreError> {
        let n = self.put_open().await?;
        self.lease_call(LeaseCall::Commit(n + 1)).await?;
        self.fill.progress.send_modify(|p| {
            p.committed = n + 1;
            p.open.clear();
        });
        self.open_len = 0;
        Ok(())
    }

    /// The digest was verified: put the last segment and make every segment
    /// readable. Returns the segment count and what was written.
    pub(super) async fn seal(&mut self) -> Result<(u32, StoreOutcome), CoreError> {
        let count = self.put_open().await? + 1;
        // The last segment is in storage; promotion holds no memory.
        self.permit = None;
        let total = self.size;
        self.lease_call(LeaseCall::Finish(Phase::Verified { total }))
            .await?;
        self.fill.progress.send_modify(|p| {
            p.committed = count;
            p.open.clear();
            p.phase = Phase::Verified { total };
            p.verified = true;
        });
        let content_hash = hex::encode(std::mem::take(&mut self.hasher).finalize());
        Ok((
            count,
            StoreOutcome {
                content_hash,
                size: total,
            },
        ))
    }

    /// Say how the fill ended, release the lease, and delete the segments
    /// unless they were promoted.
    pub(super) async fn finish(mut self, phase: Phase) {
        self.ended = true;
        self.stop_heartbeat();
        self.deactivate();
        let failed = !matches!(phase, Phase::Done);
        if let Some(id) = self.lease {
            let key = &self.fill.key;
            let leases = &self.coordinator.leases;
            let finished =
                tokio::time::timeout(LEASE_CALL_TIMEOUT, leases.finish(key, id, phase.clone()))
                    .await;
            if !matches!(finished, Ok(Ok(_))) {
                tracing::warn!(%key, "fill lease: finish failed or timed out");
            }
            // A shared row keeps its end phase until it expires, so a follower
            // that polls learns how the fill ended; `take` replaces an ended
            // row at once. In process, followers were told through the watch.
            if !leases.shared() {
                if let Err(e) = leases.release(key, id).await {
                    tracing::warn!(%key, error = %e, "fill lease: release failed");
                }
            }
        }
        self.fill.progress.send_modify(|p| p.phase = phase);
        self.coordinator.release(&self.fill.key, &self.fill);
        if failed && self.written > 0 {
            // Readers were told first; a reader still on a segment is reset.
            if let Err(e) = self
                .fill
                .storage
                .delete_segments(&self.staged, self.written)
                .await
            {
                tracing::warn!(key = %self.staged, error = %e, "failed to delete the segments of a failed fill");
            }
        }
    }

    async fn lease_call(&mut self, call: LeaseCall) -> Result<(), CoreError> {
        let Some(id) = self.lease else {
            return Ok(());
        };
        if self.lost.load(Ordering::Relaxed) {
            return Err(self.lease_lost());
        }
        if self.lease_down_until.is_some_and(|t| Instant::now() < t) {
            return Ok(());
        }
        let (key, leases) = (&self.fill.key, &self.coordinator.leases);
        let call = async {
            match call {
                LeaseCall::Commit(n) => leases.commit(key, id, n).await,
                LeaseCall::Finish(phase) => leases.finish(key, id, phase).await,
            }
        };
        let r = tokio::time::timeout(LEASE_CALL_TIMEOUT, call)
            .await
            .unwrap_or_else(|_| Err(CoreError::Registry("fill lease call timed out".to_owned())));
        match r {
            Ok(true) => {
                self.lease_down_until = None;
                Ok(())
            }
            Ok(false) => Err(self.lease_lost()),
            // RFC 0048-bis §10.2: without the row the holder cannot be fenced;
            // it keeps filling and serves its own readers.
            Err(e) => {
                metrics::counter!("batlehub_proxy_fill_lease_errors_total").increment(1);
                tracing::warn!(%key, error = %e, "fill lease unavailable mid-fill; continuing");
                self.lease_down_until =
                    Some(Instant::now() + heartbeat_every(self.coordinator.leases.ttl()));
                Ok(())
            }
        }
    }

    fn lease_lost(&mut self) -> CoreError {
        metrics::counter!("batlehub_proxy_fill_lease_lost_total", "registry" => Arc::clone(&self.registry)).increment(1);
        tracing::warn!(key = %self.fill.key, "cold fill lost its lease, stopping");
        self.lease = None;
        self.stop_heartbeat();
        CoreError::Registry("the cold fill lost its lease".to_owned())
    }
}

impl FillWriter {
    fn stop_heartbeat(&mut self) {
        if let Some(beat) = self.beat.take() {
            beat.abort();
        }
    }

    fn deactivate(&mut self) {
        if std::mem::take(&mut self.active) {
            metrics::gauge!("batlehub_proxy_fill_active", "registry" => Arc::clone(&self.registry))
                .decrement(1.0);
        }
    }
}

/// What the lease said a starting request does.
pub(super) enum Start {
    /// This replica fills: it holds the lease, or the lease store failed (R10).
    Fill,
    /// Another replica holds a live lease: follow it (R3).
    Follow(LeaseState),
    /// The artifact is already in storage (R5): end the fill `Done`.
    Cached,
}

enum LeaseCall {
    Commit(u32),
    Finish(Phase),
}

impl Drop for FillWriter {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        self.stop_heartbeat();
        self.deactivate();
        let failed = Phase::Failed(FillError::other("the cold fill stopped before it finished"));
        self.fill.progress.send_modify(|p| p.phase = failed);
        self.coordinator.release(&self.fill.key, &self.fill);
        let (lease, written) = (self.lease, self.written);
        if lease.is_none() && written == 0 {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (fill, leases) = (Arc::clone(&self.fill), Arc::clone(&self.coordinator.leases));
        let staged = std::mem::take(&mut self.staged);
        rt.spawn(async move {
            if let Some(id) = lease {
                let _ = leases.release(&fill.key, id).await;
            }
            if written > 0 {
                let _ = fill.storage.delete_segments(&staged, written).await;
            }
        });
    }
}

/// What a request does with a fill once it has one.
pub(super) enum Served {
    /// The bytes, streamed from the segments as they become readable.
    Stream(ByteStream),
    /// The fill ended and promoted the artifact; read it from storage.
    FromStorage,
    /// Upstream forbade caching; fetch for this request alone.
    NoStore,
}

impl Fill {
    /// Whether this fill is another replica's, followed here.
    pub(super) fn is_remote(&self) -> bool {
        self.remote.load(Ordering::Relaxed)
    }

    /// [`Self::serve_from`] byte 0.
    #[cfg(test)]
    pub(super) async fn serve(self: Arc<Self>, wait_for_end: bool) -> Result<Served, CoreError> {
        self.serve_from(wait_for_end, 0).await
    }

    /// The bytes the fill has received so far, committed or open.
    pub(super) fn received(&self) -> u64 {
        let p = self.progress.borrow();
        u64::from(p.committed) * FILL_SEGMENT_BYTES as u64
            + p.open.iter().map(|b| b.len() as u64).sum::<u64>()
    }

    /// Wait until there is something to serve, then say how to serve it.
    ///
    /// `wait_for_end` is the quarantine case: a registry that holds artifacts
    /// before serving them never streams a byte the policy has not seen.
    /// A stream starts at byte `from` (RFC 0058 §5.3 L3, `Range: bytes=N-`):
    /// it joins at the segment holding `from`, so it still ends on the
    /// withheld last segment.
    pub(super) async fn serve_from(
        self: Arc<Self>,
        wait_for_end: bool,
        from: u64,
    ) -> Result<Served, CoreError> {
        let mut rx = self.progress.subscribe();
        loop {
            let stream = {
                let p = rx.borrow_and_update();
                match &p.phase {
                    Phase::Failed(e) => return Err(e.to_core()),
                    Phase::NoStore => return Ok(Served::NoStore),
                    Phase::Done => return Ok(Served::FromStorage),
                    _ if wait_for_end => false,
                    Phase::Verified { .. } => true,
                    Phase::Filling => p.committed > 0 || p.open.len() > 1,
                }
            };
            if stream {
                return Ok(Served::Stream(self.stream(rx, from)));
            }
            if rx.changed().await.is_err() {
                return Err(CoreError::Registry("the cold fill vanished".to_owned()));
            }
        }
    }

    fn stream(self: Arc<Self>, rx: watch::Receiver<Progress>, from: u64) -> ByteStream {
        let seg_bytes = FILL_SEGMENT_BYTES as u64;
        // `from % seg_bytes` is below `FILL_SEGMENT_BYTES`, a `usize`.
        let within = (from % seg_bytes) as usize;
        let reader = Reader {
            fill: self,
            rx,
            seg: u32::try_from(from / seg_bytes).unwrap_or(u32::MAX),
            off: within,
            skip: within,
            chunk: 0,
            source: None,
            tail: false,
            done: false,
        };
        Box::pin(futures::stream::unfold(reader, |mut r| async move {
            if r.done {
                return None;
            }
            match r.next().await {
                Some(Ok(b)) => Some((Ok(b), r)),
                Some(Err(e)) => {
                    r.done = true;
                    Some((Err(e), r))
                }
                None => None,
            }
        }))
    }
}

/// One request reading a fill: segment `seg`, `off` bytes into it.
struct Reader {
    fill: Arc<Fill>,
    rx: watch::Receiver<Progress>,
    seg: u32,
    off: usize,
    /// Bytes of the open segment still to drop before the first one served:
    /// a ranged join that starts inside it (`off` already counts them).
    skip: usize,
    /// The next chunk of the open segment, while `seg` is the open one.
    chunk: usize,
    /// A segment read from storage, or (`tail`) the promoted artifact.
    source: Option<ByteStream>,
    tail: bool,
    done: bool,
}

enum Step {
    Chunk(Bytes),
    Segment,
    /// A followed fill ended `Done` without this replica seeing its count:
    /// the rest is read from the artifact.
    Tail,
    Wait,
    End,
    Fail(CoreError),
}

impl Reader {
    async fn next(&mut self) -> Option<Result<Bytes, CoreError>> {
        loop {
            if let Some(source) = self.source.as_mut() {
                match source.next().await {
                    Some(Ok(b)) => {
                        self.off += b.len();
                        return Some(Ok(b));
                    }
                    Some(Err(e)) => return Some(Err(e)),
                    None if self.tail => return None,
                    None => {
                        self.source = None;
                        self.seg += 1;
                        (self.off, self.chunk) = (0, 0);
                        continue;
                    }
                }
            }
            let step = {
                let p = self.rx.borrow_and_update();
                match &p.phase {
                    Phase::Failed(e) => Step::Fail(e.to_core()),
                    _ if self.seg < p.committed => Step::Segment,
                    // Every byte is read, but the body ends only once the
                    // artifact is promoted and recorded: a complete body
                    // still means a stored one.
                    Phase::Verified { .. } => Step::Wait,
                    Phase::Done if p.verified => Step::End,
                    Phase::Done => Step::Tail,
                    Phase::NoStore => Step::Fail(CoreError::Registry(
                        "the cold fill was not stored".to_owned(),
                    )),
                    // Every chunk of the open segment but the newest (R6).
                    Phase::Filling if self.seg == p.committed => match p.open.get(self.chunk) {
                        Some(b) if self.chunk + 1 < p.open.len() => Step::Chunk(b.clone()),
                        _ => Step::Wait,
                    },
                    // A ranged join ahead of the open segment.
                    Phase::Filling => Step::Wait,
                }
            };
            match step {
                Step::Chunk(mut b) => {
                    self.chunk += 1;
                    if self.skip >= b.len() {
                        self.skip -= b.len();
                        continue;
                    }
                    b = b.slice(std::mem::take(&mut self.skip)..);
                    self.off += b.len();
                    return Some(Ok(b));
                }
                Step::Segment => {
                    self.skip = 0;
                    if let Err(e) = self.open_segment().await {
                        return Some(Err(e));
                    }
                }
                Step::Tail => {
                    self.skip = 0;
                    if let Err(e) = self.open_artifact().await {
                        return Some(Err(e));
                    }
                }
                Step::Wait => {
                    if self.rx.changed().await.is_err() {
                        return Some(Err(CoreError::Registry(
                            "the cold fill vanished".to_owned(),
                        )));
                    }
                }
                Step::End => return None,
                Step::Fail(e) => return Some(Err(e)),
            }
        }
    }

    /// Read committed segment `seg` from storage, from `off` on. Promotion
    /// deletes the segments: a reader that finds its segment gone waits for
    /// the fill to end and, promoted, continues from the artifact.
    async fn open_segment(&mut self) -> Result<(), CoreError> {
        let storage = &self.fill.storage;
        let staged =
            self.fill.staged.get().ok_or_else(|| {
                CoreError::Registry("cold fill segment without a fill".to_owned())
            })?;
        let off = self.off as u64;
        // A reader that was on the open segment when it was committed resumes
        // mid-segment: a ranged read where the segment is its own object (S3
        // answers it with `Range`), else read it and skip (the filesystem's
        // one staging file is not addressable by segment key).
        if off > 0 {
            if let Some(key) = segment_key(staged, self.seg) {
                if let Some(a) = storage.retrieve_from(&key, off).await? {
                    self.source = Some(a.stream);
                    return Ok(());
                }
            }
        }
        if let Some(s) = storage.get_segment(staged, self.seg).await? {
            self.source = Some(skip_bytes(s, off));
            return Ok(());
        }
        loop {
            match &self.rx.borrow_and_update().phase {
                Phase::Done => break,
                Phase::Failed(e) => return Err(e.to_core()),
                _ => {}
            }
            if self.rx.changed().await.is_err() {
                return Err(CoreError::Registry("the cold fill vanished".to_owned()));
            }
        }
        self.open_artifact().await
    }

    /// Continue from the promoted artifact at this reader's offset.
    async fn open_artifact(&mut self) -> Result<(), CoreError> {
        let storage = &self.fill.storage;
        let offset = u64::from(self.seg) * FILL_SEGMENT_BYTES as u64 + self.off as u64;
        let artifact = storage
            .retrieve_from(&self.fill.key, offset)
            .await?
            .ok_or_else(|| {
                CoreError::Registry(format!(
                    "artifact '{}' vanished during its cold fill",
                    self.fill.key
                ))
            })?;
        self.source = Some(artifact.stream);
        self.tail = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{StorageMeta, StoredArtifact};
    use async_trait::async_trait;

    /// Storage by trait defaults, plus a way to see which keys exist and how
    /// many chunks each segment was handed over in.
    #[derive(Default)]
    struct Mem(Mutex<HashMap<String, Bytes>>, Mutex<Vec<usize>>);

    #[async_trait]
    impl StorageBackend for Mem {
        async fn store(&self, key: &str, data: Bytes, _: StorageMeta) -> Result<(), CoreError> {
            self.0.lock().unwrap().insert(key.to_owned(), data);
            Ok(())
        }
        async fn retrieve(&self, key: &str) -> Result<Option<StoredArtifact>, CoreError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .map(|b| StoredArtifact {
                    stream: Box::pin(futures::stream::once(async move { Ok(b) })),
                    meta: StorageMeta::default(),
                }))
        }
        async fn exists(&self, key: &str) -> Result<bool, CoreError> {
            Ok(self.0.lock().unwrap().contains_key(key))
        }
        async fn delete(&self, key: &str) -> Result<bool, CoreError> {
            Ok(self.0.lock().unwrap().remove(key).is_some())
        }
        async fn delete_by_prefix(&self, _: &str) -> Result<usize, CoreError> {
            Ok(0)
        }
        async fn stat_by_prefix(&self, _: &str) -> Result<(u64, u64), CoreError> {
            Ok((0, 0))
        }
        async fn put_segment_parts(
            &self,
            staged: &str,
            n: u32,
            parts: Vec<Bytes>,
        ) -> Result<(), CoreError> {
            self.1.lock().unwrap().push(parts.len());
            let joined: Vec<u8> = parts.concat();
            self.put_segment(staged, n, Bytes::from(joined)).await
        }
        async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, CoreError> {
            let map = self.0.lock().unwrap();
            Ok(map
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect())
        }
    }

    fn setup() -> (Arc<FillCoordinator>, Arc<Mem>, Arc<dyn StorageBackend>) {
        let mem = Arc::new(Mem::default());
        let storage: Arc<dyn StorageBackend> = mem.clone();
        (Arc::new(FillCoordinator::default()), mem, storage)
    }

    /// RFC 0058 §5.3 L5: the permit is a field of the writer, so a fill
    /// task that panics returns it; one that completes returns it at `seal`.
    #[tokio::test]
    async fn a_fill_returns_its_permit_when_it_panics_and_after_its_last_segment() {
        use crate::services::transfer_budget::TransferClass;
        let budget = TransferBudget::new(4);
        let mem = Arc::new(Mem::default());
        let storage: Arc<dyn StorageBackend> = mem.clone();
        let coordinator = Arc::new(FillCoordinator::default().with_budget(Arc::clone(&budget)));
        let mut writer = started(&coordinator, &storage).await;
        writer.hold(Some(
            coordinator
                .budget()
                .acquire(TransferClass::Download, "a")
                .await
                .unwrap(),
        ));
        assert_eq!(budget.held(), 1);
        let task = tokio::spawn(async move {
            let _writer = writer;
            panic!("the fill panicked");
        });
        assert!(task.await.is_err());
        assert_eq!(budget.held(), 0, "the panicking fill returned its permit");

        let mut writer = started(&coordinator, &storage).await;
        writer.hold(Some(
            coordinator
                .budget()
                .acquire(TransferClass::Download, "a")
                .await
                .unwrap(),
        ));
        writer.push(Bytes::from_static(b"body")).await.unwrap();
        writer.seal().await.unwrap();
        assert_eq!(
            budget.held(),
            0,
            "returned after the last segment, before promotion"
        );
        writer.finish(Phase::Done).await;
    }

    async fn started(
        coordinator: &Arc<FillCoordinator>,
        storage: &Arc<dyn StorageBackend>,
    ) -> FillWriter {
        let Joined::Started(mut writer) = coordinator.join_or_start("k", storage) else {
            panic!("the first request starts the fill")
        };
        assert!(matches!(
            writer.start(Arc::from("r"), false).await,
            Start::Fill
        ));
        *writer
    }

    async fn read_all(s: ByteStream) -> Result<Vec<u8>, CoreError> {
        let mut s = s;
        let mut out = Vec::new();
        while let Some(chunk) = s.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out)
    }

    /// RFC 0048 §6.6: a registry that holds artifacts before serving them
    /// never streams; it is served from storage once the fill has ended.
    #[tokio::test]
    async fn a_quarantined_kind_still_stores_before_serving() {
        let (coordinator, _, storage) = setup();
        let mut writer = started(&coordinator, &storage).await;
        writer.push(Bytes::from_static(b"one-")).await.unwrap();
        writer.push(Bytes::from_static(b"two-")).await.unwrap();
        let fill = writer.fill();
        let held = tokio::spawn(Arc::clone(&fill).serve(true));
        let streamed = Arc::clone(&fill).serve(false).await.unwrap();
        assert!(
            matches!(streamed, Served::Stream(_)),
            "an ordinary registry streams"
        );
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!held.is_finished(), "a holding registry waits for the end");
        writer.seal().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !held.is_finished(),
            "verified is not done: nothing promoted yet"
        );
        writer.finish(Phase::Done).await;
        assert!(matches!(held.await.unwrap().unwrap(), Served::FromStorage));
        assert!(coordinator.is_idle());
    }

    /// The same across replicas: a holding registry on a replica that follows
    /// another's fill streams none of its committed segments, waits past
    /// `Verified` for `Done`, and is then served the promoted artifact whole.
    #[tokio::test]
    async fn a_quarantined_kind_waits_for_done_on_every_replica() {
        let leases = Arc::new(InMemoryFillLeases::default());
        let a = Arc::new(FillCoordinator::new(leases.clone(), "a".into()));
        let b = Arc::new(FillCoordinator::new(leases, "b".into()));
        let (_, _, storage) = setup();
        let mut writer = started(&a, &storage).await;
        writer
            .push(Bytes::from(vec![b'x'; FILL_SEGMENT_BYTES]))
            .await
            .unwrap();
        writer.push(Bytes::from_static(b"y")).await.unwrap();
        assert_eq!(writer.fill().progress.borrow().committed, 1);

        let Joined::Started(mut follower) = b.join_or_start("k", &storage) else {
            panic!("B's first request starts its own fill")
        };
        let Start::Follow(state) = follower.start(Arc::from("r"), false).await else {
            panic!("B follows the fill A holds")
        };
        let on_b = follower.fill();
        tokio::spawn((*follower).follow(state));
        let held = tokio::spawn(Arc::clone(&on_b).serve(true));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!held.is_finished(), "a committed segment is not served");

        let (count, outcome) = writer.seal().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!held.is_finished(), "verified is not done on B either");
        storage
            .promote_segments(writer.staged(), count, "k", &outcome)
            .await
            .unwrap();
        writer.finish(Phase::Done).await;
        let served = tokio::time::timeout(std::time::Duration::from_secs(5), held)
            .await
            .expect("B is released by A's end")
            .unwrap()
            .unwrap();
        assert!(matches!(served, Served::FromStorage));
        let body =
            crate::ports::collect_byte_stream(storage.retrieve("k").await.unwrap().unwrap().stream)
                .await
                .unwrap();
        assert_eq!(body.len(), FILL_SEGMENT_BYTES + 1, "the whole artifact");
    }

    /// The newest chunk is withheld until the fill ends, and a writer dropped
    /// without an end fails its readers instead of stranding them.
    #[tokio::test]
    async fn the_last_chunk_waits_for_the_end_and_a_dropped_writer_fails() {
        let (coordinator, mem, storage) = setup();
        let mut writer = started(&coordinator, &storage).await;
        let Joined::Joined(fill) = coordinator.join_or_start("k", &storage) else {
            panic!("the second request joins")
        };
        writer.push(Bytes::from_static(b"one-")).await.unwrap();
        writer.push(Bytes::from_static(b"two")).await.unwrap();
        let Served::Stream(mut s) = fill.serve(false).await.unwrap() else {
            panic!("readable bytes stream")
        };
        assert_eq!(
            s.next().await.unwrap().unwrap(),
            Bytes::from_static(b"one-")
        );
        let pending = tokio::time::timeout(std::time::Duration::from_millis(30), s.next()).await;
        assert!(pending.is_err(), "the newest chunk is withheld");
        drop(writer); // no end: the reader must not hang
        let err = s.next().await.unwrap().expect_err("the fill failed");
        assert!(
            err.to_string().contains("stopped before it finished"),
            "{err}"
        );
        assert!(coordinator.is_idle());
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(mem.0.lock().unwrap().is_empty(), "nothing left in storage");
    }

    /// T3: a body that is an exact multiple of the segment size keeps its
    /// last — full — segment withheld until the digest is verified, for a
    /// local reader and in storage alike.
    #[tokio::test]
    async fn an_exact_multiple_of_the_segment_size_withholds_its_last_segment() {
        let (coordinator, mem, storage) = setup();
        let mut writer = started(&coordinator, &storage).await;
        let seg = |b: u8| Bytes::from(vec![b; FILL_SEGMENT_BYTES]);
        writer.push(seg(b'a')).await.unwrap();
        writer.push(seg(b'b')).await.unwrap();
        let fill = writer.fill();
        let Served::Stream(mut s) = Arc::clone(&fill).serve(false).await.unwrap() else {
            panic!("segment 0 is committed")
        };
        let mut got = 0;
        while got < FILL_SEGMENT_BYTES {
            got += s.next().await.unwrap().unwrap().len();
        }
        let pending = tokio::time::timeout(std::time::Duration::from_millis(30), s.next()).await;
        assert!(pending.is_err(), "the full last segment is withheld");
        let staged = writer.staged().to_owned();
        assert!(mem
            .0
            .lock()
            .unwrap()
            .contains_key(&segment_key(&staged, 0).unwrap()));
        assert!(
            !mem.0
                .lock()
                .unwrap()
                .contains_key(&segment_key(&staged, 1).unwrap()),
            "the last segment is not even in storage before verification"
        );
        let (count, outcome) = writer.seal().await.unwrap();
        assert_eq!((count, outcome.size), (2, 2 * FILL_SEGMENT_BYTES as u64));
        writer.finish(Phase::Done).await;
        let rest = read_all(s).await.unwrap();
        assert_eq!(rest.len(), FILL_SEGMENT_BYTES);
        assert!(rest.iter().all(|b| *b == b'b'));
    }

    /// A reader part-way through the open segment when it is committed
    /// resumes from storage at its offset, then reads the next one from memory.
    #[tokio::test]
    async fn a_reader_on_the_open_segment_resumes_from_storage_when_it_commits() {
        let (coordinator, _, storage) = setup();
        let mut writer = started(&coordinator, &storage).await;
        let half = FILL_SEGMENT_BYTES / 2;
        writer.push(Bytes::from(vec![b'a'; half])).await.unwrap();
        writer
            .push(Bytes::from(vec![b'b'; half - 1]))
            .await
            .unwrap();
        let Served::Stream(mut s) = writer.fill().serve(false).await.unwrap() else {
            panic!("one chunk is readable")
        };
        assert_eq!(s.next().await.unwrap().unwrap().len(), half);
        // Fills segment 0 and starts segment 1: segment 0 is committed.
        writer.push(Bytes::from_static(b"bcd")).await.unwrap();
        writer.push(Bytes::from_static(b"e")).await.unwrap();
        let mut got = vec![b'a'; half];
        for _ in 0..2 {
            got.extend_from_slice(&s.next().await.unwrap().unwrap());
        }
        assert_eq!(
            got.len(),
            FILL_SEGMENT_BYTES + 2,
            "segment 0 whole, then \"cd\""
        );
        writer.seal().await.unwrap();
        writer.finish(Phase::Done).await;
        got.extend(read_all(s).await.unwrap());
        let mut want = vec![b'a'; half];
        want.extend(vec![b'b'; half]);
        want.extend_from_slice(b"cde");
        assert!(got == want);
    }

    /// Promotion deletes the segments under a reader still on them: it
    /// continues from the promoted artifact at its offset.
    #[tokio::test]
    async fn a_reader_whose_segment_vanished_continues_from_the_artifact() {
        let (coordinator, _, storage) = setup();
        let mut writer = started(&coordinator, &storage).await;
        let mut body = vec![b'x'; FILL_SEGMENT_BYTES];
        body.extend_from_slice(b"tail");
        writer.push(Bytes::from(body.clone())).await.unwrap();
        let fill = writer.fill();
        let (count, outcome) = writer.seal().await.unwrap();
        let Served::Stream(mut s) = Arc::clone(&fill).serve(false).await.unwrap() else {
            panic!("a verified fill streams")
        };
        // Segment 0 read from storage; segment 1 will be gone.
        let mut got = s.next().await.unwrap().unwrap().to_vec();
        assert_eq!(got.len(), FILL_SEGMENT_BYTES);
        let staged = writer.staged().to_owned();
        storage
            .promote_segments(&staged, count, "k", &outcome)
            .await
            .unwrap();
        assert!(storage.get_segment(&staged, 1).await.unwrap().is_none());
        writer.finish(Phase::Done).await;
        got.extend(read_all(s).await.unwrap());
        assert_eq!(got, body);
        assert_eq!(
            outcome.content_hash,
            crate::services::integrity::sha256_hex(&body)
        );
    }

    /// The memory fix: a segment received in many chunks reaches storage as
    /// those chunks, not joined into a second segment-sized buffer.
    #[tokio::test]
    async fn a_segment_is_put_from_its_chunks_without_joining_them() {
        let (coordinator, mem, storage) = setup();
        let mut writer = started(&coordinator, &storage).await;
        let quarter = FILL_SEGMENT_BYTES / 4;
        for _ in 0..5 {
            writer.push(Bytes::from(vec![b'q'; quarter])).await.unwrap();
        }
        writer.seal().await.unwrap();
        assert_eq!(
            *mem.1.lock().unwrap(),
            vec![4, 1],
            "a full segment of four chunks, then the last of one"
        );
    }

    /// A quiet upstream keeps its lease: the heartbeat runs on a timer, not
    /// on chunks, and stops with the fill.
    #[tokio::test]
    async fn a_stalled_fill_keeps_its_lease_and_the_heartbeat_stops_with_it() {
        let ttl = Duration::from_millis(90);
        let leases = Arc::new(InMemoryFillLeases::with_ttl(ttl));
        let coordinator = Arc::new(FillCoordinator::new(leases.clone(), "a".into()));
        let (_, _, storage) = setup();
        let writer = started(&coordinator, &storage).await;
        tokio::time::sleep(ttl * 4).await; // no byte from upstream
        assert!(
            matches!(leases.take("k", "b").await.unwrap(), Taken::Running(_)),
            "still alive after four lease lifetimes of silence"
        );
        writer.finish(Phase::Done).await;
        assert!(
            matches!(leases.take("k", "b").await.unwrap(), Taken::Started { .. }),
            "released at the end"
        );
    }

    /// R7, T3: a follower that handed out bytes of a fill that then vanished
    /// does not finish the body from an artifact another fill promoted.
    #[tokio::test]
    async fn a_vanished_fill_ends_done_only_if_no_byte_of_it_was_read() {
        let (coordinator, _, storage) = setup();
        let Joined::Started(writer) = coordinator.join_or_start("k", &storage) else {
            panic!("the first request starts")
        };
        storage
            .store(
                "k",
                Bytes::from_static(b"another fill's"),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(writer.vanished().await, Phase::Done, "nothing read yet");
        writer.fill.progress.send_modify(|p| p.committed = 1);
        assert!(
            matches!(writer.vanished().await, Phase::Failed(_)),
            "a prefix was read: reset, never spliced"
        );
    }

    /// T6: the sweep deletes an expired fill's segments and its row, and
    /// leaves a live one alone.
    #[tokio::test]
    async fn the_sweep_deletes_an_expired_fills_segments() {
        let ttl = std::time::Duration::from_millis(30);
        let leases = InMemoryFillLeases::with_ttl(ttl).as_shared();
        let (_, mem, storage) = setup();
        let Taken::Started { fill, .. } = leases.take("k", "dead").await.unwrap() else {
            panic!("the first take starts")
        };
        let staged = fill_staging_key(fill, "k");
        storage
            .put_segment(&staged, 0, Bytes::from_static(b"orphan"))
            .await
            .unwrap();
        assert!(leases.commit("k", fill, 1).await.unwrap());
        assert_eq!(
            sweep_fills(&leases, storage.as_ref(), ttl).await,
            0,
            "still live"
        );
        assert!(!mem.0.lock().unwrap().is_empty());
        tokio::time::sleep(ttl * 2).await;
        assert_eq!(
            sweep_fills(&leases, storage.as_ref(), ttl).await,
            2,
            "segments 0..written"
        );
        assert!(mem.0.lock().unwrap().is_empty(), "the segments are gone");
        assert!(
            leases
                .expired(std::time::Duration::ZERO)
                .await
                .unwrap()
                .is_empty(),
            "and the row"
        );
    }

    /// RFC 0056 §14 q12: an expired git mirror lease is reaped, but the fill
    /// sweep touches no storage for it — its leftovers are the git sweep's.
    #[tokio::test]
    async fn the_sweep_reaps_a_git_lease_without_touching_storage() {
        let ttl = std::time::Duration::from_millis(30);
        let leases = InMemoryFillLeases::with_ttl(ttl).as_shared();
        let (_, mem, storage) = setup();
        let key = format!("{}gh/o/r", crate::ports::GIT_LEASE_PREFIX);
        let Taken::Started { fill, .. } = leases.take(&key, "dead").await.unwrap() else {
            panic!("the first take starts")
        };
        let staged = fill_staging_key(fill, &key);
        storage
            .put_segment(&staged, 0, Bytes::from_static(b"not a git segment"))
            .await
            .unwrap();
        tokio::time::sleep(ttl * 2).await;
        assert_eq!(sweep_fills(&leases, storage.as_ref(), ttl).await, 0);
        assert!(!mem.0.lock().unwrap().is_empty(), "storage untouched");
        assert!(
            leases
                .expired(std::time::Duration::ZERO)
                .await
                .unwrap()
                .is_empty(),
            "the lease row is reaped"
        );
    }

    /// A lease store that is down for commits only.
    struct CommitsDown {
        inner: InMemoryFillLeases,
        commits: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl FillLeases for CommitsDown {
        fn shared(&self) -> bool {
            self.inner.shared()
        }
        fn ttl(&self) -> Duration {
            self.inner.ttl()
        }
        async fn take(&self, key: &str, holder: &str) -> Result<Taken, CoreError> {
            self.inner.take(key, holder).await
        }
        async fn commit(&self, _: &str, _: FillId, _: u32) -> Result<bool, CoreError> {
            self.commits.fetch_add(1, Ordering::SeqCst);
            Err(CoreError::Registry("database down".into()))
        }
        async fn heartbeat(&self, key: &str, fill: FillId) -> Result<bool, CoreError> {
            self.inner.heartbeat(key, fill).await
        }
        async fn finish(&self, key: &str, fill: FillId, phase: Phase) -> Result<bool, CoreError> {
            self.inner.finish(key, fill, phase).await
        }
        async fn release(&self, key: &str, fill: FillId) -> Result<(), CoreError> {
            self.inner.release(key, fill).await
        }
        async fn reap(&self, key: &str, fill: FillId) -> Result<Option<u32>, CoreError> {
            self.inner.reap(key, fill).await
        }
        fn follow(
            &self,
            key: &str,
            fill: FillId,
        ) -> futures::stream::BoxStream<'static, Result<LeaseState, CoreError>> {
            self.inner.follow(key, fill)
        }
        async fn expired(
            &self,
            older_than: Duration,
        ) -> Result<Vec<(String, FillId, u32)>, CoreError> {
            self.inner.expired(older_than).await
        }
    }

    /// R10: a lease store that fails costs one call per heartbeat period, not
    /// one per segment, and the fill keeps going.
    #[tokio::test]
    async fn a_lease_outage_costs_one_call_per_heartbeat_period() {
        let leases = Arc::new(CommitsDown {
            inner: InMemoryFillLeases::default(),
            commits: Default::default(),
        });
        let coordinator = Arc::new(FillCoordinator::new(leases.clone(), "a".into()));
        let (_, _, storage) = setup();
        let mut writer = started(&coordinator, &storage).await;
        for &b in b"abcd" {
            writer
                .push(Bytes::from(vec![b; FILL_SEGMENT_BYTES]))
                .await
                .expect("the fill keeps going without its lease store");
        }
        assert_eq!(writer.fill().progress.borrow().committed, 3);
        assert_eq!(
            leases.commits.load(Ordering::SeqCst),
            1,
            "three commits, one lease call"
        );
        writer.finish(Phase::Done).await;
    }

    /// T4: a committed count forged past the segments that exist hands out
    /// no byte of them: the reader is reset with the fill, never served a
    /// short body that ends cleanly.
    #[tokio::test]
    async fn a_forged_committed_count_past_the_segments_resets_the_reader() {
        let (coordinator, _, storage) = setup();
        let writer = started(&coordinator, &storage).await;
        let fill = writer.fill();
        fill.progress.send_modify(|p| p.committed = 3);
        let Served::Stream(s) = Arc::clone(&fill).serve(false).await.unwrap() else {
            panic!("a committed count streams")
        };
        let reading = tokio::spawn(read_all(s));
        tokio::time::sleep(Duration::from_millis(30)).await;
        writer
            .finish(Phase::Failed(FillError::other("forged")))
            .await;
        assert!(
            reading.await.unwrap().is_err(),
            "reset, never a short clean body"
        );
    }

    /// RFC 0058 §5.3 L3: a ranged join reads exactly bytes `from..` of the
    /// body, starting in a committed segment, on a segment boundary, inside
    /// the open segment (mid-chunk and on a chunk boundary), and ahead of it.
    #[tokio::test]
    async fn a_ranged_join_yields_exactly_the_bytes_from_its_offset() {
        let (coordinator, _, storage) = setup();
        let mut writer = started(&coordinator, &storage).await;
        let seg = FILL_SEGMENT_BYTES;
        let body: Vec<u8> = (0..seg + 400).map(|i| (i % 251) as u8).collect();
        let fill = writer.fill();
        let reader = |from: usize| {
            let fill = Arc::clone(&fill);
            tokio::spawn(async move {
                let Served::Stream(s) = fill.serve_from(false, from as u64).await.unwrap() else {
                    panic!("a running fill streams")
                };
                read_all(s).await.unwrap()
            })
        };
        for half in body[..seg].chunks(seg / 2) {
            writer.push(Bytes::copy_from_slice(half)).await.unwrap();
        }
        // Ahead of the open segment: it must not read segment 0's chunks.
        let ahead = reader(seg + 150);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        for part in body[seg..].chunks(100) {
            writer.push(Bytes::copy_from_slice(part)).await.unwrap();
        }
        assert_eq!(fill.progress.borrow().committed, 1);
        assert_eq!(fill.received(), body.len() as u64);
        let mut offsets = vec![seg + 150];
        let mut readers = vec![ahead];
        for from in [10, seg, seg + 150, seg + 100, seg + 399] {
            offsets.push(from);
            readers.push(reader(from));
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let (count, outcome) = writer.seal().await.unwrap();
        storage
            .promote_segments(writer.staged(), count, "k", &outcome)
            .await
            .unwrap();
        writer.finish(Phase::Done).await;
        for (from, reader) in offsets.iter().zip(readers) {
            let got = reader.await.unwrap();
            assert!(got == body[*from..], "from {from}: {} bytes", got.len());
        }
    }
}
