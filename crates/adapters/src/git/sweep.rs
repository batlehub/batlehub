//! The git sweep (RFC 0056 §5.4, §14 q12): what no generation still needs
//! leaves storage. Run by one replica at a time, elected through
//! [`GIT_SWEEP_LEADER_KEY`] as the fill sweep is through its own key.
//!
//! Kept, for every repository: the head's snapshot and its `previous`'s,
//! every generation superseded less than `grace` ago, the packs any of those
//! list, and every key recorded as being published under a live lease or
//! less than `grace` ago — the head's packs are never deleted, however old.
//! Deleted: the rest of the repository's keys, among them the snapshots a
//! refresh wrote and then lost the head to (orphans, which have no generation
//! row). A repository dropped from `[git] repos` is deleted whole once
//! nothing has touched it for its `removed_grace_days`.
//!
//! The order is what makes it safe: a refresh records a key as publishing
//! before it writes it, and moves the head (recording the generation) before
//! it forgets the publishing rows; the sweep lists storage first and reads
//! the rows after, so every key it lists is covered by a row it then reads.

use std::collections::HashSet;
use std::time::Duration;

use batlehub_core::entities::{GitRepo, RegistryKind};
use batlehub_core::ports::StorageBackend;

use super::head::PgGitHeads;
use super::layout::{repo_prefix, snapshot_key};
use super::mirror::MAX_PACKS;
use super::snapshot;

/// The advisory lock that elects the one replica running [`sweep`].
pub const GIT_SWEEP_LEADER_KEY: i64 = 0x0056_0005_eee0;

/// How long a superseded generation, or a key being published, is kept: above
/// the longest fetch and the storage router's 300 s lookup cache (§14 q12).
pub const SWEEP_GRACE: Duration = Duration::from_secs(3600);

/// What one sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Storage keys deleted.
    pub deleted: usize,
    /// Repositories deleted whole: dropped from `repos` past their grace.
    pub removed: Vec<GitRepo>,
    /// Repositories over [`MAX_PACKS`]: the caller consolidates them.
    pub to_consolidate: Vec<GitRepo>,
}

/// Sweep every mirror with a head row. `removal_grace(repo)` is `None` while
/// the repository is listed in its registry's `repos`, else how long it is
/// kept after its last refresh attempt.
pub async fn sweep(
    heads: &PgGitHeads,
    storage: &dyn StorageBackend,
    grace: Duration,
    removal_grace: &(dyn Fn(&GitRepo) -> Option<Duration> + Sync),
) -> SweepReport {
    let mut report = SweepReport::default();
    let rows = match heads.list().await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "git sweep: listing the mirrors failed");
            return report;
        }
    };
    for (registry, path, head) in rows {
        // The kind only picks the segment-count rule; GitLab's admits every
        // path a head row can hold.
        let Ok(repo) = GitRepo::parse(RegistryKind::Gitlab, &registry, &path) else {
            tracing::warn!(%registry, "git sweep: a head row names an invalid repository; skipped");
            continue;
        };
        match sweep_repo(heads, storage, grace, &repo, &head, removal_grace(&repo)).await {
            Ok(Outcome::Swept { deleted, packs }) => {
                report.deleted = report.deleted.saturating_add(deleted);
                if packs > MAX_PACKS {
                    report.to_consolidate.push(repo);
                }
            }
            Ok(Outcome::Removed { deleted }) => {
                report.deleted = report.deleted.saturating_add(deleted);
                report.removed.push(repo);
            }
            Err(e) => tracing::warn!(%repo, error = %e, "git sweep: repository skipped"),
        }
    }
    if report.deleted > 0 {
        metrics::counter!("batlehub_git_sweep_deleted_total").increment(report.deleted as u64);
        tracing::info!(
            deleted = report.deleted,
            removed = report.removed.len(),
            "git sweep done"
        );
    }
    report
}

enum Outcome {
    Swept { deleted: usize, packs: usize },
    Removed { deleted: usize },
}

