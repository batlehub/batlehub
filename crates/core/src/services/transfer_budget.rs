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
/// How long a request waits for a permit before it is refused.
pub const ACQUIRE_WAIT: Duration = Duration::from_secs(5);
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

#[derive(Default)]
struct State {
    held: u32,
    uploads: u32,
    waiting: usize,
    by_identity: HashMap<String, u32>,
}

/// The budget: a counter of permits under one lock, with a per-identity and
/// a per-upload share and a bounded queue.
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

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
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

    fn try_take(&self, s: &mut State, class: TransferClass, identity: &str) -> bool {
        let mine = s.by_identity.get(identity).copied().unwrap_or(0);
        let free = s.held < self.total
            && mine < self.per_identity()
            && (class != TransferClass::Upload || s.uploads < self.per_upload());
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

    /// One permit for `identity`, waiting at most [`ACQUIRE_WAIT`]; refused
    /// with [`CoreError::TransferBusy`] when the wait runs out or
    /// [`MAX_WAITERS`] already wait.
    pub async fn acquire(
        self: &Arc<Self>,
        class: TransferClass,
        identity: &str,
    ) -> Result<TransferPermit, CoreError> {
        let deadline = tokio::time::Instant::now() + ACQUIRE_WAIT;
        {
            let mut s = self.lock();
            if self.try_take(&mut s, class, identity) {
                self.gauges(&s);
                return Ok(self.permit(class, identity));
            }
            if s.waiting >= MAX_WAITERS {
                return Err(self.refuse(class, "too many requests already wait"));
            }
            s.waiting += 1;
            self.gauges(&s);
        }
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
        let mut s = self.lock();
        s.waiting -= 1;
        self.gauges(&s);
        drop(s);
        match taken {
            true => Ok(self.permit(class, identity)),
            false => Err(self.refuse(class, "no permit freed within 5 s")),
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
    async fn a_waiter_gets_a_freed_permit_and_is_otherwise_refused_after_5_s() {
        let budget = TransferBudget::new(1);
        let held = budget.acquire(TransferClass::Download, "a").await.unwrap();
        let start = tokio::time::Instant::now();
        let refused = budget.acquire(TransferClass::Download, "b").await;
        assert!(matches!(refused, Err(CoreError::TransferBusy(_))));
        assert_eq!(start.elapsed(), ACQUIRE_WAIT);

        let b = Arc::clone(&budget);
        let waiter =
            tokio::spawn(async move { b.acquire(TransferClass::Download, "b").await.is_ok() });
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(held);
        assert!(waiter.await.unwrap(), "the freed permit went to the waiter");
        assert_eq!(budget.held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn one_identity_holds_at_most_a_quarter_and_uploads_half() {
        let budget = TransferBudget::new(8);
        let mine: Vec<_> =
            futures::future::join_all((0..2).map(|_| budget.acquire(TransferClass::Download, "a")))
                .await;
        assert!(mine.iter().all(Result::is_ok));
        assert!(budget.acquire(TransferClass::Download, "a").await.is_err());
        assert!(budget.acquire(TransferClass::Download, "b").await.is_ok());

        let budget = TransferBudget::new(8);
        let mut ups = Vec::new();
        for who in ["u1", "u1", "u2", "u2"] {
            ups.push(budget.acquire(TransferClass::Upload, who).await.unwrap());
        }
        assert!(budget.acquire(TransferClass::Upload, "u3").await.is_err());
        assert!(budget.acquire(TransferClass::Download, "u3").await.is_ok());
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
