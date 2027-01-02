//! The explore queries' group filter against real SQL (RFC 0059 §4.5): the
//! listing and its count apply the same prefixes, a `_` or `%` in a group is a
//! character and not a wildcard, and an empty prefix list matches nothing.
//!
//!   DATABASE_URL=postgresql://batlehub:changeme@localhost/batlehub \
//!     cargo test -p batlehub-adapters --test it pg_explore_group::

use crate::common;

use std::sync::atomic::{AtomicU64, Ordering};

use batlehub_adapters::db::packages::PoolOptions;
use batlehub_adapters::db::PgPackageRepository;
use batlehub_core::{
    entities::{AccessEvent, ExploreFilter, ExploreSortBy, ExploreViewer, PackageId, Role},
    ports::PackageRepository,
};

static TEST_ID: AtomicU64 = AtomicU64::new(0);

async fn repo(url: &str) -> (PgPackageRepository, String) {
    let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
    let repo = PgPackageRepository::new(
        url,
        PoolOptions {
            max_connections: 4,
            min_connections: 1,
            acquire_timeout_secs: 10,
        },
    )
    .await
    .expect("connect to postgres");
    repo.run_migrations().await.expect("run migrations");
    (repo, format!("grp-{}-{id}", std::process::id()))
}

async fn seed(repo: &PgPackageRepository, registry: &str, names: &[&str]) {
    for name in names {
        repo.record_access(AccessEvent::allowed_download(
            PackageId::new(registry, *name, "1.0.0"),
            Some("user-1".to_owned()),
            Role::User,
        ))
        .await
        .expect("record access");
    }
}

/// The names listed and the total counted, for one group filter.
async fn listed(
    repo: &PgPackageRepository,
    registry: &str,
    prefixes: Option<Vec<String>>,
) -> (Vec<String>, u64) {
    let filter = ExploreFilter {
        registry: Some(registry.to_owned()),
        group_prefixes: prefixes,
        sort_by: ExploreSortBy::Name,
        limit: 100,
        viewer: ExploreViewer {
            is_admin: true,
            is_authenticated: true,
            groups: vec![],
            user: None,
        },
        ..ExploreFilter::default()
    };
    let rows = repo.explore_packages(filter.clone()).await.expect("list");
    let total = repo.count_explore_packages(filter).await.expect("count");
    let mut names: Vec<String> = rows.into_iter().map(|e| e.name).collect();
    names.sort();
    (names, total)
}

#[tokio::test]
async fn the_group_filter_lists_and_counts_the_same_rows() {
    let Some(url) = common::require_db_url() else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let (repo, reg) = repo(&url).await;
    seed(
        &repo,
        &reg,
        &[
            "org.acme:lib",
            "org.acme:util",
            "org.acmecorp:x",
            "com.other:y",
        ],
    )
    .await;

    let (names, total) = listed(&repo, &reg, Some(vec![format!("{reg}/org.acme:")])).await;
    assert_eq!(names, ["org.acme:lib", "org.acme:util"]);
    assert_eq!(total, 2);

    let (names, total) = listed(&repo, &reg, None).await;
    assert_eq!(names.len(), 4, "no filter is the whole registry: {names:?}");
    assert_eq!(total, 4);

    let (names, total) = listed(&repo, &reg, Some(vec![])).await;
    assert!(
        names.is_empty(),
        "an empty prefix list matches nothing: {names:?}"
    );
    assert_eq!(total, 0);
}

/// `LIKE` would read `_` as any character and `%` as any run; `starts_with`
/// reads them as themselves.
#[tokio::test]
async fn like_metacharacters_in_a_group_are_literal() {
    let Some(url) = common::require_db_url() else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let (repo, reg) = repo(&url).await;
    seed(&repo, &reg, &["a_b:lib", "axb:lib", "a%b:lib", "azzb:lib"]).await;

    let (names, _) = listed(&repo, &reg, Some(vec![format!("{reg}/a_b:")])).await;
    assert_eq!(names, ["a_b:lib"]);
    let (names, _) = listed(&repo, &reg, Some(vec![format!("{reg}/a%b:")])).await;
    assert_eq!(names, ["a%b:lib"]);
}

/// A prefix names its registry: the same group in another registry is not a
/// match, however its names start.
#[tokio::test]
async fn a_prefix_is_scoped_to_its_registry() {
    let Some(url) = common::require_db_url() else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let (repo, reg) = repo(&url).await;
    let other = format!("{reg}-other");
    seed(&repo, &reg, &["org.acme:lib"]).await;
    seed(&repo, &other, &["org.acme:lib"]).await;

    let (names, total) = listed(&repo, &reg, Some(vec![format!("{other}/org.acme:")])).await;
    assert!(names.is_empty(), "{names:?}");
    assert_eq!(total, 0);
}
