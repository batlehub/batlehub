//! The mirror's head, generation and publishing rows (RFC 0056 §5.4, §14
//! q11, q12), on Postgres. Adapters-internal: no core service reads them.
//!
//! The head moves by [`PgGitHeads::advance`], **one statement** that compares
//! the generation it replaces and, in the same statement, requires the
//! writer's `fill_leases` row to hold its fill id, be `filling` and be
//! unexpired. The lease port's own calls fence on the fill id alone and never
//! test expiry, so a check made before the update would leave a window. The
//! lease is always `PgFillLeases`, whatever `[cache]` says: an in-process
//! lease has no row here, and no head could ever move.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

use batlehub_core::entities::GitRepo;
use batlehub_core::error::CoreError;
use batlehub_core::ports::FillId;

use crate::db::DbResultExt;

/// A failure stored on the head is cut to this (the texts are fixed, §7.3).
const ERROR_MAX: usize = 512;

/// The lease a head write is fenced on: the `fill_leases` key and the fill id
/// `take` returned.
#[derive(Debug, Clone, Copy)]
pub struct HeadLease<'a> {
    pub key: &'a str,
    pub fill: FillId,
}

/// One repository's head row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHead {
    /// `None` until a first generation is published.
    pub generation: Option<u64>,
    pub fetched_at: Option<DateTime<Utc>>,
    pub last_attempt: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    /// The head snapshot's pack bytes, written with the generation.
    pub pack_bytes: u64,
}

#[derive(Clone)]
pub struct PgGitHeads {
    pool: PgPool,
}

fn to_db(n: u64) -> Result<i64, CoreError> {
    i64::try_from(n).map_err(|_| CoreError::InvalidInput("git generation out of range".into()))
}

fn from_db(n: Option<i64>) -> Result<Option<u64>, CoreError> {
    n.map(|n| u64::try_from(n).map_err(|_| CoreError::Database("negative git generation".into())))
        .transpose()
}

macro_rules! head_select {
    ($rest:literal) => {
        concat!(
            "SELECT registry, repo, generation, fetched_at, last_attempt, last_error, pack_bytes \
             FROM git_mirror_heads ",
            $rest
        )
    };
}

fn head_of(r: &sqlx::postgres::PgRow) -> Result<GitHead, CoreError> {
    Ok(GitHead {
        generation: from_db(r.try_get("generation").db_err()?)?,
        fetched_at: r.try_get("fetched_at").db_err()?,
        last_attempt: r.try_get("last_attempt").db_err()?,
        last_error: r.try_get("last_error").db_err()?,
        pack_bytes: from_db(Some(r.try_get("pack_bytes").db_err()?))?.unwrap_or(0),
    })
}

fn listed(rows: &[sqlx::postgres::PgRow]) -> Result<Vec<(String, String, GitHead)>, CoreError> {
    rows.iter()
        .map(|r| {
            Ok((
                r.try_get("registry").db_err()?,
                r.try_get("repo").db_err()?,
                head_of(r)?,
            ))
        })
        .collect()
}

impl PgGitHeads {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The head row, `None` when the repository was never attempted.
    pub async fn read(&self, repo: &GitRepo) -> Result<Option<GitHead>, CoreError> {
        let row = sqlx::query(head_select!("WHERE registry = $1 AND repo = $2"))
            .bind(repo.registry())
            .bind(repo.path())
            .fetch_optional(&self.pool)
            .await
            .db_err()?;
        row.as_ref().map(head_of).transpose()
    }

    /// A generation number no other writer will ever name.
    pub async fn next_generation(&self) -> Result<u64, CoreError> {
        let n: i64 = sqlx::query_scalar("SELECT nextval('git_mirror_generation_seq')")
            .fetch_one(&self.pool)
            .await
            .db_err()?;
        from_db(Some(n))?.ok_or_else(|| CoreError::Database("nextval returned nothing".into()))
    }

