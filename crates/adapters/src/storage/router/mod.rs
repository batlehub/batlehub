use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use sha2::Digest;
use sqlx::PgPool;

use batlehub_core::{
    error::CoreError,
    ports::{ByteStream, StorageBackend, StorageMeta, StoreOutcome, StoredArtifact},
};

mod routing;
mod tracking;

pub use routing::route_key_to_backend;

/// Escape `%`, `_`, and `\` in `prefix` and append a trailing `%`, so it can be
/// bound to a `LIKE ... ESCAPE '\'` clause without literal wildcard characters
/// in the prefix (e.g. from a package name/version) matching more broadly than
/// intended.
fn like_prefix_pattern(prefix: &str) -> String {
    let mut escaped = String::with_capacity(prefix.len() + 1);
    for c in prefix.chars() {
        if c == '\\' || c == '%' || c == '_' {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped.push('%');
    escaped
}

/// Routes artifact storage operations across multiple named backends, with
/// content-addressable deduplication via the `artifact_dedup_index` and
/// `artifact_dedup_refs` tables.
///
/// **Dedup model:**
/// - Physical blobs are stored under `"blob/{sha256_hex}"` in the selected backend.
/// - `artifact_dedup_refs` maps each logical artifact key to a content hash.
/// - `artifact_dedup_index` maps each content hash to its physical key and ref count.
/// - When two logical keys share identical bytes, only one physical blob is written.
/// - Deleting a logical key decrements the ref count; the blob is deleted only when
///   the ref count reaches zero.
/// - Artifacts written before this feature was enabled have no dedup entries and are
///   served via the legacy path (direct logical-key lookup).
///
/// **What the router delegates, and what it answers itself.** Per-key operations
/// reach the backend underneath: `store`, `retrieve`, `exists` and `delete` all
/// resolve a backend and call it, `delete` on the physical `blob/<hash>` key
/// once the last reference is gone.
///
/// The three prefix operations do not. [`delete_by_prefix`], [`stat_by_prefix`]
/// and [`list_keys`] are answered from `artifact_dedup_refs` unioned with
/// `artifact_storage`, and never call their namesake on a backend. They cannot
/// delegate: the caller's prefix is a *logical* one such as `artifact:npm/`,
/// while the physical objects sit at `blob/<sha256>`, so a backend-side scan
/// would match nothing. `delete_by_prefix` accordingly resolves the logical keys
/// here and deletes them one at a time through [`delete`].
///
/// The practical consequence is that a leaf backend's own implementation of
/// those three is dead code in the wired server, since `initialize_storage`
/// wraps even a single backend in a router. It still has to be correct; see the
/// note on the `StorageBackend` trait.
///
/// [`delete_by_prefix`]: StorageBackend::delete_by_prefix
/// [`stat_by_prefix`]: StorageBackend::stat_by_prefix
/// [`list_keys`]: StorageBackend::list_keys
/// [`delete`]: StorageBackend::delete
pub struct StorageRouter {
    pub(super) backends: HashMap<String, Arc<dyn StorageBackend>>,
    pub(super) default_name: String,
    /// registry_name → backend_name from RegistryConfig.storage
    pub(super) registry_assignments: HashMap<String, String>,
    pub(super) pool: PgPool,
    pub(super) read_caches: std::sync::Arc<crate::db::read_cache::ReadCaches>,
}

impl StorageRouter {
    pub fn new(
        backends: HashMap<String, Arc<dyn StorageBackend>>,
        default_name: String,
        registry_assignments: HashMap<String, String>,
        pool: PgPool,
    ) -> Self {
        Self {
            backends,
            default_name,
            registry_assignments,
            pool,
            read_caches: Default::default(),
        }
    }

    /// Read through `caches` — the set the server's invalidation listener
    /// keeps fresh — instead of a private set no listener runs for, which
    /// sends every read to the database.
    pub fn with_read_caches(
        mut self,
        caches: std::sync::Arc<crate::db::read_cache::ReadCaches>,
    ) -> Self {
        self.read_caches = caches;
        self
    }

    fn backend_name_for_key(&self, key: &str) -> &str {
        routing::route_key_to_backend(key, &self.registry_assignments, &self.default_name)
    }

    /// The leaf backend holding `key`, when `key` is a staging key.
    ///
    /// Staged bytes are unverified and live for one request, so they never
    /// enter the dedup tables or `artifact_storage`: every operation on them
    /// goes straight to the backend their destination routes to, and
    /// [`promote_segments`](StorageBackend::promote_segments) is what gives them a logical key.
    fn staging_leaf(&self, key: &str) -> Option<&Arc<dyn StorageBackend>> {
        batlehub_core::ports::staged_destination(key)
            .map(|_| self.resolve_backend(self.backend_name_for_key(key)))
    }

    /// [`staging_leaf`](Self::staging_leaf) for the segment methods, which
    /// have no meaning on a logical key.
    fn segment_leaf(&self, staged: &str) -> Result<&Arc<dyn StorageBackend>, CoreError> {
        batlehub_core::ports::require_segment_key(staged, 0)?;
        self.staging_leaf(staged).ok_or_else(|| {
            CoreError::InvalidInput(format!("{staged:?} is not a fill's staging key"))
        })
    }

    pub(super) fn resolve_backend(&self, name: &str) -> &Arc<dyn StorageBackend> {
        self.backends
            .get(name)
            .or_else(|| self.backends.get(&self.default_name))
            .expect("default storage backend must always be present")
    }

    /// Resolve the backend for a legacy (pre-dedup) artifact `key`: the backend
    /// recorded in `artifact_storage` when it exists, or the backend the
    /// routing rules currently assign the key to otherwise (never recorded, or
    /// predates that bookkeeping). Shared by `retrieve`/`exists`/`delete`'s
    /// legacy-path fallback.
    async fn legacy_backend_for(&self, key: &str) -> Result<Arc<dyn StorageBackend>, CoreError> {
        match self.recorded_backend_for_key(key).await? {
            Some(b) => Ok(b),
            None => Ok(self.resolve_backend(self.backend_name_for_key(key)).clone()),
        }
    }

    /// Run the dedup bookkeeping transaction for a logical `target.key` whose
    /// bytes hash to `target.content_hash`, materializing the physical blob
    /// from `source` when it is not already there.
    ///
    /// Shared by [`store`](StorageBackend::store) (bytes already in hand) and
    /// [`store_streaming`](StorageBackend::store_streaming) (bytes already
    /// staged at a temporary key). The blob is written *before* the
    /// transaction opens: it is content-addressed, so a second write of it is
    /// harmless, and a connection and a row lock held for a whole upload
    /// starved the pool under parallel publishes. The transaction then only
    /// moves rows, and re-checks the blob is still there before it commits.
    /// Any staged blob that turns out to be redundant is deleted.
    async fn finalize_dedup(
        &self,
        target: &DedupTarget<'_>,
        backend_name: &str,
        backend: &Arc<dyn StorageBackend>,
        source: BlobSource,
    ) -> Result<(), CoreError> {
        self.finalize_dedup_as(target, backend_name, backend, source, false)
            .await
            .map(|_| ())
    }

    /// [`Self::finalize_dedup`]; under `create_new`, `false` and no row
    /// written when `target.key` is already mapped. The blob, written first,
    /// is then an orphan only when it is not another key's.
    async fn finalize_dedup_as(
        &self,
        target: &DedupTarget<'_>,
        backend_name: &str,
        backend: &Arc<dyn StorageBackend>,
        source: BlobSource,
        create_new: bool,
    ) -> Result<bool, CoreError> {
        // Not trusting `ref_count > 1`: storage cleared without resetting the
        // database leaves the index claiming blobs that are gone, and a store
        // that trusted it returned success having written nothing
        // (tests/heavy/npm.sh).
        if backend.exists(target.content_key).await.unwrap_or(false) {
            source.discard_staged(backend).await;
        } else if let Err(e) = source.materialize(backend, target.content_key).await {
            source.discard_staged(backend).await;
            return Err(e);
        }

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("failed to begin transaction: {e}")))?;

        // Check whether this logical key already maps to a content hash.  A
        // re-store of identical bytes for the same key must NOT increment ref_count.
        let existing_hash: Option<String> = sqlx::query_scalar(
            "SELECT content_hash FROM artifact_dedup_refs WHERE logical_key = $1 FOR UPDATE",
        )
        .bind(target.key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(e.to_string()))?;

        if create_new && existing_hash.is_some() {
            tx.rollback().await.ok();
            return Ok(false);
        }
        if existing_hash.as_deref() == Some(target.content_hash) {
            tx.rollback().await.ok();
        } else if !Self::commit_new_hash(tx, target, backend, existing_hash, create_new).await? {
            return Ok(false);
        }

        // Keep the legacy artifact_storage record for routing and size queries.
        self.record_backend(target.key, backend_name, target.size)
            .await;
        // Committed: a re-pointed key must not be read from this replica's
        // cache before its own notification arrives.
        self.read_caches.dedup.forget(&target.key.to_owned());

        Ok(true)
    }

    /// A new (or changed) content hash for `key`, whose blob is already
    /// written: increment ref counts, remap the logical key, decrement the
    /// replaced hash, and commit. Under `create_new` the key is claimed rather
    /// than overwritten: `false`, and nothing committed, when a concurrent
    /// store claimed it first.
    async fn commit_new_hash(
        mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
        target: &DedupTarget<'_>,
        backend: &Arc<dyn StorageBackend>,
        existing_hash: Option<String>,
        create_new: bool,
    ) -> Result<bool, CoreError> {
        // Increment (or insert) ref count for the new hash.
        sqlx::query(
            r#"
            INSERT INTO artifact_dedup_index (content_hash, content_key, ref_count, size_bytes)
            VALUES ($1, $2, 1, $3)
            ON CONFLICT (content_hash) DO UPDATE
                SET ref_count = artifact_dedup_index.ref_count + 1
            "#,
        )
        .bind(target.content_hash)
        .bind(target.content_key)
        .bind(target.size.map(|s| s as i64))
        .execute(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("dedup index upsert failed: {e}")))?;

        // Map logical key → content hash (propagate errors instead of silently dropping).
        // This must happen before the old hash's row is touched below, so that the
        // foreign key from artifact_dedup_refs no longer points at the old hash when
        // we try to delete it.
        let mapped = match !create_new {
            true => {
                r#"
                INSERT INTO artifact_dedup_refs (logical_key, content_hash)
                VALUES ($1, $2)
                ON CONFLICT (logical_key) DO UPDATE SET content_hash = EXCLUDED.content_hash
                "#
            }
            false => {
                r#"
                INSERT INTO artifact_dedup_refs (logical_key, content_hash)
                VALUES ($1, $2)
                ON CONFLICT (logical_key) DO NOTHING
                "#
            }
        };
        let claimed = sqlx::query(mapped)
            .bind(target.key)
            .bind(target.content_hash)
            .execute(&mut *tx)
            .await
            .map_err(|e| CoreError::Storage(format!("dedup refs insert failed: {e}")))?
            .rows_affected();
        if claimed == 0 {
            tx.rollback().await.ok();
            return Ok(false);
        }

        // Decrement ref count for the previous hash if the key is being replaced.
        if let Some(old_hash) = &existing_hash {
            let old_count: i32 = sqlx::query_scalar(
                "UPDATE artifact_dedup_index SET ref_count = ref_count - 1 \
                 WHERE content_hash = $1 RETURNING ref_count",
            )
            .bind(old_hash)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| CoreError::Storage(e.to_string()))?;

            if old_count <= 0 {
                sqlx::query("DELETE FROM artifact_dedup_index WHERE content_hash = $1")
                    .bind(old_hash)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| CoreError::Storage(e.to_string()))?;
            }
        }

        // The index row is locked now: a delete that dropped the last
        // reference — and the blob — between the write above and here would
        // otherwise leave this key pointing at nothing.
        if !backend.exists(target.content_key).await.unwrap_or(false) {
            tx.rollback().await.ok();
            return Err(CoreError::Storage(format!(
                "blob {} was deleted while {} was being stored; retry",
                target.content_key, target.key
            )));
        }

        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        Ok(true)
    }
}

