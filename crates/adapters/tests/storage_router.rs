//! Integration tests for `StorageRouter`.
//!
//! Requires a running PostgreSQL instance. Set `DATABASE_URL` to opt in:
//!
//!   task test:pg-cache                              # starts Postgres via Podman automatically
//!   DATABASE_URL=postgresql://batlehub:changeme@localhost/batlehub \
//!     cargo test -p batlehub-adapters --test it storage_router::

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use sqlx::PgPool;

use batlehub_adapters::storage::{FilesystemStorageBackend, StorageRouter};
use batlehub_core::ports::{StorageBackend, StorageMeta, StoredArtifact};
use sha2::{Digest, Sha256};

fn content_key(data: &[u8]) -> String {
    format!("blob/{}", hex::encode(Sha256::digest(data)))
}

fn db_url() -> Option<String> {
    crate::common::require_db_url()
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

// Returns a unique key safe to use across parallel tests AND across test runs.
// PID is included so keys from different process invocations never collide in
// the shared dedup tables.
fn ukey(registry: &str, name: &str) -> String {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("artifact:{registry}/p{pid}-t{id}-{name}")
}

// Returns payload bytes that are unique per process invocation.
// Embedding the PID guarantees a fresh content hash on every test run, so the
// dedup system always writes a new physical blob (ref_count == 1) rather than
// reusing a blob from a previous run that no longer exists on disk.
//
// **`label` must also be unique per test.** Two tests passing the same label
// produce the same bytes, hence the same content hash, hence one shared row in
// the dedup table — which records the backend by *name*. Every test here names
// its filesystem backend "default" while pointing it at its own directory, so
// the second test's `exists`/`retrieve` resolves the blob to whichever
// directory won the race to store it and looks for it in its own. That made
// `delete_by_prefix_treats_percent_as_literal_not_wildcard` fail only when the
// full suite ran in parallel and only sometimes.
fn upayload(label: &str) -> Bytes {
    Bytes::from(format!("{label}-pid{}", std::process::id()))
}

async fn make_fs(label: &str) -> Arc<FilesystemStorageBackend> {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("batlehub-router-{label}-{pid}-{id}"));
    Arc::new(FilesystemStorageBackend::new(dir).await.unwrap())
}

async fn pool(url: &str) -> PgPool {
    let p = PgPool::connect(url).await.expect("connect to postgres");
    batlehub_adapters::migrations::embedded_migrator()
        .run(&p)
        .await
        .expect("run migrations");
    p
}

async fn collect(artifact: StoredArtifact) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut stream = artifact.stream;
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk.unwrap());
    }
    buf
}

fn single_backend_router(fs: Arc<FilesystemStorageBackend>, pool: PgPool) -> StorageRouter {
    let mut backends: HashMap<String, Arc<dyn StorageBackend>> = HashMap::new();
    backends.insert("default".to_owned(), fs);
    StorageRouter::new(backends, "default".to_owned(), HashMap::new(), pool)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn store_and_retrieve_round_trip() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("rr").await, pool(&url).await);
    let key = ukey("npm", "test-pkg");

    let data = upayload("hello-router");
    router
        .store(&key, data.clone(), StorageMeta::default())
        .await
        .unwrap();
    let artifact = router
        .retrieve(&key)
        .await
        .unwrap()
        .expect("should be found");
    assert_eq!(collect(artifact).await, data.as_ref());
}

// Re-storing different bytes under the same logical key must re-point
// artifact_dedup_refs to the new content hash and drop the old
// artifact_dedup_index row (when its ref_count reaches zero) without
// tripping the artifact_dedup_refs_content_hash_fkey constraint.
#[tokio::test]
async fn store_overwrite_with_different_content_repoints_dedup_entry() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("overwrite").await, pool(&url).await);
    let key = ukey("npm", "test-pkg");

    let first = upayload("first-version");
    router
        .store(&key, first.clone(), StorageMeta::default())
        .await
        .unwrap();

    let second = upayload("second-version-with-different-bytes");
    router
        .store(&key, second.clone(), StorageMeta::default())
        .await
        .unwrap();

    let artifact = router
        .retrieve(&key)
        .await
        .unwrap()
        .expect("should be found");
    assert_eq!(collect(artifact).await, second.as_ref());
}

