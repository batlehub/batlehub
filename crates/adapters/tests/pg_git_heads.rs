//! RFC 0056 §5.4, §14 q11 on a real database: the mirror's head moves only by
//! the one statement that compares the generation it replaces and requires
//! the writer's `fill_leases` row live — never backwards, never under a lease
//! that expired, moved on, or is someone else's.
//!
//! Each test takes a fresh database: migration 079 is new, and the shared one
//! may serve binaries that do not know it.
//!
//!   DATABASE_URL=postgresql://… cargo test -p batlehub-adapters --test it pg_git_heads::

use crate::common;

use std::time::Duration;

use batlehub_adapters::db::packages::{PgPackageRepository, PoolOptions};
use batlehub_adapters::db::PgFillLeases;
use batlehub_adapters::git::layout::lease_key;
use batlehub_adapters::git::{HeadLease, PgGitHeads};
use batlehub_core::entities::{GitRepo, RegistryKind};
use batlehub_core::ports::{FillLeases, Taken};

struct Db {
    heads: PgGitHeads,
    pool: sqlx::PgPool,
    name: String,
}

impl Db {
    async fn drop(self) {
        self.pool.close().await;
        common::drop_database(&self.name).await;
    }
}

async fn db() -> Option<Db> {
    let Some((url, name)) = common::fresh_database("git_heads").await else {
        eprintln!("skipping: DATABASE_URL is not set");
        return None;
    };
    let repo = PgPackageRepository::new(
        &url,
        PoolOptions {
            max_connections: 4,
            min_connections: 0,
            acquire_timeout_secs: 10,
        },
    )
    .await
    .expect("connect");
    repo.run_migrations().await.expect("migrations");
    Some(Db {
        heads: PgGitHeads::new(repo.pool()),
        pool: repo.pool(),
        name,
    })
}

fn repo() -> GitRepo {
    GitRepo::parse(RegistryKind::Github, "gh", "RBenv/Ruby-Build").expect("repo")
}

async fn take(leases: &PgFillLeases, key: &str) -> uuid::Uuid {
    match leases.take(key, "test").await.expect("take") {
        Taken::Started { fill, .. } => fill,
        Taken::Running(s) => panic!("lease held: {s:?}"),
    }
}

