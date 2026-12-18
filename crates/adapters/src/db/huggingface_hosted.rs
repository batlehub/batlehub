//! The hosted half of [`PgHuggingfaceRepoStore`] (migration 085, RFC 0058
//! §5.6, §6.3): repositories, commits, trees, refs, upload tokens and
//! publisher pseudonyms. The trait methods in `huggingface.rs` delegate here.

use std::time::Duration;

use sqlx::postgres::PgRow;
use sqlx::{Postgres, Row, Transaction};

use batlehub_core::error::CoreError;
use batlehub_core::ports::{
    new_pseudonym, HfCommit, HfCommitOutcome, HfCommitWrite, HfGitEntry, HfGitFile, HfHostedRef,
    HfRefKind, HfRepository, HfSweepItem, HfUploadIssue, HfUploadLease, HfUploadToken,
};
use batlehub_core::services::protocols::huggingface::git::sort_entries;

use super::huggingface::PgHuggingfaceRepoStore;
use super::DbResultExt;

// `UPLOAD_TOKEN_IDLE` and `UPLOAD_TOKEN_MAX_AGE`, as SQL; pinned by a test.
macro_rules! expired {
    () => {
        "(completed_at IS NULL AND (last_part_at <= NOW() - INTERVAL '6 hours'
              OR issued_at <= NOW() - INTERVAL '24 hours'))"
    };
}
// An open token the per-publisher cap counts: staged bytes or a part in
// flight, since a client asks for every batch before its first part.
macro_rules! staged {
    () => {
        "completed_at IS NULL AND (next_part > 1 OR lease_expires_at > NOW())"
    };
}
macro_rules! token_cols {
    () => {
        concat!(
            "token_hash, registry, repository, oid, size, publisher, staging_key, reserved_bytes,
             next_part, hash_state, hash_state_version, completed_at IS NOT NULL AS completed, ",
            expired!(),
            " AS expired"
        )
    };
}

fn u64_of(row: &PgRow, col: &str) -> Result<u64, CoreError> {
    Ok(u64::try_from(row.try_get::<i64, _>(col).db_err()?).unwrap_or(0))
}

