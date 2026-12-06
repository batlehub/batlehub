//! RFC 0048-bis R10 for a follower, on a real database: a polling follower
//! survives a failed row read and keeps following the fill.
//!
//! Its own database: it takes `fill_leases` away from every connection for a
//! moment, and every other file of this test crate runs in the same process. Its stores share no listener, so the follower polls.
//!
//!   DATABASE_URL=postgresql://… cargo test -p batlehub-adapters --test it pg_fill_leases_poll::

use crate::common;

use std::time::Duration;

use futures::StreamExt;

use batlehub_adapters::db::packages::{PgPackageRepository, PoolOptions};
use batlehub_adapters::db::PgFillLeases;
use batlehub_core::ports::{FillLeases, Phase, Taken};

/// A database outage shorter than the lease costs the follower nothing: its
/// failed polls are retried, its stream neither ends nor errors, and it
/// reports the holder's next commit and the end once the table is back.
#[tokio::test]
async fn a_polling_follower_survives_a_failed_row_read() {
    let Some((url, db)) = common::fresh_database("fillpoll").await else {
        eprintln!("skipping: DATABASE_URL is not set");
        return;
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
    let caches = repo.read_caches();
    repo.run_migrations().await.expect("migrations");
    let pool = repo.pool();
    let ttl = Duration::from_secs(10);
    let holder = PgFillLeases::with_ttl(pool.clone(), ttl);
    let follower = PgFillLeases::with_ttl(pool.clone(), ttl);
    let k = format!("artifact:fill-poll/{}/1.0", uuid::Uuid::new_v4().simple());
    let Taken::Started { fill, .. } = holder.take(&k, "a").await.unwrap() else {
        panic!("a fresh key is taken")
    };
    assert!(holder.commit(&k, fill, 1).await.unwrap());

    assert!(!caches.live(), "the follower polls");
    let mut follow = follower.follow(&k, fill);
    assert_eq!(follow.next().await.unwrap().unwrap().committed, 1);

    // Every read of the row fails for ~2.5 s: two or three of the follower's
    // one-a-second polls, well inside its 10 s lease.
    sqlx::query("ALTER TABLE fill_leases RENAME TO fill_leases_off")
        .execute(&pool)
        .await
        .unwrap();
    let during = tokio::time::timeout(Duration::from_millis(2500), follow.next()).await;
    sqlx::query("ALTER TABLE fill_leases_off RENAME TO fill_leases")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        during.is_err(),
        "the follow neither ended nor errored on a failed read: {during:?}"
    );

    assert!(holder.commit(&k, fill, 2).await.unwrap());
    let s = tokio::time::timeout(Duration::from_secs(5), follow.next())
        .await
        .expect("the next poll reads the row again")
        .unwrap()
        .unwrap();
    assert_eq!((s.committed, s.phase), (2, Phase::Filling));
    assert!(holder.finish(&k, fill, Phase::Done).await.unwrap());
    let s = tokio::time::timeout(Duration::from_secs(5), follow.next())
        .await
        .expect("the end is read too")
        .unwrap()
        .unwrap();
    assert_eq!(s.phase, Phase::Done);

    drop((follow, holder, follower, pool, repo));
    common::drop_database(&db).await;
}
