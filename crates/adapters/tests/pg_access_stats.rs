//! `package_access_stats` (migration 083) stays in step with access_events
//! through every writer: the batch, the single insert, the retention purge and
//! the audit trail's rewrite of a row.
//!
//!   DATABASE_URL=postgresql://… cargo test -p batlehub-adapters --test it pg_access_stats::

use crate::common;

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use batlehub_adapters::db::packages::PoolOptions;
use batlehub_adapters::db::PgPackageRepository;
use batlehub_core::entities::{
    AccessAction, AccessEvent, AccessResult, PackageFilter, PackageId, Role,
};
use batlehub_core::ports::PackageRepository;

async fn repo() -> Option<(PgPackageRepository, String)> {
    let url = common::require_db_url()?;
    let repo = PgPackageRepository::new(
        &url,
        PoolOptions {
            max_connections: 2,
            min_connections: 0,
            acquire_timeout_secs: 5,
        },
    )
    .await
    .expect("connect to postgres");
    repo.run_migrations().await.expect("run migrations");
    Some((repo, format!("stats-{}", Uuid::new_v4().simple())))
}

fn event(pkg: &PackageId, user: &str, result: AccessResult, at: DateTime<Utc>) -> AccessEvent {
    AccessEvent {
        action_raw: None,
        reason_code: None,
        id: Uuid::new_v4(),
        user_id: Some(user.to_owned()),
        user_role: Role::User,
        package_id: Some(pkg.clone()),
        action: AccessAction::Download,
        result,
        timestamp: at,
        ip_address: None,
        user_agent: None,
        throttled_count: None,
        detail: None,
    }
}