#[tokio::test]
async fn retrieve_missing_key_returns_none() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("miss").await, pool(&url).await);
    let key = ukey("npm", "no-such-pkg");
    assert!(router.retrieve(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn exists_before_and_after_store() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("ex").await, pool(&url).await);
    let key = ukey("npm", "ex-pkg");

    assert!(!router.exists(&key).await.unwrap());
    router
        .store(&key, upayload("exists-data"), StorageMeta::default())
        .await
        .unwrap();
    assert!(router.exists(&key).await.unwrap());
}

#[tokio::test]
async fn delete_removes_artifact() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("del").await, pool(&url).await);
    let key = ukey("npm", "del-pkg");

    router
        .store(&key, upayload("bye"), StorageMeta::default())
        .await
        .unwrap();
    router.delete(&key).await.unwrap();
    assert!(!router.exists(&key).await.unwrap());
}

// Two replicas evicting the same key at once must decrement the shared blob's
// ref_count once: a double decrement left the other keys' blob unreferenced,
// so deleting one of them failed on the refs foreign key or lost the bytes.
#[tokio::test]
async fn concurrent_deletes_of_one_key_decrement_the_shared_blob_once() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("dbl-del").await, pool(&url).await);
    let data = upayload("double-delete-shared");
    let (a, b, c) = (ukey("npm", "a"), ukey("npm", "b"), ukey("npm", "c"));
    for k in [&a, &b, &c] {
        router
            .store(k, data.clone(), StorageMeta::default())
            .await
            .unwrap();
    }

    let (r1, r2) = tokio::join!(router.delete(&a), router.delete(&a));
    r1.unwrap();
    r2.unwrap();
    router.delete(&b).await.unwrap();

    let left = router.retrieve(&c).await.unwrap().expect("c still stored");
    assert_eq!(collect(left).await, data.as_ref());
    router.delete(&c).await.unwrap();
    assert!(!router.exists(&c).await.unwrap());
}

// RFC 0058 §5.3 L4: a key linked onto a held blob is one more reference to
// it, so deleting the key it came from keeps it; a blob not held, held only by
// another registry's keys, or held at another size links nothing.
#[tokio::test]
async fn link_content_maps_a_key_onto_a_held_blob_with_its_own_reference() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("link").await, pool(&url).await);
    let data = upayload("link-content-shared");
    let hash = hex::encode(Sha256::digest(&data));
    let (a, b, c) = (ukey("hf", "a"), ukey("hf", "b"), ukey("hf", "c"));

    let absent = hex::encode(Sha256::digest(upayload("link-content-absent")));
    assert!(!router.link_content(&b, &absent, 1).await.unwrap());
    assert!(!router.link_content(&b, "not-a-hash", 1).await.unwrap());
    assert!(!router.exists(&b).await.unwrap(), "nothing written");

    router
        .store(&a, data.clone(), StorageMeta::default())
        .await
        .unwrap();
    assert!(!router
        .link_content(&ukey("other", "b"), &hash, data.len() as u64)
        .await
        .unwrap());
    assert!(!router
        .link_content(&b, &hash, data.len() as u64 + 1)
        .await
        .unwrap());
    assert!(router
        .link_content(&b, &hash, data.len() as u64)
        .await
        .unwrap());
    assert_eq!(router.size(&b).await.unwrap(), Some(data.len() as u64));

    router.delete(&a).await.unwrap();
    let linked = router.retrieve(&b).await.unwrap().expect("b still held");
    assert_eq!(collect(linked).await, data.as_ref());

    router.delete(&b).await.unwrap();
    assert!(!router
        .link_content(&c, &hash, data.len() as u64)
        .await
        .unwrap());
}

#[tokio::test]
async fn delete_missing_key_is_ok() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("ghost").await, pool(&url).await);
    let key = ukey("npm", "ghost");
    router.delete(&key).await.unwrap();
}

#[tokio::test]
async fn retrieve_falls_back_to_default_when_no_artifact_storage_record() {
    let Some(url) = db_url() else { return };
    let fs = make_fs("fallback").await;
    let key = ukey("npm", "direct-pkg");

    // Write directly to the FS backend — no artifact_storage record created.
    fs.store(&key, Bytes::from_static(b"direct"), StorageMeta::default())
        .await
        .unwrap();

    let router = single_backend_router(fs, pool(&url).await);
    // Router must fall back to resolve_backend_for_key and find the file.
    let artifact = router
        .retrieve(&key)
        .await
        .unwrap()
        .expect("fallback must succeed");
    assert_eq!(collect(artifact).await, b"direct");
}