#[tokio::test]
async fn the_head_moves_under_a_live_lease_and_supersedes_the_last_generation() {
    let Some(db) = db().await else { return };
    let leases = PgFillLeases::new(db.pool.clone());
    let r = repo();
    let key = lease_key(&r);
    let fill = take(&leases, &key).await;
    let lease = HeadLease { key: &key, fill };

    assert_eq!(db.heads.read(&r).await.unwrap(), None);
    let g1 = db.heads.next_generation().await.unwrap();
    let g2 = db.heads.next_generation().await.unwrap();
    assert!(g2 > g1);
    assert!(db.heads.advance(&r, None, g1, 0, lease).await.unwrap());
    assert!(db
        .heads
        .advance(&r, Some(g1), g2, 4096, lease)
        .await
        .unwrap());
    let head = db.heads.read(&r).await.unwrap().unwrap();
    assert_eq!(head.generation, Some(g2));
    assert_eq!(head.pack_bytes, 4096);
    assert!(head.fetched_at.is_some());
    let listed = db.heads.list_for(r.registry()).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(db
        .heads
        .list_for("no-such-registry")
        .await
        .unwrap()
        .is_empty());

    // Keyed lowercased (q17), and g1 stamped superseded, g2 not.
    let rows: Vec<(String, i64, bool)> = sqlx::query_as(
        "SELECT repo, generation, superseded_at IS NOT NULL FROM git_mirror_generations \
         ORDER BY generation",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let (g1, g2) = (g1 as i64, g2 as i64);
    assert_eq!(
        rows,
        [
            ("rbenv/ruby-build".to_owned(), g1, true),
            ("rbenv/ruby-build".to_owned(), g2, false)
        ]
    );
    db.drop().await;
}

#[tokio::test]
async fn refused_when_the_expected_generation_moved() {
    let Some(db) = db().await else { return };
    let leases = PgFillLeases::new(db.pool.clone());
    let r = repo();
    let key = lease_key(&r);
    let lease = HeadLease {
        key: &key,
        fill: take(&leases, &key).await,
    };
    let g1 = db.heads.next_generation().await.unwrap();
    let g2 = db.heads.next_generation().await.unwrap();
    let g3 = db.heads.next_generation().await.unwrap();
    assert!(db.heads.advance(&r, None, g1, 0, lease).await.unwrap());
    assert!(db.heads.advance(&r, Some(g1), g2, 0, lease).await.unwrap());

    // A writer that read g1 before the move publishes nothing.
    assert!(!db.heads.advance(&r, Some(g1), g3, 0, lease).await.unwrap());
    // Nor does one that believed no head existed.
    assert!(!db.heads.advance(&r, None, g3, 0, lease).await.unwrap());
    // Nor one expecting a head on a repository that has none.
    let other = GitRepo::parse(RegistryKind::Github, "gh", "pyenv/pyenv").unwrap();
    let other_key = lease_key(&other);
    let other_lease = HeadLease {
        key: &other_key,
        fill: take(&leases, &other_key).await,
    };
    assert!(!db
        .heads
        .advance(&other, Some(g1), g3, 0, other_lease)
        .await
        .unwrap());
    assert_eq!(db.heads.read(&other).await.unwrap(), None);
    assert_eq!(
        db.heads.read(&r).await.unwrap().unwrap().generation,
        Some(g2)
    );
    db.drop().await;
}

#[tokio::test]
async fn the_head_never_moves_backwards() {
    let Some(db) = db().await else { return };
    let leases = PgFillLeases::new(db.pool.clone());
    let r = repo();
    let key = lease_key(&r);
    let lease = HeadLease {
        key: &key,
        fill: take(&leases, &key).await,
    };
    let g1 = db.heads.next_generation().await.unwrap();
    let g2 = db.heads.next_generation().await.unwrap();
    assert!(db.heads.advance(&r, None, g2, 0, lease).await.unwrap());
    // An older number, even with the right expectation and a live lease.
    assert!(!db.heads.advance(&r, Some(g2), g1, 0, lease).await.unwrap());
    assert!(!db.heads.advance(&r, Some(g2), g2, 0, lease).await.unwrap());
    assert_eq!(
        db.heads.read(&r).await.unwrap().unwrap().generation,
        Some(g2)
    );
    db.drop().await;
}

#[tokio::test]
async fn refused_when_another_fill_holds_the_lease() {
    let Some(db) = db().await else { return };
    let leases = PgFillLeases::new(db.pool.clone());
    let r = repo();
    let key = lease_key(&r);
    let holder = take(&leases, &key).await;
    let g1 = db.heads.next_generation().await.unwrap();
    let intruder = HeadLease {
        key: &key,
        fill: uuid::Uuid::new_v4(),
    };
    assert!(!db.heads.advance(&r, None, g1, 0, intruder).await.unwrap());
    // A lease on another key does not count either.
    let wrong_key = HeadLease {
        key: "git:gh/pyenv/pyenv",
        fill: holder,
    };
    assert!(!db.heads.advance(&r, None, g1, 0, wrong_key).await.unwrap());
    assert_eq!(db.heads.read(&r).await.unwrap(), None);
    // The holder itself can.
    let lease = HeadLease {
        key: &key,
        fill: holder,
    };
    assert!(db.heads.advance(&r, None, g1, 0, lease).await.unwrap());
    db.drop().await;
}

/// The lease port's heartbeat fences on the fill id alone and never tests
/// expiry: a heartbeat that succeeded, then a pause past the TTL, must not
/// leave a window in which the head still moves.
#[tokio::test]
async fn refused_when_the_lease_expired_between_heartbeat_and_update() {
    let Some(db) = db().await else { return };
    let leases = PgFillLeases::with_ttl(db.pool.clone(), Duration::from_millis(300));
    let r = repo();
    let key = lease_key(&r);
    let fill = take(&leases, &key).await;
    let lease = HeadLease { key: &key, fill };
    let g1 = db.heads.next_generation().await.unwrap();
    assert!(leases.heartbeat(&key, fill).await.unwrap());
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!db.heads.advance(&r, None, g1, 0, lease).await.unwrap());
    assert!(!db.heads.touch(&r, g1, lease).await.unwrap());
    assert_eq!(db.heads.read(&r).await.unwrap(), None);

    // A holder that took the dead lease over publishes; the old one still cannot.
    let fresh = take(&leases, &key).await;
    let taken = HeadLease {
        key: &key,
        fill: fresh,
    };
    assert!(db.heads.advance(&r, None, g1, 0, taken).await.unwrap());
    let g2 = db.heads.next_generation().await.unwrap();
    assert!(!db.heads.advance(&r, Some(g1), g2, 0, lease).await.unwrap());
    db.drop().await;
}

#[tokio::test]
async fn touch_failure_and_publishing_rows() {
    let Some(db) = db().await else { return };
    let leases = PgFillLeases::new(db.pool.clone());
    let r = repo();
    let key = lease_key(&r);
    let lease = HeadLease {
        key: &key,
        fill: take(&leases, &key).await,
    };

    // A failure before any publish leaves a head with no generation.
    db.heads
        .record_failure(&r, &"x".repeat(2000))
        .await
        .unwrap();
    let head = db.heads.read(&r).await.unwrap().unwrap();
    assert_eq!(head.generation, None);
    assert_eq!(head.last_error.as_deref().map(str::len), Some(512));

    let g1 = db.heads.next_generation().await.unwrap();
    assert!(db.heads.advance(&r, None, g1, 0, lease).await.unwrap());
    let head = db.heads.read(&r).await.unwrap().unwrap();
    assert_eq!((head.generation, head.last_error), (Some(g1), None));
    assert!(db.heads.touch(&r, g1, lease).await.unwrap());
    assert!(!db.heads.touch(&r, g1 + 1, lease).await.unwrap());

    db.heads
        .record_publishing("git/gh/a/-/packs/p.pack", lease)
        .await
        .unwrap();
    db.heads
        .record_publishing("git/gh/a/-/packs/p.pack", lease)
        .await
        .unwrap();
    db.heads
        .record_publishing("git/gh/a/-/packs/p.idx", lease)
        .await
        .unwrap();
    assert_eq!(db.heads.forget_publishing(lease).await.unwrap(), 2);
    db.drop().await;
}
