//! The Xet read side of the Hugging Face Hub kind (RFC 0058 §5.4.2): this
//! instance is the client's CAS for a file above `xet_above_bytes`.
//!
//! - A CAS token is issued per `(repository, commit)` after the grants of a
//!   `resolve`, stored hashed with the identity (`hf_cas_tokens`).
//! - A reconstruction re-runs everything a `resolve` runs for that identity
//!   (grants, ref, rule chain, `gated`, `private`), finds the file hash in the
//!   commit's tree index, judges its path, then relays upstream's
//!   reconstruction with every xorb range rewritten onto this instance and
//!   signed (§14 q32, q59). Any refusal is `403`: a `404` pins `hf_xet` to v1.
//! - A xorb range is served from `artifact:{registry}/hf-xet/{xorb}/{a}-{b}`,
//!   filled once, single-flight under a fill lease, staged in 8 MiB segments
//!   under one permit of the transfer budget, and promoted only once every
//!   chunk passed I1.
//!
//! - The file pass and I2 (the held final block) are in
//!   `huggingface_xet_pass.rs`; a reconstruction's terms are kept in
//!   `hf_xet_terms`, so a cached file is answered without upstream.

use bytes::Bytes;
use chrono::Utc;
use futures::StreamExt;
use sha2::{Digest, Sha256};

use crate::entities::{AccessEvent, Action, Identity, PackageId};
use crate::error::CoreError;
use crate::ports::{
    fill_staging_key, hash_upload_token, is_xet_hash, new_secret_token, ArtifactMetaRecord,
    ByteStream, CacheEntry, FillError, HfCasToken, HfError, HfFilePass, HfPassVerdict, HubOf,
    Phase, StoreOutcome, Taken, XetChunkRange, XetHttpRange, XetMultiRangeFetch, XetReconstruction,
    XetTerm, CAS_TOKEN_TTL, FILL_SEGMENT_BYTES, MAX_XORB_BYTES, XORB_URL_TTL,
};
use crate::services::protocols::huggingface::chunk::RangeChecker;
use crate::services::protocols::huggingface::tree_index::TreeLookup;
use crate::services::protocols::huggingface::xet_hash::{self, XetHash};
use crate::services::signed_url::XorbUrl;
use crate::services::transfer_budget::{TransferClass, SLOW_PEER};

use super::huggingface::{hub_of, judge_path};
use super::huggingface_xet_pass::{mismatch, PassJob, StagedRange};
use super::{HfCommit, ProxyRequest, ProxyService};

/// How long an upstream signed xorb URL is kept for the xorb route: under
/// the hour the CDN signs it for.
const UPSTREAM_URL_TTL: std::time::Duration = XORB_URL_TTL;

/// How long a Xet-hash `mismatch` verdict refuses its file before a read may
/// run a new pass (each one a full upstream read of the file). A failed
/// SHA-256 audit is final and never retried (§14 q62).
pub const MISMATCH_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// A CAS token as handed to the client.
pub struct XetToken {
    pub token: String,
    pub expires_at: chrono::DateTime<Utc>,
}

/// Why a Xet route refused.
#[derive(Debug)]
pub enum XetError {
    /// The CAS token is unknown or expired: `401`, the client asks again.
    Unauthorized(String),
    /// Scope, policy or signature: `403`, never `404` (§5.4.2).
    Forbidden(String),
    /// Past the end of the file or of the range: `416`.
    Unsatisfiable,
    Core(CoreError),
}

impl From<CoreError> for XetError {
    fn from(e: CoreError) -> Self {
        match e {
            CoreError::AccessDenied(d) => Self::Forbidden(d.message),
            CoreError::NotFound(m) | CoreError::NotFoundWithheld(m) => Self::Forbidden(m),
            e => Self::Core(e),
        }
    }
}

impl From<HfError> for XetError {
    fn from(e: HfError) -> Self {
        match e {
            HfError::Core(e) => e.into(),
            HfError::Upstream(r) if r.is_not_found() || r.is_gated() || r.status == 403 => {
                Self::Forbidden(
                    r.error_message
                        .unwrap_or_else(|| format!("the Hub answered {}", r.status)),
                )
            }
            HfError::Upstream(r) => Self::Core(CoreError::Registry(format!(
                "the Hub's CAS answered {}",
                r.status
            ))),
        }
    }
}

