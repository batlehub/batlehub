//! Artifact cache paths for [`ProxyService::handle`](super::ProxyService::handle):
//! serving a fresh cache hit (with optional re-serve verification) and the
//! upstream fetch-and-cache miss path. Split out of `handle.rs` to keep the
//! top-level orchestrator readable.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use futures::{stream, StreamExt};

use crate::entities::{AccessEvent, PackageMetadata, RegistryKind};
use crate::error::CoreError;
use crate::ports::{ArtifactMetaRecord, ByteStream, Phase, RegistryClient, FILL_SEGMENT_BYTES};
use crate::services::cache_control::parse_cache_control;
use crate::services::hot_config::{IntegrityPolicy, S3_PART_CEILING_BYTES};
use crate::services::integrity::{IntegrityOutcome, StreamingVerifier};
use crate::services::transfer_budget::{TransferClass, PERMIT_BYTES, SLOW_PEER};

use super::handle::REVERIFY_BUFFER_LIMIT;
use super::{fill, ProxyRequest, ProxyResponse, ProxyService, RequestTiming};

/// `no-store` artifacts buffered whole at once, process-wide: each may be up to
/// `max_artifact_size_bytes`, and a CI fleet asks for the same one in parallel.
pub(super) static NO_STORE_BUFFERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// The artifact-cache storage key for `req`. A pure function of the package
/// coordinate, so functions below recompute it instead of taking it as a
/// parameter — `handle.rs` still holds its own copy for the `fresh_cached_artifact`
/// check that picks between the cache-hit and fetch-and-cache paths.
/// Read the first chunk of a raw response and refuse it when it starts like
/// a script and the registry's policy is `deny`.
///
/// The chunk is put back, so the caller streams the whole file exactly as it
/// came: this peeks, it does not buffer the artifact.
async fn peek_for_script(
    stream: crate::ports::ArtifactStream,
    coordinate: &str,
) -> Result<crate::ports::ArtifactStream, CoreError> {
    use futures::StreamExt;
    let mut stream = stream;
    let first = stream.next().await;
    match first {
        Some(Ok(chunk)) => {
            if crate::entities::RawPolicy::starts_like_script(&chunk) {
                return Err(CoreError::access_denied(format!(
                    "RAW_SCRIPT: '{coordinate}' begins with a script preamble; this registry's \
                     raw.scripts is \"deny\""
                )));
            }
            let head = futures::stream::once(async move { Ok(chunk) });
            Ok(Box::pin(head.chain(stream)))
        }
        Some(Err(e)) => Err(e),
        None => Ok(Box::pin(futures::stream::empty())),
    }
}

/// Who a transfer-budget permit is counted against: the user, else the
/// address, so one anonymous client cannot take more than its share either.
fn budget_identity(req: &ProxyRequest) -> String {
    req.identity
        .user_id
        .clone()
        .or_else(|| req.ip_address.clone())
        .unwrap_or_else(|| "anonymous".to_owned())
}

/// This fill's share of `batlehub_proxy_fill_bytes_in_flight`, given back on
/// drop, so a fill that ends by any path (done, error, panic, cancel) leaks
/// none of it.
pub(super) struct BytesInFlight {
    pub(super) registry: Arc<str>,
    pub(super) bytes: u64,
}

impl BytesInFlight {
    pub(super) fn add(&mut self, n: u64) {
        self.bytes = self.bytes.saturating_add(n);
        metrics::gauge!("batlehub_proxy_fill_bytes_in_flight", "registry" => Arc::clone(&self.registry))
            .increment(n as f64);
    }
}

impl Drop for BytesInFlight {
    fn drop(&mut self) {
        metrics::gauge!("batlehub_proxy_fill_bytes_in_flight", "registry" => Arc::clone(&self.registry))
            .decrement(self.bytes as f64);
    }
}

fn artifact_key_for(req: &ProxyRequest) -> String {
    format!("artifact:{}", req.package_id.cache_key())
}

impl ProxyService {
    /// [`peek_for_script`] when this is a raw coordinate on a registry whose
    /// `raw.scripts` is `deny`; the stream untouched otherwise.
    async fn refuse_raw_script(
        &self,
        req: &ProxyRequest,
        stream: crate::ports::ArtifactStream,
    ) -> Result<crate::ports::ArtifactStream, CoreError> {
        use crate::entities::{ForgeCoordinate, ForgeKind, ScriptAction};
        let Some(ForgeKind::Raw { path, .. }) =
            ForgeCoordinate::from_package_id(&req.package_id).map(|c| c.kind)
        else {
            return Ok(stream);
        };
        let deny = {
            let hot = self.hot.read().await;
            hot.forge_raw
                .get(&req.package_id.registry)
                .is_some_and(|p| p.enabled && p.scripts == ScriptAction::Deny)
        };
        if !deny {
            return Ok(stream);
        }
        peek_for_script(stream, &path).await
    }