    /// Move the head from `expected` (`None`: nothing published yet) to `new`,
    /// only if it is still at `expected`, `new` is above it, and `lease` is
    /// held, `filling` and unexpired — all in one statement. Records the new
    /// generation and stamps the replaced one's `superseded_at`. `false`: the
    /// head did not move.
    pub async fn advance(
        &self,
        repo: &GitRepo,
        expected: Option<u64>,
        new: u64,
        pack_bytes: u64,
        lease: HeadLease<'_>,
    ) -> Result<bool, CoreError> {
        let expected = expected.map(to_db).transpose()?;
        let new = to_db(new)?;
        let pack_bytes = to_db(pack_bytes)?;
        // `FOR SHARE` holds the lease row until this statement commits, so a
        // takeover's `take` waits and then reads the head this one wrote.
        let moved: bool = sqlx::query_scalar(
            r#"
            WITH lease AS (
                SELECT 1 FROM fill_leases
                WHERE storage_key = $5 AND fill_id = $6 AND phase = 'filling'
                  AND expires_at > NOW()
                FOR SHARE
            ), moved AS (
                INSERT INTO git_mirror_heads AS h
                    (registry, repo, generation, fetched_at, last_attempt, last_error, pack_bytes)
                SELECT $1, $2, $4, NOW(), NOW(), NULL, $7
                WHERE EXISTS (SELECT 1 FROM lease)
                  AND $4 > COALESCE($3::BIGINT, 0)
                  AND ($3::BIGINT IS NULL OR EXISTS (
                        SELECT 1 FROM git_mirror_heads WHERE registry = $1 AND repo = $2))
                ON CONFLICT (registry, repo) DO UPDATE SET
                    generation = EXCLUDED.generation, fetched_at = NOW(),
                    last_attempt = NOW(), last_error = NULL, pack_bytes = EXCLUDED.pack_bytes
                WHERE h.generation IS NOT DISTINCT FROM $3::BIGINT
                  AND EXCLUDED.generation > COALESCE(h.generation, 0)
                RETURNING 1
            ), born AS (
                INSERT INTO git_mirror_generations (registry, repo, generation)
                SELECT $1, $2, $4 WHERE EXISTS (SELECT 1 FROM moved)
                ON CONFLICT DO NOTHING
            ), superseded AS (
                UPDATE git_mirror_generations SET superseded_at = NOW()
                WHERE registry = $1 AND repo = $2 AND generation = $3::BIGINT
                  AND EXISTS (SELECT 1 FROM moved)
            )
            SELECT EXISTS (SELECT 1 FROM moved)
            "#,
        )
        .bind(repo.registry())
        .bind(repo.path())
        .bind(expected)
        .bind(new)
        .bind(lease.key)
        .bind(lease.fill)
        .bind(pack_bytes)
        .fetch_one(&self.pool)
        .await
        .db_err()?;
        Ok(moved)
    }

    /// A refresh that found nothing new: `fetched_at` moves, no generation is
    /// written. Fenced like [`Self::advance`]; `false` when it did not apply.
    pub async fn touch(
        &self,
        repo: &GitRepo,
        expected: u64,
        lease: HeadLease<'_>,
    ) -> Result<bool, CoreError> {
        let done = sqlx::query(
            r#"
            UPDATE git_mirror_heads SET fetched_at = NOW(), last_attempt = NOW(), last_error = NULL
            WHERE registry = $1 AND repo = $2 AND generation = $3
              AND EXISTS (
                SELECT 1 FROM fill_leases
                WHERE storage_key = $4 AND fill_id = $5 AND phase = 'filling'
                  AND expires_at > NOW()
                FOR SHARE)
            "#,
        )
        .bind(repo.registry())
        .bind(repo.path())
        .bind(to_db(expected)?)
        .bind(lease.key)
        .bind(lease.fill)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(done.rows_affected() > 0)
    }

