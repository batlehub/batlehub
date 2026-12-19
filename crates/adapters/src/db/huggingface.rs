//! [`HuggingfaceRepoStore`] on `hf_tree_commits` / `hf_tree_entries`
//! (migration 084, RFC 0058 §5.2): the proxied tree index, shared by every
//! replica on one database.
//!
//! Every write of a walk runs in a transaction that first updates the
//! commit's row on `lease_holder = $holder AND lease_expires_at > NOW()`, so a
//! holder whose lease was taken over writes nothing, and the row lock keeps a
//! takeover from interleaving with a page.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::{PgPool, Row};

use batlehub_core::error::CoreError;
use batlehub_core::ports::{chunk_hashes_in, XetChunkRange, MAX_TERM_BLOCKS};
use batlehub_core::ports::{
    HfCasToken, HfCommit, HfCommitOutcome, HfCommitWrite, HfFilePass, HfGitEntry, HfHostedRef,
    HfIntegrityRow, HfPassOrigin, HfPassVerdict, HfRefKind, HfRepository, HfSweepItem, HfTreeEntry,
    HfTreeWalk, HfUploadIssue, HfUploadLease, HfUploadToken, HuggingfaceRepoStore,
};

use super::DbResultExt;

pub struct PgHuggingfaceRepoStore {
    pool: PgPool,
}

impl PgHuggingfaceRepoStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(super) fn pool(&self) -> &PgPool {
        &self.pool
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

    async fn create_repository(
        &self,
        registry: &str,
        repo: &HfRepository,
        initial: &HfCommitWrite,
    ) -> Result<bool, CoreError> {
        self.hosted_create_repository(registry, repo, initial).await
    }