    /// Serve an artifact from a fresh cache hit. When `verify_on_serve` is set,
    /// the stored bytes are re-hashed against the recorded SHA-256 before being
    /// streamed (failing closed on a lookup error, evicting on a mismatch). See
    /// the module-level note on `REVERIFY_BUFFER_LIMIT` for the
    /// retain-vs-re-read trade-off.
    pub(super) async fn serve_cache_hit(
        &self,
        req: ProxyRequest,
        artifact_key: String,
        artifact: crate::ports::StoredArtifact,
        integrity: &IntegrityPolicy,
        timing: &RequestTiming,
    ) -> Result<ProxyResponse, CoreError> {
        let registry_name = req.package_id.registry.as_str();
        tracing::debug!(key = %artifact_key, "artifact cache hit");
        metrics::counter!("batlehub_artifact_cache_hits_total", "registry" => timing.registry_label.clone()).increment(1);
        self.metrics.record_artifact_hit(registry_name);

        // Re-serve integrity verification (opt-in via `verify_on_serve`): re-hash
        // the stored bytes against the SHA-256 we computed when they were first
        // cached. Catches storage corruption or tampering of an already-cached
        // artifact. Off by default because it reads + hashes the bytes on every
        // cache hit. The hash is computed by streaming the stored bytes through a
        // `StreamingVerifier` (memory stays bounded regardless of artifact size);
        // a verified entry is then re-opened from storage to serve.
        // Under `verify_on_serve` a range is not answered: the file is
        // re-hashed whole and served `200` (§14 q21; config refuses the pair
        // on the one kind that asks, q49).
        let response_stream = if integrity.enabled && integrity.verify_on_serve {
            self.reverify_on_serve(&req, &artifact_key, artifact.stream, timing)
                .await?
        } else if let Some(range) = super::range::asked() {
            tracing::debug!(key = %artifact_key, start = range.start, end = ?range.end, "ranged read: cache hit");
            let stream = match range.start {
                0 => artifact.stream,
                // shortcut: the lookup's stream from 0 is dropped and the
                // file reopened at the offset (one extra open); pass the
                // offset to `fresh_cached_artifact` if S3 GETs show it.
                start => {
                    drop(artifact);
                    self.storage
                        .retrieve_from(&artifact_key, start)
                        .await?
                        .ok_or_else(|| {
                            CoreError::Registry(format!(
                                "artifact '{artifact_key}' vanished during a ranged read"
                            ))
                        })?
                        .stream
                }
            };
            super::range::answered();
            super::range::bounded(stream, range)
        } else {
            artifact.stream
        };

        let meta_repo = Arc::clone(&self.artifact_meta);
        let key_clone = artifact_key.clone();
        tokio::spawn(async move {
            if let Err(e) = meta_repo.touch_artifact(&key_clone).await {
                tracing::warn!(key = %key_clone, error = %e, "touch_artifact failed");
            }
        });

        super::warn_if_audit_failed(
            self.repo
                .record_access(
                    AccessEvent::allowed_download(
                        req.package_id,
                        req.identity.user_id,
                        req.identity.role,
                    )
                    .with_ip_ua(req.ip_address.clone(), req.user_agent.clone()),
                )
                .await,
            "allowed download",
        );
        super::finish_request(&timing.registry_label, "allowed", timing.start);
        Ok(ProxyResponse::Stream(response_stream))
    }

    /// Re-serve verification for a cache hit: re-hash the stored bytes against the
    /// recorded SHA-256 and return the stream to serve. Serves as-is when no
    /// (parseable) checksum is recorded; fails closed (`IntegrityFailure`) when the
    /// checksum lookup fails or the digest mismatches. See [`serve_cache_hit`] and
    /// the `REVERIFY_BUFFER_LIMIT` note for the retain-vs-re-read trade-off.
    ///
    /// [`serve_cache_hit`]: Self::serve_cache_hit
    async fn reverify_on_serve(
        &self,
        req: &ProxyRequest,
        artifact_key: &str,
        stream: ByteStream,
        timing: &RequestTiming,
    ) -> Result<ByteStream, CoreError> {
        let registry_name = req.package_id.registry.as_str();

        let expected = match self.artifact_meta.get_artifact_checksum(artifact_key).await {
            // A recorded checksum: re-verify against it below.
            Ok(Some(c)) => c,
            // No checksum recorded (entry cached before `verify_on_serve` existed,
            // or never refreshed since): documented skip — serve as-is.
            Ok(None) => {
                tracing::debug!(key = %artifact_key, "no stored checksum for re-serve verification; serving as-is");
                return Ok(stream);
            }
            // The checksum lookup itself failed. `verify_on_serve` is an opt-in
            // guarantee that every served byte is re-verified, so fail closed
            // rather than serve possibly-corrupt bytes we cannot check. The cache
            // entry is left intact (the bytes may be fine; we just could not
            // confirm it this time).
            Err(e) => {
                let reason = format!(
                    "cannot re-verify cached artifact for {}: checksum lookup failed: {e}",
                    req.package_id,
                );
                tracing::warn!(registry = %registry_name, key = %artifact_key, error = %e, "re-serve checksum lookup failed; failing closed");
                metrics::counter!("batlehub_integrity_checks_total", "registry" => timing.registry_label.clone(), "outcome" => "lookup_failed", "phase" => "reserve").increment(1);
                super::finish_request(&timing.registry_label, "integrity_failed", timing.start);
                return Err(CoreError::IntegrityFailure(reason));
            }
        };

        // A recorded checksum that cannot be parsed: serve as-is, same as missing.
        let Some(verifier) = StreamingVerifier::new(&expected) else {
            metrics::counter!("batlehub_integrity_checks_total", "registry" => timing.registry_label.clone(), "outcome" => "unparseable", "phase" => "reserve").increment(1);
            tracing::warn!(registry = %registry_name, key = %artifact_key, "stored checksum could not be parsed; serving without re-verification");
            return Ok(stream);
        };

        // Stream the stored bytes through the hasher, retaining them up to
        // `REVERIFY_BUFFER_LIMIT` so a verified small artifact (the common
        // case) is served from the exact bytes we hashed — one read, no re-retrieve
        // race. A larger artifact drops the copy and is re-opened below.
        let (outcome, retained) = hash_stream_retaining(stream, verifier).await?;
        match outcome {
            IntegrityOutcome::Verified { algo } => {
                metrics::counter!("batlehub_integrity_checks_total", "registry" => timing.registry_label.clone(), "outcome" => "verified", "phase" => "reserve").increment(1);
                tracing::debug!(registry = %registry_name, key = %artifact_key, algo = algo.as_str(), "cached artifact re-verified on serve");
            }
            IntegrityOutcome::Mismatch {
                algo,
                expected,
                actual,
            } => {
                return Err(self
                    .evict_reverify_mismatch(
                        req,
                        artifact_key,
                        timing,
                        algo.as_str(),
                        &expected,
                        &actual,
                    )
                    .await);
            }
            // `StreamingVerifier::new` already rejected unparseable checksums, so
            // `finish` never returns `Unparseable`.
            IntegrityOutcome::Unparseable => {
                tracing::warn!(registry = %registry_name, key = %artifact_key, "re-serve verifier produced an unexpected unparseable outcome; serving without claiming verified");
            }
        }

        match retained {
            // Small artifact: serve the exact bytes we just verified.
            Some(buf) => Ok(Box::pin(futures::stream::once(async move {
                Ok::<Bytes, CoreError>(Bytes::from(buf))
            }))),
            // Oversized artifact: the verifying read consumed the stream, so re-open
            // a fresh one. A concurrent eviction between the two reads yields a clean
            // miss/error here, never unverified bytes.
            None => Ok(self
                .storage
                .retrieve(artifact_key)
                .await?
                .ok_or_else(|| {
                    CoreError::Registry(format!(
                        "artifact '{artifact_key}' vanished after re-serve verification"
                    ))
                })?
                .stream),
        }
    }

