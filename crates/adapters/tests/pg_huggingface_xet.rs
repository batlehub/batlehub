//! RFC 0058 §5.4.2, §6.3: the Xet read side's rows — CAS tokens stored by
//! their hash with the identity, expired ones unreadable and cleared, and the
//! tree index's lookup by Xet hash, the file pass's lease, checkpoint and
//! verdict, and the immutable terms — one behaviour run against the in-memory
//! store and against Postgres (migrations 086, 087).
//!
//!   DATABASE_URL=postgresql://… cargo test -p batlehub-adapters --test it pg_huggingface_xet::

use crate::common;

use std::time::Duration;

use batlehub_adapters::db::packages::{PgPackageRepository, PoolOptions};
use batlehub_adapters::db::PgHuggingfaceRepoStore;
use batlehub_core::entities::{Identity, Role};
use batlehub_core::ports::{
    HfCasToken, HfFilePass, HfIntegrityState, HfPassOrigin, HfPassVerdict, HfTreeEntry,
    HuggingfaceRepoStore, InMemoryHuggingfaceRepoStore, XetChunkRange, MAX_TERM_BLOCKS,
    XORB_URL_TTL,
};

const TTL: Duration = Duration::from_secs(60);

fn token(hash: &str, expires_in: i64) -> HfCasToken {
    HfCasToken {
        token_hash: hash.to_owned(),
        registry: "hf".to_owned(),
        repository: "org/model".to_owned(),
        commit: "c".repeat(40),
        identity: Identity {
            user_id: Some("alice".to_owned()),
            role: Role::User,
            auth_provider: Some("oidc".to_owned()),
            groups: vec!["ml".to_owned()],
        },
        expires_at: chrono::Utc::now() + chrono::Duration::seconds(expires_in),
    }
}

fn entry(path: &str, xet: Option<&str>) -> HfTreeEntry {
    HfTreeEntry {
        path: path.to_owned(),
        size: 6,
        git_oid: "ce013625030ba8dba906f756967f9e9ca394464a".to_owned(),
        lfs_oid: Some("ab".repeat(32)),
        xet_hash: xet.map(str::to_owned),
    }
}

async fn behaviour(s: &dyn HuggingfaceRepoStore) {
    s.issue_cas_token(&token("dead", -1)).await.unwrap();
    // Past XORB_URL_TTL: forgotten by the next issue.
    s.issue_cas_token(&token("gone", -3001)).await.unwrap();
    s.issue_cas_token(&token("live", 900)).await.unwrap();
    let row = s
        .cas_token("live", Duration::ZERO)
        .await
        .unwrap()
        .expect("live");
    assert_eq!(row.registry, "hf");
    assert_eq!(row.repository, "org/model");
    assert_eq!(row.commit, "c".repeat(40));
    assert_eq!(row.identity.user_id.as_deref(), Some("alice"));
    assert_eq!(row.identity.groups, vec!["ml".to_owned()]);
    assert_eq!(row.identity.auth_provider.as_deref(), Some("oidc"));
    assert!(s.cas_token("dead", Duration::ZERO).await.unwrap().is_none());
    // A xorb URL signed under it outlives the token (§5.4.2).
    assert!(s.cas_token("dead", XORB_URL_TTL).await.unwrap().is_some());
    assert!(s.cas_token("gone", XORB_URL_TTL).await.unwrap().is_none());
    assert!(s
        .cas_token("unknown", XORB_URL_TTL)
        .await
        .unwrap()
        .is_none());

    // The tree index by Xet hash: only this commit's rows answer.
    let (x1, x2) = ("1".repeat(64), "2".repeat(64));
    assert!(s
        .acquire_walk("hf", "org/model", "c1", "w", TTL)
        .await
        .unwrap()
        .is_some());
    let rows = [entry("a.bin", Some(&x1)), entry("b.txt", None)];
    s.put_page("hf", "org/model", "c1", "w", TTL, &rows, None)
        .await
        .unwrap();
    let hit = s.lookup_xet("hf", "org/model", "c1", &x1).await.unwrap();
    assert_eq!(hit.map(|e| e.path), Some("a.bin".to_owned()));
    assert!(s
        .lookup_xet("hf", "org/model", "c1", &x2)
        .await
        .unwrap()
        .is_none());
    assert!(s
        .lookup_xet("hf", "org/model", "c2", &x1)
        .await
        .unwrap()
        .is_none());
    assert!(s
        .lookup_xet("hg", "org/model", "c1", &x1)
        .await
        .unwrap()
        .is_none());

    passes(s, &x1).await;
    integrity(s, &x1).await;
    chunk_hashes(s).await;
}

