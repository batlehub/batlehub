//! PostgreSQL stores for the forge ports (RFC 0019 §5.2): remembered ref
//! resolutions and the shared rate-limit budget.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::Utc;
use sqlx::{PgPool, Row};

use batlehub_core::entities::RefKind;
use batlehub_core::error::CoreError;
use batlehub_core::ports::{
    budget_allows, BudgetRole, RateLimitBudget, RateLimitObservation, RefResolutionRepository,
    StoredRefResolution,
};

use super::DbResultExt;

/// `ref_resolutions` (migration 047).
pub struct PgRefResolutionRepository {
    pool: PgPool,
}

impl PgRefResolutionRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl RefResolutionRepository for PgRefResolutionRepository {
    async fn get(
        &self,
        registry: &str,
        owner_repo: &str,
        git_ref: &str,
    ) -> Result<Option<StoredRefResolution>, CoreError> {
        let row = sqlx::query(
            "SELECT ref_kind, sha, resolved_at, previous_sha
             FROM ref_resolutions
             WHERE registry = $1 AND owner_repo = $2 AND git_ref = $3",
        )
        .bind(registry)
        .bind(owner_repo.to_ascii_lowercase())
        .bind(git_ref)
        .fetch_optional(&self.pool)
        .await
        .db_err()?;
        row.as_ref().map(stored).transpose()
    }

    async fn get_many(
        &self,
        registry: &str,
        owner_repo: &str,
        git_refs: &[String],
    ) -> Result<HashMap<String, StoredRefResolution>, CoreError> {
        if git_refs.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query(
            "SELECT git_ref, ref_kind, sha, resolved_at, previous_sha
             FROM ref_resolutions
             WHERE registry = $1 AND owner_repo = $2 AND git_ref = ANY($3)",
        )
        .bind(registry)
        .bind(owner_repo.to_ascii_lowercase())
        .bind(git_refs)
        .fetch_all(&self.pool)
        .await
        .db_err()?;
        rows.iter()
            .map(|row| Ok((row.get::<String, _>("git_ref"), stored(row)?)))
            .collect()
    }

    async fn list_for_repo(
        &self,
        registry: &str,
        owner_repo: &str,
    ) -> Result<Vec<(String, StoredRefResolution)>, CoreError> {
        let rows = sqlx::query(
            "SELECT git_ref, ref_kind, sha, resolved_at, previous_sha
             FROM ref_resolutions
             WHERE registry = $1 AND owner_repo = $2
             ORDER BY resolved_at DESC, git_ref
             LIMIT 200",
        )
        .bind(registry)
        .bind(owner_repo.to_ascii_lowercase())
        .fetch_all(&self.pool)
        .await
        .db_err()?;
        rows.iter()
            .map(|row| Ok((row.get::<String, _>("git_ref"), stored(row)?)))
            .collect()
    }

    async fn upsert(
        &self,
        registry: &str,
        owner_repo: &str,
        git_ref: &str,
        resolution: &StoredRefResolution,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO ref_resolutions
                 (registry, owner_repo, git_ref, ref_kind, sha, resolved_at, previous_sha)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (registry, owner_repo, git_ref) DO UPDATE SET
                 ref_kind = EXCLUDED.ref_kind,
                 sha = EXCLUDED.sha,
                 resolved_at = EXCLUDED.resolved_at,
                 previous_sha = EXCLUDED.previous_sha",
        )
        .bind(registry)
        .bind(owner_repo.to_ascii_lowercase())
        .bind(git_ref)
        .bind(resolution.kind.as_str())
        .bind(&resolution.sha)
        .bind(resolution.resolved_at)
        .bind(&resolution.previous)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }

    async fn upsert_many(
        &self,
        registry: &str,
        owner_repo: &str,
        rows: &[(String, StoredRefResolution)],
    ) -> Result<(), CoreError> {
        if rows.is_empty() {
            return Ok(());
        }
        let refs: Vec<&str> = rows.iter().map(|(r, _)| r.as_str()).collect();
        let kinds: Vec<&str> = rows.iter().map(|(_, v)| v.kind.as_str()).collect();
        let shas: Vec<&str> = rows.iter().map(|(_, v)| v.sha.as_str()).collect();
        let at: Vec<chrono::DateTime<Utc>> = rows.iter().map(|(_, v)| v.resolved_at).collect();
        let previous: Vec<Option<&str>> = rows.iter().map(|(_, v)| v.previous.as_deref()).collect();
        sqlx::query(
            "INSERT INTO ref_resolutions
                 (registry, owner_repo, git_ref, ref_kind, sha, resolved_at, previous_sha)
             SELECT $1, $2, r.git_ref, r.ref_kind, r.sha, r.resolved_at, r.previous_sha
             FROM UNNEST($3::text[], $4::text[], $5::text[], $6::timestamptz[], $7::text[])
                  AS r(git_ref, ref_kind, sha, resolved_at, previous_sha)
             ON CONFLICT (registry, owner_repo, git_ref) DO UPDATE SET
                 ref_kind = EXCLUDED.ref_kind,
                 sha = EXCLUDED.sha,
                 resolved_at = EXCLUDED.resolved_at,
                 previous_sha = EXCLUDED.previous_sha",
        )
        .bind(registry)
        .bind(owner_repo.to_ascii_lowercase())
        .bind(&refs)
        .bind(&kinds)
        .bind(&shas)
        .bind(&at)
        .bind(&previous)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }
}

fn stored(row: &sqlx::postgres::PgRow) -> Result<StoredRefResolution, CoreError> {
    let kind: String = row.get("ref_kind");
    let kind: RefKind = kind
        .parse()
        .map_err(|e: String| CoreError::Other(anyhow::anyhow!("ref_resolutions: {e}")))?;
    Ok(StoredRefResolution {
        kind,
        sha: row.get("sha"),
        resolved_at: row.get("resolved_at"),
        previous: row.try_get("previous_sha").ok(),
    })
}

/// `rate_limit_budget` (migration 048).
pub struct PgRateLimitBudget {
    pool: PgPool,
}

impl PgRateLimitBudget {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl RateLimitBudget for PgRateLimitBudget {
    async fn acquire(
        &self,
        registry: &str,
        token_fingerprint: &str,
        role: BudgetRole,
    ) -> Result<bool, CoreError> {
        let row = sqlx::query(
            "SELECT remaining, rate_limit, reset_at
             FROM rate_limit_budget
             WHERE registry = $1 AND token_fingerprint = $2",
        )
        .bind(registry)
        .bind(token_fingerprint)
        .fetch_optional(&self.pool)
        .await
        .db_err()?;
        let observation = row.map(|r| RateLimitObservation {
            remaining: r.get("remaining"),
            limit: r.get("rate_limit"),
            reset_at: r.get("reset_at"),
        });
        Ok(budget_allows(observation, role, Utc::now()))
    }

    async fn observe(
        &self,
        registry: &str,
        token_fingerprint: &str,
        observation: RateLimitObservation,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO rate_limit_budget
                 (registry, token_fingerprint, remaining, rate_limit, reset_at, observed_at)
             VALUES ($1, $2, $3, $4, $5, NOW())
             ON CONFLICT (registry, token_fingerprint) DO UPDATE SET
                 remaining = EXCLUDED.remaining,
                 rate_limit = EXCLUDED.rate_limit,
                 reset_at = EXCLUDED.reset_at,
                 observed_at = NOW()",
        )
        .bind(registry)
        .bind(token_fingerprint)
        .bind(observation.remaining)
        .bind(observation.limit)
        .bind(observation.reset_at)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }
}