impl StorageRouter {
    /// `store`'s dedup path; `create_new` as in [`Self::finalize_dedup_as`].
    async fn store_inline(
        &self,
        key: &str,
        data: Bytes,
        meta: StorageMeta,
        create_new: bool,
    ) -> Result<bool, CoreError> {
        // Off the async runtime: hashing a 500 MB artifact stalls the worker.
        let hashed = data.clone();
        let content_hash =
            tokio::task::spawn_blocking(move || hex::encode(sha2::Sha256::digest(&hashed)))
                .await
                .map_err(|e| CoreError::Storage(format!("hashing task failed: {e}")))?;
        let content_key = format!("blob/{content_hash}");
        // Recorded, so `size` answers from the row rather than the bytes.
        let size = meta.size.or(Some(data.len() as u64));

        let backend_name = self.backend_name_for_key(key).to_owned();
        let backend = self.resolve_backend(&backend_name).clone();

        let target = DedupTarget {
            key,
            content_hash: &content_hash,
            content_key: &content_key,
            size,
        };
        self.finalize_dedup_as(
            &target,
            &backend_name,
            &backend,
            BlobSource::Inline(data, meta),
            create_new,
        )
        .await
    }
}

/// The logical/physical identity of one dedup transaction: which logical key
/// is being stored, the content hash its bytes produced, the physical blob
/// key that hash maps to, and the byte size (when known). Built once by
/// `store`/`store_streaming` and threaded through [`StorageRouter::finalize_dedup`]
/// and [`StorageRouter::commit_new_hash`] by reference.
///
/// Deliberately excludes `backend_name`/`backend`/`source`: those describe
/// *where* the blob is written and *how* its bytes are obtained, a separate
/// concern from *what* is being deduplicated.
struct DedupTarget<'a> {
    key: &'a str,
    content_hash: &'a str,
    content_key: &'a str,
    size: Option<u64>,
}