/// §14 q63: each verified chunk's hash by (xorb, index), whichever file's
/// pass recorded it, a longer run of a term replacing a shorter one, and a
/// failed file's own deleted; a file keeps at most MAX_TERM_BLOCKS blocks.
async fn chunk_hashes(s: &dyn HuggingfaceRepoStore) {
    let (xorb, f1, f2) = ("9".repeat(64), "4".repeat(64), "5".repeat(64));
    let h = |b: u8, n: usize| vec![b; 32 * n];
    s.put_xet_chunk_hashes("hf", &f1, (&xorb, 10), &h(1, 2))
        .await
        .unwrap();
    s.put_xet_chunk_hashes("hf", &f1, (&xorb, 10), &h(1, 3))
        .await
        .unwrap();
    s.put_xet_chunk_hashes("hf", &f2, (&xorb, 20), &h(2, 2))
        .await
        .unwrap();
    let got = s
        .xet_chunk_hashes("hf", &xorb, XetChunkRange { start: 11, end: 21 })
        .await
        .unwrap();
    let mut seen: Vec<_> = got.iter().map(|(i, h)| (*i, h[0])).collect();
    seen.sort_unstable();
    assert_eq!(seen, [(11, 1), (12, 1), (20, 2)]);
    assert!(s
        .xet_chunk_hashes("hg", &xorb, XetChunkRange { start: 0, end: 99 })
        .await
        .unwrap()
        .is_empty());
    s.delete_xet_chunk_hashes("hf", &f1).await.unwrap();
    let left = s
        .xet_chunk_hashes("hf", &xorb, XetChunkRange { start: 0, end: 99 })
        .await
        .unwrap();
    let mut left: Vec<_> = left.into_keys().collect();
    left.sort_unstable();
    assert_eq!(left, [20, 21]);

    let many = "6".repeat(64);
    for b in 0..=MAX_TERM_BLOCKS {
        s.put_xet_terms("hf", &many, &format!("{b}-{b}"), "{}")
            .await
            .unwrap();
    }
    assert_eq!(
        s.xet_terms_of("hf", &many).await.unwrap().len(),
        MAX_TERM_BLOCKS as usize
    );
}