#[tokio::test]
async fn routes_to_correct_named_backend() {
    let Some(url) = db_url() else { return };
    let fs_a = make_fs("named-a").await;
    let fs_b = make_fs("named-b").await;

    let npm_key = ukey("npm", "pkg");
    let cargo_key = ukey("cargo", "crate");

    let mut backends: HashMap<String, Arc<dyn StorageBackend>> = HashMap::new();
    backends.insert("backend-a".to_owned(), fs_a.clone());
    backends.insert("backend-b".to_owned(), fs_b.clone());

    let mut assignments = HashMap::new();
    assignments.insert("npm".to_owned(), "backend-a".to_owned());
    assignments.insert("cargo".to_owned(), "backend-b".to_owned());

    let router = StorageRouter::new(
        backends,
        "backend-a".to_owned(),
        assignments,
        pool(&url).await,
    );

    let npm_data = upayload("npm-data");
    let cargo_data = upayload("cargo-data");
    router
        .store(&npm_key, npm_data.clone(), StorageMeta::default())
        .await
        .unwrap();
    router
        .store(&cargo_key, cargo_data.clone(), StorageMeta::default())
        .await
        .unwrap();

    // Router stores blobs content-addressed as "blob/{sha256}", not under the logical key.
    let npm_blob = content_key(&npm_data);
    let cargo_blob = content_key(&cargo_data);

    assert!(
        fs_a.exists(&npm_blob).await.unwrap(),
        "npm artifact must land in backend-a"
    );
    assert!(
        !fs_b.exists(&npm_blob).await.unwrap(),
        "npm artifact must NOT be in backend-b"
    );
    assert!(
        fs_b.exists(&cargo_blob).await.unwrap(),
        "cargo artifact must land in backend-b"
    );
    assert!(
        !fs_a.exists(&cargo_blob).await.unwrap(),
        "cargo artifact must NOT be in backend-a"
    );
}

#[tokio::test]
async fn unknown_registry_uses_default_backend() {
    let Some(url) = db_url() else { return };
    let fs_default = make_fs("unk-default").await;
    let fs_other = make_fs("unk-other").await;

    let key = ukey("pypi", "some-package");

    let mut backends: HashMap<String, Arc<dyn StorageBackend>> = HashMap::new();
    backends.insert("default".to_owned(), fs_default.clone());
    backends.insert("other".to_owned(), fs_other.clone());

    // Only "npm" is assigned; "pypi" has no assignment → must fall back to default.
    let mut assignments = HashMap::new();
    assignments.insert("npm".to_owned(), "other".to_owned());

    let router = StorageRouter::new(
        backends,
        "default".to_owned(),
        assignments,
        pool(&url).await,
    );
    let pypi_data = upayload("pypi-data");
    router
        .store(&key, pypi_data.clone(), StorageMeta::default())
        .await
        .unwrap();

    // Router stores blobs content-addressed as "blob/{sha256}", not under the logical key.
    let blob = content_key(&pypi_data);
    assert!(
        fs_default.exists(&blob).await.unwrap(),
        "unassigned registry must use default backend"
    );
    assert!(!fs_other.exists(&blob).await.unwrap());
}

// Regression: re-storing identical bytes after the physical blob was deleted
// (e.g. `./storage` wiped without resetting the DB) must restore the blob and
// make `retrieve` return the content — not a "vanished immediately after caching"
// 502 error.
#[tokio::test]
async fn restore_after_physical_blob_deleted() {
    let Some(url) = db_url() else { return };
    let fs = make_fs("restore").await;
    let key = ukey("jetbrains", "idea");

    let data = upayload("idea-archive");
    let blob = content_key(&data);

    // First store: sets up dedup tables + physical blob.
    let router = single_backend_router(fs.clone(), pool(&url).await);
    router
        .store(&key, data.clone(), StorageMeta::default())
        .await
        .unwrap();
    assert!(router.exists(&key).await.unwrap());

    // Simulate clearing the storage directory without resetting the DB.
    fs.delete(&blob).await.unwrap();
    assert!(
        !router.exists(&key).await.unwrap(),
        "blob gone → exists false"
    );

    // Re-store the same bytes (same hash). Must restore the physical blob.
    router
        .store(&key, data.clone(), StorageMeta::default())
        .await
        .unwrap();

    // retrieve must now succeed — no "vanished immediately after caching" error.
    let artifact = router
        .retrieve(&key)
        .await
        .unwrap()
        .expect("blob must be retrievable after re-store");
    assert_eq!(collect(artifact).await, data.as_ref());
}