/// How [`StorageRouter::finalize_dedup`] obtains the physical blob bytes when a
/// content hash is seen for the first time.
enum BlobSource {
    /// Bytes already in memory (the `store` path).
    Inline(Bytes, StorageMeta),
    /// Bytes already streamed to a staging key (the `store_streaming` path),
    /// promoted to the content key with a cheap backend move.
    Staged(String),
    /// A cold fill's segments (RFC 0048-bis), assembled by the leaf straight
    /// into the content key — never into a staging object copied a second
    /// time — and only on a first reference.
    Segments { staged: String, count: u32 },
    /// Nothing to write: the blob is another key's already
    /// ([`link_content`](StorageBackend::link_content)). Reaching
    /// `materialize` means it went away, which is an error.
    Present,
}

impl BlobSource {
    /// Place the blob at `content_key` (first reference only).
    async fn materialize(
        &self,
        backend: &Arc<dyn StorageBackend>,
        content_key: &str,
    ) -> Result<(), CoreError> {
        match self {
            BlobSource::Inline(data, meta) => {
                backend.store(content_key, data.clone(), meta.clone()).await
            }
            BlobSource::Staged(staging_key) => backend.move_key(staging_key, content_key).await,
            // Assembly leaves the segments on S3; delete them here so every
            // path through `finalize_dedup` consumes the source, as a move does.
            BlobSource::Segments { staged, count } => {
                backend
                    .assemble_segments(staged, *count, content_key)
                    .await?;
                self.discard_staged(backend).await;
                Ok(())
            }
            BlobSource::Present => Err(CoreError::Storage(format!(
                "blob {content_key} is no longer there to link"
            ))),
        }
    }