    /// Evict a corrupt cached artifact (bytes + recorded meta), audit, finish the
    /// request, and build the `IntegrityFailure` for a re-serve digest mismatch.
    async fn evict_reverify_mismatch(
        &self,
        req: &ProxyRequest,
        artifact_key: &str,
        timing: &RequestTiming,
        algo: &str,
        expected: &str,
        actual: &str,
    ) -> CoreError {
        let registry_name = req.package_id.registry.as_str();
        metrics::counter!("batlehub_integrity_checks_total", "registry" => timing.registry_label.clone(), "outcome" => "mismatch", "phase" => "reserve").increment(1);
        tracing::warn!(registry = %registry_name, key = %artifact_key, algo, %expected, %actual, "cached artifact failed re-serve integrity check; evicting");
        // Drop the corrupt entry so a later request re-fetches clean bytes.
        if let Err(e) = self.storage.delete(artifact_key).await {
            tracing::warn!(key = %artifact_key, error = %e, "failed to evict corrupt cached artifact");
        }
        if let Err(e) = self.artifact_meta.delete_artifact_meta(artifact_key).await {
            tracing::warn!(key = %artifact_key, error = %e, "failed to delete meta for corrupt artifact");
        }
        let reason = format!(
            "cached artifact failed re-serve integrity check for {}: {algo} digest mismatch (expected {expected}, got {actual})",
            req.package_id,
        );
        self.audit_integrity_failure(req, &reason, "reserve integrity mismatch", timing)
            .await;
        CoreError::IntegrityFailure(reason)
    }

