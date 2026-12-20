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
use std::time::{Duration, Instant};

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
/// No new object is started once a batch has run this long (§6.3); the
/// repodata regeneration after it is never cut.
pub const BATCH_MAX_DURATION: Duration = Duration::from_secs(5 * 60);
/// One object's copy is abandoned after this long, and skipped until every
/// other object of the registry has had its turn.
pub const COPY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// What one batch did for one registry.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BatchOutcome {
    /// Objects moved (both legacy keys deleted).
    pub moved: usize,
    /// A bound was reached: run another batch at once.
    pub more: bool,
}

/// Per-process state of the migration: which legacy-shaped sidecars are
/// epoch 0 (never read again), which warnings were already logged, which
/// objects timed out this round, how many objects each registry has moved
/// since its last `done` line, and which registries carry a gauge.
#[derive(Default)]
pub struct RpmEpochMigration {
    epoch_zero: Mutex<HashSet<String>>,
    warned: Mutex<HashSet<String>>,
    slow: Mutex<HashSet<String>>,
    moved: Mutex<HashMap<String, usize>>,
    gauged: Mutex<HashSet<String>>,
}

enum Step {
    Moved,
    /// Set aside for an operator: no later pass moves it.
    Held,
    /// Not moved this time; a later pass retries it.
    Pending,
}

/// Whether the migration can move `held`, a legacy sidecar at its legacy
/// path: the rule-5 `409` promises a retry only then.
pub async fn movable(
    storage: &dyn StorageBackend,
    registry: &str,
    held: &rpm::RpmPackage,
) -> Result<bool, CoreError> {
    if held.epoch == 0 || rpm::check_coordinate(held).is_err() {
        return Ok(false);
    }
    let blob = repo_storage_key(
        registry,
        &format!("packages/{}.rpm", held.legacy_storage_id()),
    );
    if !storage.exists(&blob).await? {
        return Ok(false);
    }
    Ok(
        match read(storage, &rpm_sidecar_key(registry, &held.storage_path())).await? {
            None => true,
            Some(b) => serde_json::from_slice::<rpm::RpmPackage>(&b)
                .is_ok_and(|moved| moved.sha256 == held.sha256),
        },
    )
}

