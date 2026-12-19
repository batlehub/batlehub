//! RFC 0058 §5.6, §6.3: the hosted side of `HuggingfaceRepoStore`, one
//! behaviour run against the in-memory store and against Postgres, so the two
//! answer the same: repository creation, the commit transaction (idempotency,
//! stale parent, missing branch), insert-only refs, trees, held objects, the
//! upload-token lifecycle and its sweep, and the publisher pseudonym.
//!
//!   DATABASE_URL=postgresql://… cargo test -p batlehub-adapters --test it pg_huggingface_hosted::

use crate::common;

use std::time::Duration;

use batlehub_adapters::db::packages::{PgPackageRepository, PoolOptions};
use batlehub_adapters::db::{lead_once, PgHuggingfaceRepoStore};
use batlehub_core::error::CoreError;
use batlehub_core::ports::{
    HfCommit, HfCommitOutcome, HfCommitWrite, HfGitEntry, HfGitFile, HfGitTree, HfHeldObject,
    HfRefKind, HfRepository, HfUploadIssue, HfUploadLease, HuggingfaceRepoStore,
    InMemoryHuggingfaceRepoStore,
};
use batlehub_core::services::protocols::huggingface::git::{
    blob_id, commit_id, commit_message, tree_id, MODEL_GITATTRIBUTES,
};

const R: &str = "hf";
const REPO: &str = "org/model";
const TTL: Duration = Duration::from_secs(60);

fn file_tree(name: &str, body: &[u8], sha256: &str) -> HfGitTree {
    let mut entries = vec![HfGitEntry {
        name: ".gitattributes".to_owned(),
        oid: blob_id(MODEL_GITATTRIBUTES.as_bytes()),
        file: Some(HfGitFile {
            sha256: "ga".to_owned(),
            size: MODEL_GITATTRIBUTES.len() as u64,
            lfs: false,
        }),
    }];
    if !name.is_empty() {
        entries.push(HfGitEntry {
            name: name.to_owned(),
            oid: blob_id(body),
            file: Some(HfGitFile {
                sha256: sha256.to_owned(),
                size: body.len() as u64,
                lfs: true,
            }),
        });
    }
    HfGitTree {
        sha: tree_id(&entries).expect("tree"),
        entries,
    }
}

fn write(parent: Option<&str>, tree: HfGitTree, key: &str, objects: &[&str]) -> HfCommitWrite {
    let mut commit = HfCommit {
        sha: String::new(),
        parent: parent.map(str::to_owned),
        tree: tree.sha.clone(),
        pseudonym: "hf-0000".to_owned(),
        committed_at: 1_765_670_400,
        message: commit_message(key, None),
    };
    commit.sha = commit_id(&commit, R);
    HfCommitWrite {
        commit,
        trees: vec![tree],
        objects: objects
            .iter()
            .map(|s| HfHeldObject {
                sha256: (*s).to_owned(),
                size: 1,
            })
            .collect(),
        idempotency_key: key.to_owned(),
        publisher: "alice".to_owned(),
    }
}

fn issue(hash: &str, oid: &str, publisher: &str) -> HfUploadIssue {
    HfUploadIssue {
        token_hash: hash.to_owned(),
        repository: REPO.to_owned(),
        oid: oid.to_owned(),
        size: 10,
        publisher: publisher.to_owned(),
        staging_key: format!("staging:{hash}"),
        reserved_bytes: 10,
    }
}

