//! RFC 0054 §6.3: move locally published RPMs with a non-zero epoch from the
//! legacy `packages/<epoch>-<nevra>.rpm` to `packages/<epoch>/<nevra>.rpm`.
//!
//! The server runs [`RpmEpochMigration::migrate_batch`] per RPM registry under
//! a transaction-scoped advisory lock, at start and every 15 minutes, and
//! again at once while a batch reports [`BatchOutcome::more`]. Every step is
//! idempotent, so a crash, a timeout or a second replica resumes rather than
//! repeats.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use batlehub_adapters::repo::{rpm, OpenPgpSigner};
use batlehub_core::{
    error::CoreError,
    ports::{StorageBackend, StorageMeta},
};

use super::publish::{regenerate_rpm, regenerate_until_settled, rpm_sidecar_key};
use super::repo_storage_key;

/// At most this many objects are moved by one batch (§6.3).
pub const BATCH_MAX_OBJECTS: usize = 100;
/// At most this many bytes are copied by one batch (§6.3).
pub const BATCH_MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// What one batch did for one registry.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BatchOutcome {
    /// Objects moved (both legacy keys deleted).
    pub moved: usize,
    /// A bound was reached: run another batch at once.
    pub more: bool,
}

/// Per-process state of the migration: which legacy-shaped sidecars are
/// epoch 0 (never read again), which warnings were already logged, and how
/// many objects each registry has moved since its last `done` line.
#[derive(Default)]
pub struct RpmEpochMigration {
    epoch_zero: Mutex<HashSet<String>>,
    warned: Mutex<HashSet<String>>,
    moved: Mutex<HashMap<String, usize>>,
}

enum Step {
    Moved,
    Left,
}

