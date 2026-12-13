//! The refresh tasks of RFC 0056 §4.2 *Freshness* and §14 q19: a refresh runs
//! as a background task a request only waits on, so a client that goes away
//! never cancels it; one task per repository per process, and the mirror's
//! lease keeps it to one per estate.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::entities::{GitRepo, GitSnapshot};
use crate::ports::{GitMirror, GitMirrorError, GitRefreshOutcome, GitRefreshPolicy};

type Outcome = Option<Result<GitRefreshOutcome, GitMirrorError>>;

/// How long a request holding a snapshot waits for a refresh before it
/// answers from that snapshot, marked stale.
pub const HELD_WAIT: Duration = Duration::from_secs(10);

/// How long a first clone waits for the mirror before `ERR … being fetched`.
pub const COLD_WAIT: Duration = Duration::from_secs(120);

/// The running refreshes of this process, shared across reloads.
pub struct GitRefreshes {
    running: Arc<Mutex<HashMap<GitRepo, watch::Receiver<Outcome>>>>,
    /// The generation of each repository whose tag commits this process last
    /// wrote to the ref table.
    recorded: Mutex<HashMap<GitRepo, u64>>,
    held_wait: Duration,
    cold_wait: Duration,
}

impl Default for GitRefreshes {
    fn default() -> Self {
        Self::with_waits(HELD_WAIT, COLD_WAIT)
    }
}

/// What a wait ended with.
#[derive(Debug)]
pub(super) enum Waited {
    Snapshot(GitSnapshot),
    Failed(GitMirrorError),
    TimedOut,
}

impl GitRefreshes {
    /// Other bounds than [`HELD_WAIT`] and [`COLD_WAIT`] (tests).
    pub fn with_waits(held_wait: Duration, cold_wait: Duration) -> Self {
        Self {
            running: Arc::default(),
            recorded: Mutex::default(),
            held_wait,
            cold_wait,
        }
    }

    /// Whether this caller is the one to record `generation` of `repo`: true
    /// once per generation per process, until [`Self::unclaim`].
    pub(super) fn claim_record(&self, repo: &GitRepo, generation: u64) -> bool {
        let mut recorded = self
            .recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recorded.insert(repo.clone(), generation) != Some(generation)
    }

    /// A record that failed: the next request tries again.
    pub(super) fn unclaim(&self, repo: &GitRepo, generation: u64) {
        let mut recorded = self
            .recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recorded.get(repo) == Some(&generation) {
            recorded.remove(repo);
        }
    }

    pub(super) fn bound(&self, held: bool) -> Duration {
        if held {
            self.held_wait
        } else {
            self.cold_wait
        }
    }

    /// Join the repository's running refresh, or start one.
    fn join(
        &self,
        mirror: &Arc<dyn GitMirror>,
        repo: &GitRepo,
        policy: &GitRefreshPolicy,
    ) -> watch::Receiver<Outcome> {
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rx) = running.get(repo) {
            return rx.clone();
        }
        let (tx, rx) = watch::channel(None);
        running.insert(repo.clone(), rx.clone());
        drop(running);
        let (mirror, repo, policy) = (Arc::clone(mirror), repo.clone(), policy.clone());
        let running = Arc::clone(&self.running);
        tokio::spawn(async move {
            let outcome = mirror.refresh(&repo, &policy).await;
            // Nobody waiting is not a failure: the task ran for the next one.
            let _ = tx.send(Some(outcome));
            running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&repo);
        });
        rx
    }

    /// Wait at most `bound` for a snapshot fetched after `since` (any, when
    /// `None`). A refresh another replica holds is followed by re-reading the
    /// head; once its lease expires the next start here takes it over (q19).
    pub(super) async fn wait(
        &self,
        mirror: &Arc<dyn GitMirror>,
        repo: &GitRepo,
        policy: &GitRefreshPolicy,
        bound: Duration,
        since: Option<DateTime<Utc>>,
    ) -> Waited {
        let deadline = Instant::now() + bound;
        let poll = (bound / 4).min(Duration::from_secs(1));
        loop {
            let mut rx = self.join(mirror, repo, policy);
            let outcome =
                match tokio::time::timeout_at(deadline, rx.wait_for(Option::is_some)).await {
                    Err(_) => return Waited::TimedOut,
                    // The task ended without answering: it panicked.
                    Ok(Err(_)) => return Waited::Failed(GitMirrorError::Upstream),
                    Ok(Ok(outcome)) => outcome.clone(),
                };
            match outcome {
                Some(Ok(GitRefreshOutcome::Updated(s) | GitRefreshOutcome::Unchanged(s))) => {
                    return Waited::Snapshot(s)
                }
                Some(Err(GitMirrorError::RefreshRunning)) => {
                    if tokio::time::timeout_at(deadline, tokio::time::sleep(poll))
                        .await
                        .is_err()
                    {
                        return Waited::TimedOut;
                    }
                    if let Ok(Some(s)) = mirror.snapshot(repo).await {
                        if since.is_none_or(|t| s.fetched_at > t) {
                            return Waited::Snapshot(s);
                        }
                    }
                }
                Some(Err(e)) => return Waited::Failed(e),
                None => return Waited::Failed(GitMirrorError::Upstream),
            }
        }
    }
}