/// The storage key of one xorb range: per registry, never shared across
/// registries, whose upstreams may differ (§14 q20). The hash is checked as 64
/// hex by every caller before it gets here.
pub(crate) fn xorb_key(registry: &str, xorb: &str, range: XetHttpRange) -> String {
    format!(
        "artifact:{registry}/hf-xet/{xorb}/{}-{}",
        range.start, range.end
    )
}

fn upstream_url_key(registry: &str, xorb: &str, range: XetHttpRange) -> String {
    format!(
        "hf-xorb-url:{registry}:{xorb}:{}-{}",
        range.start, range.end
    )
}

/// At most `left` bytes of `stream`.
fn take_bytes(stream: ByteStream, left: u64) -> ByteStream {
    Box::pin(stream.scan(left, |left, item| {
        let out = match item {
            Ok(_) if *left == 0 => None,
            Ok(mut b) => {
                if b.len() as u64 > *left {
                    b.truncate(*left as usize);
                }
                *left -= b.len() as u64;
                Some(Ok(b))
            }
            Err(e) => Some(Err(e)),
        };
        futures::future::ready(out)
    }))
}

impl ProxyService {
    /// A CAS token for `commit`, already admitted for `identity` with
    /// `releases:read` (§5.4.2 row 2).
    pub async fn hf_xet_issue(
        &self,
        commit: &HfCommit,
        identity: &Identity,
    ) -> Result<XetToken, CoreError> {
        let token = new_secret_token();
        let expires_at = Utc::now()
            + chrono::Duration::from_std(CAS_TOKEN_TTL).unwrap_or(chrono::Duration::zero());
        let store = self.hot.read().await.huggingface_hosted.clone();
        store
            .issue_cas_token(&HfCasToken {
                token_hash: hash_upload_token(&token),
                registry: commit.registry.clone(),
                repository: commit.name.clone(),
                commit: commit.commit().to_owned(),
                identity: identity.clone(),
                expires_at,
            })
            .await?;
        Ok(XetToken { token, expires_at })
    }

    /// Whether `size` bytes of `registry` go over Xet: above
    /// `xet_above_bytes`, and only with the key that signs xorb URLs.
    pub async fn hf_xet_serves(&self, registry: &str, size: u64) -> bool {
        let hot = self.hot.read().await;
        hot.signed_url.is_some()
            && hot
                .huggingface
                .get(registry)
                .is_some_and(|p| size > p.xet_above_bytes)
    }

    /// §7.6: one allowed download per file a client reads through Xet, as a
    /// `resolve` GET records one. Its first block is what every download
    /// asks; a re-ask of that block under the same token is not a second
    /// download, so the token and file are remembered for the token's life.
    async fn hf_xet_audit_download(
        &self,
        req: &ProxyRequest,
        token_hash: &str,
        file_hash: &str,
        path: &str,
    ) {
        let seen = format!("hf-xet-dl:{token_hash}:{file_hash}");
        if matches!(self.cache.get(&seen).await, Ok(Some(e)) if !e.is_expired()) {
            return;
        }
        let now = Utc::now();
        let entry = CacheEntry {
            metadata: crate::entities::PackageMetadata::minimal(
                req.package_id.clone(),
                serde_json::Value::Null,
            ),
            cached_at: now,
            expires_at: chrono::Duration::from_std(CAS_TOKEN_TTL)
                .ok()
                .map(|t| now + t),
        };
        if let Err(e) = self.cache.set(&seen, entry, Some(CAS_TOKEN_TTL)).await {
            tracing::warn!(error = %e, "xet: the download mark was not kept");
        }
        super::warn_if_audit_failed(
            self.repo
                .record_access(
                    AccessEvent::allowed_download(
                        req.package_id.clone().with_artifact(path),
                        req.identity.user_id.clone(),
                        req.identity.role.clone(),
                    )
                    .with_ip_ua(req.ip_address.clone(), req.user_agent.clone()),
                )
                .await,
            "allowed xet download",
        );
    }

