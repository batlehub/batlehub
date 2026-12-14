//! [`HuggingfaceRepoStore`] on `hf_tree_commits` / `hf_tree_entries`
//! (migration 084, RFC 0058 §5.2): the proxied tree index, shared by every
//! replica on one database.
//!
//! Every write of a walk runs in a transaction that first updates the
//! commit's row on `lease_holder = $holder AND lease_expires_at > NOW()`, so a
//! holder whose lease was taken over writes nothing, and the row lock keeps a
//! takeover from interleaving with a page.

use std::time::Duration;

use async_trait::async_trait;
use sqlx::{PgPool, Row};

use batlehub_core::error::CoreError;
use batlehub_core::ports::{HfTreeEntry, HfTreeWalk, HuggingfaceRepoStore};

use super::DbResultExt;

pub struct PgHuggingfaceRepoStore {
    pool: PgPool,
}

impl PgHuggingfaceRepoStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

// Macros rather than consts: sqlx takes only `&'static str` SQL, so the
// statements are assembled with `concat!`.
macro_rules! key {
    () => {
        "registry = $1 AND repository = $2 AND commit_sha = $3"
    };
}
macro_rules! held {
    () => {
        "lease_holder = $4 AND lease_expires_at > NOW()"
    };
}

fn walk_of(row: &sqlx::postgres::PgRow) -> Result<HfTreeWalk, CoreError> {
    Ok(HfTreeWalk {
        complete: row.try_get("complete").db_err()?,
        refused: row.try_get("refused").db_err()?,
        cursor: row.try_get("cursor").db_err()?,
        entries: u64::try_from(row.try_get::<i64, _>("entry_count").db_err()?).unwrap_or(0),
    })
}

fn to_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

#[async_trait]
impl HuggingfaceRepoStore for PgHuggingfaceRepoStore {
    async fn acquire_walk(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<HfTreeWalk>, CoreError> {
        let row = sqlx::query(
            "INSERT INTO hf_tree_commits AS c
                 (registry, repository, commit_sha, lease_holder, lease_expires_at)
             VALUES ($1, $2, $3, $4, NOW() + make_interval(secs => $5))
             ON CONFLICT (registry, repository, commit_sha) DO UPDATE
                 SET lease_holder = EXCLUDED.lease_holder,
                     lease_expires_at = EXCLUDED.lease_expires_at
                 WHERE NOT c.complete AND NOT c.refused
                   AND (c.lease_holder IS NULL OR c.lease_holder = EXCLUDED.lease_holder
                        OR c.lease_expires_at IS NULL OR c.lease_expires_at <= NOW())
             RETURNING complete, refused, cursor, entry_count",
        )
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .bind(holder)
        .bind(ttl.as_secs_f64())
        .fetch_optional(&self.pool)
        .await
        .db_err()?;
        row.as_ref().map(walk_of).transpose()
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
        let mut tx = self.pool.begin().await.db_err()?;
        let held = sqlx::query(concat!(
            "UPDATE hf_tree_commits
             SET cursor = $5, lease_expires_at = NOW() + make_interval(secs => $6)
             WHERE ",
            key!(),
            " AND ",
            held!(),
            " AND NOT complete AND NOT refused
             RETURNING entry_count"
        ))
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .bind(holder)
        .bind(next_cursor)
        .bind(ttl.as_secs_f64())
        .fetch_optional(&mut *tx)
        .await
        .db_err()?;
        let Some(held) = held else {
            return Ok(None);
        };
        let before: i64 = held.try_get("entry_count").db_err()?;

        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        let sizes: Vec<i64> = entries.iter().map(|e| to_i64(e.size)).collect();
        let git: Vec<&str> = entries.iter().map(|e| e.git_oid.as_str()).collect();
        let lfs: Vec<Option<&str>> = entries.iter().map(|e| e.lfs_oid.as_deref()).collect();
        let xet: Vec<Option<&str>> = entries.iter().map(|e| e.xet_hash.as_deref()).collect();
        // `xmax = 0` on a returned row: inserted, not updated, so a page
        // written again after a takeover is not counted twice.
        let inserted: i64 = sqlx::query(
            "WITH up AS (
                 INSERT INTO hf_tree_entries
                     (registry, repository, commit_sha, path, size, git_oid, lfs_oid, xet_hash)
                 SELECT $1, $2, $3, p, s, g, l, x
                 FROM UNNEST($4::text[], $5::bigint[], $6::text[], $7::text[], $8::text[])
                     AS t(p, s, g, l, x)
                 ON CONFLICT (registry, repository, commit_sha, path) DO UPDATE
                     SET size = EXCLUDED.size, git_oid = EXCLUDED.git_oid,
                         lfs_oid = EXCLUDED.lfs_oid, xet_hash = EXCLUDED.xet_hash
                 RETURNING (xmax = 0) AS inserted
             )
             SELECT COUNT(*) FILTER (WHERE inserted) AS n FROM up",
        )
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .bind(&paths)
        .bind(&sizes)
        .bind(&git)
        .bind(&lfs)
        .bind(&xet)
        .fetch_one(&mut *tx)
        .await
        .db_err()?
        .try_get("n")
        .db_err()?;

        let total = before.saturating_add(inserted);
        sqlx::query(concat!(
            "UPDATE hf_tree_commits SET entry_count = $4 WHERE ",
            key!()
        ))
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .bind(total)
        .execute(&mut *tx)
        .await
        .db_err()?;
        tx.commit().await.db_err()?;
        Ok(Some(u64::try_from(total).unwrap_or(0)))
    }