fn i64_of(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn token_of(row: &PgRow) -> Result<HfUploadToken, CoreError> {
    let state: Option<Vec<u8>> = row.try_get("hash_state").db_err()?;
    let version: Option<i16> = row.try_get("hash_state_version").db_err()?;
    Ok(HfUploadToken {
        token_hash: row.try_get("token_hash").db_err()?,
        registry: row.try_get("registry").db_err()?,
        repository: row.try_get("repository").db_err()?,
        oid: row.try_get("oid").db_err()?,
        size: u64_of(row, "size")?,
        publisher: row.try_get("publisher").db_err()?,
        staging_key: row.try_get("staging_key").db_err()?,
        reserved_bytes: u64_of(row, "reserved_bytes")?,
        next_part: u32::try_from(row.try_get::<i32, _>("next_part").db_err()?).unwrap_or(1),
        hash_state: state.zip(version),
        completed: row.try_get("completed").db_err()?,
        expired: row.try_get("expired").db_err()?,
    })
}

fn commit_of(row: &PgRow) -> Result<HfCommit, CoreError> {
    Ok(HfCommit {
        sha: row.try_get("commit_sha").db_err()?,
        parent: row.try_get("parent_sha").db_err()?,
        tree: row.try_get("tree_sha").db_err()?,
        pseudonym: row.try_get("pseudonym").db_err()?,
        committed_at: row.try_get("committed_at").db_err()?,
        message: row.try_get("message").db_err()?,
    })
}

fn entry_of(row: &PgRow) -> Result<HfGitEntry, CoreError> {
    let mode: String = row.try_get("mode").db_err()?;
    let file = if mode == "40000" {
        None
    } else {
        Some(HfGitFile {
            sha256: row
                .try_get::<Option<String>, _>("sha256")
                .db_err()?
                .unwrap_or_default(),
            size: u64::try_from(row.try_get::<Option<i64>, _>("size").db_err()?.unwrap_or(0))
                .unwrap_or(0),
            lfs: row.try_get("lfs").db_err()?,
        })
    };
    Ok(HfGitEntry {
        name: row.try_get("name").db_err()?,
        oid: row.try_get("oid").db_err()?,
        file,
    })
}

fn ref_of(row: &PgRow) -> Result<HfHostedRef, CoreError> {
    let kind: String = row.try_get("kind").db_err()?;
    Ok(HfHostedRef {
        kind: HfRefKind::parse(&kind)
            .ok_or_else(|| CoreError::Database(format!("hf_refs: kind {kind}")))?,
        name: row.try_get("name").db_err()?,
        commit: row.try_get("commit_sha").db_err()?,
    })
}

async fn write_commit(
    tx: &mut Transaction<'_, Postgres>,
    registry: &str,
    repo: &str,
    w: &HfCommitWrite,
) -> Result<(), CoreError> {
    let c = &w.commit;
    sqlx::query(
        "INSERT INTO hf_commits (registry, repository, commit_sha, parent_sha, tree_sha,
             pseudonym, committed_at, message, idempotency_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(registry)
    .bind(repo)
    .bind(&c.sha)
    .bind(&c.parent)
    .bind(&c.tree)
    .bind(&c.pseudonym)
    .bind(c.committed_at)
    .bind(&c.message)
    .bind(&w.idempotency_key)
    .execute(&mut **tx)
    .await
    .db_err()?;

    let rows = w
        .trees
        .iter()
        .flat_map(|t| t.entries.iter().map(move |e| (t, e)));
    let (mut sha, mut name, mut mode, mut oid) = (vec![], vec![], vec![], vec![]);
    let (mut sha256, mut size, mut lfs) = (vec![], vec![], vec![]);
    for (t, e) in rows {
        sha.push(t.sha.as_str());
        name.push(e.name.as_str());
        mode.push(if e.file.is_some() { "100644" } else { "40000" });
        oid.push(e.oid.as_str());
        sha256.push(e.file.as_ref().map(|f| f.sha256.as_str()));
        size.push(e.file.as_ref().map(|f| i64_of(f.size)));
        lfs.push(e.file.as_ref().is_some_and(|f| f.lfs));
    }
    sqlx::query(
        "INSERT INTO hf_trees (registry, repository, tree_sha, name, mode, oid, sha256, size, lfs)
         SELECT $1, $9, t, n, m, o, s, z, l
         FROM UNNEST($2::text[], $3::text[], $4::text[], $5::text[], $6::text[],
                     $7::bigint[], $8::bool[]) AS x(t, n, m, o, s, z, l)
         ON CONFLICT DO NOTHING",
    )
    .bind(registry)
    .bind(&sha)
    .bind(&name)
    .bind(&mode)
    .bind(&oid)
    .bind(&sha256)
    .bind(&size)
    .bind(&lfs)
    .bind(repo)
    .execute(&mut **tx)
    .await
    .db_err()?;

    let objs: Vec<&str> = w.objects.iter().map(|o| o.sha256.as_str()).collect();
    let sizes: Vec<i64> = w.objects.iter().map(|o| i64_of(o.size)).collect();
    sqlx::query(
        "INSERT INTO hf_repo_objects (registry, repository, sha256, size)
         SELECT $1, $2, s, z FROM UNNEST($3::text[], $4::bigint[]) AS x(s, z)
         ON CONFLICT DO NOTHING",
    )
    .bind(registry)
    .bind(repo)
    .bind(&objs)
    .bind(&sizes)
    .execute(&mut **tx)
    .await
    .db_err()?;
    // The content is referenced now: one of the committer's uploads of each
    // object, the least reserved, is converted; any other is the sweep's.
    sqlx::query(
        "DELETE FROM hf_upload_tokens WHERE token_hash IN (
             SELECT DISTINCT ON (oid) token_hash FROM hf_upload_tokens
              WHERE registry = $1 AND repository = $2 AND publisher = $4
                AND completed_at IS NOT NULL AND oid = ANY($3)
              ORDER BY oid, reserved_bytes, token_hash)",
    )
    .bind(registry)
    .bind(repo)
    .bind(&objs)
    .bind(&w.publisher)
    .execute(&mut **tx)
    .await
    .db_err()?;
    Ok(())
}

impl PgHuggingfaceRepoStore {
    pub(super) async fn hosted_create_repository(
        &self,
        registry: &str,
        repo: &HfRepository,
        initial: &HfCommitWrite,
    ) -> Result<bool, CoreError> {
        let mut tx = self.pool().begin().await.db_err()?;
        // A deleted name is never created again (RFC 0016).
        let created = sqlx::query(
            "INSERT INTO hf_repositories (registry, repository, repo_type, private, created_at)
             SELECT $1, $2, $3, $4, $5
              WHERE NOT EXISTS (SELECT 1 FROM hf_deleted_repositories
                                 WHERE registry = $1 AND repository = $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(registry)
        .bind(&repo.repository)
        .bind(&repo.repo_type)
        .bind(repo.private)
        .bind(repo.created_at)
        .execute(&mut *tx)
        .await
        .db_err()?;
        if created.rows_affected() != 1 {
            return Ok(false);
        }
        write_commit(&mut tx, registry, &repo.repository, initial).await?;
        sqlx::query(
            "INSERT INTO hf_refs (registry, repository, name, kind, commit_sha)
             VALUES ($1, $2, 'main', 'branch', $3)",
        )
        .bind(registry)
        .bind(&repo.repository)
        .bind(&initial.commit.sha)
        .execute(&mut *tx)
        .await
        .db_err()?;
        tx.commit().await.db_err()?;
        Ok(true)
    }

    pub(super) async fn hosted_repository(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Option<HfRepository>, CoreError> {
        let row = sqlx::query(
            "SELECT repository, repo_type, private, created_at FROM hf_repositories
             WHERE registry = $1 AND repository = $2",
        )
        .bind(registry)
        .bind(repository)
        .fetch_optional(self.pool())
        .await
        .db_err()?;
        row.map(|r| {
            Ok(HfRepository {
                repository: r.try_get("repository").db_err()?,
                repo_type: r.try_get("repo_type").db_err()?,
                private: r.try_get("private").db_err()?,
                created_at: r.try_get("created_at").db_err()?,
            })
        })
        .transpose()
    }

    pub(super) async fn hosted_owns_name(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<bool, CoreError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM hf_repositories
                             WHERE registry = $1 AND repository = $2)
                 OR EXISTS (SELECT 1 FROM hf_deleted_repositories
                             WHERE registry = $1 AND repository = $2)",
        )
        .bind(registry)
        .bind(repository)
        .fetch_one(self.pool())
        .await
        .db_err()
    }

    pub(super) async fn hosted_delete_repository(
        &self,
        registry: &str,
        repository: &str,
    ) -> Result<Option<Vec<HfUploadToken>>, CoreError> {
        let mut tx = self.pool().begin().await.db_err()?;
        let found: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM hf_repositories WHERE registry = $1 AND repository = $2 FOR UPDATE",
        )
        .bind(registry)
        .bind(repository)
        .fetch_optional(&mut *tx)
        .await
        .db_err()?;
        if found.is_none() {
            return Ok(None);
        }
        // The token hash is `released_token_hash` (core), spelled in SQL.
        sqlx::query(
            "INSERT INTO hf_upload_tokens (token_hash, registry, repository, oid, size,
                 publisher, staging_key, reserved_bytes, completed_at)
             SELECT 'deleted:' || registry || ':' || repository || ':' || sha256, registry,
                    repository, sha256,
                    0, '', '', 0, NOW()
               FROM hf_repo_objects WHERE registry = $1 AND repository = $2
             ON CONFLICT DO NOTHING",
        )
        .bind(registry)
        .bind(repository)
        .execute(&mut *tx)
        .await
        .db_err()?;
        let open = sqlx::query(concat!(
            "DELETE FROM hf_upload_tokens
              WHERE registry = $1 AND repository = $2 AND completed_at IS NULL
             RETURNING ",
            token_cols!()
        ))
        .bind(registry)
        .bind(repository)
        .fetch_all(&mut *tx)
        .await
        .db_err()?
        .iter()
        .map(token_of)
        .collect::<Result<Vec<_>, _>>()?;
        // Commits, refs and object rows go with it (ON DELETE CASCADE); trees
        // are content-addressed and shared across the registry, and stay.
        sqlx::query("DELETE FROM hf_repositories WHERE registry = $1 AND repository = $2")
            .bind(registry)
            .bind(repository)
            .execute(&mut *tx)
            .await
            .db_err()?;
        sqlx::query(
            "INSERT INTO hf_deleted_repositories (registry, repository) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(registry)
        .bind(repository)
        .execute(&mut *tx)
        .await
        .db_err()?;
        tx.commit().await.db_err()?;
        Ok(Some(open))
    }

    pub(super) async fn hosted_commit(
        &self,
        registry: &str,
        repo: &str,
        branch: &str,
        expected_parent: &str,
        w: &HfCommitWrite,
    ) -> Result<HfCommitOutcome, CoreError> {
        let mut tx = self.pool().begin().await.db_err()?;
        // The repository row first, as a delete takes it, then the branch
        // row, the lock that serialises the move (§14 q56): the commit row's
        // foreign key would take the first after the second, and a delete
        // holding it waits on the branch row its cascade reaches.
        let present: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM hf_repositories WHERE registry = $1 AND repository = $2
             FOR KEY SHARE",
        )
        .bind(registry)
        .bind(repo)
        .fetch_optional(&mut *tx)
        .await
        .db_err()?;
        if present.is_none() {
            return Ok(HfCommitOutcome::NoBranch);
        }
        let head = sqlx::query(
            "SELECT kind, commit_sha FROM hf_refs
             WHERE registry = $1 AND repository = $2 AND name = $3 FOR UPDATE",
        )
        .bind(registry)
        .bind(repo)
        .bind(branch)
        .fetch_optional(&mut *tx)
        .await
        .db_err()?;
        let replayed: Option<String> = sqlx::query_scalar(
            "SELECT commit_sha FROM hf_commits
             WHERE registry = $1 AND repository = $2 AND idempotency_key = $3",
        )
        .bind(registry)
        .bind(repo)
        .bind(&w.idempotency_key)
        .fetch_optional(&mut *tx)
        .await
        .db_err()?;
        if let Some(sha) = replayed {
            return Ok(HfCommitOutcome::Replayed(sha));
        }
        let head = match head {
            Some(row) if row.try_get::<String, _>("kind").db_err()? == "branch" => {
                row.try_get::<String, _>("commit_sha").db_err()?
            }
            _ => return Ok(HfCommitOutcome::NoBranch),
        };
        if head != expected_parent {
            return Ok(HfCommitOutcome::StaleParent { head });
        }
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM hf_commits
                 WHERE registry = $1 AND repository = $2 AND commit_sha = $3)",
        )
        .bind(registry)
        .bind(repo)
        .bind(&w.commit.sha)
        .fetch_one(&mut *tx)
        .await
        .db_err()?;
        if !exists {
            write_commit(&mut tx, registry, repo, w).await?;
        }
        sqlx::query(
            "UPDATE hf_refs SET commit_sha = $4
             WHERE registry = $1 AND repository = $2 AND name = $3 AND kind = 'branch'",
        )
        .bind(registry)
        .bind(repo)
        .bind(branch)
        .bind(&w.commit.sha)
        .execute(&mut *tx)
        .await
        .db_err()?;
        tx.commit().await.db_err()?;
        // Made on another branch this second: its parent is this head.
        Ok(match exists {
            true => HfCommitOutcome::Replayed(w.commit.sha.clone()),
            false => HfCommitOutcome::Created,
        })
    }

    pub(super) async fn hosted_get_commit(
        &self,
        registry: &str,
        repo: &str,
        sha: &str,
    ) -> Result<Option<HfCommit>, CoreError> {
        let row = sqlx::query(
            "SELECT commit_sha, parent_sha, tree_sha, pseudonym, committed_at, message
             FROM hf_commits WHERE registry = $1 AND repository = $2 AND commit_sha = $3",
        )
        .bind(registry)
        .bind(repo)
        .bind(sha)
        .fetch_optional(self.pool())
        .await
        .db_err()?;
        row.as_ref().map(commit_of).transpose()
    }

    pub(super) async fn hosted_get_tree(
        &self,
        registry: &str,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<HfGitEntry>, CoreError> {
        let rows = sqlx::query(
            "SELECT name, mode, oid, sha256, size, lfs FROM hf_trees
             WHERE registry = $1 AND repository = $3 AND tree_sha = $2",
        )
        .bind(registry)
        .bind(sha)
        .bind(repo)
        .fetch_all(self.pool())
        .await
        .db_err()?;
        let mut entries = rows.iter().map(entry_of).collect::<Result<Vec<_>, _>>()?;
        sort_entries(&mut entries);
        Ok(entries)
    }

    pub(super) async fn hosted_get_tree_entry(
        &self,
        registry: &str,
        repo: &str,
        tree: &str,
        name: &str,
    ) -> Result<Option<HfGitEntry>, CoreError> {
        let row = sqlx::query(
            "SELECT name, mode, oid, sha256, size, lfs FROM hf_trees
             WHERE registry = $1 AND repository = $4 AND tree_sha = $2 AND name = $3",
        )
        .bind(registry)
        .bind(tree)
        .bind(name)
        .bind(repo)
        .fetch_optional(self.pool())
        .await
        .db_err()?;
        row.as_ref().map(entry_of).transpose()
    }

    pub(super) async fn hosted_list_refs(
        &self,
        registry: &str,
        repo: &str,
    ) -> Result<Vec<HfHostedRef>, CoreError> {
        sqlx::query(
            "SELECT kind, name, commit_sha FROM hf_refs
             WHERE registry = $1 AND repository = $2 ORDER BY name",
        )
        .bind(registry)
        .bind(repo)
        .fetch_all(self.pool())
        .await
        .db_err()?
        .iter()
        .map(ref_of)
        .collect()
    }

    pub(super) async fn hosted_create_ref(
        &self,
        registry: &str,
        repo: &str,
        kind: HfRefKind,
        name: &str,
        commit: &str,
    ) -> Result<bool, CoreError> {
        if self
            .hosted_get_commit(registry, repo, commit)
            .await?
            .is_none()
        {
            return Err(CoreError::NotFound(format!("{repo}: no commit {commit}")));
        }
        let done = sqlx::query(
            "INSERT INTO hf_refs (registry, repository, name, kind, commit_sha)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(registry)
        .bind(repo)
        .bind(name)
        .bind(kind.as_str())
        .bind(commit)
        .execute(self.pool())
        .await
        .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn hosted_resolve_ref(
        &self,
        registry: &str,
        repo: &str,
        name: &str,
    ) -> Result<Option<HfHostedRef>, CoreError> {
        let row = sqlx::query(
            "SELECT kind, name, commit_sha FROM hf_refs
             WHERE registry = $1 AND repository = $2 AND name = $3",
        )
        .bind(registry)
        .bind(repo)
        .bind(name)
        .fetch_optional(self.pool())
        .await
        .db_err()?;
        row.as_ref().map(ref_of).transpose()
    }

    pub(super) async fn hosted_issue_upload_tokens(
        &self,
        registry: &str,
        issues: &[HfUploadIssue],
        max_open: u32,
    ) -> Result<bool, CoreError> {
        let publishers: std::collections::BTreeSet<&str> =
            issues.iter().map(|i| i.publisher.as_str()).collect();
        let mut tx = self.pool().begin().await.db_err()?;
        // Publishers in order, so two batches lock in the same order.
        for p in publishers {
            // Serialise the count and the insert per publisher, so two
            // concurrent batches cannot both pass the cap.
            sqlx::query(
                "SELECT pg_advisory_xact_lock(hashtextextended('hf_upload_tokens:' || $1, 0))",
            )
            .bind(p)
            .execute(&mut *tx)
            .await
            .db_err()?;
            let open: i64 = sqlx::query_scalar(concat!(
                "SELECT COUNT(*) FROM hf_upload_tokens WHERE publisher = $1 AND NOT ",
                expired!(),
                " AND ",
                staged!()
            ))
            .bind(p)
            .fetch_one(&mut *tx)
            .await
            .db_err()?;
            if open >= i64::from(max_open) {
                return Ok(false);
            }
        }
        let col = |f: fn(&HfUploadIssue) -> &str| issues.iter().map(f).collect::<Vec<_>>();
        let sizes: Vec<i64> = issues.iter().map(|i| i64_of(i.size)).collect();
        let reserved: Vec<i64> = issues.iter().map(|i| i64_of(i.reserved_bytes)).collect();
        sqlx::query(
            "INSERT INTO hf_upload_tokens (token_hash, registry, repository, oid, size,
                 publisher, staging_key, reserved_bytes)
             SELECT h, $1, r, o, s, p, k, b
             FROM UNNEST($2::text[], $3::text[], $4::text[], $5::bigint[], $6::text[],
                         $7::text[], $8::bigint[]) AS x(h, r, o, s, p, k, b)",
        )
        .bind(registry)
        .bind(col(|i| &i.token_hash))
        .bind(col(|i| &i.repository))
        .bind(col(|i| &i.oid))
        .bind(&sizes)
        .bind(col(|i| &i.publisher))
        .bind(col(|i| &i.staging_key))
        .bind(&reserved)
        .execute(&mut *tx)
        .await
        .db_err()?;
        tx.commit().await.db_err()?;
        Ok(true)
    }

    pub(super) async fn hosted_record_completed_upload(
        &self,
        registry: &str,
        i: &HfUploadIssue,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO hf_upload_tokens (token_hash, registry, repository, oid, size,
                 publisher, staging_key, reserved_bytes, completed_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW())",
        )
        .bind(&i.token_hash)
        .bind(registry)
        .bind(&i.repository)
        .bind(&i.oid)
        .bind(i64_of(i.size))
        .bind(&i.publisher)
        .bind(&i.staging_key)
        .bind(i64_of(i.reserved_bytes))
        .execute(self.pool())
        .await
        .db_err()?;
        Ok(())
    }

    pub(super) async fn hosted_completed_upload(
        &self,
        registry: &str,
        repository: &str,
        publisher: &str,
        oid: &str,
    ) -> Result<Option<u64>, CoreError> {
        let size: Option<i64> = sqlx::query_scalar(
            "SELECT size FROM hf_upload_tokens
              WHERE registry = $1 AND repository = $2 AND publisher = $3 AND oid = $4
                AND completed_at IS NOT NULL
              LIMIT 1",
        )
        .bind(registry)
        .bind(repository)
        .bind(publisher)
        .bind(oid)
        .fetch_optional(self.pool())
        .await
        .db_err()?;
        Ok(size.map(|s| u64::try_from(s).unwrap_or(0)))
    }

    pub(super) async fn hosted_open_upload_tokens(
        &self,
        publisher: &str,
    ) -> Result<u64, CoreError> {
        let n: i64 = sqlx::query_scalar(concat!(
            "SELECT COUNT(*) FROM hf_upload_tokens WHERE publisher = $1 AND completed_at IS NULL AND NOT ",
            expired!()
        ))
        .bind(publisher)
        .fetch_one(self.pool())
        .await
        .db_err()?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    pub(super) async fn hosted_upload_token(
        &self,
        token_hash: &str,
    ) -> Result<Option<HfUploadToken>, CoreError> {
        let row = sqlx::query(concat!(
            "SELECT ",
            token_cols!(),
            " FROM hf_upload_tokens WHERE token_hash = $1"
        ))
        .bind(token_hash)
        .fetch_optional(self.pool())
        .await
        .db_err()?;
        row.as_ref().map(token_of).transpose()
    }

    pub(super) async fn hosted_lease_upload(
        &self,
        token_hash: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<HfUploadLease, CoreError> {
        let row = sqlx::query(concat!(
            "UPDATE hf_upload_tokens
             SET lease_holder = $2, lease_expires_at = NOW() + make_interval(secs => $3)
             WHERE token_hash = $1 AND completed_at IS NULL AND NOT ",
            expired!(),
            " AND (lease_holder IS NULL OR lease_holder = $2 OR lease_expires_at <= NOW())
             RETURNING ",
            token_cols!()
        ))
        .bind(token_hash)
        .bind(holder)
        .bind(ttl.as_secs_f64())
        .fetch_optional(self.pool())
        .await
        .db_err()?;
        if let Some(row) = row {
            return Ok(HfUploadLease::Granted(token_of(&row)?));
        }
        Ok(match self.hosted_upload_token(token_hash).await? {
            None => HfUploadLease::Gone,
            Some(t) if t.completed => HfUploadLease::Completed(t),
            Some(t) if t.expired => HfUploadLease::Gone,
            Some(_) => HfUploadLease::Busy,
        })
    }

    pub(super) async fn hosted_record_part(
        &self,
        token_hash: &str,
        holder: &str,
        next_part: u32,
        hash_state: Option<(&[u8], i16)>,
    ) -> Result<bool, CoreError> {
        let done = sqlx::query(
            "UPDATE hf_upload_tokens
             SET next_part = $3, hash_state = $4, hash_state_version = $5,
                 last_part_at = NOW(), lease_holder = NULL, lease_expires_at = NULL
             WHERE token_hash = $1 AND lease_holder = $2 AND lease_expires_at > NOW()
               AND completed_at IS NULL",
        )
        .bind(token_hash)
        .bind(holder)
        .bind(i32::try_from(next_part).unwrap_or(i32::MAX))
        .bind(hash_state.map(|(s, _)| s))
        .bind(hash_state.map(|(_, v)| v))
        .execute(self.pool())
        .await
        .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn hosted_complete_upload(
        &self,
        token_hash: &str,
        holder: &str,
    ) -> Result<bool, CoreError> {
        let done = sqlx::query(
            "UPDATE hf_upload_tokens
             SET completed_at = NOW(), lease_holder = NULL, lease_expires_at = NULL
             WHERE token_hash = $1 AND lease_holder = $2 AND lease_expires_at > NOW()
               AND completed_at IS NULL",
        )
        .bind(token_hash)
        .bind(holder)
        .execute(self.pool())
        .await
        .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn hosted_release_upload(
        &self,
        token_hash: &str,
        holder: &str,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "UPDATE hf_upload_tokens SET lease_holder = NULL, lease_expires_at = NULL
             WHERE token_hash = $1 AND lease_holder = $2",
        )
        .bind(token_hash)
        .bind(holder)
        .execute(self.pool())
        .await
        .db_err()?;
        Ok(())
    }

    pub(super) async fn hosted_expire_upload_tokens(
        &self,
        registry: &str,
        limit: u32,
    ) -> Result<Vec<HfUploadToken>, CoreError> {
        sqlx::query(concat!(
            "DELETE FROM hf_upload_tokens WHERE token_hash IN (
                 SELECT token_hash FROM hf_upload_tokens WHERE registry = $1 AND ",
            expired!(),
            " LIMIT $2 FOR UPDATE SKIP LOCKED)
             RETURNING ",
            token_cols!()
        ))
        .bind(registry)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .db_err()?
        .iter()
        .map(token_of)
        .collect()
    }

    pub(super) async fn hosted_sweepable_uploads(
        &self,
        registry: &str,
        older_than: Duration,
        limit: u32,
    ) -> Result<Vec<HfSweepItem>, CoreError> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            token_cols!(),
            ", EXISTS (SELECT 1 FROM hf_repo_objects o
                       WHERE o.registry = t.registry AND o.sha256 = t.oid) AS referenced
             FROM hf_upload_tokens t
             WHERE registry = $1 AND completed_at < NOW() - make_interval(secs => $2)
               AND NOT EXISTS (SELECT 1 FROM hf_upload_tokens
                          WHERE registry = t.registry AND oid = t.oid
                            AND token_hash <> t.token_hash
                            AND ((completed_at IS NULL AND NOT ",
            expired!(),
            ") OR completed_at >= NOW() - make_interval(secs => $2)))
             ORDER BY token_hash LIMIT $3"
        ))
        .bind(registry)
        .bind(older_than.as_secs_f64())
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .db_err()?;
        rows.iter()
            .map(|r| {
                Ok(HfSweepItem {
                    token: token_of(r)?,
                    referenced: r.try_get("referenced").db_err()?,
                })
            })
            .collect()
    }

    pub(super) async fn hosted_delete_upload_token(
        &self,
        token_hash: &str,
    ) -> Result<bool, CoreError> {
        let done = sqlx::query("DELETE FROM hf_upload_tokens WHERE token_hash = $1")
            .bind(token_hash)
            .execute(self.pool())
            .await
            .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn hosted_publisher_pseudonym(
        &self,
        principal: &str,
    ) -> Result<String, CoreError> {
        sqlx::query(
            "INSERT INTO hf_publishers (principal, pseudonym) VALUES ($1, $2)
             ON CONFLICT (principal) DO NOTHING",
        )
        .bind(principal)
        .bind(new_pseudonym())
        .execute(self.pool())
        .await
        .db_err()?;
        sqlx::query_scalar("SELECT pseudonym FROM hf_publishers WHERE principal = $1")
            .bind(principal)
            .fetch_one(self.pool())
            .await
            .db_err()
    }

    pub(super) async fn hosted_erase_publisher(&self, principal: &str) -> Result<bool, CoreError> {
        let done = sqlx::query("DELETE FROM hf_publishers WHERE principal = $1")
            .bind(principal)
            .execute(self.pool())
            .await
            .db_err()?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn hosted_held_in(
        &self,
        registry: &str,
        sha256: &str,
        repositories: &[String],
    ) -> Result<bool, CoreError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM hf_repo_objects
                 WHERE registry = $1 AND sha256 = $2 AND repository = ANY($3))",
        )
        .bind(registry)
        .bind(sha256)
        .bind(repositories)
        .fetch_one(self.pool())
        .await
        .db_err()
    }

    pub(super) async fn hosted_holders(
        &self,
        registry: &str,
        sha256: &str,
        limit: u32,
    ) -> Result<Vec<String>, CoreError> {
        sqlx::query_scalar(
            "SELECT repository FROM hf_repo_objects
              WHERE registry = $1 AND sha256 = $2 ORDER BY repository LIMIT $3",
        )
        .bind(registry)
        .bind(sha256)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .db_err()
    }
}

#[cfg(test)]
mod tests {
    use batlehub_core::ports::{UPLOAD_TOKEN_IDLE, UPLOAD_TOKEN_MAX_AGE};

    #[test]
    fn the_sql_expiry_is_the_ports_constants() {
        assert_eq!(UPLOAD_TOKEN_IDLE.as_secs(), 6 * 3600);
        assert_eq!(UPLOAD_TOKEN_MAX_AGE.as_secs(), 24 * 3600);
        assert!(expired!().contains("'6 hours'") && expired!().contains("'24 hours'"));
    }
}
