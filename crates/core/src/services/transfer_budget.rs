//! The process-wide transfer budget (RFC 0058 §5.3 L5): every 8 MiB a
//! `huggingface` transfer holds in memory takes one permit, so the number of
//! large transfers running at once is bounded by the pod's memory limit and an
//! overload is a refusal the client retries rather than an OOM kill that drops
//! every in-flight fill.
//!
//! Built once per process, before the actix factory (which runs per worker),
//! and shared by `Arc`. A permit is an RAII guard: its `Drop` returns it on
//! every way out, a panic included.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

use crate::error::CoreError;
use crate::ports::FILL_SEGMENT_BYTES;

const MIB: u64 = 1024 * 1024;

/// What one permit stands for: one fill segment in memory.
pub const PERMIT_BYTES: u64 = FILL_SEGMENT_BYTES as u64;
/// The process's idle footprint, never lent out: the soak measures
/// 258–300 MiB idle (RFC 0058 §14 q51).
pub const BASELINE_BYTES: u64 = 320 * MIB;
/// The limit assumed when neither the cgroup nor `[server]
/// memory_limit_bytes` gives one (`server.memory-limit-unknown`).
pub const UNKNOWN_LIMIT_BYTES: u64 = 1024 * MIB;
/// Under this many permits a `huggingface` registry is a validation error.
pub const MIN_PERMITS: u32 = 4;
/// Requests queued for a permit at once; the next one is refused at once.
pub const MAX_WAITERS: usize = 64;
/// A quarter of the queue per identity, as of the permits: one identity
/// cannot fill the queue and refuse everyone else at once.
pub const MAX_WAITERS_PER_IDENTITY: usize = MAX_WAITERS / 4;
/// How long a request waits for a permit before it is refused, per class.
/// A download answers its `429` within `huggingface_hub`'s 10 s read timeout,
/// or the client reads a timeout and not the refusal it would retry.
pub const DOWNLOAD_WAIT: Duration = Duration::from_secs(8);
/// Long enough for a lone high-performance `hf_xet` to be queued, not
/// refused, behind its own ranges (RFC 0058 §16.1, case 26).
pub const XET_WAIT: Duration = Duration::from_secs(30);
pub const UPLOAD_WAIT: Duration = Duration::from_secs(30);
/// A permit-holding transfer that has not moved [`PERMIT_BYTES`] within this
/// is cut and returns its permit.
pub const SLOW_PEER: Duration = Duration::from_secs(120);
/// The `code` of a refusal, which the web layer answers with a jittered
/// `Retry-After`.
pub const REFUSAL_CODE: &str = "transfer-budget";

/// The permits a process with memory limit `limit` (`None`: unknown, 1 GiB
/// assumed) and `git_budget` (RFC 0056's, when a registry serves git) gets:
/// `min(limit − 320 MiB − git_budget, 40 % of limit) / 8 MiB`.
pub fn permits_for(limit: Option<u64>, git_budget: Option<u64>) -> u32 {
    let limit = limit.unwrap_or(UNKNOWN_LIMIT_BYTES);
    let left = limit
        .saturating_sub(BASELINE_BYTES)
        .saturating_sub(git_budget.unwrap_or(0));
    let bytes = left.min(limit / 5 * 2);
    u32::try_from(bytes / PERMIT_BYTES).unwrap_or(u32::MAX)
}

/// The memory limit under which [`permits_for`] gives [`MIN_PERMITS`], for
/// the validation message.
pub fn minimum_limit(git_budget: Option<u64>) -> u64 {
    let need = u64::from(MIN_PERMITS) * PERMIT_BYTES;
    // 40 % of the limit binds below 800 MiB + git, the subtraction above it.
    (BASELINE_BYTES + git_budget.unwrap_or(0) + need).max(need.div_ceil(2) * 5)
}