    /// Claim one of the `per_hour` first fetches `repo`'s registry may start
    /// in an hour (§14 q24): `true` when `repo` already has a head row (it is
    /// not a first fetch, or another holder claimed it) or a claim was free,
    /// in which case the row is written now and counts for the next hour.
    /// Serialised per registry by an advisory lock, so replicas that claim at
    /// once cannot both take the last one.
    pub async fn claim_first_fetch(
        &self,
        repo: &GitRepo,
        per_hour: u32,
    ) -> Result<bool, CoreError> {
        let mut tx = self.pool.begin().await.db_err()?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('git-first-fetch:' || $1))")
            .bind(repo.registry())
            .execute(&mut *tx)
            .await
            .db_err()?;
        let claimed: bool = sqlx::query_scalar(
            r#"
            WITH claimed AS (
                INSERT INTO git_mirror_heads (registry, repo, first_attempt)
                SELECT $1, $2, NOW()
                WHERE (SELECT count(*) FROM git_mirror_heads
                       WHERE registry = $1 AND first_attempt > NOW() - INTERVAL '1 hour') < $3
                ON CONFLICT (registry, repo) DO NOTHING
                RETURNING 1
            )
            SELECT EXISTS (SELECT 1 FROM claimed)
                OR EXISTS (SELECT 1 FROM git_mirror_heads WHERE registry = $1 AND repo = $2)
            "#,
        )
        .bind(repo.registry())
        .bind(repo.path())
        .bind(i64::from(per_hour))
        .fetch_one(&mut *tx)
        .await
        .db_err()?;
        tx.commit().await.db_err()?;
        Ok(claimed)
    }

    /// A failed refresh: `last_attempt` and `last_error`, the backoff's input.
    /// The head itself does not change.
    pub async fn record_failure(&self, repo: &GitRepo, error: &str) -> Result<(), CoreError> {
        let error: String = error.chars().take(ERROR_MAX).collect();
        sqlx::query(
            "INSERT INTO git_mirror_heads (registry, repo, last_attempt, last_error) \
             VALUES ($1, $2, NOW(), $3) \
             ON CONFLICT (registry, repo) DO UPDATE SET \
                 last_attempt = NOW(), last_error = EXCLUDED.last_error",
        )
        .bind(repo.registry())
        .bind(repo.path())
        .bind(error)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }

    /// Record `key` as being published under `lease`, before it is uploaded,
    /// so the sweep leaves it alone while the lease lives (§14 q12).
    pub async fn record_publishing(
        &self,
        key: &str,
        lease: HeadLease<'_>,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO git_mirror_publishing (storage_key, fill_id, lease_key) \
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(key)
        .bind(lease.fill)
        .bind(lease.key)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }

    /// Every repository with a head row, as `(registry, repo, head)`: what the
    /// git sweep walks.
    pub async fn list(&self) -> Result<Vec<(String, String, GitHead)>, CoreError> {
        let rows = sqlx::query(head_select!("ORDER BY registry, repo"))
            .fetch_all(&self.pool)
            .await
            .db_err()?;
        listed(&rows)
    }

    /// The head rows of one registry, as [`Self::list`] gives them.
    pub async fn list_for(
        &self,
        registry: &str,
    ) -> Result<Vec<(String, String, GitHead)>, CoreError> {
        let rows = sqlx::query(head_select!("WHERE registry = $1 ORDER BY repo"))
            .bind(registry)
            .fetch_all(&self.pool)
            .await
            .db_err()?;
        listed(&rows)
    }

    /// The generations recorded for `repo` and whether each is still within
    /// `grace` of being superseded (never superseded counts as within).
    pub async fn generations(
        &self,
        repo: &GitRepo,
        grace: std::time::Duration,
    ) -> Result<Vec<(u64, bool)>, CoreError> {
        let rows = sqlx::query(
            "SELECT generation, \
                    (superseded_at IS NULL OR superseded_at > NOW() - make_interval(secs => $3)) AS recent \
             FROM git_mirror_generations WHERE registry = $1 AND repo = $2",
        )
        .bind(repo.registry())
        .bind(repo.path())
        .bind(grace.as_secs_f64())
        .fetch_all(&self.pool)
        .await
        .db_err()?;
        rows.iter()
            .map(|r| {
                let g = from_db(r.try_get("generation").db_err()?)?
                    .ok_or_else(|| CoreError::Database("null generation".into()))?;
                Ok((g, r.try_get("recent").db_err()?))
            })
            .collect()
    }

    /// The storage keys under `prefix` recorded as being published whose lease
    /// is live, or which started less than `grace` ago: the sweep keeps them.
    // shortcut: the `left(..) = $1` prefix filters here scan the table, which holds
    // only in-flight publishes; index `storage_key text_pattern_ops` if it grows.
    pub async fn protected(
        &self,
        prefix: &str,
        grace: std::time::Duration,
    ) -> Result<Vec<String>, CoreError> {
        sqlx::query_scalar(
            r#"
            SELECT DISTINCT p.storage_key FROM git_mirror_publishing p
            WHERE left(p.storage_key, length($1)) = $1
              AND (p.started_at > NOW() - make_interval(secs => $2)
                   OR EXISTS (SELECT 1 FROM fill_leases f
                              WHERE f.storage_key = p.lease_key AND f.fill_id = p.fill_id
                                AND f.expires_at > NOW()))
            "#,
        )
        .bind(prefix)
        .bind(grace.as_secs_f64())
        .fetch_all(&self.pool)
        .await
        .db_err()
    }

    /// Drop the publishing rows under `prefix` that [`Self::protected`] no
    /// longer covers.
    pub async fn drop_dead_publishing(
        &self,
        prefix: &str,
        grace: std::time::Duration,
    ) -> Result<u64, CoreError> {
        let done = sqlx::query(
            r#"
            DELETE FROM git_mirror_publishing p
            WHERE left(p.storage_key, length($1)) = $1
              AND p.started_at <= NOW() - make_interval(secs => $2)
              AND NOT EXISTS (SELECT 1 FROM fill_leases f
                              WHERE f.storage_key = p.lease_key AND f.fill_id = p.fill_id
                                AND f.expires_at > NOW())
            "#,
        )
        .bind(prefix)
        .bind(grace.as_secs_f64())
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(done.rows_affected())
    }

    /// Forget generation rows whose snapshots the sweep deleted.
    pub async fn delete_generations(
        &self,
        repo: &GitRepo,
        generations: &[u64],
    ) -> Result<(), CoreError> {
        let generations = generations
            .iter()
            .map(|g| to_db(*g))
            .collect::<Result<Vec<_>, _>>()?;
        sqlx::query(
            "DELETE FROM git_mirror_generations \
             WHERE registry = $1 AND repo = $2 AND generation = ANY($3)",
        )
        .bind(repo.registry())
        .bind(repo.path())
        .bind(generations)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }

    /// Forget a repository whose mirror the sweep deleted: its head and
    /// generation rows, and the publishing rows under `prefix`.
    pub async fn forget(&self, repo: &GitRepo, prefix: &str) -> Result<(), CoreError> {
        let mut tx = self.pool.begin().await.db_err()?;
        for sql in [
            "DELETE FROM git_mirror_heads WHERE registry = $1 AND repo = $2",
            "DELETE FROM git_mirror_generations WHERE registry = $1 AND repo = $2",
        ] {
            sqlx::query(sql)
                .bind(repo.registry())
                .bind(repo.path())
                .execute(&mut *tx)
                .await
                .db_err()?;
        }
        sqlx::query("DELETE FROM git_mirror_publishing WHERE left(storage_key, length($1)) = $1")
            .bind(prefix)
            .execute(&mut *tx)
            .await
            .db_err()?;
        tx.commit().await.db_err()
    }

    /// Drop the publishing rows of `lease`, once its head moved or it gave up.
    pub async fn forget_publishing(&self, lease: HeadLease<'_>) -> Result<u64, CoreError> {
        let done =
            sqlx::query("DELETE FROM git_mirror_publishing WHERE lease_key = $1 AND fill_id = $2")
                .bind(lease.key)
                .bind(lease.fill)
                .execute(&self.pool)
                .await
                .db_err()?;
        Ok(done.rows_affected())
    }
}