    /// Cache miss: fetch the artifact from upstream and stream it to storage
    /// while enforcing the size limit and hashing it incrementally — peak memory
    /// stays bounded to one chunk regardless of artifact size. After the stream
    /// completes, the advertised-checksum verdict is checked; on a blocking
    /// mismatch the just-stored bytes are evicted and never served. The client is
    /// then served from the freshly cached entry (also streamed). When the
    /// upstream says `no-store`, falls back to a buffered serve-from-memory path
    /// (see [`Self::serve_no_store`]) since verify-before-serve has nothing to
    /// stream from. `refresh`: the caller found the artifact in storage and
    /// wants it fetched again (see [`fill::FillWriter::start`]).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn fetch_and_cache(
        &self,
        req: ProxyRequest,
        client: Arc<dyn RegistryClient>,
        metadata: PackageMetadata,
        integrity: &IntegrityPolicy,
        limit: u64,
        timing: &RequestTiming,
        refresh: bool,
    ) -> Result<ProxyResponse, CoreError> {
        let registry = req.package_id.registry.clone();
        let registry_name = registry.as_str();
        let artifact_key = artifact_key_for(&req);

        // ── Missing-checksum gate (no artifact bytes needed) ───────────────────
        // Per request, because it reads the caller's role: a joiner is judged
        // on its own identity, not on the one that started the fill.
        self.gate_missing_checksum(&req, &metadata, integrity, &artifact_key, timing)
            .await?;

        // A registry that holds artifacts before serving them (RFC 0018) keeps
        // store-then-serve: streaming never hands out bytes it would hold.
        let hold = self.hot.read().await.security.contains_key(registry_name);

        // RFC 0058 §5.3 L4: an LFS file whose bytes another commit already
        // stored is linked, not fetched. The verdict gate ran in the rule
        // chain before this, on this coordinate, so linking skips no hold.
        let is_hf = client.registry_type() == RegistryKind::Huggingface.as_str();
        if is_hf && integrity.enabled && !refresh {
            if let Some(served) = self
                .serve_linked(&req, &metadata, &artifact_key, integrity, limit, timing)
                .await
            {
                return served;
            }
        }

        // RFC 0058 §5.3 L5: a huggingface fill holds a transfer-budget permit
        // from before its first byte. A request that would join a running
        // fill takes none; one that waited and then joined drops its own.
        let permit = match is_hf && !self.fills.is_running(&artifact_key) {
            true => Some(
                self.fills
                    .budget()
                    .acquire(TransferClass::Download, &budget_identity(&req))
                    .await?,
            ),
            false => None,
        };

        // ── Join the running fill, or start it detached (RFC 0048 §15 Q9) ─────
        let mut no_store_stream = None;
        let (fill, started) = match self.fills.join_or_start(&artifact_key, &self.storage) {
            fill::Joined::Joined(fill) => {
                drop(permit);
                tracing::debug!(key = %artifact_key, "joining the running cold fill");
                metrics::counter!("batlehub_proxy_fill_joined_total", "registry" => timing.registry_label.clone(), "scope" => "local").increment(1);
                (fill, false)
            }
            fill::Joined::Started(mut writer) => {
                writer.hold(permit);
                let fill = writer.fill();
                let (hand_over, handed) = tokio::sync::oneshot::channel();
                no_store_stream = Some(handed);
                let this = self.clone();
                let client = Arc::clone(&client);
                let metadata = metadata.clone();
                let (req, integrity, timing) = (req.clone(), integrity.clone(), timing.clone());
                tokio::spawn(async move {
                    match writer
                        .start(Arc::clone(&timing.registry_label), refresh)
                        .await
                    {
                        fill::Start::Fill => {}
                        fill::Start::Follow(state) => return writer.follow(state).await,
                        fill::Start::Cached => return writer.finish(Phase::Done).await,
                    }
                    let end = match this
                        .fill_artifact(
                            &mut writer,
                            &req,
                            client,
                            metadata,
                            &integrity,
                            limit,
                            &timing,
                        )
                        .await
                    {
                        Ok(None) => Phase::Done,
                        Ok(Some(stream)) => {
                            // Sent before `finish`, so the starter finds it;
                            // a starter already gone simply drops it.
                            let _ = hand_over.send(stream);
                            Phase::NoStore
                        }
                        Err(e) => Phase::Failed((&e).into()),
                    };
                    writer.finish(end).await;
                });
                (fill, true)
            }
        };

        // RFC 0058 §5.3 L3: `bytes=N-` joins the fill at `N`; a closed range
        // waits for the end, so it is never a complete answer of unchecked
        // bytes (§14 q21).
        let range = super::range::asked();
        let wait_for_end = hold || range.is_some_and(|r| r.end.is_some());
        let from = match range {
            Some(r) if !wait_for_end => r.start,
            _ => 0,
        };
        // "Beyond": more than one segment past what the fill has received,
        // a fill restarted from zero after a takeover or a client
        // reconnecting high. Parked behind it, the reader would outlast the
        // client's read timeout, so it is fetched from `N` for itself (q58).
        let beyond = from > fill.received() + FILL_SEGMENT_BYTES as u64;
        let served = match beyond {
            true => None,
            false => Some(Arc::clone(&fill).serve_from(wait_for_end, from).await?),
        };
        let stream = match served {
            None => {
                tracing::debug!(key = %artifact_key, start = from, "ranged read: beyond the fill, uncached");
                let stream = self.fetch_uncached_from(&req, &client, from, limit).await?;
                super::range::answered();
                stream
            }
            Some(fill::Served::Stream(stream)) => {
                if range.is_some() {
                    tracing::debug!(key = %artifact_key, start = from, "ranged read: joined the fill");
                    super::range::answered();
                }
                first_byte_timed(stream, &fill, timing.start)
            }
            Some(fill::Served::FromStorage) => {
                let start = range.map_or(0, |r| r.start);
                let stream = self
                    .storage
                    .retrieve_from(&artifact_key, start)
                    .await?
                    .ok_or_else(|| {
                        CoreError::Registry(format!(
                            "artifact '{artifact_key}' vanished immediately after caching"
                        ))
                    })?
                    .stream;
                match range {
                    Some(range) => {
                        tracing::debug!(key = %artifact_key, start, end = ?range.end, "ranged read: waited for the fill");
                        super::range::answered();
                        super::range::bounded(stream, range)
                    }
                    None => stream,
                }
            }
            Some(fill::Served::NoStore) => {
                // Upstream forbade caching, so there was nothing to share: the
                // starter takes the stream its fill already opened, a joiner
                // fetches for itself.
                let handed = match no_store_stream {
                    Some(handed) => handed.await.ok(),
                    None => None,
                };
                let stream = match handed {
                    Some(stream) => stream,
                    None => {
                        self.fetch_artifact_or_record_error(
                            &client,
                            &req,
                            &metadata,
                            &timing.registry_label,
                            Instant::now(),
                        )
                        .await?
                        .stream
                    }
                };
                return self
                    .serve_no_store(req, stream, &metadata, integrity, limit, timing)
                    .await;
            }
        };

        super::warn_if_audit_failed(
            self.repo
                .record_access(
                    AccessEvent::allowed_download(
                        req.package_id,
                        req.identity.user_id,
                        req.identity.role,
                    )
                    .with_ip_ua(req.ip_address.clone(), req.user_agent.clone()),
                )
                .await,
            "allowed download",
        );
        // The console's Fetch reads the status row this event writes right
        // after the answer (TD-0004 §2), so the request that cached the
        // artifact waits for it; the fill does the same for the artifact row.
        if started {
            self.repo.flush_access_events().await;
            if let Some(cache) = &self.explore_cache {
                cache.invalidate(Some(registry_name)).await;
            }
        }
        super::finish_request(&timing.registry_label, "allowed", timing.start);
        Ok(ProxyResponse::Stream(stream))
    }

    /// `Range: bytes=from-` fetched for this request alone (RFC 0058 §5.3
    /// L3, §14 q58), under a transfer-budget permit held until the stream is
    /// dropped and cut at `limit`. These bytes are not hash-verified as a
    /// whole: only the fill's digest covers a file, and this read never ends
    /// it. That is the RFC's accepted cost of not parking the client.
    async fn fetch_uncached_from(
        &self,
        req: &ProxyRequest,
        client: &Arc<dyn RegistryClient>,
        from: u64,
        limit: u64,
    ) -> Result<ByteStream, CoreError> {
        let permit = self
            .fills
            .budget()
            .acquire(TransferClass::Download, &budget_identity(req))
            .await?;
        let fetched = client.fetch_artifact_from(&req.package_id, from).await?;
        let mut left = limit.saturating_sub(from);
        // §5.3 L5: the client pulls this stream, so a client that stops
        // reading would hold the permit for as long as its connection lives.
        // A watchdog holds it instead and lets it go when fewer than 8 MiB
        // were read in 120 s; the stream then ends on its next poll.
        let read = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (alive, gone) = tokio::sync::oneshot::channel::<()>();
        {
            let (read, cut) = (Arc::clone(&read), Arc::clone(&cut));
            tokio::spawn(async move {
                let _held = permit;
                tokio::pin!(gone);
                let mut mark = 0u64;
                loop {
                    tokio::select! {
                        _ = &mut gone => return,
                        () = tokio::time::sleep(SLOW_PEER) => {}
                    }
                    let now = read.load(std::sync::atomic::Ordering::Relaxed);
                    if now < mark.saturating_add(PERMIT_BYTES) {
                        cut.store(true, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                    mark = now;
                }
            });
        }
        Ok(Box::pin(fetched.stream.map(move |chunk| {
            let _alive = &alive;
            if cut.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(CoreError::Registry(format!(
                    "the client read less than {PERMIT_BYTES} bytes in {} s; the ranged read was cut",
                    SLOW_PEER.as_secs()
                )));
            }
            let b = chunk?;
            left = left.checked_sub(b.len() as u64).ok_or_else(|| {
                CoreError::Registry("ranged read exceeds the artifact size limit".to_owned())
            })?;
            read.fetch_add(b.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Ok(b)
        })))
    }

    /// Serve `artifact_key` from content storage already holds under the
    /// file's LFS `oid` (its bare SHA-256), as a cache hit. `None` when there
    /// is no such content or linking failed: the caller fills as usual.
    async fn serve_linked(
        &self,
        req: &ProxyRequest,
        metadata: &PackageMetadata,
        artifact_key: &str,
        integrity: &IntegrityPolicy,
        limit: u64,
        timing: &RequestTiming,
    ) -> Option<Result<ProxyResponse, CoreError>> {
        let oid = metadata.checksum.as_deref().filter(|c| {
            c.len() == 64
                && c.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })?;
        // The storage links only onto this registry's own keys of this size;
        // above the limit, the fill refuses it as it would any other.
        let size = metadata
            .extra
            .get("size")?
            .as_u64()
            .filter(|s| *s <= limit)?;
        match self.storage.link_content(artifact_key, oid, size).await {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => {
                tracing::warn!(key = %artifact_key, error = %e, "linking held content failed; filling");
                return None;
            }
        }
        // Deleted between the link and here: a plain miss, so fill.
        let artifact = match self.storage.retrieve(artifact_key).await {
            Ok(Some(artifact)) => artifact,
            Ok(None) => return None,
            Err(e) => return Some(Err(e)),
        };
        let registry_name = req.package_id.registry.as_str();
        tracing::debug!(key = %artifact_key, "LFS content already held; linked, not fetched");
        if let Err(e) = self
            .artifact_meta
            .record_artifact(ArtifactMetaRecord {
                key: artifact_key,
                registry: registry_name,
                package_name: &req.package_id.name,
                version: &req.package_id.version,
                size: Some(size),
                checksum: Some(oid),
            })
            .await
        {
            tracing::warn!(key = %artifact_key, error = %e, "record_artifact failed");
        }
        self.maybe_introspect_artifact(
            registry_name,
            artifact_key,
            metadata,
            RegistryKind::Huggingface.as_str(),
        )
        .await;
        let served = self
            .serve_cache_hit(
                req.clone(),
                artifact_key.to_owned(),
                artifact,
                integrity,
                timing,
            )
            .await;
        // A new coordinate for the catalogue, as a fill's is.
        self.repo.flush_access_events().await;
        if let Some(cache) = &self.explore_cache {
            cache.invalidate(Some(registry_name)).await;
        }
        Some(served)
    }

    /// The detached half of a cold miss: upstream → segments in storage, read
    /// by the fill's subscribers, verified, promoted and recorded. `Ok(Some)`
    /// when upstream said `no-store`: nothing was cached, and the stream it
    /// opened is returned unread for the request that started the fill.
    #[allow(clippy::too_many_arguments)]
    async fn fill_artifact(
        &self,
        writer: &mut fill::FillWriter,
        req: &ProxyRequest,
        client: Arc<dyn RegistryClient>,
        metadata: PackageMetadata,
        integrity: &IntegrityPolicy,
        limit: u64,
        timing: &RequestTiming,
    ) -> Result<Option<ByteStream>, CoreError> {
        let registry_name = req.package_id.registry.as_str();
        let artifact_key = artifact_key_for(req);
        tracing::debug!(key = %artifact_key, "artifact not cached, fetching from upstream");
        metrics::counter!("batlehub_artifact_cache_misses_total", "registry" => timing.registry_label.clone()).increment(1);
        self.metrics.record_artifact_miss(registry_name);
        let upstream_start = Instant::now();
        let mut upstream = self
            .fetch_artifact_or_record_error(
                &client,
                req,
                &metadata,
                &timing.registry_label,
                upstream_start,
            )
            .await?;
        // Times the whole body transfer (not just time-to-headers) — see
        // `time_upstream_stream` for why.
        upstream.stream = super::time_upstream_stream(
            Arc::clone(&timing.registry_label),
            "fetch_artifact",
            upstream_start,
            Arc::clone(&self.metrics),
            upstream.stream,
        );

        // RFC 0019 §4.2 *Raw content*, phase 3 — the shebang half of the
        // script check, on the bytes rather than the name. Only under
        // `scripts = "deny"`: refusing costs the first chunk and nothing
        // else, while a `warn` that had to read bytes would mean buffering
        // every raw file to say something the response already says by name.
        upstream.stream = self
            .refuse_raw_script(req, upstream.stream)
            .await
            .inspect_err(|_| {
                tracing::info!(package = %req.package_id, "raw: refused by scripts = deny");
            })?;

        let skip_artifact_cache = upstream
            .cache_control
            .as_deref()
            .map(|h| parse_cache_control(h).no_store)
            .unwrap_or(false);
        if skip_artifact_cache {
            tracing::debug!(key = %artifact_key, "upstream Cache-Control: no-store; skipping artifact cache");
            return Ok(Some(upstream.stream));
        }

        // ── Build the advertised-checksum verifier (None ⇒ no verification) ────
        // `None` covers: integrity disabled, no advertised checksum (gated
        // before the fill), or an unparseable checksum (treated like missing,
        // with a metric).
        let verifier = build_artifact_verifier(
            integrity,
            &metadata,
            &timing.registry_label,
            registry_name,
            &artifact_key,
        );

        // ── Upstream → segments of the fill's staging key, hashing and
        // size-limiting in flight; readers follow the committed segments.
        // Always staged, verified or not: the artifact key appears only through
        // the promotion below (RFC 0048-bis §6.4).
        let had_verifier = verifier.is_some();
        let outcome_slot: Arc<Mutex<Option<IntegrityOutcome>>> = Arc::new(Mutex::new(None));
        let mut instrumented =
            instrument_upstream(upstream.stream, limit, verifier, Arc::clone(&outcome_slot));
        // RFC 0058 §5.3 L5: a permit-holding fill whose upstream has not sent
        // 8 MiB within 120 s is cut, so a trickling peer cannot pin a permit.
        let mut in_flight = BytesInFlight {
            registry: Arc::clone(&timing.registry_label),
            bytes: 0,
        };
        let slow_cut = writer.holds_permit();
        let mut deadline = tokio::time::Instant::now() + SLOW_PEER;
        let mut since_deadline = 0u64;
        loop {
            let next = match slow_cut {
                false => instrumented.next().await,
                true => tokio::time::timeout_at(deadline, instrumented.next())
                    .await
                    .map_err(|_| {
                        tracing::warn!(key = %artifact_key, "slow upstream: fill cut, permit returned");
                        CoreError::Registry(format!(
                            "upstream sent less than {PERMIT_BYTES} bytes in {} s; the fill was cut",
                            SLOW_PEER.as_secs()
                        ))
                    })?,
            };
            let Some(chunk) = next else { break };
            let chunk = chunk?;
            in_flight.add(chunk.len() as u64);
            since_deadline += chunk.len() as u64;
            if since_deadline >= PERMIT_BYTES {
                since_deadline %= PERMIT_BYTES;
                deadline = tokio::time::Instant::now() + SLOW_PEER;
            }
            writer.push(chunk).await?;
        }
        drop(instrumented);

        // ── Inspect the advertised-checksum verdict (post-stream) ──────────────
        // On a refusal the fill ends failed and its segments are deleted.
        let verify_outcome = outcome_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.enforce_verify_outcome(req, had_verifier, verify_outcome, integrity, timing)
            .await?;

        // Verified (or warn-only): the last segment is written and every
        // segment becomes readable, then promoted onto the artifact key — on
        // the router, assembled straight into `blob/<sha256>`.
        let (count, store_outcome) = writer.seal().await?;
        drop(in_flight);
        metrics::counter!("batlehub_cached_bytes_total", "registry" => timing.registry_label.clone())
            .increment(store_outcome.size);
        let assembly = Instant::now();
        self.storage
            .promote_segments(writer.staged(), count, &artifact_key, &store_outcome)
            .await?;
        metrics::histogram!("batlehub_proxy_fill_assembly_seconds")
            .record(assembly.elapsed().as_secs_f64());

        // The digest computed by the streaming store is the same bare SHA-256 the
        // re-serve path expects, so persist it as the stored checksum directly —
        // no second hashing pass.
        if let Err(e) = self
            .artifact_meta
            .record_artifact(ArtifactMetaRecord {
                key: &artifact_key,
                registry: registry_name,
                package_name: &req.package_id.name,
                version: &req.package_id.version,
                size: Some(store_outcome.size),
                checksum: Some(&store_outcome.content_hash),
            })
            .await
        {
            tracing::warn!(key = %artifact_key, error = %e, "record_artifact failed");
        }

        self.maybe_introspect_artifact(
            registry_name,
            &artifact_key,
            &metadata,
            client.registry_type(),
        )
        .await;

        // The catalogue lists this package from the status row the request's
        // `record_access` writes and the artifact row above; until now its
        // cached listing held neither, for up to `ExploreCache`'s TTL. Once
        // per cached artifact, never on a hit — after both writes, so a
        // listing read in between cannot put the old answer back.
        //
        // `record_access` only *queues* the event since access events are
        // batched (TD-0004 §2), so the status row is waited for here: without
        // it the console's Fetch answered 200 while the upstream search still
        // said `already_cached: false`, and the listing re-cached the old
        // answer for the whole TTL.
        self.repo.flush_access_events().await;
        if let Some(cache) = &self.explore_cache {
            cache.invalidate(Some(registry_name)).await;
        }
        Ok(None)
    }

    /// Enforce the integrity policy when upstream advertises no checksum. No-op
    /// unless integrity is on and the checksum is missing; fails closed (evicting
    /// nothing, since no bytes are stored yet) when metadata is required and the
    /// caller's role is not exempt.
    async fn gate_missing_checksum(
        &self,
        req: &ProxyRequest,
        metadata: &PackageMetadata,
        integrity: &IntegrityPolicy,
        artifact_key: &str,
        timing: &RequestTiming,
    ) -> Result<(), CoreError> {
        if !integrity.enabled {
            return Ok(());
        }
        match metadata.checksum.as_deref() {
            // A checksum the stream cannot check verifies nothing, so
            // `require_metadata` treats it as absent; otherwise the verifier
            // logs and counts it.
            Some(c) if checksum_verifier(metadata, c).is_some() || !integrity.require_metadata => {
                return Ok(())
            }
            _ => {}
        }
        let registry_name = req.package_id.registry.as_str();
        metrics::counter!("batlehub_integrity_checks_total", "registry" => timing.registry_label.clone(), "outcome" => "missing").increment(1);
        if integrity.require_metadata && !req.identity.role.clears_bypass(&integrity.bypass_roles) {
            let reason = format!(
                "integrity policy requires checksum metadata, but upstream provided none usable for {}",
                req.package_id,
            );
            self.audit_integrity_failure(req, &reason, "integrity missing metadata", timing)
                .await;
            return Err(CoreError::IntegrityFailure(reason));
        }
        tracing::debug!(registry = %registry_name, key = %artifact_key, "upstream provided no integrity metadata");
        Ok(())
    }

    /// Inspect the post-stream advertised-checksum verdict and fail closed when
    /// required: a verifier that published no verdict (stream not consumed) or a
    /// blocking mismatch. In both cases the fill fails, so its segments are
    /// deleted and never promoted or served. `Ok(())` means proceed.
    async fn enforce_verify_outcome(
        &self,
        req: &ProxyRequest,
        had_verifier: bool,
        verify_outcome: Option<IntegrityOutcome>,
        integrity: &IntegrityPolicy,
        timing: &RequestTiming,
    ) -> Result<(), CoreError> {
        let registry_name = req.package_id.registry.as_str();
        // Pure function of `req`; see `fetch_and_cache`'s matching comment.
        let artifact_key = artifact_key_for(req);

        // Fail closed: a verifier was installed but published no verdict, which
        // means the stream was not consumed to completion. We cannot claim the
        // bytes were verified, so evict and reject rather than serve them.
        if had_verifier && verify_outcome.is_none() {
            let reason = format!(
                "integrity verification did not complete for {}",
                req.package_id,
            );
            self.audit_integrity_failure(req, &reason, "integrity incomplete", timing)
                .await;
            return Err(CoreError::IntegrityFailure(reason));
        }

        if let Some(outcome) = &verify_outcome {
            if let Some(reason) = classify_integrity_outcome(
                outcome,
                integrity.block_on_mismatch,
                &timing.registry_label,
                registry_name,
                &artifact_key,
                &req.package_id,
            ) {
                self.audit_integrity_failure(req, &reason, "integrity mismatch", timing)
                    .await;
                return Err(CoreError::IntegrityFailure(reason));
            }
        }
        Ok(())
    }

    /// Record a proxy-error audit event and finish the request as integrity-failed.
    async fn audit_integrity_failure(
        &self,
        req: &ProxyRequest,
        reason: &str,
        audit_label: &str,
        timing: &RequestTiming,
    ) {
        super::warn_if_audit_failed(
            self.repo
                .record_access(
                    AccessEvent::proxy_error(
                        req.package_id.clone(),
                        req.identity.user_id.clone(),
                        req.identity.role.clone(),
                        reason.to_owned(),
                    )
                    .with_ip_ua(req.ip_address.clone(), req.user_agent.clone()),
                )
                .await,
            audit_label,
        );
        super::finish_request(&timing.registry_label, "integrity_failed", timing.start);
    }

    /// `no-store` fallback: the upstream forbids caching, so there is nothing to
    /// stream-then-verify from. Buffer the bytes (bounded by `limit`), run the
    /// one-shot integrity check to preserve the verify-before-serve guarantee,
    /// then serve from memory without persisting. At most
    /// [`NO_STORE_BUFFERS`] buffers are held at once; the others wait.
    async fn serve_no_store(
        &self,
        req: ProxyRequest,
        mut stream: ByteStream,
        metadata: &PackageMetadata,
        integrity: &IntegrityPolicy,
        limit: u64,
        timing: &RequestTiming,
    ) -> Result<ProxyResponse, CoreError> {
        let registry_name = req.package_id.registry.as_str();
        // Pure function of `req`; see `fetch_and_cache`'s matching comment.
        let artifact_key = artifact_key_for(&req);
        let cap = self.hot.read().await.no_store_buffer_bytes;
        let _buffer = NO_STORE_BUFFERS
            .acquire()
            .await
            .map_err(|e| CoreError::Other(anyhow::anyhow!("no-store buffer semaphore: {e}")))?;
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            let read = buf.len() as u64 + chunk.len() as u64;
            if read > limit {
                return Err(CoreError::PayloadTooLarge(format!(
                    "artifact exceeds the {limit} byte limit"
                )));
            }
            // RFC 0058 §5.3 L7: counted on the bytes read, whatever the
            // upstream declared, so no body is held whole past the cap.
            if read > cap {
                metrics::counter!("batlehub_no_store_refusals_total", "registry" => timing.registry_label.clone()).increment(1);
                return Err(CoreError::Registry(format!(
                    "upstream answered 'Cache-Control: no-store' for a body larger than \
                     [limits] no_store_buffer_bytes = {cap}: such a body is buffered whole to \
                     be verified, so it is refused"
                )));
            }
            buf.extend_from_slice(&chunk);
        }
        let data = Bytes::from(buf);

        if integrity.enabled {
            use crate::services::integrity::verify;
            // Missing-checksum is gated by the caller; only Some(..) reaches here
            // with anything to check. Nothing is stored, so a blocking verdict just
            // returns — there is no cached entry to evict.
            if let Some(expected) = metadata.checksum.as_deref() {
                // `verify` hashes the whole buffer synchronously; offload it to a
                // blocking task so a large artifact's SHA computation doesn't stall
                // this Tokio worker's other in-flight requests.
                let expected_owned = expected.to_owned();
                let data_for_hash = data.clone();
                let outcome =
                    tokio::task::spawn_blocking(move || verify(&expected_owned, &data_for_hash))
                        .await
                        .map_err(|e| {
                            CoreError::Other(anyhow::anyhow!("integrity check task panicked: {e}"))
                        })?;
                if let Some(reason) = classify_integrity_outcome(
                    &outcome,
                    integrity.block_on_mismatch,
                    &timing.registry_label,
                    registry_name,
                    &artifact_key,
                    &req.package_id,
                ) {
                    self.audit_integrity_failure(&req, &reason, "integrity mismatch", timing)
                        .await;
                    return Err(CoreError::IntegrityFailure(reason));
                }
            }
        }

        super::warn_if_audit_failed(
            self.repo
                .record_access(
                    AccessEvent::allowed_download(
                        req.package_id,
                        req.identity.user_id,
                        req.identity.role,
                    )
                    .with_ip_ua(req.ip_address.clone(), req.user_agent.clone()),
                )
                .await,
            "allowed download",
        );
        super::finish_request(&timing.registry_label, "allowed", timing.start);
        Ok(ProxyResponse::Stream(Box::pin(stream::once(async move {
            Ok(data)
        }))))
    }
}