    /// Best-effort removal of a staged blob that won't be promoted.
    async fn discard_staged(&self, backend: &Arc<dyn StorageBackend>) {
        match self {
            BlobSource::Inline(..) | BlobSource::Present => {}
            BlobSource::Staged(staging_key) => {
                if let Err(e) = backend.delete(staging_key).await {
                    tracing::warn!(key = %staging_key, error = %e, "failed to delete staged blob");
                }
            }
            BlobSource::Segments { staged, count } => {
                if let Err(e) = backend.delete_segments(staged, *count).await {
                    tracing::warn!(key = %staged, error = %e, "failed to delete fill segments");
                }
            }
        }
    }
}

#[async_trait]
impl StorageBackend for StorageRouter {
    async fn store(&self, key: &str, data: Bytes, meta: StorageMeta) -> Result<(), CoreError> {
        if let Some(leaf) = self.staging_leaf(key) {
            return leaf.store(key, data, meta).await;
        }
        self.store_inline(key, data, meta, false).await.map(|_| ())
    }

    /// Claimed through `artifact_dedup_refs`, so of two concurrent writers of
    /// one key exactly one gets `true`.
    async fn store_new(
        &self,
        key: &str,
        data: Bytes,
        meta: StorageMeta,
    ) -> Result<bool, CoreError> {
        if let Some(leaf) = self.staging_leaf(key) {
            return leaf.store_new(key, data, meta).await;
        }
        // A pre-dedup key has no refs row to conflict on.
        if self.exists(key).await? {
            return Ok(false);
        }
        self.store_inline(key, data, meta, true).await
    }