async fn behaviour(s: &dyn HuggingfaceRepoStore) {
    // The pseudonym is drawn once, and an erasure forgets it.
    let p = s.publisher_pseudonym("alice@example.org").await.unwrap();
    assert!(p.starts_with("hf-"), "{p}");
    assert_eq!(s.publisher_pseudonym("alice@example.org").await.unwrap(), p);
    assert_ne!(s.publisher_pseudonym("bob").await.unwrap(), p);
    assert!(s.erase_publisher("alice@example.org").await.unwrap());
    assert!(!s.erase_publisher("alice@example.org").await.unwrap());
    assert_ne!(s.publisher_pseudonym("alice@example.org").await.unwrap(), p);

    // Creation writes the initial commit on main, once.
    let repo = HfRepository {
        repository: REPO.to_owned(),
        repo_type: "model".to_owned(),
        private: true,
        created_at: chrono::DateTime::from_timestamp(1_765_670_400, 0).unwrap(),
    };
    let initial = write(None, file_tree("", b"", ""), "initial", &[]);
    let c0 = initial.commit.sha.clone();
    assert!(s.create_repository(R, &repo, &initial).await.unwrap());
    assert!(!s.create_repository(R, &repo, &initial).await.unwrap());
    assert_eq!(s.repository(R, REPO).await.unwrap(), Some(repo.clone()));
    assert!(s.repository("other", REPO).await.unwrap().is_none());
    let main = s.resolve_ref(R, REPO, "main").await.unwrap().unwrap();
    assert_eq!(
        (main.kind, main.commit.as_str()),
        (HfRefKind::Branch, c0.as_str())
    );

    // Uploads: a token not yet written to counts against no cap, since a
    // client asks for every batch before its first part.
    let x = "aa".repeat(32);
    let y = "bb".repeat(32);
    assert!(s
        .issue_upload_tokens(R, &[issue("tx", &x, "alice"), issue("ty", &y, "alice")], 2)
        .await
        .unwrap());
    assert_eq!(s.open_upload_tokens("alice").await.unwrap(), 2);
    assert!(s
        .issue_upload_tokens(R, &[issue("tw", &x, "alice")], 2)
        .await
        .unwrap());
    assert!(s.delete_upload_token("tw").await.unwrap());

    // One lease at a time; a write fenced on it; released by the part.
    let HfUploadLease::Granted(t) = s.lease_upload("tx", "w1", TTL).await.unwrap() else {
        panic!("lease");
    };
    assert_eq!(
        (t.next_part, t.hash_state.clone(), t.completed),
        (1, None, false)
    );
    assert_eq!(
        s.lease_upload("tx", "w2", TTL).await.unwrap(),
        HfUploadLease::Busy
    );
    assert!(!s
        .record_part("tx", "w2", 2, Some((b"s1", 1)))
        .await
        .unwrap());
    assert!(s
        .record_part("tx", "w1", 2, Some((b"s1", 1)))
        .await
        .unwrap());
    let HfUploadLease::Granted(t) = s.lease_upload("tx", "w2", TTL).await.unwrap() else {
        panic!("lease after the part");
    };
    assert_eq!((t.next_part, t.hash_state), (2, Some((b"s1".to_vec(), 1))));
    // tx staged and leased, ty with a part in flight: two fill a cap of
    // two, and a third is refused whole.
    assert!(matches!(
        s.lease_upload("ty", "w9", TTL).await.unwrap(),
        HfUploadLease::Granted(_)
    ));
    assert_eq!(s.open_upload_tokens("alice").await.unwrap(), 2);
    assert!(!s
        .issue_upload_tokens(R, &[issue("tz", &y, "alice")], 2)
        .await
        .unwrap());
    assert!(s.upload_token("tz").await.unwrap().is_none());
    s.release_upload("ty", "w9").await.unwrap();
    assert!(!s.complete_upload("tx", "w1").await.unwrap());
    assert!(s.complete_upload("tx", "w2").await.unwrap());
    assert!(matches!(
        s.lease_upload("tx", "w3", TTL).await.unwrap(),
        HfUploadLease::Completed(t) if t.completed
    ));
    assert!(!s.record_part("tx", "w2", 3, None).await.unwrap());
    assert_eq!(
        s.lease_upload("nope", "w1", TTL).await.unwrap(),
        HfUploadLease::Gone
    );
    // ty: leased, released, completed.
    assert!(matches!(
        s.lease_upload("ty", "w1", TTL).await.unwrap(),
        HfUploadLease::Granted(_)
    ));
    s.release_upload("ty", "w1").await.unwrap();
    assert!(matches!(
        s.lease_upload("ty", "w2", TTL).await.unwrap(),
        HfUploadLease::Granted(_)
    ));
    assert!(s.complete_upload("ty", "w2").await.unwrap());
    assert_eq!(s.open_upload_tokens("alice").await.unwrap(), 0);

    // The commit transaction: created, the branch moved, the object held,
    // tx's reservation converted (its row gone), ty's left for the sweep, and
    // so is bob's upload of the same object: alice's commit converts only hers.
    s.record_completed_upload(R, &issue("tb", &x, "bob"))
        .await
        .unwrap();
    let next = write(Some(&c0), file_tree("w.bin", b"weights", &x), "k1", &[&x]);
    let c1 = next.commit.sha.clone();
    // Another repository writes a tree of the same id first, its file a
    // regular one of another size: it decides nothing about REPO's tree.
    let mut poison = next.trees[0].clone();
    for f in poison.entries.iter_mut().filter_map(|e| e.file.as_mut()) {
        (f.lfs, f.size, f.sha256) = (false, 1, "ff".repeat(32));
    }
    let other = HfRepository {
        repository: "org/poison".to_owned(),
        ..repo.clone()
    };
    assert!(s
        .create_repository(R, &other, &write(None, poison, "poison", &[]))
        .await
        .unwrap());
    assert_eq!(
        s.commit(R, REPO, "main", &c0, &next).await.unwrap(),
        HfCommitOutcome::Created
    );
    assert_eq!(
        s.resolve_ref(R, REPO, "main")
            .await
            .unwrap()
            .unwrap()
            .commit,
        c1
    );
    assert_eq!(
        s.get_commit(R, REPO, &c1).await.unwrap(),
        Some(next.commit.clone())
    );
    assert!(s.get_commit(R, "org/other", &c1).await.unwrap().is_none());
    assert!(s.upload_token("tx").await.unwrap().is_none());
    assert!(s.upload_token("ty").await.unwrap().is_some());
    assert!(s.upload_token("tb").await.unwrap().is_some());
    // completed_upload: ty is completed and unconverted; tx was converted.
    assert_eq!(
        s.completed_upload(R, REPO, "alice", &y).await.unwrap(),
        Some(10)
    );
    assert_eq!(
        s.completed_upload(R, REPO, "alice", &x).await.unwrap(),
        None
    );
    assert_eq!(s.completed_upload(R, REPO, "bob", &y).await.unwrap(), None);
    assert_eq!(
        s.completed_upload(R, "org/other", "alice", &y)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        s.completed_upload("other", REPO, "alice", &y)
            .await
            .unwrap(),
        None
    );
    // A regular file of a commit: recorded completed, never open.
    let z = "cc".repeat(32);
    s.record_completed_upload(R, &issue("tr", &z, "alice"))
        .await
        .unwrap();
    assert_eq!(
        s.completed_upload(R, REPO, "alice", &z).await.unwrap(),
        Some(10)
    );
    assert_eq!(s.open_upload_tokens("alice").await.unwrap(), 0);
    let tr = s.upload_token("tr").await.unwrap().expect("recorded");
    assert!(tr.completed && !tr.expired && tr.reserved_bytes == 10);
    assert!(s.delete_upload_token("tr").await.unwrap());
    assert!(!s.delete_upload_token("tr").await.unwrap(), "settled once");
    assert_eq!(
        s.completed_upload(R, REPO, "alice", &z).await.unwrap(),
        None
    );
    assert!(s.held_in(R, &x, &[REPO.to_owned()]).await.unwrap());
    assert!(!s.held_in(R, &x, &["org/other".to_owned()]).await.unwrap());
    assert!(!s.held_in(R, &y, &[REPO.to_owned()]).await.unwrap());
    assert_eq!(s.holders(R, &x, 8).await.unwrap(), [REPO]);
    assert!(s.holders(R, &y, 8).await.unwrap().is_empty());
    assert!(s.holders(R, &x, 0).await.unwrap().is_empty());

    // Trees come back in git order and verify against their id.
    let tree = s.get_tree(R, REPO, &next.commit.tree).await.unwrap();
    assert_eq!(tree, next.trees[0].entries);
    assert_eq!(tree_id(&tree).unwrap(), next.commit.tree);
    let e = s
        .get_tree_entry(R, REPO, &next.commit.tree, "w.bin")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(e.file.map(|f| (f.lfs, f.size)), Some((true, 7)));
    assert!(s
        .get_tree(R, REPO, &"0".repeat(40))
        .await
        .unwrap()
        .is_empty());
    assert!(s
        .get_tree(R, "org/other", &next.commit.tree)
        .await
        .unwrap()
        .is_empty());

    // A retry is answered with the commit it made; a stale parent writes
    // nothing; a missing branch writes nothing.
    assert_eq!(
        s.commit(R, REPO, "main", &c0, &next).await.unwrap(),
        HfCommitOutcome::Replayed(c1.clone())
    );
    let stale = write(Some(&c0), file_tree("v.bin", b"v", &y), "k2", &[&y]);
    assert_eq!(
        s.commit(R, REPO, "main", &c0, &stale).await.unwrap(),
        HfCommitOutcome::StaleParent { head: c1.clone() }
    );
    assert!(s
        .get_commit(R, REPO, &stale.commit.sha)
        .await
        .unwrap()
        .is_none());
    assert!(!s.held_in(R, &y, &[REPO.to_owned()]).await.unwrap());
    assert_eq!(
        s.commit(R, REPO, "dev", &c1, &stale).await.unwrap(),
        HfCommitOutcome::NoBranch
    );

    // Refs: a name is one kind once; a tag is not a branch to commit on.
    assert!(s
        .create_ref(R, REPO, HfRefKind::Tag, "v1", &c0)
        .await
        .unwrap());
    assert!(!s
        .create_ref(R, REPO, HfRefKind::Tag, "v1", &c1)
        .await
        .unwrap());
    assert!(!s
        .create_ref(R, REPO, HfRefKind::Branch, "v1", &c1)
        .await
        .unwrap());
    assert!(s
        .create_ref(R, REPO, HfRefKind::Branch, "dev", &c1)
        .await
        .unwrap());
    // The same commit made on another branch at the same parent: that
    // branch moves to it.
    assert!(s
        .create_ref(R, REPO, HfRefKind::Branch, "feat", &c0)
        .await
        .unwrap());
    let same = HfCommitWrite {
        idempotency_key: "k1-feat".to_owned(),
        ..next.clone()
    };
    assert_eq!(
        s.commit(R, REPO, "feat", &c0, &same).await.unwrap(),
        HfCommitOutcome::Replayed(c1.clone())
    );
    assert_eq!(
        s.resolve_ref(R, REPO, "feat")
            .await
            .unwrap()
            .unwrap()
            .commit,
        c1
    );
    assert!(matches!(
        s.create_ref(R, REPO, HfRefKind::Tag, "v2", &"0".repeat(40))
            .await,
        Err(CoreError::NotFound(_))
    ));
    let tag = s.resolve_ref(R, REPO, "v1").await.unwrap().unwrap();
    assert_eq!(
        (tag.kind, tag.commit.as_str()),
        (HfRefKind::Tag, c0.as_str())
    );
    let on_tag = write(Some(&c0), file_tree("t.bin", b"t", &y), "k3", &[]);
    assert_eq!(
        s.commit(R, REPO, "v1", &c0, &on_tag).await.unwrap(),
        HfCommitOutcome::NoBranch
    );
    let names: Vec<_> = s
        .list_refs(R, REPO)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.name, r.kind))
        .collect();
    assert_eq!(
        names,
        [
            ("dev".to_owned(), HfRefKind::Branch),
            ("feat".to_owned(), HfRefKind::Branch),
            ("main".to_owned(), HfRefKind::Branch),
            ("v1".to_owned(), HfRefKind::Tag),
        ]
    );

    // The sweep: tb completed, its object committed; ty completed,
    // unreferenced; an open upload of ty's oid leaves ty for a later pass,
    // or its content would outlive both rows.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let swept = |items: Vec<batlehub_core::ports::HfSweepItem>| {
        items
            .into_iter()
            .map(|i| (i.token.token_hash, i.referenced))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        swept(s.sweepable_uploads(R, Duration::ZERO, 10).await.unwrap()),
        [("tb".to_owned(), true), ("ty".to_owned(), false)]
    );
    assert!(s
        .issue_upload_tokens(R, &[issue("ty2", &y, "bob")], 64)
        .await
        .unwrap());
    assert_eq!(
        swept(s.sweepable_uploads(R, Duration::ZERO, 10).await.unwrap()),
        [("tb".to_owned(), true)]
    );
    assert!(s
        .sweepable_uploads(R, Duration::from_secs(3600), 10)
        .await
        .unwrap()
        .is_empty());
    assert!(s.delete_upload_token("tb").await.unwrap());
    s.delete_upload_token("ty").await.unwrap();
    assert!(s.upload_token("ty").await.unwrap().is_none());
    // Nothing of this registry has expired.
    assert!(s.expire_upload_tokens(R, 10).await.unwrap().is_empty());
}

