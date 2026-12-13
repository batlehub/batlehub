//! The warm path's jobs on Postgres (RFC 0056 §6.5, §14 q19), beside the
//! head rows, so any replica answers a poll.

use async_trait::async_trait;
use sqlx::{PgPool, Row};

use batlehub_core::entities::GitWarmJob;
use batlehub_core::error::CoreError;
use batlehub_core::ports::GitWarmJobs;

use crate::db::DbResultExt;

#[derive(Clone)]
pub struct PgGitWarmJobs {
    pool: PgPool,
}

impl PgGitWarmJobs {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl GitWarmJobs for PgGitWarmJobs {
    async fn save(&self, job: &GitWarmJob) -> Result<(), CoreError> {
        let items = serde_json::to_value(&job.items)
            .map_err(|e| CoreError::Database(format!("git warm job items: {e}")))?;
        sqlx::query(
            "INSERT INTO git_warm_jobs (id, registry, created_at, finished_at, items) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (id) DO UPDATE SET finished_at = EXCLUDED.finished_at, items = EXCLUDED.items",
        )
        .bind(&job.id)
        .bind(&job.registry)
        .bind(job.created_at)
        .bind(job.finished_at)
        .bind(items)
        .execute(&self.pool)
        .await
        .db_err()?;
        if job.finished_at.is_none() {
            return Ok(());
        }
        // Pruned once per job, as it finishes: a week of history is plenty
        // for a poll; nothing reads older ones.
        sqlx::query("DELETE FROM git_warm_jobs WHERE created_at < NOW() - INTERVAL '7 days'")
            .execute(&self.pool)
            .await
            .db_err()?;
        Ok(())
    }

    async fn get(&self, id: &str) -> Result<Option<GitWarmJob>, CoreError> {
        let row = sqlx::query(
            "SELECT id, registry, created_at, finished_at, items FROM git_warm_jobs WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .db_err()?;
        row.map(|r| {
            let items: serde_json::Value = r.try_get("items").db_err()?;
            Ok(GitWarmJob {
                id: r.try_get("id").db_err()?,
                registry: r.try_get("registry").db_err()?,
                created_at: r.try_get("created_at").db_err()?,
                finished_at: r.try_get("finished_at").db_err()?,
                items: serde_json::from_value(items)
                    .map_err(|e| CoreError::Database(format!("git warm job items: {e}")))?,
            })
        })
        .transpose()
    }
}
