//! The process-wide limits every git path shares (RFC 0056 §6.6, §14 q9,
//! q21): the byte budget on packs held in memory, the gate on concurrent pack
//! generations with its bounded queue, and the cap on concurrent refreshes.
//!
//! Built once by the server and handed to every [`GixMirror`](super::GixMirror),
//! never rebuilt by a reload: a rebuilt budget would let in-flight fetches
//! keep the old permits while new ones take fresh ones.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use batlehub_core::ports::GitMirrorError;

/// The per-object inflation cap (§14 q10, q21): no single decoded object or
/// delta buffer may grow past it, and every resolving thread is charged it.
pub const OBJECT_CAP_BYTES: u64 = 16 * 1024 * 1024;

/// What one object costs in bookkeeping (counts, seen-sets), charged from the
/// index header before a pack is opened (§14 q25).
pub const PER_OBJECT_BYTES: u64 = 128;

/// More objects than this and a repository is too large (§14 q25).
pub const MAX_OBJECTS: u64 = 2_000_000;

/// Concurrent refreshes per process (§14 q21), outside the generation gate.
pub const REFRESH_SLOTS: usize = 2;

/// Requests waiting for a generation slot beyond which `Busy` answers (§6.6).
pub const GENERATION_QUEUE: usize = 32;

/// The process's git limits, shared by every mirror.
pub struct GitLimits {
    budget: Arc<ByteBudget>,
    generation: Arc<Semaphore>,
    waiting: AtomicUsize,
    refreshes: Arc<Semaphore>,
}

impl GitLimits {
    /// `memory_budget_bytes` from `[server.git]`; `min(4, cpus)` generation
    /// slots.
    pub fn new(memory_budget_bytes: u64) -> Arc<Self> {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        Self::with_slots(memory_budget_bytes, cpus.min(4))
    }

    /// [`Self::new`] with an explicit number of generation slots.
    pub fn with_slots(memory_budget_bytes: u64, generation_slots: usize) -> Arc<Self> {
        Arc::new(Self {
            budget: Arc::new(ByteBudget {
                capacity: memory_budget_bytes,
                used: AtomicU64::new(0),
            }),
            generation: Arc::new(Semaphore::new(generation_slots.max(1))),
            waiting: AtomicUsize::new(0),
            refreshes: Arc::new(Semaphore::new(REFRESH_SLOTS)),
        })
    }

    /// Charge `bytes` to the budget. `TooLarge` when the whole budget could
    /// never hold them, `Busy` when it cannot now. Released when the permit
    /// drops.
    pub fn charge(&self, bytes: u64) -> Result<BudgetPermit, GitMirrorError> {
        let mut permit = BudgetPermit {
            budget: Arc::clone(&self.budget),
            bytes: 0,
        };
        permit.grow(bytes)?;
        Ok(permit)
    }

    /// Bytes charged right now, every path together.
    pub fn in_use(&self) -> u64 {
        self.budget.used.load(Ordering::Acquire)
    }

    /// Wait for a pack generation slot; `Busy` when [`GENERATION_QUEUE`]
    /// requests already wait.
    pub async fn generation_slot(&self) -> Result<OwnedSemaphorePermit, GitMirrorError> {
        if let Ok(p) = Arc::clone(&self.generation).try_acquire_owned() {
            return Ok(p);
        }
        let queued = self.waiting.fetch_add(1, Ordering::AcqRel);
        let _leave = Leave(&self.waiting);
        if queued >= GENERATION_QUEUE {
            return Err(GitMirrorError::Busy);
        }
        metrics::gauge!("batlehub_git_pack_queue_depth").set(queued.saturating_add(1) as f64);
        Arc::clone(&self.generation)
            .acquire_owned()
            .await
            .map_err(|_| GitMirrorError::Busy)
    }

    /// Wait for one of the [`REFRESH_SLOTS`].
    pub async fn refresh_slot(&self) -> Result<OwnedSemaphorePermit, GitMirrorError> {
        Arc::clone(&self.refreshes)
            .acquire_owned()
            .await
            .map_err(|_| GitMirrorError::Busy)
    }
}

struct Leave<'a>(&'a AtomicUsize);

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        let left = self.0.fetch_sub(1, Ordering::AcqRel).saturating_sub(1);
        metrics::gauge!("batlehub_git_pack_queue_depth").set(left as f64);
    }
}

struct ByteBudget {
    capacity: u64,
    used: AtomicU64,
}

/// Bytes held against the budget; given back on drop.
pub struct BudgetPermit {
    budget: Arc<ByteBudget>,
    bytes: u64,
}

impl BudgetPermit {
    /// Charge `bytes` more, under the same rules as [`GitLimits::charge`].
    /// A failed grow charges nothing.
    pub fn grow(&mut self, bytes: u64) -> Result<(), GitMirrorError> {
        let wanted = self
            .bytes
            .checked_add(bytes)
            .ok_or(GitMirrorError::TooLarge)?;
        if wanted > self.budget.capacity {
            return Err(GitMirrorError::TooLarge);
        }
        let mut used = self.budget.used.load(Ordering::Acquire);
        loop {
            let next = used
                .checked_add(bytes)
                .filter(|n| *n <= self.budget.capacity)
                .ok_or(GitMirrorError::Busy)?;
            match self.budget.used.compare_exchange_weak(
                used,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(now) => used = now,
            }
        }
        self.bytes = wanted;
        gauge(&self.budget);
        Ok(())
    }

    /// What this permit holds.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for BudgetPermit {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
        gauge(&self.budget);
    }
}

fn gauge(budget: &ByteBudget) {
    metrics::gauge!("batlehub_git_budget_bytes_in_use")
        .set(budget.used.load(Ordering::Acquire) as f64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhaustion_is_busy_and_a_drop_gives_the_bytes_back() {
        let limits = GitLimits::with_slots(100, 1);
        let a = limits.charge(60).unwrap();
        assert_eq!(limits.charge(50).err(), Some(GitMirrorError::Busy));
        let mut b = limits.charge(40).unwrap();
        assert_eq!(b.grow(1), Err(GitMirrorError::Busy));
        assert_eq!(b.bytes(), 40, "a failed grow charges nothing");
        assert_eq!(limits.in_use(), 100);
        drop(a);
        assert_eq!(limits.in_use(), 40);
        b.grow(60).unwrap();
        drop(b);
        assert_eq!(limits.in_use(), 0);
    }

    #[test]
    fn more_than_the_whole_budget_is_too_large() {
        let limits = GitLimits::with_slots(100, 1);
        assert_eq!(limits.charge(101).err(), Some(GitMirrorError::TooLarge));
        assert_eq!(
            limits.charge(u64::MAX).err(),
            Some(GitMirrorError::TooLarge)
        );
        let mut p = limits.charge(1).unwrap();
        assert_eq!(p.grow(u64::MAX), Err(GitMirrorError::TooLarge));
        assert_eq!(limits.in_use(), 1);
    }

    #[tokio::test]
    async fn the_generation_queue_is_bounded() {
        let limits = GitLimits::with_slots(1, 1);
        let held = limits.generation_slot().await.unwrap();
        let mut waiters = Vec::new();
        for _ in 0..GENERATION_QUEUE {
            let l = Arc::clone(&limits);
            waiters.push(tokio::spawn(
                async move { l.generation_slot().await.map(drop) },
            ));
        }
        while limits.waiting.load(Ordering::Acquire) < GENERATION_QUEUE {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            limits.generation_slot().await.err(),
            Some(GitMirrorError::Busy)
        );
        drop(held);
        for w in waiters {
            assert!(w.await.unwrap().is_ok());
        }
    }
}