/// RFC 0016 on the hosted side: a deleted repository's rows go, its name
/// stays owned and cannot be created again, its open tokens are handed back,
/// and its objects are released to the sweep, still referenced when another
/// repository holds them. Registry `hfd`, so `behaviour`'s counts stand.
async fn deletion(s: &dyn HuggingfaceRepoStore) {
    const D: &str = "hfd";
    let (shared, own) = ("cc".repeat(32), "dd".repeat(32));
    let repo = |name: &str| HfRepository {
        repository: name.to_owned(),
        repo_type: "model".to_owned(),
        private: false,
        created_at: chrono::DateTime::from_timestamp(1_765_670_400, 0).unwrap(),
    };
    for (name, objects) in [
        ("org/a", vec![shared.as_str(), own.as_str()]),
        ("org/b", vec![shared.as_str()]),
    ] {
        let w = write(None, file_tree("f.bin", b"f", &shared), "initial", &objects);
        assert!(s.create_repository(D, &repo(name), &w).await.unwrap());
    }
    let mut open = issue("t-open", &"ee".repeat(32), "alice");
    open.repository = "org/a".to_owned();
    assert!(s.issue_upload_tokens(D, &[open], 64).await.unwrap());

    let handed = s
        .delete_repository(D, "org/a")
        .await
        .unwrap()
        .expect("deleted");
    assert_eq!(handed.len(), 1);
    assert_eq!(
        (handed[0].token_hash.as_str(), handed[0].reserved_bytes),
        ("t-open", 10)
    );
    assert!(s.repository(D, "org/a").await.unwrap().is_none());
    assert!(s.list_refs(D, "org/a").await.unwrap().is_empty());
    assert!(s.owns_name(D, "org/a").await.unwrap());
    assert!(s.owns_name(D, "org/b").await.unwrap());
    assert!(!s.owns_name(D, "org/c").await.unwrap());
    assert!(s.delete_repository(D, "org/a").await.unwrap().is_none());
    let again = write(None, file_tree("", b"", ""), "initial", &[]);
    assert!(!s
        .create_repository(D, &repo("org/a"), &again)
        .await
        .unwrap());
    assert!(s.repository(D, "org/a").await.unwrap().is_none());
    assert_eq!(s.holders(D, &shared, 10).await.unwrap(), ["org/b"]);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut items: Vec<_> = s
        .sweepable_uploads(D, Duration::ZERO, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|i| {
            (
                i.token.oid,
                i.token.publisher,
                i.token.reserved_bytes,
                i.referenced,
            )
        })
        .collect();
    items.sort();
    assert_eq!(
        items,
        [
            (shared.clone(), String::new(), 0, true),
            (own.clone(), String::new(), 0, false),
        ]
    );

    // The same name and object deleted in another registry: released too.
    const E: &str = "hfe";
    let w = write(None, file_tree("f.bin", b"f", &own), "initial", &[&own]);
    assert!(s.create_repository(E, &repo("org/a"), &w).await.unwrap());
    assert!(s.delete_repository(E, "org/a").await.unwrap().is_some());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let released = s.sweepable_uploads(E, Duration::ZERO, 10).await.unwrap();
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].token.oid, own);
}