// Regression: a *different* logical key storing bytes whose hash is already in
// the dedup index, after the physical blob went missing. `reuse_identical_blob`
// covers the same-key case; this is the other one, and it was not covered — the
// dedup hit skipped materialisation on the strength of `ref_count > 1`, so
// `store_streaming` reported success having written nothing and the caller's
// `retrieve` came back empty. The proxy turns that into
// "staged artifact '…' vanished before promotion" → 502, permanently, because
// every later fetch hits the same dangling row.
//
// Found by tests/heavy/npm.sh: its storage directory is per-run and the dedup
// index in Postgres is not, which is the same shape as an operator recreating
// a cache bucket.
#[tokio::test]
async fn dedup_hit_restores_a_missing_blob_for_a_new_key() {
    let Some(url) = db_url() else { return };
    let fs = make_fs("dedup-restore").await;
    let router = single_backend_router(fs.clone(), pool(&url).await);

    let data = upayload("shared-bytes");
    let blob = content_key(&data);
    let first = ukey("npm", "first");
    let second = ukey("npm", "second");

    router
        .store(&first, data.clone(), StorageMeta::default())
        .await
        .unwrap();
    assert!(fs.exists(&blob).await.unwrap());

    // The bucket is recreated / the cache directory is wiped; the DB is not.
    fs.delete(&blob).await.unwrap();

    // A second key now stores the same bytes. This is a dedup *hit*: the index
    // says the blob exists. It does not.
    router
        .store(&second, data.clone(), StorageMeta::default())
        .await
        .unwrap();

    let artifact = router
        .retrieve(&second)
        .await
        .unwrap()
        .expect("a dedup hit must not report success for bytes it did not write");
    assert_eq!(collect(artifact).await, data.as_ref());

    // ...and the key that was there first is readable again too, because there
    // is only ever one physical blob behind both of them.
    let artifact = router
        .retrieve(&first)
        .await
        .unwrap()
        .expect("blob restored");
    assert_eq!(collect(artifact).await, data.as_ref());
}

// A literal `%` in a prefix must be treated as a literal character, not a SQL
// wildcard. Without escaping, `LIKE 'base-50%%'` (prefix's own `%` plus the
// trailing wildcard the router appends) degrades to "starts with base-50",
// matching keys that never contained the literal `%` at all.
#[tokio::test]
async fn stat_by_prefix_treats_percent_as_literal_not_wildcard() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("pct-stat").await, pool(&url).await);
    let base = ukey("npm", "orig");

    // Contains a literal '%' right after "-50" — must match.
    let matching_key = format!("{base}-50%-real");
    // Starts with "-50" but the next character is '1', not '%' — must NOT
    // match a correctly-escaped `LIKE '{base}-50%%'` (prefix `%` escaped to
    // literal, trailing `%` as the only wildcard).
    let decoy_key = format!("{base}-501-other");

    router
        .store(
            &matching_key,
            upayload("stat-match"),
            StorageMeta::default(),
        )
        .await
        .unwrap();
    router
        .store(&decoy_key, upayload("stat-decoy"), StorageMeta::default())
        .await
        .unwrap();

    let prefix = format!("{base}-50%");
    let (count, _total) = router.stat_by_prefix(&prefix).await.unwrap();
    assert_eq!(
        count, 1,
        "only the key containing the literal '%' should match"
    );
}

#[tokio::test]
async fn delete_by_prefix_treats_percent_as_literal_not_wildcard() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("pct-del").await, pool(&url).await);
    let base = ukey("npm", "orig");

    let matching_key = format!("{base}-50%-real");
    let decoy_key = format!("{base}-501-other");

    router
        .store(&matching_key, upayload("del-match"), StorageMeta::default())
        .await
        .unwrap();
    router
        .store(&decoy_key, upayload("del-decoy"), StorageMeta::default())
        .await
        .unwrap();

    let prefix = format!("{base}-50%");
    let deleted = router.delete_by_prefix(&prefix).await.unwrap();
    assert_eq!(deleted, 1, "only the literal '%' key should be deleted");
    assert!(
        !router.exists(&matching_key).await.unwrap(),
        "matching key must be gone"
    );
    assert!(
        router.exists(&decoy_key).await.unwrap(),
        "decoy key must survive an escaped prefix delete"
    );
}