async fn sweep_repo(
    heads: &PgGitHeads,
    storage: &dyn StorageBackend,
    grace: Duration,
    repo: &GitRepo,
    head: &super::GitHead,
    removal_grace: Option<Duration>,
) -> Result<Outcome, String> {
    let prefix = repo_prefix(repo).map_err(|e| e.to_string())?;
    // Storage first, rows after: see the module header.
    let keys = storage
        .list_keys(&prefix)
        .await
        .map_err(|e| e.to_string())?;
    let protected: HashSet<String> = heads
        .protected(&prefix, grace)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();

    if let Some(removed_for) = removal_grace {
        let last = head.last_attempt.max(head.fetched_at);
        let idle = last
            .and_then(|t| (chrono::Utc::now() - t).to_std().ok())
            .unwrap_or(Duration::MAX);
        if idle >= removed_for && protected.is_empty() {
            let deleted = delete_all(storage, &keys).await;
            heads
                .forget(repo, &prefix)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(Outcome::Removed { deleted });
        }
    }

    let generations = heads
        .generations(repo, grace)
        .await
        .map_err(|e| e.to_string())?;
    let mut keep_generations: HashSet<u64> = generations
        .iter()
        .filter(|(_, recent)| *recent)
        .map(|(g, _)| *g)
        .collect();
    keep_generations.extend(head.generation);
    let mut keep_packs = HashSet::new();
    let mut head_packs = 0usize;
    let mut queue: Vec<u64> = keep_generations.iter().copied().collect();
    let mut read = HashSet::new();
    while let Some(generation) = queue.pop() {
        if !read.insert(generation) {
            continue;
        }
        // A kept snapshot that cannot be read leaves the repository alone:
        // what its packs are is unknown.
        let snapshot = read_snapshot(storage, repo, generation).await?;
        if Some(generation) == head.generation {
            head_packs = snapshot.packs.len();
            if let Some(previous) = snapshot.previous {
                keep_generations.insert(previous);
                queue.push(previous);
            }
        }
        keep_packs.extend(snapshot.packs.into_iter().map(|p| p.checksum.to_string()));
    }

    let mut deleted = 0usize;
    let mut forgotten = Vec::new();
    for key in &keys {
        if protected.contains(key) {
            continue;
        }
        let Some(rest) = key.strip_prefix(&prefix) else {
            continue;
        };
        let doomed = if let Some(g) = rest
            .strip_prefix("refs/")
            .and_then(|r| r.strip_suffix(".json"))
            .and_then(|g| g.parse::<u64>().ok())
        {
            let doomed = !keep_generations.contains(&g);
            if doomed {
                forgotten.push(g);
            }
            doomed
        } else if let Some(sum) = rest
            .strip_prefix("packs/pack-")
            .and_then(|r| r.strip_suffix(".pack").or_else(|| r.strip_suffix(".idx")))
        {
            !keep_packs.contains(sum)
        } else {
            false
        };
        if doomed {
            match storage.delete(key).await {
                Ok(_) => deleted = deleted.saturating_add(1),
                Err(e) => tracing::warn!(%key, error = %e, "git sweep: delete failed"),
            }
        }
    }
    let stale: Vec<u64> = generations
        .iter()
        .map(|(g, _)| *g)
        .filter(|g| !keep_generations.contains(g))
        .collect();
    forgotten.extend(stale);
    forgotten.sort_unstable();
    forgotten.dedup();
    if !forgotten.is_empty() {
        heads
            .delete_generations(repo, &forgotten)
            .await
            .map_err(|e| e.to_string())?;
    }
    heads
        .drop_dead_publishing(&prefix, grace)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Outcome::Swept {
        deleted,
        packs: head_packs,
    })
}

async fn read_snapshot(
    storage: &dyn StorageBackend,
    repo: &GitRepo,
    generation: u64,
) -> Result<batlehub_core::entities::GitSnapshot, String> {
    let key = snapshot_key(repo, generation).map_err(|e| e.to_string())?;
    let stored = storage
        .retrieve(&key)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("snapshot {generation} is missing"))?;
    let bytes = batlehub_core::ports::collect_byte_stream(stored.stream)
        .await
        .map_err(|e| e.to_string())?;
    snapshot::decode(repo, generation, &bytes).map_err(|e| e.to_string())
}

async fn delete_all(storage: &dyn StorageBackend, keys: &[String]) -> usize {
    let mut deleted = 0usize;
    for key in keys {
        match storage.delete(key).await {
            Ok(_) => deleted = deleted.saturating_add(1),
            Err(e) => tracing::warn!(%key, error = %e, "git sweep: delete failed"),
        }
    }
    deleted
}