impl RpmEpochMigration {
    /// Run one bounded batch over `registry`'s `_index/rpm/`, then regenerate
    /// its repodata when the marker says a move happened (§6.3 steps 1–8).
    pub async fn migrate_batch(
        &self,
        storage: &dyn StorageBackend,
        registry: &str,
        signer: Option<&OpenPgpSigner>,
    ) -> Result<BatchOutcome, CoreError> {
        let prefix = format!("local:{registry}/_index/rpm/");
        let marker = repo_storage_key(registry, "_migration/rpm-epoch");
        let mut keys = storage.list_keys(&prefix).await?;
        keys.sort();
        let mut out = BatchOutcome::default();
        let mut bytes = 0u64;
        let mut legacy = 0usize;
        for key in keys {
            let Some(stem) = key
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".json"))
                .filter(|stem| !stem.contains('/'))
            else {
                continue;
            };
            if rpm::legacy_to_storage_path(stem).is_none() || self.is_epoch_zero(&key) {
                continue;
            }
            if out.moved >= BATCH_MAX_OBJECTS || bytes >= BATCH_MAX_BYTES {
                out.more = true;
                break;
            }
            let Some(raw) = read(storage, &key).await? else {
                continue;
            };
            let pkg = match serde_json::from_slice::<rpm::RpmPackage>(&raw) {
                Ok(pkg) => pkg,
                Err(e) => {
                    legacy += 1;
                    self.warn_once(registry, &key, || {
                        format!(
                            "{key} fails check_coordinate (unreadable sidecar: {e}); left in place"
                        )
                    });
                    continue;
                }
            };
            if pkg.epoch == 0 {
                self.lock(&self.epoch_zero).insert(key);
                continue;
            }
            legacy += 1;
            if let Err(e) = rpm::check_coordinate(&pkg) {
                self.warn_once(registry, &key, || {
                    format!("{key} fails check_coordinate ({e}); left in place")
                });
                continue;
            }
            // A sidecar under another epoch's legacy name is no state a publish writes.
            if pkg.legacy_storage_id() != stem {
                self.warn_once(registry, &key, || {
                    format!(
                        "{key} records {} (epoch {}); left in place",
                        pkg.nevra(),
                        pkg.epoch
                    )
                });
                continue;
            }
            match self
                .move_one(storage, registry, &key, &marker, &pkg, &mut bytes)
                .await?
            {
                Step::Moved => {
                    out.moved += 1;
                    legacy -= 1;
                }
                Step::Left => {}
            }
        }
        if storage.exists(&marker).await? {
            regenerate_until_settled(storage, &prefix, || {
                regenerate_rpm(storage, registry, signer)
            })
            .await
            .map_err(|e| CoreError::Storage(format!("rpm epoch migration: {e}")))?;
            storage.delete(&marker).await?;
        }
        if !out.more {
            metrics::gauge!("batlehub_rpm_epoch_legacy_objects", "registry" => registry.to_owned())
                .set(legacy as f64);
        }
        let mut moved = self.lock(&self.moved);
        let total = moved.entry(registry.to_owned()).or_default();
        *total += out.moved;
        if !out.more && out.moved == 0 && *total > 0 {
            tracing::info!("rpm epoch migration: {registry}: done, moved {total}");
            *total = 0;
        }
        Ok(out)
    }

    /// §6.3 steps 3 to 7 for one legacy object.
    async fn move_one(
        &self,
        storage: &dyn StorageBackend,
        registry: &str,
        legacy_sidecar: &str,
        marker: &str,
        pkg: &rpm::RpmPackage,
        copied_bytes: &mut u64,
    ) -> Result<Step, CoreError> {
        let new_path = pkg.storage_path();
        let new_sidecar = rpm_sidecar_key(registry, &new_path);
        let new_location = format!("packages/{new_path}.rpm");
        let legacy_blob = repo_storage_key(
            registry,
            &format!("packages/{}.rpm", pkg.legacy_storage_id()),
        );
        // Steps 3–5; a lost `store_new` race goes back to step 3, a bounded number of times.
        let mut copied = false;
        for _ in 0..3 {
            if let Some(held) = read(storage, &new_sidecar).await? {
                let held = serde_json::from_slice::<rpm::RpmPackage>(&held)
                    .map(|h| h.sha256)
                    .unwrap_or_default();
                if held == pkg.sha256 {
                    copied = true;
                    break;
                }
                self.warn_once(registry, legacy_sidecar, || {
                    format!(
                        "{} is held at both paths with different checksums ({}, {held}); the \
                         new path is kept",
                        pkg.nevra(),
                        pkg.sha256
                    )
                });
                return Ok(Step::Left);
            }
            let Some(blob) = storage.retrieve(&legacy_blob).await? else {
                self.warn_once(registry, legacy_sidecar, || {
                    format!("{legacy_sidecar} has no blob; left in place")
                });
                return Ok(Step::Left);
            };
            let stored = storage
                .store_streaming(
                    &repo_storage_key(registry, &new_location),
                    blob.stream,
                    blob.meta,
                )
                .await?;
            *copied_bytes = copied_bytes.saturating_add(stored.size);
            let moved = rpm::RpmPackage {
                location: new_location.clone(),
                ..pkg.clone()
            };
            let json = serde_json::to_vec(&moved).map_err(|e| CoreError::Other(e.into()))?;
            if storage
                .store_new(&new_sidecar, json.into(), StorageMeta::default())
                .await?
            {
                copied = true;
                break;
            }
        }
        if !copied {
            return Ok(Step::Left);
        }
        // Step 6: the marker first, so a crash after a delete still regenerates.
        storage
            .store(
                marker,
                bytes::Bytes::from_static(b"1"),
                StorageMeta::default(),
            )
            .await?;
        let still_ours = read(storage, legacy_sidecar)
            .await?
            .and_then(|b| serde_json::from_slice::<rpm::RpmPackage>(&b).ok())
            .is_some_and(|h| h.epoch == pkg.epoch && h.sha256 == pkg.sha256);
        if !still_ours {
            return Ok(Step::Left);
        }
        // Step 7: blob before sidecar, so the sidecar keeps refusing an epoch-0
        // publish of this id until the blob is gone.
        storage.delete(&legacy_blob).await?;
        storage.delete(legacy_sidecar).await?;
        Ok(Step::Moved)
    }

    fn is_epoch_zero(&self, key: &str) -> bool {
        self.lock(&self.epoch_zero).contains(key)
    }

    fn warn_once(&self, registry: &str, key: &str, message: impl FnOnce() -> String) {
        if self.lock(&self.warned).insert(key.to_owned()) {
            tracing::warn!("rpm epoch migration: {registry}: {}", message());
        }
    }

    fn lock<'a, T>(&self, m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
        m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

async fn read(storage: &dyn StorageBackend, key: &str) -> Result<Option<Vec<u8>>, CoreError> {
    match storage.retrieve(key).await? {
        Some(a) => Ok(Some(
            batlehub_core::ports::collect_byte_stream(a.stream)
                .await?
                .to_vec(),
        )),
        None => Ok(None),
    }
}