async fn tracked_rows(pool: &PgPool, key: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM artifact_dedup_refs WHERE logical_key = $1) \
              + (SELECT COUNT(*) FROM artifact_storage WHERE storage_key = $1)",
    )
    .bind(key)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The health page's cache size. `SUM` of the `bigint` column is a `numeric`,
/// which failed to decode as `i64` and was read as 0 — every registry showed
/// N artifacts weighing 0 B, whatever the backend.
#[tokio::test]
async fn stat_by_prefix_counts_and_sums_the_recorded_sizes() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("stat").await, pool(&url).await);
    let registry = format!(
        "stat{}x{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    for (name, payload) in [("a", upayload("stat-a")), ("b", upayload("stat-bb"))] {
        let stream: batlehub_core::ports::ByteStream =
            Box::pin(futures::stream::once(async move { Ok(payload) }));
        router
            .store_streaming(
                &format!("artifact:{registry}/{name}"),
                stream,
                StorageMeta::default(),
            )
            .await
            .unwrap();
    }
    let expected = (upayload("stat-a").len() + upayload("stat-bb").len()) as u64;
    assert_eq!(
        router
            .stat_by_prefix(&format!("artifact:{registry}/"))
            .await
            .unwrap(),
        (2, expected)
    );
}

// ── Fill segments (RFC 0048-bis) ──────────────────────────────────────────────

/// A leaf that counts `assemble_segments` calls and otherwise is `inner`.
struct CountingLeaf {
    inner: Arc<FilesystemStorageBackend>,
    assembled: AtomicU64,
}