/// `(access_count, last_accessed, last_accessed_by)` as the listing shows them.
async fn listed(
    repo: &PgPackageRepository,
    reg: &str,
) -> (u64, Option<DateTime<Utc>>, Option<String>) {
    let rows = repo
        .list_packages(PackageFilter {
            registry: Some(reg.to_owned()),
            limit: 10,
            ..PackageFilter::new()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "one version listed");
    let r = &rows[0];
    (r.access_count, r.last_accessed, r.last_accessed_by.clone())
}

fn secs(t: Option<DateTime<Utc>>) -> Option<i64> {
    t.map(|t| t.timestamp())
}

#[tokio::test]
async fn the_counts_follow_the_batch_the_purge_and_a_rewrite() {
    let Some((repo, reg)) = repo().await else {
        return;
    };
    repo.start_access_batching();
    let pkg = PackageId::new(&reg, "pkg", "1.0.0");
    let now = Utc::now();
    let (old, mid, new) = (
        now - Duration::days(40),
        now - Duration::days(2),
        now - Duration::hours(1),
    );

    // One batch repeating the coordinate, a denial newest of all.
    for (user, at) in [("alice", old), ("bob", mid), ("bob", mid)] {
        repo.record_access(event(&pkg, user, AccessResult::Allowed, at))
            .await
            .unwrap();
    }
    let denied = AccessResult::Denied {
        reason: "no".into(),
    };
    repo.record_access(event(&pkg, "mallory", denied, new))
        .await
        .unwrap();
    repo.flush_access_events().await;

    let (count, last, by) = listed(&repo, &reg).await;
    assert_eq!(count, 4);
    assert_eq!(
        secs(last),
        Some(new.timestamp()),
        "the last access counts every outcome"
    );
    assert_eq!(
        by.as_deref(),
        Some("bob"),
        "the last *allowed* access names its user"
    );

    // A single-row insert lands too.
    let carol = now - Duration::minutes(5);
    repo.flush_access_events().await;
    sqlx::query(
        "INSERT INTO access_events (id, user_id, registry, package_name, package_version, action, outcome, created_at)
         VALUES ($1, 'carol', $2, 'pkg', '1.0.0', 'download', 'allowed', $3)",
    )
    .bind(Uuid::new_v4())
    .bind(&reg)
    .bind(carol)
    .execute(&repo.pool())
    .await
    .unwrap();
    let (count, _, by) = listed(&repo, &reg).await;
    assert_eq!(count, 5);
    assert_eq!(by.as_deref(), Some("carol"));

    // The audit trail pseudonymises carol's row.
    sqlx::query(
        "UPDATE access_events SET user_id = 'pseudo-1' WHERE registry = $1 AND user_id = 'carol'",
    )
    .bind(&reg)
    .execute(&repo.pool())
    .await
    .unwrap();
    assert_eq!(listed(&repo, &reg).await.2.as_deref(), Some("pseudo-1"));

    // Retention drops everything older than a week: alice's row.
    repo.purge_events_before(now - Duration::days(7))
        .await
        .unwrap();
    let (count, last, _) = listed(&repo, &reg).await;
    assert_eq!(count, 4);
    assert_eq!(
        secs(last),
        Some(carol.timestamp()),
        "the purge leaves the newest row"
    );

    // The newest allowed row goes: the user falls back to the one before.
    sqlx::query("DELETE FROM access_events WHERE registry = $1 AND user_id = 'pseudo-1'")
        .bind(&reg)
        .execute(&repo.pool())
        .await
        .unwrap();
    let (count, _, by) = listed(&repo, &reg).await;
    assert_eq!(count, 3);
    assert_eq!(by.as_deref(), Some("bob"));
}

#[tokio::test]
async fn a_batch_writes_one_status_row_per_coordinate() {
    let Some((repo, reg)) = repo().await else {
        return;
    };
    repo.start_access_batching();
    let pkg = PackageId::new(&reg, "pkg", "1.0.0");
    // A denial first must not stop the allowed repeat from creating the row.
    let denied = AccessResult::Denied {
        reason: "no".into(),
    };
    repo.record_access(event(&pkg, "a", denied, Utc::now()))
        .await
        .unwrap();
    for _ in 0..5 {
        repo.record_access(event(&pkg, "a", AccessResult::Allowed, Utc::now()))
            .await
            .unwrap();
    }
    repo.flush_access_events().await;
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM package_statuses WHERE registry = $1")
        .bind(&reg)
        .fetch_one(&repo.pool())
        .await
        .unwrap();
    assert_eq!(n, 1);
}

async fn file_rows_carry_the_version_count(repo: &dyn PackageRepository, reg: &str) {
    let version = PackageId::new(reg, "org/model", "c0ffee");
    for file in ["config.json", "model.safetensors", "model.safetensors"] {
        let pkg = version.clone().with_artifact(file);
        repo.record_access(event(&pkg, "a", AccessResult::Allowed, Utc::now()))
            .await
            .unwrap();
    }
    let rows = repo
        .list_packages(PackageFilter {
            registry: Some(reg.to_owned()),
            limit: 10,
            ..PackageFilter::new()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 2, "one status row per file");
    for r in &rows {
        assert_eq!(r.access_count, 3, "{:?}", r.package_id.artifact);
    }

    let blocked = batlehub_core::entities::PackageStatus::Blocked {
        reason: "pickle".into(),
        blocked_by: "admin".into(),
        blocked_at: Utc::now(),
    };
    repo.set_status(&version.clone().with_artifact("config.json"), blocked)
        .await
        .unwrap();
    let later = PackageId::new(reg, "org/model", "d00d").with_artifact("config.json");
    repo.record_access(event(&later, "a", AccessResult::Allowed, Utc::now()))
        .await
        .unwrap();
    let versions = repo.version_summaries(reg, "org/model", 500).await.unwrap();
    assert_eq!(versions.len(), 2, "one row per version: {versions:?}");
    assert_eq!(versions[0].package_id.version, "c0ffee");
    assert!(
        versions[0].status.is_blocked(),
        "a blocked file's row first"
    );
    assert_eq!(versions[0].access_count, 3);
    let first = repo.version_summaries(reg, "org/model", 1).await.unwrap();
    assert_eq!(first.len(), 1, "the cap counts versions, not files");
}

#[tokio::test]
async fn every_file_row_of_a_version_carries_the_version_count_in_both_stores() {
    let memory = batlehub_adapters::in_memory::InMemoryPackageRepository::new();
    file_rows_carry_the_version_count(memory.as_ref(), "files-mem").await;
    let Some((repo, reg)) = repo().await else {
        return;
    };
    file_rows_carry_the_version_count(&repo, &reg).await;
}
