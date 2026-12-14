//! RFC 0058 §5.2, §14 q57 on a real database: the proxied tree index's
//! lease fences every write, a takeover continues at the persisted cursor, a
//! page written twice counts once, and refusal and eviction drop the rows.
//!
//! A fresh database: migration 084 is new.
//!
//!   DATABASE_URL=postgresql://… cargo test -p batlehub-adapters --test it pg_huggingface_tree_index::

use crate::common;

use std::time::Duration;

use batlehub_adapters::db::packages::{PgPackageRepository, PoolOptions};
use batlehub_adapters::db::PgHuggingfaceRepoStore;
use batlehub_core::ports::{HfTreeEntry, HuggingfaceRepoStore};

const TTL: Duration = Duration::from_secs(60);

fn entry(path: &str, lfs: bool) -> HfTreeEntry {
    HfTreeEntry {
        path: path.to_owned(),
        size: 6,
        git_oid: "ce013625030ba8dba906f756967f9e9ca394464a".to_owned(),
        lfs_oid: lfs.then(|| "ab".repeat(32)),
        xet_hash: lfs.then(|| "x1".to_owned()),
    }
}

#[tokio::test]
async fn the_tree_index_lease_cursor_refusal_and_eviction() {
    let Some((url, name)) = common::fresh_database("hf_tree").await else {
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
    repo.run_migrations().await.expect("migrations");
    let pool = repo.pool();
    let s = PgHuggingfaceRepoStore::new(pool.clone());

    // One holder; another is refused and writes nothing.
    let walk = s.acquire_walk("hf", "o/r", "c", "a", TTL).await.unwrap();
    assert_eq!(walk.map(|w| (w.complete, w.entries)), Some((false, 0)));
    assert!(s
        .acquire_walk("hf", "o/r", "c", "b", TTL)
        .await
        .unwrap()
        .is_none());
    let x = [entry("x", false)];
    assert_eq!(
        s.put_page("hf", "o/r", "c", "b", TTL, &x, None)
            .await
            .unwrap(),
        None
    );

    // Pages upsert, and a page written again counts once.
    let page = [
        entry("config.json", false),
        entry("model.safetensors", true),
    ];
    assert_eq!(
        s.put_page("hf", "o/r", "c", "a", TTL, &page, Some("k1"))
            .await
            .unwrap(),
        Some(2)
    );
    assert_eq!(
        s.put_page("hf", "o/r", "c", "a", Duration::ZERO, &page, Some("k1"))
            .await
            .unwrap(),
        Some(2)
    );
    assert_eq!(s.count("hf", "o/r", "c").await.unwrap(), 2);
    assert_eq!(
        s.lookup("hf", "o/r", "c", "model.safetensors")
            .await
            .unwrap(),
        Some(entry("model.safetensors", true))
    );
    assert_eq!(s.lookup("hf", "o/r", "c", "nope").await.unwrap(), None);

    // `a`'s lease ran out with that page: `b` takes over at the cursor, `a`
    // can no longer finish.
    let taken = s
        .acquire_walk("hf", "o/r", "c", "b", TTL)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((taken.cursor.as_deref(), taken.entries), (Some("k1"), 2));
    assert!(!s.mark_complete("hf", "o/r", "c", "a").await.unwrap());
    assert!(s.mark_complete("hf", "o/r", "c", "b").await.unwrap());
    let st = s.state("hf", "o/r", "c").await.unwrap().unwrap();
    assert!(st.complete && st.cursor.is_none());
    assert!(s
        .acquire_walk("hf", "o/r", "c", "z", TTL)
        .await
        .unwrap()
        .is_none());

    // A refused commit keeps its marker and no rows.
    s.acquire_walk("hf", "o/r", "big", "a", TTL).await.unwrap();
    s.put_page("hf", "o/r", "big", "a", TTL, &page, None)
        .await
        .unwrap();
    assert!(s.mark_refused("hf", "o/r", "big", "a").await.unwrap());
    assert_eq!(s.count("hf", "o/r", "big").await.unwrap(), 0);
    assert!(s.state("hf", "o/r", "big").await.unwrap().unwrap().refused);

    // Eviction: idle commits of the registry, not one being walked, not
    // another registry's.
    s.acquire_walk("hf", "o/r", "walking", "a", TTL)
        .await
        .unwrap();
    s.acquire_walk("other", "o/r", "c", "a", Duration::ZERO)
        .await
        .unwrap();
    sqlx::query("UPDATE hf_tree_commits SET last_accessed_at = NOW() - INTERVAL '10 days'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(s.evict_idle("hf", 7).await.unwrap(), 2);
    assert!(s.state("hf", "o/r", "c").await.unwrap().is_none());
    assert_eq!(s.count("hf", "o/r", "c").await.unwrap(), 0);
    assert!(s.state("hf", "o/r", "walking").await.unwrap().is_some());
    assert!(s.state("other", "o/r", "c").await.unwrap().is_some());

    s.delete_commit("hf", "o/r", "walking").await.unwrap();
    assert!(s.state("hf", "o/r", "walking").await.unwrap().is_none());

    pool.close().await;
    common::drop_database(&name).await;
}