#[async_trait::async_trait]
impl StorageBackend for CountingLeaf {
    async fn store(
        &self,
        key: &str,
        data: Bytes,
        meta: StorageMeta,
    ) -> Result<(), batlehub_core::error::CoreError> {
        self.inner.store(key, data, meta).await
    }
    async fn move_key(&self, from: &str, to: &str) -> Result<(), batlehub_core::error::CoreError> {
        self.inner.move_key(from, to).await
    }
    async fn put_segment(
        &self,
        staged: &str,
        n: u32,
        data: Bytes,
    ) -> Result<(), batlehub_core::error::CoreError> {
        self.inner.put_segment(staged, n, data).await
    }
    async fn get_segment(
        &self,
        staged: &str,
        n: u32,
    ) -> Result<Option<batlehub_core::ports::ByteStream>, batlehub_core::error::CoreError> {
        self.inner.get_segment(staged, n).await
    }
    async fn assemble_segments(
        &self,
        staged: &str,
        count: u32,
        dest: &str,
    ) -> Result<(), batlehub_core::error::CoreError> {
        self.assembled.fetch_add(1, Ordering::Relaxed);
        self.inner.assemble_segments(staged, count, dest).await
    }
    async fn delete_segments(
        &self,
        staged: &str,
        upto: u32,
    ) -> Result<(), batlehub_core::error::CoreError> {
        self.inner.delete_segments(staged, upto).await
    }
    async fn retrieve_from(
        &self,
        key: &str,
        offset: u64,
    ) -> Result<Option<StoredArtifact>, batlehub_core::error::CoreError> {
        self.inner.retrieve_from(key, offset).await
    }
    async fn delete_stale_staging(
        &self,
        older_than: std::time::Duration,
    ) -> Result<usize, batlehub_core::error::CoreError> {
        self.inner.delete_stale_staging(older_than).await
    }
    async fn retrieve(
        &self,
        key: &str,
    ) -> Result<Option<StoredArtifact>, batlehub_core::error::CoreError> {
        self.inner.retrieve(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool, batlehub_core::error::CoreError> {
        self.inner.exists(key).await
    }
    async fn delete(&self, key: &str) -> Result<bool, batlehub_core::error::CoreError> {
        self.inner.delete(key).await
    }
    async fn delete_by_prefix(
        &self,
        prefix: &str,
    ) -> Result<usize, batlehub_core::error::CoreError> {
        self.inner.delete_by_prefix(prefix).await
    }
    async fn stat_by_prefix(
        &self,
        prefix: &str,
    ) -> Result<(u64, u64), batlehub_core::error::CoreError> {
        self.inner.stat_by_prefix(prefix).await
    }
    async fn list_keys(
        &self,
        prefix: &str,
    ) -> Result<Vec<String>, batlehub_core::error::CoreError> {
        self.inner.list_keys(prefix).await
    }
}

/// Two segments — a full one and a tail unique to this run — and their
/// `StoreOutcome`, as the fill will compute it.
fn fill_payload(label: &str) -> (Vec<Bytes>, batlehub_core::ports::StoreOutcome) {
    let full = Bytes::from(vec![7u8; batlehub_core::ports::FILL_SEGMENT_BYTES]);
    let tail = upayload(label);
    let whole = [full.as_ref(), tail.as_ref()].concat();
    let outcome = batlehub_core::ports::StoreOutcome {
        content_hash: hex::encode(Sha256::digest(&whole)),
        size: whole.len() as u64,
    };
    (vec![full, tail], outcome)
}

async fn put_all(router: &StorageRouter, staged: &str, segments: &[Bytes]) {
    for (n, seg) in segments.iter().enumerate() {
        router
            .put_segment(staged, n as u32, seg.clone())
            .await
            .unwrap();
    }
}

/// Segments are staging: they reach the leaf untracked, `promote_segments`
/// assembles them straight into `blob/<hash>` on a first reference, and a
/// dedup hit assembles nothing and deletes them.
#[tokio::test]
async fn segments_promote_into_the_blob_and_a_dedup_hit_assembles_nothing() {
    let Some(url) = db_url() else { return };
    let fs = make_fs("segments").await;
    let leaf = Arc::new(CountingLeaf {
        inner: fs.clone(),
        assembled: AtomicU64::new(0),
    });
    let pool = pool(&url).await;
    let mut backends: HashMap<String, Arc<dyn StorageBackend>> = HashMap::new();
    backends.insert("default".to_owned(), leaf.clone());
    let router = StorageRouter::new(backends, "default".to_owned(), HashMap::new(), pool.clone());

    let (segments, outcome) = fill_payload("segments-promote");
    let whole: Vec<u8> = segments.concat();
    let key = ukey("npm", "segmented");
    let staged = batlehub_core::ports::staging_key_for(&key);
    put_all(&router, &staged, &segments).await;
    let seg0 = batlehub_core::ports::segment_key(&staged, 0).unwrap();
    assert_eq!(
        tracked_rows(&pool, &staged).await + tracked_rows(&pool, &seg0).await,
        0
    );
    let read = router
        .get_segment(&staged, 1)
        .await
        .unwrap()
        .expect("committed segment");
    assert_eq!(
        batlehub_core::ports::collect_byte_stream(read)
            .await
            .unwrap(),
        segments[1]
    );
    assert!(
        !router.exists(&key).await.unwrap(),
        "not servable before promotion"
    );

    router
        .promote_segments(&staged, 2, &key, &outcome)
        .await
        .unwrap();
    assert_eq!(leaf.assembled.load(Ordering::Relaxed), 1);
    assert!(fs
        .exists(&format!("blob/{}", outcome.content_hash))
        .await
        .unwrap());
    assert!(
        router.get_segment(&staged, 0).await.unwrap().is_none(),
        "segments consumed"
    );
    assert_eq!(
        tracked_rows(&pool, &key).await,
        2,
        "one ref, one storage row"
    );
    assert_eq!(
        collect(router.retrieve(&key).await.unwrap().unwrap()).await,
        whole
    );
    let from = router.retrieve_from(&key, 5).await.unwrap().unwrap();
    assert_eq!(collect(from).await, whole[5..]);

    // The same bytes filled for a second key: one more ref, no assembly.
    let second = ukey("npm", "segmented-again");
    let staged = batlehub_core::ports::staging_key_for(&second);
    put_all(&router, &staged, &segments).await;
    router
        .promote_segments(&staged, 2, &second, &outcome)
        .await
        .unwrap();
    assert_eq!(
        leaf.assembled.load(Ordering::Relaxed),
        1,
        "a dedup hit assembles nothing"
    );
    assert!(
        router.get_segment(&staged, 1).await.unwrap().is_none(),
        "segments deleted"
    );
    assert_eq!(
        collect(router.retrieve(&second).await.unwrap().unwrap()).await,
        whole
    );
}

/// The trait-default assembly through the router lands as a tracked, dedup'd
/// artifact; the segment methods refuse a logical key outright.
#[tokio::test]
async fn segments_on_the_router_route_to_the_leaf_and_refuse_logical_keys() {
    let Some(url) = db_url() else { return };
    let fs = make_fs("segment-routes").await;
    let pool = pool(&url).await;
    let router = single_backend_router(fs.clone(), pool.clone());

    let key = ukey("npm", "assembled");
    let data = upayload("segment-default-assembly");
    assert!(router.put_segment(&key, 0, data.clone()).await.is_err());
    assert!(router.get_segment(&key, 0).await.is_err());
    assert!(router.delete_segments(&key, 1).await.is_err());

    let staged = batlehub_core::ports::staging_key_for(&key);
    router.put_segment(&staged, 0, data.clone()).await.unwrap();
    router.assemble_segments(&staged, 1, &key).await.unwrap();
    assert_eq!(tracked_rows(&pool, &key).await, 2);
    assert!(fs.exists(&content_key(&data)).await.unwrap());
    assert_eq!(
        collect(router.retrieve(&key).await.unwrap().unwrap()).await,
        data.as_ref()
    );
    router.delete_segments(&staged, 1).await.unwrap();
    assert!(router.get_segment(&staged, 0).await.unwrap().is_none());
    // Nothing stale on a fresh leaf; the sweep reaches it through the router.
    assert_eq!(
        router
            .delete_stale_staging(std::time::Duration::from_secs(3600))
            .await
            .unwrap(),
        0
    );
}

/// A leaf that, while writing a blob, needs a connection of the router's pool —
/// as every other request does while a large upload is being written.
struct PoolProbingLeaf {
    inner: Arc<FilesystemStorageBackend>,
    pool: PgPool,
    starved: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl StorageBackend for PoolProbingLeaf {
    async fn store(
        &self,
        key: &str,
        data: Bytes,
        meta: StorageMeta,
    ) -> Result<(), batlehub_core::error::CoreError> {
        if sqlx::query("SELECT 1").execute(&self.pool).await.is_err() {
            self.starved.store(true, Ordering::SeqCst);
        }
        self.inner.store(key, data, meta).await
    }
    async fn retrieve(
        &self,
        key: &str,
    ) -> Result<Option<StoredArtifact>, batlehub_core::error::CoreError> {
        self.inner.retrieve(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool, batlehub_core::error::CoreError> {
        self.inner.exists(key).await
    }
    async fn delete(&self, key: &str) -> Result<bool, batlehub_core::error::CoreError> {
        self.inner.delete(key).await
    }
    async fn delete_by_prefix(
        &self,
        prefix: &str,
    ) -> Result<usize, batlehub_core::error::CoreError> {
        self.inner.delete_by_prefix(prefix).await
    }
    async fn stat_by_prefix(
        &self,
        prefix: &str,
    ) -> Result<(u64, u64), batlehub_core::error::CoreError> {
        self.inner.stat_by_prefix(prefix).await
    }
    async fn list_keys(
        &self,
        prefix: &str,
    ) -> Result<Vec<String>, batlehub_core::error::CoreError> {
        self.inner.list_keys(prefix).await
    }
}

#[tokio::test]
async fn a_blob_is_written_without_holding_a_pool_connection() {
    let Some(url) = db_url() else { return };
    pool(&url).await;
    let one = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect(&url)
        .await
        .unwrap();
    let leaf = Arc::new(PoolProbingLeaf {
        inner: make_fs("pool-probe").await,
        pool: one.clone(),
        starved: Default::default(),
    });
    let mut backends: HashMap<String, Arc<dyn StorageBackend>> = HashMap::new();
    backends.insert("default".to_owned(), leaf.clone());
    let router = StorageRouter::new(backends, "default".to_owned(), HashMap::new(), one);

    router
        .store(
            &ukey("npm", "pool-probe"),
            upayload("pool-probe"),
            StorageMeta::default(),
        )
        .await
        .unwrap();

    assert!(!leaf.starved.load(Ordering::SeqCst));
}

#[tokio::test]
async fn of_two_concurrent_store_new_calls_one_claims_the_key() {
    let Some(url) = db_url() else { return };
    let router = single_backend_router(make_fs("store-new").await, pool(&url).await);
    let key = ukey("maven", "store-new");

    let (a, b) = tokio::join!(
        router.store_new(&key, upayload("store-new-a"), StorageMeta::default()),
        router.store_new(&key, upayload("store-new-b"), StorageMeta::default()),
    );

    assert_eq!([a.unwrap(), b.unwrap()].iter().filter(|c| **c).count(), 1);
    assert!(!router
        .store_new(&key, upayload("store-new-c"), StorageMeta::default())
        .await
        .unwrap());
}