    async fn cas_row(
        &self,
        registry: &str,
        token: &str,
        grace: std::time::Duration,
    ) -> Result<HfCasToken, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        let row = store
            .cas_token(&hash_upload_token(token), grace)
            .await
            .map_err(XetError::Core)?
            .ok_or_else(|| XetError::Unauthorized("unknown or expired CAS token".to_owned()))?;
        if row.registry != registry {
            return Err(XetError::Forbidden(format!(
                "this CAS token was issued by another registry than '{registry}'"
            )));
        }
        Ok(row)
    }

    /// The identity `registry` issued `token` to, within a xorb URL's grace;
    /// `None` for a token it did not issue. Read by the auth middleware, so
    /// the user block and the rate limit see the holder and not an anonymous
    /// caller.
    pub async fn hf_cas_identity(
        &self,
        registry: &str,
        token: &str,
    ) -> Result<Option<crate::entities::Identity>, CoreError> {
        match self.cas_row(registry, token, XORB_URL_TTL).await {
            Ok(row) => Ok(Some(row.identity)),
            Err(XetError::Core(e)) => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// `v2/reconstructions/{file_hash}` for the holder of `token`: one block
    /// (`range`) of the file, its xorb ranges rewritten under `cas_base`
    /// (`{registry base}/_xet`). Returns the document and the file's size.
    pub async fn hf_xet_reconstruction(
        &self,
        registry: &str,
        token: &str,
        file_hash: &str,
        range: Option<XetHttpRange>,
        (cas_base, net): (&str, (Option<String>, Option<String>)),
    ) -> Result<(XetReconstruction, u64), XetError> {
        let row = self
            .cas_row(registry, token, std::time::Duration::ZERO)
            .await?;
        if !is_xet_hash(file_hash) {
            return Err(XetError::Forbidden(format!(
                "'{file_hash}' is not a Xet hash"
            )));
        }
        let signer = self.hot.read().await.signed_url.clone().ok_or_else(|| {
            XetError::Forbidden(
                "this instance has no [server.signed_urls] key, which the Xet routes need"
                    .to_owned(),
            )
        })?;
        // Everything a `resolve` of this commit runs, again, for the token's
        // identity: a block or a revoked grant since the token was issued
        // stops the next block (§14 q32).
        let req = ProxyRequest {
            package_id: PackageId::new(registry, &row.repository, &row.commit),
            identity: row.identity.clone(),
            action: Action::ReleasesRead,
            ip_address: net.0,
            user_agent: net.1,
        };
        let commit = self.hf_commit(&req).await?;
        if commit.commit() != row.commit {
            return Err(XetError::Forbidden("the token's commit moved".to_owned()));
        }
        let index = self.hot.read().await.huggingface_tree_index.clone();
        let hub = HubOf(std::sync::Arc::clone(&commit.client));
        let who = row.identity.user_id.as_deref().unwrap_or("anonymous");
        let (found, settled) = index
            .lookup_xet(&hub, (registry, &commit.name, &row.commit), file_hash, who)
            .await?;
        let entry = match found {
            TreeLookup::Entry(e) => e,
            TreeLookup::Missing if !settled => {
                return Err(XetError::Core(CoreError::TransferBusy(
                    "this commit's tree is still being indexed".to_owned(),
                )))
            }
            TreeLookup::Missing => {
                return Err(XetError::Forbidden(format!(
                    "no file of {} at {} has the Xet hash {file_hash}",
                    commit.name, row.commit
                )))
            }
            TreeLookup::TooLarge => {
                return Err(XetError::Forbidden(format!(
                    "{} at {} has more files than this instance indexes",
                    commit.name, row.commit
                )))
            }
        };
        judge_path(&commit, &entry.path)?;
        self.within_limit(&commit, &entry).await?;
        if entry.size <= commit.policy.xet_above_bytes {
            return Err(XetError::Forbidden(format!(
                "{} is served over HTTP here (xet_above_bytes)",
                entry.path
            )));
        }
        let lfs_oid = entry.lfs_oid.clone().ok_or_else(|| {
            XetError::Forbidden(format!(
                "{} has no lfs.oid to verify it against",
                entry.path
            ))
        })?;
        let store = self.hot.read().await.huggingface_hosted.clone();
        let pass = store
            .file_pass(registry, file_hash)
            .await
            .map_err(XetError::Core)?;
        let mut verdict = pass.as_ref().and_then(|p| p.verdict);
        // The SHA-256 audit behind a verified Xet hash (§14 q60) still runs.
        let mut open = pass.as_ref().is_none_or(HfFilePass::open);
        // A Xet-hash mismatch is refused, then retried once it is
        // MISMATCH_RETRY old: a CDN that served a bad byte once is not the
        // file's final word. A failed audit is final; the store keeps it.
        if verdict == Some(HfPassVerdict::Mismatch)
            && store
                .retry_mismatched_file_pass(registry, file_hash, MISMATCH_RETRY)
                .await
                .map_err(XetError::Core)?
        {
            (verdict, open) = (None, true);
        }
        if verdict == Some(HfPassVerdict::Mismatch) {
            return Err(mismatch(file_hash));
        }
        let mut doc = self
            .hf_xet_doc(
                registry,
                commit.client.as_ref(),
                (&commit.name, &row.commit, file_hash),
                range,
            )
            .await?;
        // I2: the block that reaches the file's end is the final one; its
        // ranges wait for the pass. Any other block of an unverified file is
        // §14 q40's residual.
        let last = range.is_none_or(|r| r.end.saturating_add(1) >= entry.size);
        let mut held_for = "";
        if verdict.is_none() {
            if last {
                held_for = file_hash;
            } else {
                metrics::counter!("batlehub_xet_unverified_partial_reads_total",
                    "registry" => registry.to_owned())
                .increment(1);
            }
        }
        if open {
            self.hf_xet_spawn_pass(PassJob {
                registry: registry.to_owned(),
                repository: commit.name.clone(),
                commit: row.commit.clone(),
                file: file_hash.to_owned(),
                path: entry.path.clone(),
                size: entry.size,
                lfs_oid: lfs_oid.to_ascii_lowercase(),
                client: std::sync::Arc::clone(&commit.client),
            });
        }
        if range.is_none_or(|r| r.start == 0) {
            self.hf_xet_audit_download(&req, &row.token_hash, file_hash, &entry.path)
                .await;
        }
        Self::rewrite_xorbs(
            registry,
            (&row, token),
            &signer,
            (cas_base, held_for),
            &mut doc,
        );
        Ok((doc, entry.size))
    }

    /// Keep each upstream signed URL of `doc` for the range fills, under the
    /// hour the CDN signs it for; never logged.
    pub(super) async fn remember_xorb_urls(
        &self,
        registry: &str,
        doc: &XetReconstruction,
    ) -> Result<(), XetError> {
        for (xorb, fetches) in &doc.xorbs {
            for fetch in fetches {
                for d in &fetch.ranges {
                    let now = Utc::now();
                    let record = crate::entities::PackageMetadata::minimal(
                        PackageId::new(registry, "hf-xet", xorb),
                        serde_json::json!({
                            "url": fetch.url,
                            "first": d.chunks.start,
                            "chunks": d.chunks.end.saturating_sub(d.chunks.start),
                        }),
                    );
                    let entry = CacheEntry {
                        metadata: record,
                        cached_at: now,
                        expires_at: chrono::Duration::from_std(UPSTREAM_URL_TTL)
                            .ok()
                            .map(|t| now + t),
                    };
                    self.cache
                        .set(
                            &upstream_url_key(registry, xorb, d.bytes),
                            entry,
                            Some(UPSTREAM_URL_TTL),
                        )
                        .await
                        .map_err(XetError::Core)?;
                }
            }
        }
        Ok(())
    }

    /// Every xorb range of `doc` as one URL of this instance, signed for the
    /// token, and, when it holds a chunk of the file's last term, for the file
    /// whose pass it waits for (`held_for`, empty outside a final block). The
    /// client cannot finish without that term, so holding it alone is I2; a
    /// block of `hf_xet`'s high-performance mode is up to 16 GB, and holding
    /// all of it made its first ranges wait for the pass to hash it (case 26).
    fn rewrite_xorbs(
        registry: &str,
        (row, token): (&HfCasToken, &str),
        signer: &crate::services::signed_url::SignedUrlService,
        (cas_base, held_for): (&str, &str),
        doc: &mut XetReconstruction,
    ) {
        let exp =
            (Utc::now() + chrono::Duration::from_std(XORB_URL_TTL).unwrap_or_default()).timestamp();
        let last = doc.terms.last().cloned();
        for (xorb, fetches) in doc.xorbs.iter_mut() {
            let mut ours = Vec::new();
            for fetch in fetches.drain(..) {
                for d in fetch.ranges {
                    let held_for = if holds_last_term(last.as_ref(), xorb, d.chunks) {
                        held_for
                    } else {
                        ""
                    };
                    let file = if held_for.is_empty() {
                        String::new()
                    } else {
                        format!("&file={held_for}")
                    };
                    let sig = signer.sign_xorb(&XorbUrl {
                        registry,
                        token_id: &row.token_hash,
                        xorb,
                        start: d.bytes.start,
                        end: d.bytes.end,
                        exp,
                        held_for,
                    });
                    ours.push(XetMultiRangeFetch {
                        url: format!(
                            "{cas_base}/xorbs/{xorb}/{}-{}?token={}&exp={exp}{file}&sig={sig}",
                            d.bytes.start, d.bytes.end, token
                        ),
                        ranges: vec![d],
                    });
                }
            }
            *fetches = ours;
        }
    }

    /// One xorb range for the holder of a signed URL: `(stream, length)` of
    /// `asked` (within `signed`), from the range cache, filled once when
    /// missing.
    pub async fn hf_xet_xorb(
        &self,
        registry: &str,
        (xorb, signed): (&str, XetHttpRange),
        (token, exp, sig, held_for): (&str, i64, &str, &str),
        asked: Option<XetHttpRange>,
    ) -> Result<(ByteStream, XetHttpRange), XetError> {
        if !is_xet_hash(xorb)
            || signed.start > signed.end
            || signed.length() > MAX_XORB_BYTES
            || !(held_for.is_empty() || is_xet_hash(held_for))
        {
            return Err(XetError::Forbidden("not a xorb range".to_owned()));
        }
        let signer = self.hot.read().await.signed_url.clone().ok_or_else(|| {
            XetError::Forbidden("this instance has no [server.signed_urls] key".to_owned())
        })?;
        let token_id = hash_upload_token(token);
        let url = XorbUrl {
            registry,
            token_id: &token_id,
            xorb,
            start: signed.start,
            end: signed.end,
            exp,
            held_for,
        };
        if !signer.verify_xorb(&url, sig, Utc::now()) {
            return Err(XetError::Forbidden(
                "this xorb URL is not signed here, or expired; ask the reconstruction again"
                    .to_owned(),
            ));
        }
        // Redemption loads the token too: a range is served only as a
        // reconstruction of this registry handed it out, under a token at
        // most XORB_URL_TTL past its own expiry (the URL's `exp` bounds it).
        let row = self
            .cas_row(registry, token, XORB_URL_TTL)
            .await
            .map_err(|e| match e {
                XetError::Unauthorized(m) => XetError::Forbidden(m),
                e => e,
            })?;
        let asked = asked.unwrap_or(signed);
        if asked.start < signed.start || asked.end > signed.end || asked.start > asked.end {
            return Err(XetError::Unsatisfiable);
        }
        let key = xorb_key(registry, xorb, signed);
        let held = self.storage.exists(&key).await.map_err(XetError::Core)?;
        metrics::counter!("batlehub_xet_ranges_total", "registry" => registry.to_owned(),
            "source" => if held { "cache" } else { "upstream" })
        .increment(1);
        let who = row.identity.user_id.as_deref().unwrap_or("anonymous");
        // A final-block URL of a file already failed: refused before any
        // upstream fetch.
        if !held_for.is_empty() && self.hf_xet_failed(registry, held_for).await? {
            return Err(mismatch(held_for));
        }
        if held {
            let meta = std::sync::Arc::clone(&self.artifact_meta);
            let touched = key.clone();
            tokio::spawn(async move {
                if let Err(e) = meta.touch_artifact(&touched).await {
                    tracing::warn!(key = %touched, error = %e, "touch_artifact failed");
                }
            });
        } else {
            self.hf_xet_stage(registry, (xorb, signed), &key, who)
                .await?;
        }
        if !held_for.is_empty() {
            // Read before the wait, which can outlast the record.
            let (_, chunks) = self.xorb_record(registry, xorb, signed).await?;
            // The range is staged and checked; it waits for the file (I2),
            // holding no body byte and no permit, then is checked against the
            // chunk hashes the pass folded: it may have been staged from
            // another cut of the xorb than the pass's, before any was known.
            let released = match self.hf_xet_hold(&row, held_for, &row.identity).await {
                Ok(()) => {
                    self.hf_xet_check_released(registry, (xorb, signed), chunks, &key)
                        .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = released {
                // Staged after the pass purged the file (whatever ended the
                // hold, a hold cap included): purge it too.
                if matches!(e, XetError::Core(CoreError::IntegrityFailure(_)))
                    || self.hf_xet_failed(registry, held_for).await?
                {
                    let _ = self.storage.delete(&key).await;
                    let _ = self.artifact_meta.delete_artifact_meta(&key).await;
                }
                return Err(e);
            }
        }
        let stored = self
            .hf_xet_range_stream(
                registry,
                (xorb, signed),
                &key,
                who,
                asked.start - signed.start,
            )
            .await?;
        Ok((take_bytes(stored, asked.length()), asked))
    }

    /// Whether `file`'s pass ended `mismatch`.
    async fn hf_xet_failed(&self, registry: &str, file: &str) -> Result<bool, XetError> {
        let store = self.hot.read().await.huggingface_hosted.clone();
        Ok(store
            .file_pass(registry, file)
            .await
            .map_err(XetError::Core)?
            .is_some_and(|p| p.verdict == Some(HfPassVerdict::Mismatch)))
    }

    /// The stored range from `offset`; evicted since it was found, it is
    /// staged again once (an eviction pass may take any range at any time).
    pub(super) async fn hf_xet_range_stream(
        &self,
        registry: &str,
        (xorb, range): (&str, XetHttpRange),
        key: &str,
        who: &str,
        offset: u64,
    ) -> Result<ByteStream, XetError> {
        for attempt in 0..2 {
            if attempt > 0 {
                self.hf_xet_stage(registry, (xorb, range), key, who).await?;
            }
            if let Some(stored) = self
                .storage
                .retrieve_from(key, offset)
                .await
                .map_err(XetError::Core)?
            {
                return Ok(stored.stream);
            }
        }
        Err(XetError::Core(CoreError::TransferBusy(
            "this xorb range is being fetched elsewhere".to_owned(),
        )))
    }

    /// Fill `key` once: the lease's holder fetches, every other request of
    /// any replica waits for it to end.
    pub(super) async fn hf_xet_stage(
        &self,
        registry: &str,
        (xorb, range): (&str, XetHttpRange),
        key: &str,
        who: &str,
    ) -> Result<(), XetError> {
        let leases = std::sync::Arc::clone(self.fills.leases());
        // A second take, once, after a leader whose lease lapsed: it died.
        for _ in 0..2 {
            let (fill, previous) = match leases
                .take(key, self.fills.holder())
                .await
                .map_err(XetError::Core)?
            {
                Taken::Running(state) => {
                    let mut follow = leases.follow(key, state.fill);
                    while let Some(s) = follow.next().await {
                        match s.map_err(XetError::Core)?.phase {
                            // The leader's refusal is this request's too: an
                            // I1 failure must not read as a range now held.
                            Phase::Failed(e) => return Err(XetError::Core(e.to_core())),
                            p if p.is_terminal() => return Ok(()),
                            _ => {}
                        }
                    }
                    if self.storage.exists(key).await.map_err(XetError::Core)? {
                        return Ok(());
                    }
                    continue;
                }
                Taken::Started { fill, previous } => (fill, previous),
            };
            if let Some((prev, n)) = previous {
                let staged = fill_staging_key(prev, key);
                if let Err(e) = self.storage.delete_segments(&staged, n).await {
                    tracing::warn!(key, error = %e, "xet: a dead staging was not deleted");
                }
            }
            let staged = fill_staging_key(fill, key);
            // The lease lives through the permit wait and a slow range, so
            // followers keep following.
            let _beat = StopBeat(super::fill::spawn_heartbeat(
                std::sync::Arc::clone(&leases),
                key.to_owned(),
                fill,
                std::sync::Arc::default(),
            ));
            let result = self
                .hf_xet_fill(registry, (xorb, range), (key, &staged, fill), who)
                .await;
            let phase = match &result {
                Ok(()) => Phase::Done,
                Err(XetError::Core(e)) => Phase::Failed(FillError::from(e)),
                Err(_) => Phase::Failed(FillError::from(&CoreError::access_denied(
                    "xorb range refused",
                ))),
            };
            if let Err(e) = leases.finish(key, fill, phase).await {
                tracing::warn!(key, error = %e, "xet: the range's lease was not ended");
            }
            return result;
        }
        Err(XetError::Core(CoreError::TransferBusy(
            "the fill of this xorb range stopped; retry shortly".to_owned(),
        )))
    }

    /// The upstream URL of a xorb range and the chunks it holds, as the
    /// reconstruction that named it recorded them.
    async fn xorb_record(
        &self,
        registry: &str,
        xorb: &str,
        range: XetHttpRange,
    ) -> Result<(String, XetChunkRange), XetError> {
        let record = self
            .cache
            .get(&upstream_url_key(registry, xorb, range))
            .await
            .map_err(XetError::Core)?
            .filter(|e| !e.is_expired())
            .ok_or_else(|| {
                XetError::Forbidden(
                    "this xorb range's upstream URL expired; ask the reconstruction again"
                        .to_owned(),
                )
            })?;
        let extra = &record.metadata.extra;
        let field = |k: &str| extra.get(k).and_then(serde_json::Value::as_u64);
        let (Some(url), Some(first), Some(chunks)) = (
            extra.get("url").and_then(serde_json::Value::as_str),
            field("first").and_then(|f| u32::try_from(f).ok()),
            field("chunks").and_then(|c| u32::try_from(c).ok()),
        ) else {
            return Err(XetError::Core(CoreError::Cache(
                "a xorb URL record is malformed".to_owned(),
            )));
        };
        Ok((
            url.to_owned(),
            XetChunkRange {
                start: first,
                end: first.saturating_add(chunks),
            },
        ))
    }

    async fn hf_xet_fill(
        &self,
        registry: &str,
        (xorb, range): (&str, XetHttpRange),
        (key, staged, fill): (&str, &str, crate::ports::FillId),
        who: &str,
    ) -> Result<(), XetError> {
        if self.storage.exists(key).await.map_err(XetError::Core)? {
            return Ok(());
        }
        let url_key = upstream_url_key(registry, xorb, range);
        let (url, chunks) = self.xorb_record(registry, xorb, range).await?;
        let url = url.as_str();
        // §14 q63: the chunks a pass verified are checked against it.
        let store = self.hot.read().await.huggingface_hosted.clone();
        let verified = store
            .xet_chunk_hashes(registry, xorb, chunks)
            .await
            .map_err(XetError::Core)?;
        let _permit = self
            .fills
            .budget()
            .acquire(TransferClass::Xet, who)
            .await
            .map_err(XetError::Core)?;
        let (client, _) = self.hf_client(registry).await?;
        let stream = match hub_of(client.as_ref())?.xet_xorb_range(url, range).await {
            Ok(s) => s,
            Err(HfError::Upstream(r)) if r.status == 403 => {
                // The signed URL expired upstream: the client re-asks the
                // reconstruction, which signs a fresh one.
                let _ = self.cache.invalidate(&url_key).await;
                return Err(XetError::Forbidden(
                    "the upstream URL of this range expired; ask the reconstruction again"
                        .to_owned(),
                ));
            }
            Err(e) => return Err(e.into()),
        };
        let mut written = 0u32;
        let staged_result = self
            .stage_checked(
                stream,
                (key, staged, fill),
                (range, chunks),
                &verified,
                &mut written,
            )
            .await;
        match staged_result {
            Ok((outcome, leaves)) => {
                self.storage
                    .promote_segments(staged, written, key, &outcome)
                    .await
                    .map_err(XetError::Core)?;
                self.fills.xet().remember_staged(
                    key,
                    StagedRange {
                        content_hash: outcome.content_hash.clone(),
                        leaves,
                    },
                );
                // The row eviction counts and picks from (L6). Its package is
                // `xet:{xorb}`, a name no repository can carry (`:`), so the
                // Explorer's per-commit sizes never see a range.
                let package = format!("xet:{xorb}");
                let version = format!("{}-{}", range.start, range.end);
                if let Err(e) = self
                    .artifact_meta
                    .record_artifact(ArtifactMetaRecord {
                        key,
                        registry,
                        package_name: &package,
                        version: &version,
                        size: Some(outcome.size),
                        checksum: Some(&outcome.content_hash),
                    })
                    .await
                {
                    tracing::warn!(key, error = %e, "xet: the range's cache row was not recorded");
                }
                tracing::debug!(
                    registry,
                    xorb,
                    start = range.start,
                    end = range.end,
                    "xet: xorb range stored"
                );
                Ok(())
            }
            Err(e) => {
                if let Err(d) = self.storage.delete_segments(staged, written + 1).await {
                    tracing::warn!(key, error = %d, "xet: a refused range's staging was not deleted");
                }
                Err(e)
            }
        }
    }

    /// Write `stream` to 8 MiB segments of `staged`, I1 checked chunk by
    /// chunk as it arrives; `Err` on any malformed chunk, on a length other
    /// than the range's, on a chunk count other than the reconstruction's
    /// (`chunks`), or on a chunk whose hash differs from the one a pass
    /// verified (`verified`, by chunk index in the xorb). With the outcome,
    /// the hash and length of every chunk, for the file pass.
    async fn stage_checked(
        &self,
        mut stream: ByteStream,
        (key, staged, fill): (&str, &str, crate::ports::FillId),
        (range, chunks): (XetHttpRange, XetChunkRange),
        verified: &std::collections::HashMap<u32, [u8; 32]>,
        written: &mut u32,
    ) -> Result<(StoreOutcome, Vec<(XetHash, u64)>), XetError> {
        let leases = self.fills.leases();
        let i1 = |why: String| {
            XetError::Core(CoreError::IntegrityFailure(format!(
                "xorb range {key} refused: {why}"
            )))
        };
        let mut checker = RangeChecker::default();
        let mut sha = Sha256::new();
        let mut leaves = Vec::new();
        let (mut total, mut open, mut parts) = (0u64, 0usize, Vec::<Bytes>::new());
        // §5.3 L5: each 8 MiB within SLOW_PEER, or the range is cut and its
        // permit returned.
        let mut deadline = tokio::time::Instant::now() + SLOW_PEER;
        loop {
            let next = tokio::time::timeout_at(deadline, stream.next())
                .await
                .map_err(|_| {
                    XetError::Core(CoreError::Registry(format!(
                        "xorb range {key}: no 8 MiB within {} s",
                        SLOW_PEER.as_secs()
                    )))
                })?;
            let Some(piece) = next else { break };
            let mut piece = piece.map_err(XetError::Core)?;
            let mut differs = None;
            checker
                .feed_each(&piece, |idx, chunk| {
                    let at = chunks.start.saturating_add(idx as u32);
                    let hash = xet_hash::chunk_hash(chunk);
                    if verified.get(&at).is_some_and(|h| *h != hash) {
                        differs.get_or_insert(at);
                    }
                    leaves.push((hash, chunk.len() as u64));
                })
                .map_err(|e| i1(e.to_string()))?;
            if let Some(at) = differs {
                return Err(i1(format!(
                    "chunk {at} does not hash to the one a file pass verified"
                )));
            }
            sha.update(&piece);
            total += piece.len() as u64;
            while !piece.is_empty() {
                let take = (FILL_SEGMENT_BYTES - open).min(piece.len());
                parts.push(piece.split_to(take));
                open += take;
                if open == FILL_SEGMENT_BYTES {
                    self.storage
                        .put_segment_parts(staged, *written, std::mem::take(&mut parts))
                        .await
                        .map_err(XetError::Core)?;
                    *written += 1;
                    open = 0;
                    deadline = tokio::time::Instant::now() + SLOW_PEER;
                    if !leases
                        .commit(key, fill, *written)
                        .await
                        .map_err(XetError::Core)?
                    {
                        return Err(XetError::Core(CoreError::Storage(format!(
                            "the lease on {key} was lost mid-range"
                        ))));
                    }
                }
            }
        }
        if open > 0 || *written == 0 {
            self.storage
                .put_segment_parts(staged, *written, parts)
                .await
                .map_err(XetError::Core)?;
            *written += 1;
        }
        let (n, _) = checker.finish().map_err(|e| i1(e.to_string()))?;
        if total != range.length() {
            return Err(i1(format!("{total} bytes, not {}", range.length())));
        }
        let want = chunks.end - chunks.start;
        if n != want {
            return Err(i1(format!(
                "{n} chunks, not the {want} its reconstruction names"
            )));
        }
        Ok((
            StoreOutcome {
                content_hash: hex::encode(sha.finalize()),
                size: total,
            },
            leaves,
        ))
    }
}

/// Stops a fill lease's heartbeat when the fill ends, however it ends.
struct StopBeat(tokio::task::AbortHandle);

impl Drop for StopBeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Whether a range of `xorb` holding `chunks` carries part of the file's last
/// term; with no term at all, every range is held.
fn holds_last_term(last: Option<&XetTerm>, xorb: &str, chunks: XetChunkRange) -> bool {
    last.is_none_or(|t| t.hash == xorb && chunks.start < t.range.end && t.range.start < chunks.end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(hash: &str, start: u32, end: u32) -> XetTerm {
        XetTerm {
            hash: hash.to_owned(),
            unpacked_length: 1,
            range: XetChunkRange { start, end },
        }
    }

    #[test]
    fn only_the_ranges_of_the_last_term_are_held() {
        let last = term("b", 10, 20);
        let r = |start, end| XetChunkRange { start, end };
        assert!(holds_last_term(Some(&last), "b", r(10, 20)));
        assert!(
            holds_last_term(Some(&last), "b", r(0, 11)),
            "overlaps its first chunk"
        );
        assert!(
            holds_last_term(Some(&last), "b", r(19, 40)),
            "overlaps its last chunk"
        );
        assert!(
            !holds_last_term(Some(&last), "b", r(0, 10)),
            "ends where it starts"
        );
        assert!(!holds_last_term(Some(&last), "b", r(20, 30)));
        assert!(
            !holds_last_term(Some(&last), "a", r(10, 20)),
            "another xorb"
        );
        assert!(
            holds_last_term(None, "a", r(0, 1)),
            "no term: everything held"
        );
    }
}