/// The console's reads of the passes (§14 q61): by the commits whose tree
/// names the file, and as a list of the open and the recently failed.
async fn integrity(s: &dyn HuggingfaceRepoStore, failed: &str) {
    let hf = ["hf".to_owned()];
    let by_commit = s
        .commit_integrity("hf", &["org/model".to_owned()])
        .await
        .unwrap();
    let seen: Vec<_> = by_commit
        .iter()
        .map(|r| {
            (
                r.origin.commit.as_str(),
                r.origin.path.as_str(),
                r.origin.size,
            )
        })
        .collect();
    assert_eq!(seen, [("c1", "a.bin", 6)]);
    assert_eq!(
        by_commit[0].pass.integrity(),
        HfIntegrityState::Sha256Mismatch
    );
    assert!(s
        .commit_integrity("hf", &["org/other".to_owned()])
        .await
        .unwrap()
        .is_empty());
    let listed = s
        .integrity_passes(&hf, Duration::from_secs(3600), 10)
        .await
        .unwrap();
    let files: Vec<_> = listed.iter().map(|r| r.file_hash.as_str()).collect();
    assert_eq!(files, [failed]);
    assert!(s
        .integrity_passes(&hf, Duration::ZERO, 10)
        .await
        .unwrap()
        .is_empty());
    // An open pass is listed whatever its age, with the file it was read for.
    let open = "3".repeat(64);
    let origin = HfPassOrigin {
        repository: "org/model".to_owned(),
        commit: "c9".to_owned(),
        path: "w.bin".to_owned(),
        size: 9,
    };
    s.take_file_pass("hf", &open, "z", TTL, &origin)
        .await
        .unwrap()
        .expect("taken");
    assert!(s
        .checkpoint_file_pass("hf", &open, "z", TTL, (4, b"fold", 2))
        .await
        .unwrap());
    let listed = s.integrity_passes(&hf, Duration::ZERO, 10).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].origin, origin);
    assert_eq!(listed[0].pass.integrity(), HfIntegrityState::Verifying);
    assert_eq!(listed[0].pass.progress(), 4);
    assert!(s
        .integrity_passes(&["hg".to_owned()], Duration::from_secs(3600), 10)
        .await
        .unwrap()
        .is_empty());
}

/// The SHA-256 audit behind a verified Xet hash (§14 q60): the pass is taken
/// again for it, its checkpoint is its own, and its mismatch fails the file.
async fn audit(s: &dyn HuggingfaceRepoStore, file: &str) {
    assert!(!s
        .checkpoint_file_audit("hf", file, "c", TTL, (1, b"early", 1))
        .await
        .unwrap());
    assert!(s
        .finish_file_pass("hf", file, "c", HfPassVerdict::Verified)
        .await
        .unwrap());
    let taken = s
        .take_file_pass("hf", file, "d", TTL, &HfPassOrigin::default())
        .await
        .unwrap();
    assert_eq!(
        taken.map(|p| p.verdict),
        Some(Some(HfPassVerdict::Verified))
    );
    assert!(!s
        .checkpoint_file_pass("hf", file, "d", TTL, (9, b"fold", 2))
        .await
        .unwrap());
    assert!(s
        .checkpoint_file_audit("hf", file, "d", Duration::ZERO, (3, b"sha", 1))
        .await
        .unwrap());
    let resumed = s
        .take_file_pass("hf", file, "e", TTL, &HfPassOrigin::default())
        .await
        .unwrap()
        .expect("open");
    assert_eq!(
        (resumed.audit_offset, resumed.audit_state),
        (3, Some((b"sha".to_vec(), 1)))
    );
    assert!(!s
        .finish_file_audit("hf", file, "d", HfPassVerdict::Verified)
        .await
        .unwrap());
    assert!(s
        .finish_file_audit("hf", file, "e", HfPassVerdict::Mismatch)
        .await
        .unwrap());
    let ended = s.file_pass("hf", file).await.unwrap().expect("row");
    assert_eq!(
        (ended.verdict, ended.audit_verdict),
        (Some(HfPassVerdict::Mismatch), Some(HfPassVerdict::Mismatch))
    );
    assert!(s
        .take_file_pass("hf", file, "f", TTL, &HfPassOrigin::default())
        .await
        .unwrap()
        .is_none());
    // A failed audit is final: no retry forgets it (§14 q62).
    assert!(!s
        .retry_mismatched_file_pass("hf", file, Duration::ZERO)
        .await
        .unwrap());
    assert!(s.file_pass("hf", file).await.unwrap().is_some());
}