    /// Streaming counterpart to [`store`](Self::store). The bytes are streamed
    /// to a temporary staging key on the target backend (peak memory bounded to
    /// one chunk/part), and the content hash that decides dedup is computed
    /// during that write. The staged blob is then promoted to `blob/<hash>` with
    /// a cheap backend move on first reference, or discarded on a dedup hit.
    async fn store_streaming(
        &self,
        key: &str,
        stream: ByteStream,
        meta: StorageMeta,
    ) -> Result<StoreOutcome, CoreError> {
        if let Some(leaf) = self.staging_leaf(key) {
            return leaf.store_streaming(key, stream, meta).await;
        }
        let backend_name = self.backend_name_for_key(key).to_owned();
        let backend = self.resolve_backend(&backend_name).clone();

        let staging_key = format!("blob/staging/{}", uuid::Uuid::new_v4());
        let outcome = match backend.store_streaming(&staging_key, stream, meta).await {
            Ok(o) => o,
            Err(e) => {
                // The stream failed mid-write (e.g. size limit hit, or upstream
                // error). Drop any partially-written staging blob.
                if let Err(del) = backend.delete(&staging_key).await {
                    tracing::warn!(key = %staging_key, error = %del, "failed to delete partial staging blob");
                }
                return Err(e);
            }
        };
        let content_key = format!("blob/{}", outcome.content_hash);
        let size = Some(outcome.size);

        // `finalize_dedup` promotes or discards the staged blob on its own happy
        // paths, but its early DB-error returns do not. Keep the staging key here
        // and clean it up if finalize fails, so a transient DB error can never
        // leak an orphaned `blob/staging/<uuid>` (there is no staging GC sweep).
        let target = DedupTarget {
            key,
            content_hash: &outcome.content_hash,
            content_key: &content_key,
            size,
        };
        if let Err(e) = self
            .finalize_dedup(
                &target,
                &backend_name,
                &backend,
                BlobSource::Staged(staging_key.clone()),
            )
            .await
        {
            if let Err(del) = backend.delete(&staging_key).await {
                tracing::warn!(key = %staging_key, error = %del, "failed to delete staging blob after finalize_dedup error");
            }
            return Err(e);
        }

        Ok(outcome)
    }

    async fn put_segment(&self, staged: &str, n: u32, data: Bytes) -> Result<(), CoreError> {
        self.segment_leaf(staged)?
            .put_segment(staged, n, data)
            .await
    }

    async fn put_segment_parts(
        &self,
        staged: &str,
        n: u32,
        parts: Vec<Bytes>,
    ) -> Result<(), CoreError> {
        self.segment_leaf(staged)?
            .put_segment_parts(staged, n, parts)
            .await
    }

    async fn get_segment(&self, staged: &str, n: u32) -> Result<Option<ByteStream>, CoreError> {
        self.segment_leaf(staged)?.get_segment(staged, n).await
    }

    async fn delete_segments(&self, staged: &str, upto: u32) -> Result<(), CoreError> {
        self.segment_leaf(staged)?
            .delete_segments(staged, upto)
            .await
    }