impl RpmEpochMigration {
    /// Run one bounded batch over `registry`'s `_index/rpm/`, then regenerate
    /// its repodata when this batch or an interrupted one moved something
    /// (§6.3 steps 1–8).
    pub async fn migrate_batch(
        &self,
        storage: &dyn StorageBackend,
        registry: &str,
        signer: Option<&OpenPgpSigner>,
    ) -> Result<BatchOutcome, CoreError> {
        let started = Instant::now();
        let prefix = format!("local:{registry}/_index/rpm/");
        let marker = repo_storage_key(registry, "_migration/rpm-epoch");
        let mut keys = storage.list_keys(&prefix).await?;
        keys.sort();
        let mut out = BatchOutcome::default();
        let mut bytes = 0u64;
        let (mut pending, mut held) = (0usize, 0usize);
        for key in keys {
            let Some(stem) = key
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".json"))
            else {
                continue;
            };
            let nested = stem.contains('/');
            if nested && !is_pre_slash_name(stem) {
                continue;
            }
            if (!nested && rpm::legacy_to_storage_path(stem).is_none()) || self.is_epoch_zero(&key)
            {
                continue;
            }
            if self.lock(&self.slow).contains(&key) {
                pending += 1;
                continue;
            }
            if out.moved >= BATCH_MAX_OBJECTS
                || bytes >= BATCH_MAX_BYTES
                || started.elapsed() >= BATCH_MAX_DURATION
            {
                out.more = true;
                break;
            }
            let step = match tokio::time::timeout(
                COPY_TIMEOUT,
                self.visit(storage, registry, &key, stem, &marker, &mut bytes),
            )
            .await
            {
                Ok(Ok(step)) => step,
                Ok(Err(e)) => {
                    self.warn_once(registry, &key, || format!("{key}: {e}; retried next pass"));
                    Some(Step::Pending)
                }
                Err(_) => {
                    self.lock(&self.slow).insert(key.clone());
                    self.warn_once(registry, &key, || {
                        format!(
                            "{key}: the copy took longer than {}s; retried after the others",
                            COPY_TIMEOUT.as_secs()
                        )
                    });
                    Some(Step::Pending)
                }
            };
            match step {
                Some(Step::Moved) => out.moved += 1,
                Some(Step::Held) => held += 1,
                Some(Step::Pending) => pending += 1,
                None => {}
            }
        }
        if !out.more {
            self.lock(&self.slow).clear();
        }
        let total = {
            let mut moved = self.lock(&self.moved);
            let total = moved.entry(registry.to_owned()).or_default();
            *total += out.moved;
            *total
        };
        if out.moved > 0 || storage.exists(&marker).await? {
            regenerate_until_settled(storage, &prefix, || {
                regenerate_rpm(storage, registry, signer)
            })
            .await
            .map_err(|e| CoreError::Storage(format!("rpm epoch migration: {e}")))?;
            storage.delete(&marker).await?;
        }
        if !out.more {
            self.set_gauge(registry, pending, held);
            if pending == 0 && total > 0 {
                tracing::info!("rpm epoch migration: {registry}: done, moved {total}");
                self.lock(&self.moved).remove(registry);
            }
        }
        Ok(out)
    }

    /// Zero the gauges of registries no longer configured.
    pub fn forget_registries(&self, live: &HashSet<String>) {
        let gone: Vec<String> = self
            .lock(&self.gauged)
            .iter()
            .filter(|r| !live.contains(*r))
            .cloned()
            .collect();
        for registry in gone {
            self.set_gauge(&registry, 0, 0);
            self.lock(&self.gauged).remove(&registry);
        }
    }

    fn set_gauge(&self, registry: &str, pending: usize, held: usize) {
        for (state, n) in [("pending", pending), ("held", held)] {
            metrics::gauge!("batlehub_rpm_epoch_legacy_objects", "registry" => registry.to_owned(), "state" => state)
                .set(n as f64);
        }
        self.lock(&self.gauged).insert(registry.to_owned());
    }

    /// §6.3 steps 1–2 for one legacy-shaped sidecar; `None` when it is not
    /// a legacy object at all.
    async fn visit(
        &self,
        storage: &dyn StorageBackend,
        registry: &str,
        key: &str,
        stem: &str,
        marker: &str,
        bytes: &mut u64,
    ) -> Result<Option<Step>, CoreError> {
        let Some(raw) = read(storage, key).await? else {
            return Ok(None);
        };
        let pkg = match serde_json::from_slice::<rpm::RpmPackage>(&raw) {
            Ok(pkg) => pkg,
            Err(e) => {
                self.warn_once(registry, key, || {
                    format!("{key} fails check_coordinate (unreadable sidecar: {e}); left in place")
                });
                return Ok(Some(Step::Held));
            }
        };
        if pkg.epoch == 0 {
            self.lock(&self.epoch_zero).insert(key.to_owned());
            return Ok(None);
        }
        if let Err(e) = rpm::check_coordinate(&pkg) {
            self.warn_once(registry, key, || {
                format!("{key} fails check_coordinate ({e}); left in place")
            });
            return Ok(Some(Step::Held));
        }
        if stem.contains('/') || pkg.legacy_storage_id() != stem {
            self.warn_once(registry, key, || {
                format!(
                    "{key} records {} (epoch {}), not the package its path names; left in place",
                    pkg.nevra(),
                    pkg.epoch
                )
            });
            return Ok(Some(Step::Held));
        }
        self.move_one(storage, registry, key, marker, &pkg, bytes)
            .await
            .map(Some)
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
        let new_blob = repo_storage_key(registry, &new_location);
        let legacy_blob = repo_storage_key(
            registry,
            &format!("packages/{}.rpm", pkg.legacy_storage_id()),
        );
        // Steps 3–5; a lost `store_new` race goes back to step 3, a bounded number of times.
        let mut copied = false;
        for _ in 0..3 {
            if let Some(raw) = read(storage, &new_sidecar).await? {
                let at_new = serde_json::from_slice::<rpm::RpmPackage>(&raw).ok();
                if at_new.as_ref().is_some_and(|h| h.sha256 == pkg.sha256) {
                    copied = true;
                    break;
                }
                self.warn_once(registry, legacy_sidecar, || match &at_new {
                    Some(h) if h.nevra() == pkg.nevra() && h.epoch == pkg.epoch => format!(
                        "{} is held at both paths with different checksums ({}, {}); the \
                         new path is kept",
                        pkg.nevra(),
                        pkg.sha256,
                        h.sha256
                    ),
                    Some(h) => format!(
                        "the new path of {} (epoch {}) holds {} (epoch {}); left in place",
                        pkg.nevra(),
                        pkg.epoch,
                        h.nevra(),
                        h.epoch
                    ),
                    None => format!("{new_sidecar} is unreadable; {legacy_sidecar} left in place"),
                });
                return Ok(Step::Held);
            }
            let Some(blob) = storage.retrieve(&legacy_blob).await? else {
                self.warn_once(registry, legacy_sidecar, || {
                    format!("{legacy_sidecar} has no blob; left in place")
                });
                return Ok(Step::Held);
            };
            let stored = storage
                .store_streaming(&new_blob, blob.stream, blob.meta)
                .await?;
            *copied_bytes = copied_bytes.saturating_add(stored.size);
            // A publish replaced the legacy bytes since the sidecar was read:
            // never record a checksum the copy does not have.
            if !stored.content_hash.eq_ignore_ascii_case(&pkg.sha256) {
                storage.delete(&new_blob).await?;
                return Ok(Step::Pending);
            }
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
            return Ok(Step::Pending);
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
            return Ok(Step::Pending);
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

/// A nested sidecar whose first segment is no epoch: the `<epoch>-<nevra>`
/// of a name with a `/`, stored before v1.7.0 (§5.1).
fn is_pre_slash_name(stem: &str) -> bool {
    stem.split_once('/')
        .is_some_and(|(first, _)| first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()))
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