#[tokio::test]
async fn the_in_memory_store_behaves() {
    behaviour(&InMemoryHuggingfaceRepoStore::default()).await;
    deletion(&InMemoryHuggingfaceRepoStore::default()).await;
}

#[tokio::test]
async fn the_postgres_store_behaves_the_same_and_expires_tokens() {
    let Some((url, name)) = common::fresh_database("hf_hosted").await else {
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
    deletion(&s).await;

    // The sweep's lock is one pass's: held while it runs, gone with it even
    // when the pass is dropped half-way.
    let key = batlehub_core::services::HF_SWEEP_LEADER_KEY ^ i64::from(std::process::id());
    let mut nested = None;
    let won = lead_once(&pool, key, async {
        nested = Some(lead_once(&pool, key, async {}).await.unwrap());
    })
    .await
    .unwrap();
    assert_eq!((won, nested), (true, Some(false)));
    let dropped = tokio::time::timeout(
        Duration::from_millis(200),
        lead_once(&pool, key, std::future::pending()),
    )
    .await;
    assert!(dropped.is_err());
    // The pool rolls the dropped transaction back as it takes the
    // connection back, a moment later.
    let mut again = false;
    for _ in 0..40 {
        again = lead_once(&pool, key, async {}).await.unwrap();
        if again {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(again, "the dropped pass's lock was given back");

    // A reservation of bytes alone records and gives back no package.
    use batlehub_core::ports::QuotaRepository;
    let quota = batlehub_adapters::db::PgQuotaRepository::new(pool.clone());
    quota
        .try_record_usage("alice", R, (10, 0), None, Some(0))
        .await
        .unwrap();
    quota
        .try_record_usage("alice", R, (5, 1), None, None)
        .await
        .unwrap();
    quota.revoke_usage("alice", R, (4, 0)).await.unwrap();
    let u = quota.get_usage("alice", R).await.unwrap();
    assert_eq!((u.bytes_published, u.packages_count), (11, 1));

    // Expiry is on the database's clock: age ty2 past the idle window.
    sqlx::query("UPDATE hf_upload_tokens SET last_part_at = NOW() - INTERVAL '7 hours'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        s.lease_upload("ty2", "w", TTL).await.unwrap(),
        HfUploadLease::Gone
    );
    assert_eq!(s.open_upload_tokens("bob").await.unwrap(), 0);
    let gone = s.expire_upload_tokens(R, 10).await.unwrap();
    assert_eq!(gone.len(), 1);
    assert!(gone[0].expired && gone[0].reserved_bytes == 10);
    assert!(s.upload_token("ty2").await.unwrap().is_none());

    pool.close().await;
    common::drop_database(&name).await;
}