    /// Maps `key` onto `blob/<content_hash>` through the same dedup
    /// transaction as a store, when that blob is already on the backend `key`
    /// routes to, referenced by a key of `key`'s own space (`artifact:hf/…`
    /// links only onto what `artifact:hf/…` holds: never another registry's
    /// or a hosted repository's content, which the caller has no right to),
    /// and recorded at `size` bytes. `commit_new_hash` re-checks the blob
    /// under the index row lock, so a concurrent delete of its last reference
    /// cannot leave `key` pointing at nothing.
    async fn link_content(
        &self,
        key: &str,
        content_hash: &str,
        size: u64,
    ) -> Result<bool, CoreError> {
        let is_sha256 = content_hash.len() == 64
            && content_hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        let Some((space, _)) = key.split_once('/') else {
            return Ok(false);
        };
        if !is_sha256 || self.staging_leaf(key).is_some() {
            return Ok(false);
        }
        let held: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT di.size_bytes FROM artifact_dedup_refs dr
             JOIN artifact_dedup_index di USING (content_hash)
             WHERE dr.content_hash = $1 AND dr.logical_key LIKE $2 ESCAPE '\\'
             LIMIT 1",
        )
        .bind(content_hash)
        .bind(like_prefix_pattern(&format!("{space}/")))
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(e.to_string()))?;
        if held != Some(i64::try_from(size).ok()) {
            return Ok(false);
        }
        let backend_name = self.backend_name_for_key(key).to_owned();
        let backend = self.resolve_backend(&backend_name).clone();
        let content_key = format!("blob/{content_hash}");
        if !backend.exists(&content_key).await? {
            return Ok(false);
        }
        let target = DedupTarget {
            key,
            content_hash,
            content_key: &content_key,
            size: Some(size),
        };
        self.finalize_dedup(&target, &backend_name, &backend, BlobSource::Present)
            .await?;
        Ok(true)
    }

    // `assemble_segments` keeps the trait default: re-streamed through this
    // router's `store_streaming`, so a logical `dest` gets its dedup rows.
    // `promote_segments` is the path that assembles nothing on a dedup hit.

    /// One dedup
    /// transaction for `key`; on a first reference the leaf assembles the
    /// segments straight into `blob/<hash>`, on a dedup hit they are deleted.
    async fn promote_segments(
        &self,
        staged: &str,
        count: u32,
        key: &str,
        outcome: &StoreOutcome,
    ) -> Result<(), CoreError> {
        batlehub_core::ports::require_segments(staged, count)?;
        let leaf = self.segment_leaf(staged)?.clone();
        let backend_name = self.backend_name_for_key(key).to_owned();
        let backend = self.resolve_backend(&backend_name).clone();
        // A staging key routes as its destination, so this holds unless the
        // caller promotes a fill of one artifact onto another's key.
        if !Arc::ptr_eq(&leaf, &backend) {
            return Err(CoreError::InvalidInput(format!(
                "segments of {staged} live on another backend than {key}"
            )));
        }
        let content_key = format!("blob/{}", outcome.content_hash);
        let target = DedupTarget {
            key,
            content_hash: &outcome.content_hash,
            content_key: &content_key,
            size: Some(outcome.size),
        };
        let source = BlobSource::Segments {
            staged: staged.to_owned(),
            count,
        };
        // `finalize_dedup` consumes the segments on its happy paths, not on an early database error.
        if let Err(e) = self
            .finalize_dedup(&target, &backend_name, &backend, source)
            .await
        {
            if let Err(del) = backend.delete_segments(staged, count).await {
                tracing::warn!(key = %staged, error = %del, "failed to delete fill segments after promotion error");
            }
            return Err(e);
        }
        Ok(())
    }

    async fn retrieve_from(
        &self,
        key: &str,
        offset: u64,
    ) -> Result<Option<StoredArtifact>, CoreError> {
        if let Some(leaf) = self.staging_leaf(key) {
            return leaf.retrieve_from(key, offset).await;
        }
        if let Some((content_key, backend)) = self.dedup_content_key(key).await? {
            if let Some(artifact) = backend.retrieve_from(&content_key, offset).await? {
                return Ok(Some(artifact));
            }
            self.read_caches.dedup.forget(&key.to_owned());
        }
        self.legacy_backend_for(key)
            .await?
            .retrieve_from(key, offset)
            .await
    }

    /// Every leaf's sweep; one leaf failing does not spare the others.
    async fn delete_stale_staging(
        &self,
        older_than: std::time::Duration,
    ) -> Result<usize, CoreError> {
        let mut total = 0;
        for (name, backend) in &self.backends {
            match backend.delete_stale_staging(older_than).await {
                Ok(n) => total += n,
                Err(e) => {
                    tracing::warn!(backend = %name, error = %e, "stale staging sweep failed")
                }
            }
        }
        Ok(total)
    }

    /// Intentionally unsupported: a logical key here is a row in `artifact_dedup_refs`
    /// pointing at a shared content blob, not a movable physical object, so a
    /// logical-key move has no stable meaning (see the `move_key` note on the
    /// [`StorageBackend`] trait). The router promotes staged blobs by calling
    /// `move_key` on the *inner* leaf backend, never on itself.
    async fn move_key(&self, _from: &str, _to: &str) -> Result<(), CoreError> {
        Err(CoreError::Storage(
            "move_key is not supported on the deduplicating storage router".into(),
        ))
    }

    /// From `artifact_storage`, without touching the bytes; a row with no
    /// size (written before sizes were recorded) falls back to the artifact.
    async fn size(&self, key: &str) -> Result<Option<u64>, CoreError> {
        let recorded: Option<Option<i64>> =
            sqlx::query_scalar("SELECT size_bytes FROM artifact_storage WHERE storage_key = $1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| CoreError::Storage(e.to_string()))?;
        match recorded.flatten() {
            Some(size) => Ok(u64::try_from(size).ok()),
            None => Ok(self.retrieve(key).await?.and_then(|s| s.meta.size)),
        }
    }

    async fn retrieve(&self, key: &str) -> Result<Option<StoredArtifact>, CoreError> {
        if let Some(leaf) = self.staging_leaf(key) {
            return leaf.retrieve(key).await;
        }
        // Dedup path: resolve logical key → physical content key.
        if let Some((content_key, backend)) = self.dedup_content_key(key).await? {
            let artifact = backend.retrieve(&content_key).await?;
            if artifact.is_some() {
                return Ok(artifact);
            }
            // Physical blob missing (possible race during first write); fall through.
            self.read_caches.dedup.forget(&key.to_owned());
        }

        // Legacy path: artifact was stored before dedup was enabled.
        let backend = self.legacy_backend_for(key).await?;
        let artifact = backend.retrieve(key).await?;
        if let Some(ref a) = artifact {
            if let Some(size) = a.meta.size {
                self.lazy_update_size(key, size).await;
            }
        }
        Ok(artifact)
    }

    async fn exists(&self, key: &str) -> Result<bool, CoreError> {
        if let Some(leaf) = self.staging_leaf(key) {
            return leaf.exists(key).await;
        }
        // Dedup path.
        if let Some((content_key, backend)) = self.dedup_content_key(key).await? {
            return backend.exists(&content_key).await;
        }

        // Legacy path.
        self.legacy_backend_for(key).await?.exists(key).await
    }

    async fn delete(&self, key: &str) -> Result<bool, CoreError> {
        if let Some(leaf) = self.staging_leaf(key) {
            return leaf.delete(key).await;
        }
        // ── Dedup path ────────────────────────────────────────────────────────
        // Delegates the heavy DB work to `delete_dedup_entry` in tracking.rs.
        let existed = if self.delete_dedup_entry(key).await? {
            true
        } else {
            // ── Legacy path ───────────────────────────────────────────────────
            let backend = self.legacy_backend_for(key).await?;
            backend.delete(key).await?
        };

        // Clean up the routing record regardless of path.
        let _ = sqlx::query("DELETE FROM artifact_storage WHERE storage_key = $1")
            .bind(key)
            .execute(&self.pool)
            .await
            .inspect_err(
                |e| tracing::warn!(error = %e, key, "failed to delete artifact_storage record"),
            );
        self.read_caches.dedup.forget(&key.to_owned());

        Ok(existed)
    }

    /// Returns count and total size of all logical artifact keys matching `prefix`.
    /// Queries the DB tables rather than the physical backend (which now stores
    /// content-addressed blobs under `blob/` prefixes).
    async fn stat_by_prefix(&self, prefix: &str) -> Result<(u64, u64), CoreError> {
        use sqlx::Row;
        let like = like_prefix_pattern(prefix);
        let row = sqlx::query(
            r#"
            SELECT COUNT(*) AS cnt, COALESCE(SUM(size_bytes), 0)::bigint AS total
            FROM artifact_storage
            WHERE storage_key LIKE $1 ESCAPE '\'
            "#,
        )
        .bind(&like)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(e.to_string()))?;

        // `SUM` of a `bigint` is a `numeric` in Postgres, hence the cast above.
        // Read with `?`, not `unwrap_or(0)`: decoding the uncast column failed on
        // every call, and the fallback turned it into a cache of N artifacts
        // weighing 0 B on the health page.
        let count: i64 = row
            .try_get("cnt")
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let total: i64 = row
            .try_get("total")
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        Ok((count as u64, total as u64))
    }

    async fn delete_by_prefix(&self, prefix: &str) -> Result<usize, CoreError> {
        let keys = self.logical_keys_by_prefix(prefix).await?;
        let count = keys.len();
        for key in keys {
            if let Err(e) = self.delete(&key).await {
                tracing::warn!(error = %e, key, "delete_by_prefix: failed to delete artifact");
            }
        }
        Ok(count)
    }

    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, CoreError> {
        self.logical_keys_by_prefix(prefix).await
    }
}