    async fn mark_complete(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
    ) -> Result<bool, CoreError> {
        let done = sqlx::query(concat!(
            "UPDATE hf_tree_commits
             SET complete = TRUE, cursor = NULL, lease_holder = NULL, lease_expires_at = NULL
             WHERE ",
            key!(),
            " AND ",
            held!()
        ))
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .bind(holder)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    async fn mark_refused(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        holder: &str,
    ) -> Result<bool, CoreError> {
        let mut tx = self.pool.begin().await.db_err()?;
        let done = sqlx::query(concat!(
            "UPDATE hf_tree_commits
             SET refused = TRUE, cursor = NULL, lease_holder = NULL, lease_expires_at = NULL
             WHERE ",
            key!(),
            " AND ",
            held!()
        ))
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .bind(holder)
        .execute(&mut *tx)
        .await
        .db_err()?;
        if done.rows_affected() != 1 {
            return Ok(false);
        }
        sqlx::query(concat!("DELETE FROM hf_tree_entries WHERE ", key!()))
            .bind(registry)
            .bind(repo)
            .bind(commit)
            .execute(&mut *tx)
            .await
            .db_err()?;
        tx.commit().await.db_err()?;
        Ok(true)
    }

    async fn state(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
    ) -> Result<Option<HfTreeWalk>, CoreError> {
        let row = sqlx::query(concat!(
            "SELECT complete, refused, cursor, entry_count FROM hf_tree_commits WHERE ",
            key!()
        ))
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .fetch_optional(&self.pool)
        .await
        .db_err()?;
        row.as_ref().map(walk_of).transpose()
    }

    async fn lookup(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        path: &str,
    ) -> Result<Option<HfTreeEntry>, CoreError> {
        // The access is recorded at most hourly: eviction counts in days, and
        // a `HEAD` per file should not be a write per file.
        sqlx::query(concat!(
            "UPDATE hf_tree_commits SET last_accessed_at = NOW()
             WHERE ",
            key!(),
            " AND last_accessed_at < NOW() - INTERVAL '1 hour'"
        ))
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .execute(&self.pool)
        .await
        .db_err()?;
        let row = sqlx::query(concat!(
            "SELECT path, size, git_oid, lfs_oid, xet_hash FROM hf_tree_entries
             WHERE ",
            key!(),
            " AND path = $4"
        ))
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .bind(path)
        .fetch_optional(&self.pool)
        .await
        .db_err()?;
        row.map(|row| {
            Ok(HfTreeEntry {
                path: row.try_get("path").db_err()?,
                size: u64::try_from(row.try_get::<i64, _>("size").db_err()?).unwrap_or(0),
                git_oid: row.try_get("git_oid").db_err()?,
                lfs_oid: row.try_get("lfs_oid").db_err()?,
                xet_hash: row.try_get("xet_hash").db_err()?,
            })
        })
        .transpose()
    }

    async fn count(&self, registry: &str, repo: &str, commit: &str) -> Result<u64, CoreError> {
        let n: i64 = sqlx::query(concat!(
            "SELECT COUNT(*) AS n FROM hf_tree_entries WHERE ",
            key!()
        ))
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .fetch_one(&self.pool)
        .await
        .db_err()?
        .try_get("n")
        .db_err()?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    async fn delete_commit(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
    ) -> Result<(), CoreError> {
        let mut tx = self.pool.begin().await.db_err()?;
        for sql in [
            concat!("DELETE FROM hf_tree_entries WHERE ", key!()),
            concat!("DELETE FROM hf_tree_commits WHERE ", key!()),
        ] {
            sqlx::query(sql)
                .bind(registry)
                .bind(repo)
                .bind(commit)
                .execute(&mut *tx)
                .await
                .db_err()?;
        }
        tx.commit().await.db_err()
    }

    async fn evict_idle(&self, registry: &str, idle_days: u32) -> Result<u64, CoreError> {
        let n: i64 = sqlx::query(
            "WITH idle AS (
                 DELETE FROM hf_tree_commits
                 WHERE registry = $1
                   AND last_accessed_at < NOW() - make_interval(days => $2)
                   AND (lease_expires_at IS NULL OR lease_expires_at <= NOW())
                 RETURNING repository, commit_sha
             ), rows AS (
                 DELETE FROM hf_tree_entries e USING idle
                 WHERE e.registry = $1 AND e.repository = idle.repository
                   AND e.commit_sha = idle.commit_sha
             )
             SELECT COUNT(*) AS n FROM idle",
        )
        .bind(registry)
        .bind(i32::try_from(idle_days).unwrap_or(i32::MAX))
        .fetch_one(&self.pool)
        .await
        .db_err()?
        .try_get("n")
        .db_err()?;
        Ok(u64::try_from(n).unwrap_or(0))
    }
}
