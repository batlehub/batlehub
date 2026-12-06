//! `list_packages` stops counting a version's downloads at `ACCESS_COUNT_CAP`.
//!
//! The count used to walk every `access_events` index entry of every listed
//! version, so the admin listing was as slow as its most-downloaded row (a
//! culprit-sql scan after a soak: 2.5 ms and 677 pages to return one row). It
//! now reads at most one past the cap and says when it stopped.
//!
//!   DATABASE_URL=postgresql://… cargo test -p batlehub-adapters --test it pg_access_count_cap::

use crate::common;

use batlehub_adapters::db::packages::PoolOptions;
use batlehub_adapters::db::PgPackageRepository;
use batlehub_core::entities::{PackageFilter, ACCESS_COUNT_CAP};
use batlehub_core::ports::PackageRepository;

fn db_url() -> Option<String> {
    common::require_db_url()
}

/// One listed version with `n` downloads, the newest an hour ago.
async fn seed(pool: &sqlx::PgPool, reg: &str, version: &str, n: i64) {
    sqlx::query(
        "INSERT INTO package_statuses (id, registry, package_name, package_version, status)
         VALUES (gen_random_uuid(), $1, 'popular', $2, 'available')",
    )
    .bind(reg)
    .bind(version)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO access_events
             (id, registry, package_name, package_version, action, outcome, created_at)
         SELECT gen_random_uuid(), $1, 'popular', $2, 'download', 'allowed',
                NOW() - interval '1 hour' - make_interval(secs => g)
         FROM generate_series(0, $3 - 1) AS g",
    )
    .bind(reg)
    .bind(version)
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_listing_counts_up_to_the_cap_and_says_when_it_stopped() {
    let Some(url) = db_url() else {
        eprintln!("skipping: DATABASE_URL is not set");
        return;
    };
    let repo = PgPackageRepository::new(
        &url,
        PoolOptions {
            max_connections: 2,
            min_connections: 0,
            acquire_timeout_secs: 10,
        },
    )
    .await
    .expect("connect");
    repo.run_migrations().await.expect("migrations");
    let reg = format!("cap-{}", std::process::id());
    let cap = ACCESS_COUNT_CAP as i64;
    seed(&repo.pool(), &reg, "1.0.0", 3).await;
    seed(&repo.pool(), &reg, "2.0.0", cap).await;
    seed(&repo.pool(), &reg, "3.0.0", cap + 5).await;

    let rows = repo
        .list_packages(PackageFilter {
            registry: Some(reg.clone()),
            limit: 10,
            ..PackageFilter::new()
        })
        .await
        .unwrap();
    let got: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r.package_id.version.as_str(),
                r.access_count,
                r.access_count_capped,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("1.0.0", 3, false),
            ("2.0.0", ACCESS_COUNT_CAP, false),
            ("3.0.0", ACCESS_COUNT_CAP, true),
        ],
        "exact below and at the cap, capped and flagged above it"
    );
    // The newest download, not the cap's last counted one.
    for r in &rows {
        let ago = chrono::Utc::now() - r.last_accessed.expect("last_accessed");
        assert!(
            ago.num_minutes() <= 61,
            "{} last accessed {ago} ago",
            r.package_id.version
        );
    }
}