/// Drain `stream` through `verifier`, retaining the bytes up to
/// `REVERIFY_BUFFER_LIMIT`. Returns the final digest verdict plus the
/// retained bytes (`None` once the cap is crossed — the caller re-opens storage).
async fn hash_stream_retaining(
    mut stream: ByteStream,
    mut verifier: StreamingVerifier,
) -> Result<(IntegrityOutcome, Option<Vec<u8>>), CoreError> {
    let mut retained: Option<Vec<u8>> = Some(Vec::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        verifier.update(&chunk);
        if let Some(buf) = retained.as_mut() {
            if buf.len() + chunk.len() > REVERIFY_BUFFER_LIMIT {
                // Over the cap: stop retaining and hash-only from here.
                retained = None;
            } else {
                buf.extend_from_slice(&chunk);
            }
        }
    }
    Ok((verifier.finish(), retained))
}

/// Build the advertised-checksum verifier for the streaming path. Returns `None`
/// when integrity is disabled, no checksum is advertised (gated earlier), or the
/// checksum is unparseable (treated like missing, with a metric).
fn build_artifact_verifier(
    integrity: &IntegrityPolicy,
    metadata: &PackageMetadata,
    registry_label: &Arc<str>,
    registry_name: &str,
    artifact_key: &str,
) -> Option<StreamingVerifier> {
    if !integrity.enabled {
        return None;
    }
    let checksum = metadata.checksum.as_deref()?;
    match checksum_verifier(metadata, checksum) {
        Some(v) => Some(v),
        None => {
            metrics::counter!("batlehub_integrity_checks_total", "registry" => registry_label.clone(), "outcome" => "unparseable").increment(1);
            tracing::warn!(registry = %registry_name, key = %artifact_key, checksum = checksum, "advertised checksum could not be parsed; skipping verification");
            None
        }
    }
}