/// A `Retry-After` for a refusal, jittered between 2 and 10 s so the clients
/// it refused do not come back as one burst.
pub fn retry_after_secs() -> u64 {
    2 + (uuid::Uuid::new_v4().as_u128() % 9) as u64
}

/// What a permit is held for: each class has its own refusal counter, and
/// uploads their own cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TransferClass {
    Download,
    Xet,
    Upload,
}

impl TransferClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Xet => "xet",
            Self::Upload => "upload",
        }
    }

    /// How long a request of this class waits for a permit.
    pub fn wait(self) -> Duration {
        match self {
            Self::Download => DOWNLOAD_WAIT,
            Self::Xet => XET_WAIT,
            Self::Upload => UPLOAD_WAIT,
        }
    }
}

#[derive(Default)]
struct State {
    held: u32,
    uploads: u32,
    waiting: usize,
    by_identity: HashMap<String, u32>,
    /// Who waits, by (identity, class), for fair admission.
    queued: HashMap<(String, TransferClass), u32>,
}

/// The budget: a counter of permits under one lock and a bounded queue. The
/// total is the hard cap; the per-identity and per-upload shares are
/// work-conserving: a request over one takes a free permit only while no
/// waiter within both of its own shares is queued.
pub struct TransferBudget {
    total: u32,
    state: Mutex<State>,
    freed: Notify,
}

impl TransferBudget {
    pub fn new(total: u32) -> Arc<Self> {
        Arc::new(Self {
            total,
            state: Mutex::default(),
            freed: Notify::new(),
        })
    }

    pub fn total(&self) -> u32 {
        self.total
    }

    /// Permits held right now.
    pub fn held(&self) -> u32 {
        self.lock().held
    }

    /// Requests queued for a permit right now.
    pub fn waiting(&self) -> usize {
        self.lock().waiting
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn per_identity(&self) -> u32 {
        (self.total / 4).max(1)
    }

    fn per_upload(&self) -> u32 {
        (self.total / 2).max(1)
    }

    fn gauges(&self, s: &State) {
        metrics::gauge!("batlehub_transfer_budget_permits", "state" => "held")
            .set(f64::from(s.held));
        metrics::gauge!("batlehub_transfer_budget_permits", "state" => "waiting")
            .set(s.waiting as f64);
    }

    /// Within both its shares: the identity's quarter and, for an upload,
    /// the uploads' half.
    fn within_shares(&self, s: &State, class: TransferClass, identity: &str) -> bool {
        s.by_identity.get(identity).copied().unwrap_or(0) < self.per_identity()
            && (class != TransferClass::Upload || s.uploads < self.per_upload())
    }

    fn try_take(&self, s: &mut State, class: TransferClass, identity: &str) -> bool {
        // A waiter over its shares never blocks anyone, itself included.
        let free = s.held < self.total
            && (self.within_shares(s, class, identity)
                || !s
                    .queued
                    .keys()
                    .any(|(who, c)| self.within_shares(s, *c, who)));
        if free {
            s.held += 1;
            s.uploads += u32::from(class == TransferClass::Upload);
            *s.by_identity.entry(identity.to_owned()).or_default() += 1;
        }
        free
    }

    fn refuse(&self, class: TransferClass, why: &str) -> CoreError {
        metrics::counter!("batlehub_transfer_budget_refusals_total", "class" => class.as_str())
            .increment(1);
        CoreError::TransferBusy(format!(
            "this instance's transfer budget is saturated ({why}); retry shortly"
        ))
    }

    /// One permit for `identity`, waiting at most its class's
    /// [`TransferClass::wait`]; refused
    /// with [`CoreError::TransferBusy`] when the wait runs out or
    /// [`MAX_WAITERS`] already wait.
    pub async fn acquire(
        self: &Arc<Self>,
        class: TransferClass,
        identity: &str,
    ) -> Result<TransferPermit, CoreError> {
        let deadline = tokio::time::Instant::now() + class.wait();
        {
            let mut s = self.lock();
            if self.try_take(&mut s, class, identity) {
                self.gauges(&s);
                return Ok(self.permit(class, identity));
            }
            if s.waiting >= MAX_WAITERS {
                return Err(self.refuse(class, "too many requests already wait"));
            }
            let own: u32 = s
                .queued
                .iter()
                .filter(|((who, _), _)| who == identity)
                .map(|(_, n)| *n)
                .sum();
            if own as usize >= MAX_WAITERS_PER_IDENTITY {
                return Err(self.refuse(class, "this identity already has a quarter of the queue"));
            }
            s.waiting += 1;
            *s.queued.entry((identity.to_owned(), class)).or_default() += 1;
            self.gauges(&s);
        }
        // Leaves the queue on every way out, a dropped future included.
        let _queued = Queued {
            budget: self,
            key: (identity.to_owned(), class),
        };
        let wait_start = tokio::time::Instant::now();
        let taken = loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            // Registered before the check, so a permit returned in between
            // still wakes this waiter.
            freed.as_mut().enable();
            if self.try_take(&mut self.lock(), class, identity) {
                break true;
            }
            if tokio::time::timeout_at(deadline, freed).await.is_err() {
                break self.try_take(&mut self.lock(), class, identity);
            }
        };
        metrics::histogram!("batlehub_transfer_budget_wait_seconds", "class" => class.as_str())
            .record(wait_start.elapsed().as_secs_f64());
        match taken {
            true => Ok(self.permit(class, identity)),
            false => Err(self.refuse(
                class,
                &format!("no permit freed within {} s", class.wait().as_secs()),
            )),
        }
    }