    async fn repository(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Option<HfRepository>, CoreError> {
        self.hosted_repository(registry, repository).await
    }

    async fn owns_name(&self, registry: &str, repository: &str) -> Result<bool, CoreError> {
        self.hosted_owns_name(registry, repository).await
    }

    async fn delete_repository(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Option<Vec<HfUploadToken>>, CoreError> {
        self.hosted_delete_repository(registry, repository).await
    }

    async fn commit(
        &self,
        registry: &str,
        repository: &str,
        branch: &str,
        expected_parent: &str,
        write: &HfCommitWrite,
    ) -> Result<HfCommitOutcome, CoreError> {
        self.hosted_commit(registry, repository, branch, expected_parent, write)
            .await
    }

    async fn get_commit(
        &self,
        registry: &str,
        repository: &str,
        sha: &str,
    ) -> Result<Option<HfCommit>, CoreError> {
        self.hosted_get_commit(registry, repository, sha).await
    }

    async fn get_tree(
        &self,
        registry: &str,
        repository: &str,
        sha: &str,
    ) -> Result<Vec<HfGitEntry>, CoreError> {
        self.hosted_get_tree(registry, repository, sha).await
    }

    async fn get_tree_entry(
        &self,
        registry: &str,
        repository: &str,
        tree: &str,
        name: &str,
    ) -> Result<Option<HfGitEntry>, CoreError> {
        self.hosted_get_tree_entry(registry, repository, tree, name)
            .await
    }

    async fn list_refs(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Vec<HfHostedRef>, CoreError> {
        self.hosted_list_refs(registry, repository).await
    }

    async fn create_ref(
        &self,
        registry: &str,
        repository: &str,
        kind: HfRefKind,
        name: &str,
        commit: &str,
    ) -> Result<bool, CoreError> {
        self.hosted_create_ref(registry, repository, kind, name, commit)
            .await
    }

    async fn resolve_ref(
        &self,
        registry: &str,
        repository: &str,
        name: &str,
    ) -> Result<Option<HfHostedRef>, CoreError> {
        self.hosted_resolve_ref(registry, repository, name).await
    }

    async fn issue_upload_tokens(
        &self,
        registry: &str,
        issues: &[HfUploadIssue],
        max_open: u32,
    ) -> Result<bool, CoreError> {
        self.hosted_issue_upload_tokens(registry, issues, max_open)
            .await
    }

    async fn record_completed_upload(
        &self,
        registry: &str,
        issue: &HfUploadIssue,
    ) -> Result<(), CoreError> {
        self.hosted_record_completed_upload(registry, issue).await
    }

    async fn completed_upload(
        &self,
        registry: &str,
        repository: &str,
        publisher: &str,
        oid: &str,
    ) -> Result<Option<u64>, CoreError> {
        self.hosted_completed_upload(registry, repository, publisher, oid)
            .await
    }

    async fn open_upload_tokens(&self, publisher: &str) -> Result<u64, CoreError> {
        self.hosted_open_upload_tokens(publisher).await
    }

    async fn upload_token(&self, token_hash: &str) -> Result<Option<HfUploadToken>, CoreError> {
        self.hosted_upload_token(token_hash).await
    }

    async fn lease_upload(
        &self,
        token_hash: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<HfUploadLease, CoreError> {
        self.hosted_lease_upload(token_hash, holder, ttl).await
    }

    async fn record_part(
        &self,
        token_hash: &str,
        holder: &str,
        next_part: u32,
        hash_state: Option<(&[u8], i16)>,
    ) -> Result<bool, CoreError> {
        self.hosted_record_part(token_hash, holder, next_part, hash_state)
            .await
    }

    async fn complete_upload(&self, token_hash: &str, holder: &str) -> Result<bool, CoreError> {
        self.hosted_complete_upload(token_hash, holder).await
    }

    async fn release_upload(&self, token_hash: &str, holder: &str) -> Result<(), CoreError> {
        self.hosted_release_upload(token_hash, holder).await
    }

    async fn expire_upload_tokens(
        &self,
        registry: &str,
        limit: u32,
    ) -> Result<Vec<HfUploadToken>, CoreError> {
        self.hosted_expire_upload_tokens(registry, limit).await
    }

    async fn sweepable_uploads(
        &self,
        registry: &str,
        older_than: Duration,
        limit: u32,
    ) -> Result<Vec<HfSweepItem>, CoreError> {
        self.hosted_sweepable_uploads(registry, older_than, limit)
            .await
    }

    async fn delete_upload_token(&self, token_hash: &str) -> Result<bool, CoreError> {
        self.hosted_delete_upload_token(token_hash).await
    }

    async fn publisher_pseudonym(&self, principal: &str) -> Result<String, CoreError> {
        self.hosted_publisher_pseudonym(principal).await
    }

    async fn erase_publisher(&self, principal: &str) -> Result<bool, CoreError> {
        self.hosted_erase_publisher(principal).await
    }

    async fn held_in(
        &self,
        registry: &str,
        sha256: &str,
        repositories: &[String],
    ) -> Result<bool, CoreError> {
        self.hosted_held_in(registry, sha256, repositories).await
    }

    async fn holders(
        &self,
        registry: &str,
        sha256: &str,
        limit: u32,
    ) -> Result<Vec<String>, CoreError> {
        self.hosted_holders(registry, sha256, limit).await
    }

    async fn lookup_xet(
        &self,
        registry: &str,
        repo: &str,
        commit: &str,
        xet_hash: &str,
    ) -> Result<Option<HfTreeEntry>, CoreError> {
        let row = sqlx::query(concat!(
            "SELECT path, size, git_oid, lfs_oid, xet_hash FROM hf_tree_entries
             WHERE ",
            key!(),
            " AND xet_hash = $4 LIMIT 1"
        ))
        .bind(registry)
        .bind(repo)
        .bind(commit)
        .bind(xet_hash)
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

    async fn issue_cas_token(&self, token: &HfCasToken) -> Result<(), CoreError> {
        let identity = serde_json::to_string(&token.identity)
            .map_err(|e| CoreError::Database(format!("identity not serialisable: {e}")))?;
        // Tokens live 15 minutes and their xorb URLs 50 more, so the dead
        // rows are few: each issue clears them, and no sweep is needed.
        sqlx::query(
            "DELETE FROM hf_cas_tokens WHERE expires_at < NOW() - make_interval(secs => $1)",
        )
        .bind(batlehub_core::ports::XORB_URL_TTL.as_secs_f64())
        .execute(&self.pool)
        .await
        .db_err()?;
        sqlx::query(
            "INSERT INTO hf_cas_tokens
                 (token_hash, registry, repository, commit_sha, identity, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&token.token_hash)
        .bind(&token.registry)
        .bind(&token.repository)
        .bind(&token.commit)
        .bind(identity)
        .bind(token.expires_at)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }

    async fn cas_token(
        &self,
        token_hash: &str,
        grace: std::time::Duration,
    ) -> Result<Option<HfCasToken>, CoreError> {
        let row = sqlx::query(
            "SELECT registry, repository, commit_sha, identity, expires_at FROM hf_cas_tokens
             WHERE token_hash = $1 AND expires_at > NOW() - make_interval(secs => $2)",
        )
        .bind(token_hash)
        .bind(grace.as_secs_f64())
        .fetch_optional(&self.pool)
        .await
        .db_err()?;
        row.map(|row| {
            let identity: String = row.try_get("identity").db_err()?;
            Ok(HfCasToken {
                token_hash: token_hash.to_owned(),
                registry: row.try_get("registry").db_err()?,
                repository: row.try_get("repository").db_err()?,
                commit: row.try_get("commit_sha").db_err()?,
                identity: serde_json::from_str(&identity)
                    .map_err(|e| CoreError::Database(format!("stored identity: {e}")))?,
                expires_at: row.try_get("expires_at").db_err()?,
            })
        })
        .transpose()
    }

    async fn file_pass(
        &self,
        registry: &str,
        file_hash: &str,
    ) -> Result<Option<HfFilePass>, CoreError> {
        let row = sqlx::query(
            "SELECT \"offset\", sha_state, state_version, verdict,
                    audit_offset, audit_state, audit_state_version, audit_verdict
               FROM hf_file_passes WHERE registry = $1 AND file_hash = $2",
        )
        .bind(registry)
        .bind(file_hash)
        .fetch_optional(&self.pool)
        .await
        .db_err()?;
        row.as_ref().map(pass_of).transpose()
    }

    async fn take_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        ttl: Duration,
        origin: &HfPassOrigin,
    ) -> Result<Option<HfFilePass>, CoreError> {
        let row = sqlx::query(
            "INSERT INTO hf_file_passes AS p
                    (registry, file_hash, holder, lease_until,
                     repository, commit_sha, path, size)
             VALUES ($1, $2, $3, NOW() + make_interval(secs => $4), $5, $6, $7, $8)
             ON CONFLICT (registry, file_hash) DO UPDATE
                 SET holder = EXCLUDED.holder, lease_until = EXCLUDED.lease_until,
                     repository = EXCLUDED.repository, commit_sha = EXCLUDED.commit_sha,
                     path = EXCLUDED.path, size = EXCLUDED.size, updated_at = NOW()
                 WHERE (p.verdict IS NULL
                        OR (p.verdict = 'verified' AND p.audit_verdict IS NULL))
                   AND (p.holder IS NULL OR p.holder = EXCLUDED.holder
                        OR p.lease_until IS NULL OR p.lease_until <= NOW())
             RETURNING \"offset\", sha_state, state_version, verdict,
                       audit_offset, audit_state, audit_state_version, audit_verdict",
        )
        .bind(registry)
        .bind(file_hash)
        .bind(holder)
        .bind(ttl.as_secs_f64())
        .bind(&origin.repository)
        .bind(&origin.commit)
        .bind(&origin.path)
        .bind(i64::try_from(origin.size).unwrap_or(i64::MAX))
        .fetch_optional(&self.pool)
        .await
        .db_err()?;
        row.as_ref().map(pass_of).transpose()
    }

    async fn commit_integrity(
        &self,
        registry: &str,
        repositories: &[String],
    ) -> Result<Vec<HfIntegrityRow>, CoreError> {
        let rows = sqlx::query(
            "SELECT p.file_hash, p.\"offset\", p.verdict, p.audit_offset, p.audit_verdict,
                    p.updated_at, e.repository, e.commit_sha, e.path, e.size
               FROM hf_tree_entries e
               JOIN hf_file_passes p
                 ON p.registry = e.registry AND p.file_hash = e.xet_hash
              WHERE e.registry = $1 AND e.repository = ANY($2)",
        )
        .bind(registry)
        .bind(repositories)
        .fetch_all(&self.pool)
        .await
        .db_err()?;
        rows.iter().map(|r| integrity_row_of(registry, r)).collect()
    }

    async fn integrity_passes(
        &self,
        registries: &[String],
        failed_within: Duration,
        limit: u32,
    ) -> Result<Vec<HfIntegrityRow>, CoreError> {
        let rows = sqlx::query(
            "SELECT registry, file_hash, \"offset\", verdict, audit_offset, audit_verdict,
                    updated_at, repository, commit_sha, path, size
               FROM hf_file_passes
              WHERE registry = ANY($1)
                AND (verdict IS NULL
                     OR (verdict = 'verified' AND audit_verdict IS NULL)
                     OR (verdict = 'mismatch'
                         AND updated_at > NOW() - make_interval(secs => $2)))
              ORDER BY updated_at DESC
              LIMIT $3",
        )
        .bind(registries)
        .bind(failed_within.as_secs_f64())
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .db_err()?;
        rows.iter()
            .map(|r| {
                let registry: String = r.try_get("registry").db_err()?;
                integrity_row_of(&registry, r)
            })
            .collect()
    }

    async fn checkpoint_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        ttl: Duration,
        (offset, state, version): (u64, &[u8], i16),
    ) -> Result<bool, CoreError> {
        let done = sqlx::query(
            "UPDATE hf_file_passes
                SET \"offset\" = $4, sha_state = $5, state_version = $6,
                    lease_until = NOW() + make_interval(secs => $7), updated_at = NOW()
              WHERE registry = $1 AND file_hash = $2 AND holder = $3
                AND lease_until > NOW() AND verdict IS NULL",
        )
        .bind(registry)
        .bind(file_hash)
        .bind(holder)
        .bind(to_i64(offset))
        .bind(state)
        .bind(version)
        .bind(ttl.as_secs_f64())
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    async fn finish_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        verdict: HfPassVerdict,
    ) -> Result<bool, CoreError> {
        let done = sqlx::query(
            "UPDATE hf_file_passes
                SET verdict = $4, holder = NULL, lease_until = NULL, updated_at = NOW()
              WHERE registry = $1 AND file_hash = $2 AND holder = $3
                AND lease_until > NOW() AND verdict IS NULL",
        )
        .bind(registry)
        .bind(file_hash)
        .bind(holder)
        .bind(verdict.as_str())
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    async fn checkpoint_file_audit(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        ttl: Duration,
        (offset, state, version): (u64, &[u8], i16),
    ) -> Result<bool, CoreError> {
        let done = sqlx::query(
            "UPDATE hf_file_passes
                SET audit_offset = $4, audit_state = $5, audit_state_version = $6,
                    lease_until = NOW() + make_interval(secs => $7), updated_at = NOW()
              WHERE registry = $1 AND file_hash = $2 AND holder = $3
                AND lease_until > NOW() AND verdict = 'verified' AND audit_verdict IS NULL",
        )
        .bind(registry)
        .bind(file_hash)
        .bind(holder)
        .bind(to_i64(offset))
        .bind(state)
        .bind(version)
        .bind(ttl.as_secs_f64())
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    async fn finish_file_audit(
        &self,
        registry: &str,
        file_hash: &str,
        holder: &str,
        verdict: HfPassVerdict,
    ) -> Result<bool, CoreError> {
        let done = sqlx::query(
            "UPDATE hf_file_passes
                SET audit_verdict = $4,
                    verdict = CASE WHEN $4 = 'mismatch' THEN 'mismatch' ELSE verdict END,
                    holder = NULL, lease_until = NULL, updated_at = NOW()
              WHERE registry = $1 AND file_hash = $2 AND holder = $3
                AND lease_until > NOW() AND verdict = 'verified' AND audit_verdict IS NULL",
        )
        .bind(registry)
        .bind(file_hash)
        .bind(holder)
        .bind(verdict.as_str())
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    async fn retry_mismatched_file_pass(
        &self,
        registry: &str,
        file_hash: &str,
        after: Duration,
    ) -> Result<bool, CoreError> {
        let done = sqlx::query(
            "DELETE FROM hf_file_passes
              WHERE registry = $1 AND file_hash = $2 AND verdict = 'mismatch'
                AND audit_verdict IS DISTINCT FROM 'mismatch'
                AND updated_at <= NOW() - make_interval(secs => $3)",
        )
        .bind(registry)
        .bind(file_hash)
        .bind(after.as_secs_f64())
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    async fn put_xet_terms(
        &self,
        registry: &str,
        file_hash: &str,
        block: &str,
        terms: &str,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO hf_xet_terms (registry, file_hash, block, terms)
             SELECT $1, $2, $3, $4
              WHERE (SELECT count(*) FROM hf_xet_terms
                      WHERE registry = $1 AND file_hash = $2) < $5
             ON CONFLICT DO NOTHING",
        )
        .bind(registry)
        .bind(file_hash)
        .bind(block)
        .bind(terms)
        .bind(i64::from(MAX_TERM_BLOCKS))
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }

    async fn xet_terms(
        &self,
        registry: &str,
        file_hash: &str,
        block: &str,
    ) -> Result<Option<String>, CoreError> {
        sqlx::query_scalar(
            "SELECT terms FROM hf_xet_terms WHERE registry = $1 AND file_hash = $2 AND block = $3",
        )
        .bind(registry)
        .bind(file_hash)
        .bind(block)
        .fetch_optional(&self.pool)
        .await
        .db_err()
    }

    async fn xet_terms_of(
        &self,
        registry: &str,
        file_hash: &str,
    ) -> Result<Vec<String>, CoreError> {
        sqlx::query_scalar(
            "SELECT terms FROM hf_xet_terms WHERE registry = $1 AND file_hash = $2 ORDER BY block",
        )
        .bind(registry)
        .bind(file_hash)
        .fetch_all(&self.pool)
        .await
        .db_err()
    }

    async fn put_xet_chunk_hashes(
        &self,
        registry: &str,
        file_hash: &str,
        (xorb, first): (&str, u32),
        hashes: &[u8],
    ) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO hf_xet_chunk_hashes AS h (registry, xorb, first_chunk, file_hash, hashes)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (registry, xorb, first_chunk, file_hash) DO UPDATE
                 SET hashes = EXCLUDED.hashes
                 WHERE length(EXCLUDED.hashes) > length(h.hashes)",
        )
        .bind(registry)
        .bind(xorb)
        .bind(i64::from(first))
        .bind(file_hash)
        .bind(hashes)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }

    async fn xet_chunk_hashes(
        &self,
        registry: &str,
        xorb: &str,
        chunks: XetChunkRange,
    ) -> Result<HashMap<u32, [u8; 32]>, CoreError> {
        let rows: Vec<(i64, Vec<u8>)> = sqlx::query_as(
            "SELECT first_chunk, hashes FROM hf_xet_chunk_hashes
              WHERE registry = $1 AND xorb = $2
                AND first_chunk < $4 AND first_chunk + length(hashes) / 32 > $3",
        )
        .bind(registry)
        .bind(xorb)
        .bind(i64::from(chunks.start))
        .bind(i64::from(chunks.end))
        .fetch_all(&self.pool)
        .await
        .db_err()?;
        Ok(chunk_hashes_in(
            rows.into_iter()
                .filter_map(|(first, h)| Some((u32::try_from(first).ok()?, h))),
            chunks,
        ))
    }

    async fn delete_xet_chunk_hashes(
        &self,
        registry: &str,
        file_hash: &str,
    ) -> Result<(), CoreError> {
        sqlx::query("DELETE FROM hf_xet_chunk_hashes WHERE registry = $1 AND file_hash = $2")
            .bind(registry)
            .bind(file_hash)
            .execute(&self.pool)
            .await
            .db_err()?;
        Ok(())
    }
}

/// A row of the console's integrity reads: the verdicts and offsets, not the
/// checkpoints; a column older than migration 090 reads empty.
fn integrity_row_of(
    registry: &str,
    row: &sqlx::postgres::PgRow,
) -> Result<HfIntegrityRow, CoreError> {
    let verdict = |c: &str| -> Result<Option<HfPassVerdict>, CoreError> {
        let v: Option<String> = row.try_get(c).db_err()?;
        Ok(v.as_deref().and_then(HfPassVerdict::parse))
    };
    let unsigned = |c: &str| -> Result<u64, CoreError> {
        let v: Option<i64> = row.try_get(c).db_err()?;
        Ok(v.and_then(|v| u64::try_from(v).ok()).unwrap_or(0))
    };
    let text = |c: &str| -> Result<String, CoreError> {
        let v: Option<String> = row.try_get(c).db_err()?;
        Ok(v.unwrap_or_default())
    };
    Ok(HfIntegrityRow {
        registry: registry.to_owned(),
        file_hash: row.try_get("file_hash").db_err()?,
        origin: HfPassOrigin {
            repository: text("repository")?,
            commit: text("commit_sha")?,
            path: text("path")?,
            size: unsigned("size")?,
        },
        pass: HfFilePass {
            offset: unsigned("offset")?,
            verdict: verdict("verdict")?,
            audit_offset: unsigned("audit_offset")?,
            audit_verdict: verdict("audit_verdict")?,
            ..HfFilePass::default()
        },
        updated_at: row.try_get("updated_at").db_err()?,
    })
}

fn pass_of(row: &sqlx::postgres::PgRow) -> Result<HfFilePass, CoreError> {
    let state: Option<Vec<u8>> = row.try_get("sha_state").db_err()?;
    let version: Option<i16> = row.try_get("state_version").db_err()?;
    let verdict: Option<String> = row.try_get("verdict").db_err()?;
    let audit_state: Option<Vec<u8>> = row.try_get("audit_state").db_err()?;
    let audit_version: Option<i16> = row.try_get("audit_state_version").db_err()?;
    let audit_verdict: Option<String> = row.try_get("audit_verdict").db_err()?;
    Ok(HfFilePass {
        offset: u64::try_from(row.try_get::<i64, _>("offset").db_err()?).unwrap_or(0),
        sha_state: state.zip(version),
        verdict: verdict.as_deref().and_then(HfPassVerdict::parse),
        audit_offset: u64::try_from(row.try_get::<i64, _>("audit_offset").db_err()?).unwrap_or(0),
        audit_state: audit_state.zip(audit_version),
        audit_verdict: audit_verdict.as_deref().and_then(HfPassVerdict::parse),
    })
}