/// The streaming verifier of `checksum`: a `gitsha1-` one (a Hub file outside
/// LFS) hashes its length first, so it needs the size its metadata carries.
fn checksum_verifier(metadata: &PackageMetadata, checksum: &str) -> Option<StreamingVerifier> {
    match metadata
        .extra
        .get("size")
        .and_then(serde_json::Value::as_u64)
    {
        Some(len) => StreamingVerifier::with_len(checksum, len),
        None => StreamingVerifier::new(checksum),
    }
}

/// Record the metric + log line for an advertised-checksum verdict and decide
/// whether the download must be blocked. Returns `Some(reason)` when the caller
/// must fail the request (a mismatch under `block_on_mismatch`), `None`
/// otherwise. Shared by the streaming path and the `no-store` path so the
/// Verified/Mismatch/Unparseable ladder lives in exactly one place; each caller
/// does its own eviction/audit/finish on a `Some`.
fn classify_integrity_outcome(
    outcome: &IntegrityOutcome,
    block_on_mismatch: bool,
    registry_label: &Arc<str>,
    registry_name: &str,
    key: &str,
    package_id: &crate::entities::PackageId,
) -> Option<String> {
    match outcome {
        IntegrityOutcome::Verified { algo } => {
            metrics::counter!("batlehub_integrity_checks_total", "registry" => Arc::clone(registry_label), "outcome" => "verified").increment(1);
            tracing::debug!(registry = %registry_name, key = %key, algo = algo.as_str(), "artifact integrity verified");
            None
        }
        IntegrityOutcome::Mismatch {
            algo,
            expected,
            actual,
        } => {
            metrics::counter!("batlehub_integrity_checks_total", "registry" => Arc::clone(registry_label), "outcome" => "mismatch").increment(1);
            tracing::warn!(registry = %registry_name, key = %key, algo = algo.as_str(), %expected, %actual, "artifact integrity mismatch");
            block_on_mismatch.then(|| {
                format!(
                    "integrity check failed for {package_id}: {} digest mismatch (expected {expected}, got {actual})",
                    algo.as_str(),
                )
            })
        }
        // `StreamingVerifier::new` rejects unparseable checksums, so the streaming
        // path never yields this; the `no-store` one-shot `verify` can.
        IntegrityOutcome::Unparseable => {
            metrics::counter!("batlehub_integrity_checks_total", "registry" => Arc::clone(registry_label), "outcome" => "unparseable").increment(1);
            tracing::warn!(registry = %registry_name, key = %key, "advertised checksum could not be parsed; skipping verification");
            None
        }
    }
}