/// The file pass (§5.4.2 I2): one holder at a time, a checkpoint only from
/// the holder, a released lease taken over with the checkpoint, a verdict
/// ends it for good. Then the terms, insert-only.
async fn passes(s: &dyn HuggingfaceRepoStore, file: &str) {
    assert!(s.file_pass("hf", file).await.unwrap().is_none());
    let fresh = s
        .take_file_pass("hf", file, "a", TTL, &HfPassOrigin::default())
        .await
        .unwrap();
    assert_eq!(fresh, Some(HfFilePass::default()));
    assert!(s
        .take_file_pass("hf", file, "b", TTL, &HfPassOrigin::default())
        .await
        .unwrap()
        .is_none());
    assert!(!s
        .checkpoint_file_pass("hf", file, "b", TTL, (5, b"x", 1))
        .await
        .unwrap());
    assert!(s
        .checkpoint_file_pass("hf", file, "a", Duration::ZERO, (7, b"state", 1))
        .await
        .unwrap());
    let resumed = s
        .take_file_pass("hf", file, "b", TTL, &HfPassOrigin::default())
        .await
        .unwrap();
    assert_eq!(
        resumed,
        Some(HfFilePass {
            offset: 7,
            sha_state: Some((b"state".to_vec(), 1)),
            verdict: None,
            ..HfFilePass::default()
        })
    );
    assert!(!s
        .finish_file_pass("hf", file, "a", HfPassVerdict::Verified)
        .await
        .unwrap());
    assert!(s
        .finish_file_pass("hf", file, "b", HfPassVerdict::Mismatch)
        .await
        .unwrap());
    let ended = s.file_pass("hf", file).await.unwrap().expect("row");
    assert_eq!(ended.verdict, Some(HfPassVerdict::Mismatch));
    assert!(s
        .take_file_pass("hf", file, "c", TTL, &HfPassOrigin::default())
        .await
        .unwrap()
        .is_none());
    assert!(s.file_pass("hg", file).await.unwrap().is_none());
    // A mismatch is forgotten only once it is old enough.
    assert!(!s
        .retry_mismatched_file_pass("hf", file, Duration::from_secs(3600))
        .await
        .unwrap());
    assert!(s
        .retry_mismatched_file_pass("hf", file, Duration::ZERO)
        .await
        .unwrap());
    assert!(s.file_pass("hf", file).await.unwrap().is_none());
    assert!(s
        .take_file_pass("hf", file, "c", TTL, &HfPassOrigin::default())
        .await
        .unwrap()
        .is_some());
    audit(s, file).await;

    s.put_xet_terms("hf", file, "0-9", "{\"a\":1}")
        .await
        .unwrap();
    s.put_xet_terms("hf", file, "0-9", "{\"b\":2}")
        .await
        .unwrap();
    s.put_xet_terms("hf", file, "10-19", "{\"c\":3}")
        .await
        .unwrap();
    assert_eq!(
        s.xet_terms("hf", file, "0-9").await.unwrap().as_deref(),
        Some("{\"a\":1}")
    );
    assert!(s.xet_terms("hf", file, "20-29").await.unwrap().is_none());
    assert_eq!(s.xet_terms_of("hf", file).await.unwrap().len(), 2);
    assert!(s.xet_terms_of("hg", file).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_in_memory_store_keeps_cas_tokens_and_finds_xet_hashes() {
    behaviour(&InMemoryHuggingfaceRepoStore::default()).await;
}

#[tokio::test]
async fn the_postgres_store_behaves_the_same_and_clears_expired_tokens() {
    let Some((url, name)) = common::fresh_database("hf_xet").await else {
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
    behaviour(&s).await;

    // Only the hash is stored; an issue cleared the row past XORB_URL_TTL
    // and kept the one its xorb URLs still need.
    let stored: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM hf_cas_tokens")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(stored.contains(&"dead".to_owned()) && stored.contains(&"live".to_owned()));
    assert!(
        !stored.contains(&"gone".to_owned()),
        "the row past its URLs is gone"
    );
    s.issue_cas_token(&token("next", 900)).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM hf_cas_tokens")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 3, "dead, live, next");

    pool.close().await;
    common::drop_database(&name).await;
}