    fn permit(self: &Arc<Self>, class: TransferClass, identity: &str) -> TransferPermit {
        TransferPermit {
            budget: Arc::clone(self),
            class,
            identity: identity.to_owned(),
        }
    }
}

/// A place in the queue; leaving it wakes the others, whose admission may
/// have waited on it.
struct Queued<'a> {
    budget: &'a TransferBudget,
    key: (String, TransferClass),
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        let mut s = self.budget.lock();
        s.waiting = s.waiting.saturating_sub(1);
        if let Some(n) = s.queued.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                s.queued.remove(&self.key);
            }
        }
        self.budget.gauges(&s);
        drop(s);
        self.budget.freed.notify_waiters();
    }
}

/// One held permit; returned when dropped.
pub struct TransferPermit {
    budget: Arc<TransferBudget>,
    class: TransferClass,
    identity: String,
}

impl Drop for TransferPermit {
    fn drop(&mut self) {
        let mut s = self.budget.lock();
        s.held = s.held.saturating_sub(1);
        if self.class == TransferClass::Upload {
            s.uploads = s.uploads.saturating_sub(1);
        }
        if let Some(n) = s.by_identity.get_mut(&self.identity) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                s.by_identity.remove(&self.identity);
            }
        }
        self.budget.gauges(&s);
        drop(s);
        self.budget.freed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizing_follows_the_formula() {
        // 1 GiB, no git: min(704 MiB, 409.6 MiB) / 8 MiB.
        assert_eq!(permits_for(Some(1024 * MIB), None), 51);
        // Unknown limit assumes 1 GiB.
        assert_eq!(permits_for(None, None), 51);
        // 512 MiB with git's 256 MiB: nothing left.
        assert_eq!(permits_for(Some(512 * MIB), Some(256 * MIB)), 0);
        // 8 GiB: 40 % binds.
        assert_eq!(permits_for(Some(8192 * MIB), Some(256 * MIB)), 409);
        // The minimum limit gives the minimum.
        for git in [None, Some(256 * MIB)] {
            let min = minimum_limit(git);
            assert!(permits_for(Some(min), git) >= MIN_PERMITS);
            assert!(permits_for(Some(min - MIB), git) < MIN_PERMITS);
        }
    }

    #[test]
    fn retry_after_is_between_2_and_10() {
        for _ in 0..200 {
            assert!((2..=10).contains(&retry_after_secs()));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_gets_a_freed_permit_and_is_otherwise_refused_after_the_wait() {
        let budget = TransferBudget::new(1);
        let held = budget.acquire(TransferClass::Download, "a").await.unwrap();
        let start = tokio::time::Instant::now();
        let refused = budget.acquire(TransferClass::Download, "b").await;
        assert!(matches!(refused, Err(CoreError::TransferBusy(_))));
        // Under `huggingface_hub`'s 10 s read timeout, so the client reads
        // the 429 it retries; Xet and uploads wait longer.
        assert_eq!(start.elapsed(), DOWNLOAD_WAIT);
        assert!(DOWNLOAD_WAIT < Duration::from_secs(10));
        for class in [TransferClass::Xet, TransferClass::Upload] {
            let start = tokio::time::Instant::now();
            assert!(budget.acquire(class, "b").await.is_err());
            assert_eq!(start.elapsed(), Duration::from_secs(30));
        }

        let b = Arc::clone(&budget);
        let waiter =
            tokio::spawn(async move { b.acquire(TransferClass::Download, "b").await.is_ok() });
        tokio::time::sleep(DOWNLOAD_WAIT - Duration::from_secs(1)).await;
        drop(held);
        assert!(waiter.await.unwrap(), "the freed permit went to the waiter");
        assert_eq!(budget.held(), 0);
    }

    fn wait_for(
        budget: &Arc<TransferBudget>,
        class: TransferClass,
        who: &str,
    ) -> tokio::task::JoinHandle<Result<TransferPermit, CoreError>> {
        let (b, who) = (Arc::clone(budget), who.to_owned());
        tokio::spawn(async move { b.acquire(class, &who).await })
    }

    async fn until(budget: &TransferBudget, f: impl Fn(&State) -> bool) {
        while !f(&budget.lock()) {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lone_identity_takes_every_permit() {
        let budget = TransferBudget::new(8);
        let start = tokio::time::Instant::now();
        let mut mine = Vec::new();
        for _ in 0..8 {
            mine.push(budget.acquire(TransferClass::Xet, "a").await.unwrap());
        }
        assert_eq!(start.elapsed(), Duration::ZERO, "none of them waited");
        assert!(budget.acquire(TransferClass::Xet, "a").await.is_err());

        // Uploads too: their half binds only under contention.
        let budget = TransferBudget::new(8);
        let ups: Vec<_> = futures::future::join_all(
            (0..8).map(|i| budget.acquire(TransferClass::Upload, if i < 4 { "u1" } else { "u2" })),
        )
        .await;
        assert!(ups.iter().all(Result::is_ok));
    }

    #[tokio::test(start_paused = true)]
    async fn under_contention_each_identity_gets_its_share_before_the_one_over_it() {
        // Share: a quarter of 8 is 2.
        let budget = TransferBudget::new(8);
        let mut a_held = Vec::new();
        for _ in 0..8 {
            a_held.push(budget.acquire(TransferClass::Download, "a").await.unwrap());
        }
        let a_wait: Vec<_> = (0..3)
            .map(|_| wait_for(&budget, TransferClass::Download, "a"))
            .collect();
        until(&budget, |s| s.waiting == 3).await;
        let b_wait: Vec<_> = (0..2)
            .map(|_| wait_for(&budget, TransferClass::Download, "b"))
            .collect();
        until(&budget, |s| s.waiting == 5).await;

        // `a` is over its share and `b` under it: both freed permits go to `b`.
        for n in 1..=2 {
            a_held.pop();
            until(&budget, |s| s.by_identity.get("b") == Some(&n)).await;
            assert_eq!(budget.lock().by_identity.get("a"), Some(&(8 - n)));
        }
        let mut b_held = Vec::new();
        for w in b_wait {
            b_held.push(w.await.unwrap().unwrap());
        }
        // `b` at its share, nobody under it waits: `a` is served again.
        a_held.pop();
        until(&budget, |s| s.by_identity.get("a") == Some(&6)).await;
        assert_eq!(budget.held(), 8);
        assert_eq!(budget.lock().waiting, 2);
        drop(a_held);
        for w in a_wait {
            assert!(w.await.unwrap().is_ok());
        }

        // The uploads' half the same way: past it, a download waiter goes
        // first.
        let budget = TransferBudget::new(8);
        let mut ups = Vec::new();
        for i in 0..8 {
            ups.push(
                budget
                    .acquire(TransferClass::Upload, &format!("u{i}"))
                    .await
                    .unwrap(),
            );
        }
        let up = wait_for(&budget, TransferClass::Upload, "u8");
        until(&budget, |s| s.waiting == 1).await;
        let down = wait_for(&budget, TransferClass::Download, "d");
        until(&budget, |s| s.waiting == 2).await;
        ups.pop();
        assert!(down.await.unwrap().is_ok());
        assert!(!up.is_finished(), "the upload over the half waits");
        ups.pop();
        assert!(up.await.unwrap().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_waiter_frees_its_queue_slot() {
        let budget = TransferBudget::new(1);
        let _held = budget.acquire(TransferClass::Download, "a").await.unwrap();
        let gone = wait_for(&budget, TransferClass::Xet, "b");
        until(&budget, |s| s.waiting == 1).await;
        gone.abort();
        let _ = gone.await;
        let s = budget.lock();
        assert_eq!(s.waiting, 0);
        assert!(s.queued.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_queue_is_bounded() {
        let budget = TransferBudget::new(1);
        let _held = budget.acquire(TransferClass::Download, "a").await.unwrap();
        let waiters: Vec<_> = (0..MAX_WAITERS)
            .map(|i| {
                let b = Arc::clone(&budget);
                tokio::spawn(async move { b.acquire(TransferClass::Xet, &format!("w{i}")).await })
            })
            .collect();
        tokio::task::yield_now().await;
        while budget.lock().waiting < MAX_WAITERS {
            tokio::task::yield_now().await;
        }
        let start = tokio::time::Instant::now();
        assert!(budget.acquire(TransferClass::Xet, "late").await.is_err());
        assert_eq!(start.elapsed(), Duration::ZERO, "refused without waiting");
        for w in waiters {
            assert!(w.await.unwrap().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_identity_takes_a_quarter_of_the_queue_and_leaves_room_for_others() {
        let budget = TransferBudget::new(1);
        let _held = budget.acquire(TransferClass::Download, "a").await.unwrap();
        let waiters: Vec<_> = (0..MAX_WAITERS_PER_IDENTITY)
            .map(|_| wait_for(&budget, TransferClass::Download, "greedy"))
            .collect();
        until(&budget, |s| s.waiting == MAX_WAITERS_PER_IDENTITY).await;
        let start = tokio::time::Instant::now();
        assert!(budget
            .acquire(TransferClass::Download, "greedy")
            .await
            .is_err());
        assert_eq!(start.elapsed(), Duration::ZERO, "refused without waiting");
        let other = wait_for(&budget, TransferClass::Download, "other");
        until(&budget, |s| s.waiting == MAX_WAITERS_PER_IDENTITY + 1).await;
        drop(waiters);
        other.abort();
    }

    #[tokio::test]
    async fn a_panicking_holder_returns_its_permit() {
        let budget = TransferBudget::new(2);
        let permit = budget.acquire(TransferClass::Download, "a").await.unwrap();
        let task = tokio::spawn(async move {
            let _permit = permit;
            panic!("the fill panicked");
        });
        assert!(task.await.is_err());
        assert_eq!(budget.held(), 0);
    }
}