/// State threaded through [`instrument_upstream`]'s `unfold`.
struct InstrumentState {
    stream: ByteStream,
    limit: u64,
    seen: u64,
    verifier: Option<StreamingVerifier>,
    outcome: Arc<Mutex<Option<IntegrityOutcome>>>,
    done: bool,
}

/// Wrap an upstream byte stream so that, as it is consumed, it (1) enforces the
/// `limit` (yielding [`CoreError::PayloadTooLarge`] and stopping), and (2) feeds
/// an optional [`StreamingVerifier`], publishing the final [`IntegrityOutcome`]
/// into `outcome` when the stream completes cleanly. Peak extra memory is one
/// chunk — the artifact is never buffered whole.
fn instrument_upstream(
    stream: ByteStream,
    limit: u64,
    verifier: Option<StreamingVerifier>,
    outcome: Arc<Mutex<Option<IntegrityOutcome>>>,
) -> ByteStream {
    let state = InstrumentState {
        stream,
        limit,
        seen: 0,
        verifier,
        outcome,
        done: false,
    };
    Box::pin(stream::unfold(state, |mut st| async move {
        if st.done {
            return None;
        }
        match st.stream.next().await {
            Some(Ok(chunk)) => {
                st.seen += chunk.len() as u64;
                if st.seen > st.limit {
                    st.done = true;
                    let ceiling = match st.limit == S3_PART_CEILING_BYTES {
                        true => " (S3's ceiling: 10 000 parts of 8 MiB)",
                        false => "",
                    };
                    let err = CoreError::PayloadTooLarge(format!(
                        "artifact exceeds the {} byte limit{ceiling}",
                        st.limit
                    ));
                    return Some((Err(err), st));
                }
                if let Some(v) = st.verifier.as_mut() {
                    v.update(&chunk);
                }
                Some((Ok(chunk), st))
            }
            Some(Err(e)) => {
                st.done = true;
                Some((Err(e), st))
            }
            None => {
                // Clean end of stream: finalize the digest verdict. Returning
                // `None` ends the stream, so `st` is dropped here.
                if let Some(v) = st.verifier.take() {
                    *st.outcome
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(v.finish());
                }
                None
            }
        }
    }))
}

/// Record `batlehub_proxy_fill_first_byte_seconds{scope}` — from the request
/// to its first byte of a fill, the number RFC 0048-bis §15 Q1 sizes segments
/// on — when `stream` yields it.
fn first_byte_timed(
    stream: crate::ports::ByteStream,
    fill: &fill::Fill,
    start: Instant,
) -> crate::ports::ByteStream {
    let scope = if fill.is_remote() { "remote" } else { "local" };
    let mut timed = false;
    Box::pin(stream.inspect(move |chunk| {
        if !timed && chunk.is_ok() {
            timed = true;
            metrics::histogram!("batlehub_proxy_fill_first_byte_seconds", "scope" => scope)
                .record(start.elapsed().as_secs_f64());
        }
    }))
}
