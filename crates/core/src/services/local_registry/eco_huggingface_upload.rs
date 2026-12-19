//! The upload chain of a hosted Hugging Face repository (RFC 0058 §5.6 P1,
//! P2): `preupload`, the LFS `batch`, the part `PUT`s and their completion,
//! and `verify`, as `huggingface_hub` 2.7.0 drives them (`lfs.py`).
//!
//! Nothing about an upload lives in process memory between requests: the
//! token row holds the next part expected and the in-flight SHA-256 state
//! (§14 q48), the parts are segments of the token's own staging key, and
//! completion promotes them onto [`hf_content_key`] once the digest equals
//! the `oid` the batch declared. Only a commit (5D) makes the content part of
//! a readable tree.

use bytes::Bytes;
use sha2::digest::common::hazmat::{SerializableState, SerializedState};
use sha2::{Digest, Sha256};

use super::{hf_content_key, LocalRegistryService};
use crate::entities::{Action, HfPathVerdict, Identity};
use crate::error::CoreError;
use crate::ports::{
    fill_staging_key, hash_upload_token, HfUploadIssue, HfUploadLease, HfUploadToken,
    HuggingfaceRepoStore, StoreOutcome, FILL_SEGMENT_BYTES,
};
use crate::services::protocols::huggingface::git;
use crate::services::transfer_budget::SLOW_PEER;

/// A file `preupload` answers `regular` at or under this size, `lfs` above.
pub const HF_REGULAR_MAX_BYTES: u64 = 1024 * 1024;
/// The most files a `preupload` or objects a `batch` names: the client's own
/// chunk (`_commit_api.py:52`).
pub const HF_BATCH_MAX: usize = 256;
/// The most uploads with staged bytes or a part in flight one publisher
/// holds when a batch is issued (§14 q56).
pub const HF_MAX_OPEN_UPLOADS: u32 = 64;
/// The holders of an `oid` a batch checks for one the caller may read.
const HOLDERS_CHECKED: u32 = 32;
/// The format of the SHA-256 state a token row carries: `sha2` 0.11's
/// `SerializableState` of `Sha256` (core state, block count, buffer).
const HASH_STATE_VERSION: i16 = 1;
/// How long a completion holds the token: the promotion is one
/// `UploadPartCopy` per 8 MiB on S3.
///
/// shortcut: a promotion longer than this lets a retry promote beside it
/// (same bytes, same key); renew the lease from the copy loop if one is seen.
const COMPLETE_LEASE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// What `preupload` answers for one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HfUploadMode {
    Regular,
    Lfs,
}

impl HfUploadMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Regular => "regular",
            Self::Lfs => "lfs",
        }
    }
}

/// What a `batch` answers for one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HfBatchAnswer {
    /// Held in a repository the caller may read, or named twice in the
    /// batch: no `actions`, the client skips the upload.
    Held,
    /// Upload it in `parts` parts of [`FILL_SEGMENT_BYTES`] (one: `basic`)
    /// with this token.
    Upload { token: String, parts: u32 },
}

/// A part `PUT` admitted by [`LocalRegistryService::hf_part_begin`].
#[derive(Debug)]
pub enum HfPartPlan {
    /// Already hashed: answer its ETag, write nothing.
    Replay(String),
    /// Read `expected` bytes and hand them to
    /// [`LocalRegistryService::hf_part_write`], under the token's lease.
    Write(Box<HfPartWrite>),
}

#[derive(Debug)]
pub struct HfPartWrite {
    pub token: HfUploadToken,
    pub part: u32,
    pub expected: u64,
    holder: String,
}

/// The number of parts of an object of `size` bytes: ⌈size / 8 MiB⌉.
pub fn hf_part_count(size: u64) -> u32 {
    u32::try_from(size.div_ceil(FILL_SEGMENT_BYTES as u64)).unwrap_or(u32::MAX)
}

/// The size of part `part` (from 1) of an object of `size` bytes.
fn part_size(size: u64, part: u32) -> u64 {
    let seg = FILL_SEGMENT_BYTES as u64;
    size.saturating_sub(u64::from(part - 1) * seg).min(seg)
}

/// A part's ETag: derived from the token and the part number, so a re-sent
/// part gets the same one back without the bytes being read again. It vouches
/// for nothing; the digest at completion does.
pub fn hf_part_etag(token_hash: &str, part: u32) -> String {
    let id = hex::encode(Sha256::digest(format!("{token_hash}:{part}")));
    format!("\"{}\"", id.get(..32).unwrap_or(&id))
}

pub(super) fn is_sha256(oid: &str) -> bool {
    oid.len() == 64 && oid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn gone() -> CoreError {
    CoreError::NotFound("this upload token is unknown or expired; run the upload again".to_owned())
}

fn busy() -> CoreError {
    CoreError::TransferBusy("another request of this upload is in flight".to_owned())
}

fn save_state(h: &Sha256) -> Vec<u8> {
    h.serialize().to_vec()
}

fn load_state(token: &HfUploadToken) -> Result<Sha256, CoreError> {
    let Some((bytes, version)) = &token.hash_state else {
        return Ok(Sha256::new());
    };
    let corrupt = || CoreError::Database("an upload's hash state is unreadable".to_owned());
    if *version != HASH_STATE_VERSION {
        return Err(corrupt());
    }
    let state = SerializedState::<Sha256>::try_from(bytes.as_slice()).map_err(|_| corrupt())?;
    Sha256::deserialize(&state).map_err(|_| corrupt())
}

/// How long a part's writer holds its token: the slowest body read, then
/// the segment write.
const PART_LEASE: std::time::Duration =
    SLOW_PEER.saturating_add(std::time::Duration::from_secs(30));

pub(super) fn principal(identity: &Identity) -> Result<&str, CoreError> {
    identity.user_id.as_deref().ok_or_else(|| {
        CoreError::credential_denied("publishing needs this instance's token".to_owned())
    })
}

impl LocalRegistryService {
    pub(super) async fn hf_upload_store(&self) -> std::sync::Arc<dyn HuggingfaceRepoStore> {
        self.hot.read().await.huggingface_hosted.clone()
    }

    /// `releases:publish` on an existing hosted repository, its namespace
    /// and its owners.
    pub async fn hf_publishable(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
    ) -> Result<(), CoreError> {
        super::validate_package_name(name)?;
        self.authorize_write(registry, name, "", identity, Action::ReleasesPublish)
            .await?;
        principal(identity)?;
        self.hf_owner_gate(registry, name, identity).await?;
        if self
            .hf_upload_store()
            .await
            .repository(registry, name)
            .await?
            .is_none()
        {
            return Err(CoreError::NotFound(format!(
                "RepoNotFound: {name} is not a repository of registry '{registry}'"
            )));
        }
        Ok(())
    }

    /// `POST /api/{rt}/{repo}/preupload/{rev}` (§4.4): each file's upload
    /// mode, or the refusal of a path the registry would never serve
    /// (`path_allow`, `pickle`, `remote_code`), before any byte is sent.
    pub async fn hf_preupload(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
        files: &[(String, u64)],
    ) -> Result<Vec<HfUploadMode>, CoreError> {
        if files.len() > HF_BATCH_MAX {
            return Err(CoreError::InvalidInput(format!(
                "a preupload names at most {HF_BATCH_MAX} files"
            )));
        }
        self.hf_publishable(registry, name, identity).await?;
        let policy = self.hot.read().await.huggingface.get(registry).cloned();
        let mut out = Vec::with_capacity(files.len());
        for (path, size) in files {
            git::validate_commit_path(path)?;
            if let Some(HfPathVerdict::Refuse(reason)) = policy.as_ref().map(|p| p.judge_path(path))
            {
                return Err(CoreError::access_denied(reason));
            }
            out.push(match *size > HF_REGULAR_MAX_BYTES {
                true => HfUploadMode::Lfs,
                false => HfUploadMode::Regular,
            });
        }
        Ok(out)
    }

    /// The repositories holding `oid` that `identity` may read.
    pub(super) async fn hf_readable_holder(
        &self,
        registry: &str,
        oid: &str,
        identity: &Identity,
    ) -> Result<bool, CoreError> {
        let holders = self
            .hf_upload_store()
            .await
            .holders(registry, oid, HOLDERS_CHECKED)
            .await?;
        for repo in holders {
            if self
                .hf_hosted_repository(registry, &repo, identity, Action::ReleasesRead)
                .await
                .is_ok()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `POST /{prefix}{repo}.git/info/lfs/objects/batch` (§5.6 P1, P2): an
    /// object held in a repository the caller may read is skipped (§14 q22);
    /// so is one the caller uploaded to this repository already, its content
    /// still held: a run again after a failed commit is not charged twice
    /// (§10.2). The others are checked against the size limit and
    /// `xet_above_bytes` (§14 q24), their sizes reserved against the quota in
    /// one atomic check-and-record (§14 q34, q46), and each given a token.
    pub async fn hf_lfs_batch(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
        objects: &[(String, u64)],
    ) -> Result<Vec<HfBatchAnswer>, CoreError> {
        if objects.len() > HF_BATCH_MAX {
            return Err(CoreError::InvalidInput(format!(
                "a batch names at most {HF_BATCH_MAX} objects"
            )));
        }
        self.hf_publishable(registry, name, identity).await?;
        let publisher = principal(identity)?.to_owned();
        let (limit, xet_above) = {
            let hot = self.hot.read().await;
            let xet = hot.huggingface.get(registry).map(|p| p.xet_above_bytes);
            (
                crate::services::proxy::handle::artifact_limit(&hot, registry),
                xet,
            )
        };
        for (oid, size) in objects {
            if !is_sha256(oid) {
                return Err(CoreError::InvalidInput(format!(
                    "'{oid}' is not a lowercase hex SHA-256"
                )));
            }
            if *size == 0 {
                return Err(CoreError::InvalidInput(
                    "an empty file is uploaded as a regular file, not over LFS".to_owned(),
                ));
            }
            if xet_above.is_some_and(|x| *size > x) {
                return Err(CoreError::access_denied(format!(
                    "{oid} is {size} bytes, above xet_above_bytes ({}): files that large need \
                     Xet uploads, which this registry does not accept",
                    xet_above.unwrap_or_default()
                )));
            }
            if *size > limit {
                return Err(CoreError::PayloadTooLarge(format!(
                    "{oid} is {size} bytes, above the {limit}-byte limit of registry \
                     '{registry}'"
                )));
            }
        }
        let mut answers = Vec::with_capacity(objects.len());
        let mut seen = std::collections::HashSet::new();
        let mut issues = Vec::new();
        let store = self.hf_upload_store().await;
        for (oid, size) in objects {
            if !seen.insert(oid.as_str())
                || (store
                    .completed_upload(registry, name, &publisher, oid)
                    .await?
                    .is_some()
                    && self.storage.exists(&hf_content_key(registry, oid)).await?)
                || self.hf_readable_holder(registry, oid, identity).await?
            {
                answers.push(HfBatchAnswer::Held);
                continue;
            }
            let token = crate::ports::new_secret_token();
            let token_hash = hash_upload_token(&token);
            let content = hf_content_key(registry, oid);
            issues.push(HfUploadIssue {
                staging_key: fill_staging_key(&token_hash, &content),
                token_hash,
                repository: name.to_owned(),
                oid: oid.clone(),
                size: *size,
                publisher: publisher.clone(),
                reserved_bytes: *size,
            });
            answers.push(HfBatchAnswer::Upload {
                token,
                parts: hf_part_count(*size),
            });
        }
        if issues.is_empty() {
            return Ok(answers);
        }
        let total: u64 = issues.iter().map(|i| i.size).sum();
        if let Some(quota) = &self.quota {
            let tier = Self::tier_quota(&self.resolve_policy(registry, name, None).await?);
            quota
                .check_and_record_usage_at_tier(identity, registry, (total, 0), tier.as_ref())
                .await
                .map_err(|e| match e {
                    CoreError::QuotaExceeded(why) => CoreError::access_denied(format!(
                        "quota exceeded: this batch reserves {total} bytes; {why}"
                    )),
                    e => e,
                })?;
        }
        let issued = store
            .issue_upload_tokens(registry, &issues, HF_MAX_OPEN_UPLOADS)
            .await;
        if !matches!(issued, Ok(true)) {
            self.hf_refund((registry, name), &publisher, (total, 0))
                .await;
        }
        if !issued? {
            return Err(CoreError::access_denied(format!(
                "you hold {HF_MAX_OPEN_UPLOADS} open uploads already, the most this instance \
                 allows; finish them or let them expire"
            )));
        }
        Ok(answers)
    }

    /// Give `publisher` back `(bytes, packages)` reserved on `name`, under
    /// the quota the reservation was recorded against: the registry's, or a
    /// deeper tier's.
    pub(super) async fn hf_refund(
        &self,
        (registry, name): (&str, &str),
        publisher: &str,
        usage: (u64, u32),
    ) {
        let Some(quota) = &self.quota else { return };
        if publisher.is_empty() || usage == (0, 0) {
            return;
        }
        let who = Identity {
            user_id: Some(publisher.to_owned()),
            ..Identity::anonymous()
        };
        let tier = match self.resolve_policy(registry, name, None).await {
            Ok(resolved) => Self::tier_quota(&resolved),
            Err(e) => {
                tracing::warn!(registry, error = %e, "huggingface: quota tier unread for a refund");
                None
            }
        };
        if let Err(e) = quota
            .revoke_usage_at_tier(&who, registry, usage, tier.as_ref())
            .await
        {
            tracing::warn!(registry, error = %e, "huggingface upload: quota refund failed");
        }
    }

    /// The token of `registry` behind `token`, unless unknown or expired.
    async fn hf_token(&self, registry: &str, token: &str) -> Result<HfUploadToken, CoreError> {
        let row = self
            .hf_upload_store()
            .await
            .upload_token(&hash_upload_token(token))
            .await?;
        match row {
            Some(t) if t.registry == registry && (t.completed || !t.expired) => Ok(t),
            _ => Err(gone()),
        }
    }

    /// The checks of a part `PUT` that run before any byte is read (§6.4):
    /// the token, the part number, `Content-Length` exactly the part's size;
    /// then the token's lease, so one part is in flight per token.
    ///
    /// A part below the next expected one was hashed already and is
    /// answered from [`hf_part_etag`]; one above it is refused, because a
    /// segment gap is refused by storage too, and the client sends its parts
    /// in order (`_upload_parts_iteratively`).
    pub async fn hf_part_begin(
        &self,
        registry: &str,
        token: &str,
        part: u32,
        content_length: u64,
    ) -> Result<HfPartPlan, CoreError> {
        let row = self.hf_token(registry, token).await?;
        let parts = hf_part_count(row.size);
        // A `basic` upload completes on its one PUT: the same PUT again is a
        // retry of a lost answer, and the digest it was checked on stands.
        if row.completed && !(parts == 1 && part == 1 && content_length == row.size) {
            return Err(CoreError::Conflict(
                "this upload is complete; no part is taken after its digest was checked".to_owned(),
            ));
        }
        if part == 0 || part > parts {
            return Err(CoreError::InvalidInput(format!(
                "this upload has parts 1 to {parts}, not {part}"
            )));
        }
        let expected = part_size(row.size, part);
        if content_length != expected {
            return Err(CoreError::InvalidInput(format!(
                "part {part} is {expected} bytes; Content-Length says {content_length}"
            )));
        }
        if part < row.next_part || row.completed {
            return Ok(HfPartPlan::Replay(hf_part_etag(&row.token_hash, part)));
        }
        if part > row.next_part {
            return Err(CoreError::Conflict(format!(
                "part {part} arrived before part {}; parts are taken in order",
                row.next_part
            )));
        }
        let holder = uuid::Uuid::new_v4().to_string();
        let store = self.hf_upload_store().await;
        let token = match store
            .lease_upload(&row.token_hash, &holder, PART_LEASE)
            .await?
        {
            HfUploadLease::Granted(t) => t,
            HfUploadLease::Busy => return Err(busy()),
            HfUploadLease::Completed(_) => {
                return Err(CoreError::Conflict("this upload is complete".to_owned()))
            }
            HfUploadLease::Gone => return Err(gone()),
        };
        if token.next_part != part {
            // Another request took this part between the read and the lease.
            store.release_upload(&token.token_hash, &holder).await?;
            return Ok(HfPartPlan::Replay(hf_part_etag(&token.token_hash, part)));
        }
        Ok(HfPartPlan::Write(Box::new(HfPartWrite {
            token,
            part,
            expected,
            holder,
        })))
    }

    /// Give the lease of a part back without writing (the body could not be
    /// read, no transfer permit).
    pub async fn hf_part_abort(&self, w: &HfPartWrite) {
        let store = self.hf_upload_store().await;
        if let Err(e) = store.release_upload(&w.token.token_hash, &w.holder).await {
            tracing::warn!(error = %e, "huggingface upload: lease release failed");
        }
    }

    /// Write a part admitted by [`Self::hf_part_begin`]: feed the SHA-256,
    /// write the segment, record the next part and the hash state. A single
    /// part upload (`basic`, no completion request) is completed here.
    pub async fn hf_part_write(&self, w: HfPartWrite, bytes: Bytes) -> Result<String, CoreError> {
        let result = self.hf_part_write_held(&w, bytes).await;
        if result.is_err() {
            self.hf_part_abort(&w).await;
        }
        result
    }

    async fn hf_part_write_held(&self, w: &HfPartWrite, bytes: Bytes) -> Result<String, CoreError> {
        if bytes.len() as u64 != w.expected {
            return Err(CoreError::InvalidInput(format!(
                "part {} is {} bytes; {} arrived",
                w.part,
                w.expected,
                bytes.len()
            )));
        }
        let t = &w.token;
        let mut hasher = load_state(t)?;
        hasher.update(&bytes);
        // The body was read under a lease that may have lapsed, and another
        // request may have written and recorded this part since: renewed
        // here, a full term before the write, or nothing is written.
        match self
            .hf_upload_store()
            .await
            .lease_upload(&t.token_hash, &w.holder, PART_LEASE)
            .await?
        {
            HfUploadLease::Granted(now) if now.next_part == w.part => {}
            _ => return Err(busy()),
        }
        self.storage
            .put_segment(&t.staging_key, w.part - 1, bytes)
            .await?;
        let etag = hf_part_etag(&t.token_hash, w.part);
        if hf_part_count(t.size) == 1 {
            self.hf_finish(t, &w.holder, hasher).await?;
            return Ok(etag);
        }
        let state = save_state(&hasher);
        let recorded = self
            .hf_upload_store()
            .await
            .record_part(
                &t.token_hash,
                &w.holder,
                w.part + 1,
                Some((&state, HASH_STATE_VERSION)),
            )
            .await?;
        if !recorded {
            return Err(busy());
        }
        Ok(etag)
    }

    /// Check the digest and promote the staged segments onto the content key,
    /// then mark the token completed. A digest other than the `oid` purges
    /// the staging and the token, and refunds its reservation.
    async fn hf_finish(
        &self,
        t: &HfUploadToken,
        holder: &str,
        hasher: Sha256,
    ) -> Result<(), CoreError> {
        let parts = hf_part_count(t.size);
        let digest = hex::encode(hasher.finalize());
        let store = self.hf_upload_store().await;
        if digest != t.oid {
            if let Err(e) = self.storage.delete_segments(&t.staging_key, parts).await {
                tracing::warn!(error = %e, "huggingface upload: staging purge failed");
            }
            if store.delete_upload_token(&t.token_hash).await? {
                self.hf_refund(
                    (&t.registry, &t.repository),
                    &t.publisher,
                    (t.reserved_bytes, 0),
                )
                .await;
            }
            return Err(CoreError::Unprocessable(format!(
                "the uploaded bytes hash to {digest}, not to the declared oid {}; nothing was \
                 kept, upload the file again",
                t.oid
            )));
        }
        let key = hf_content_key(&t.registry, &t.oid);
        if self.storage.exists(&key).await? {
            self.storage.delete_segments(&t.staging_key, parts).await?;
        } else {
            let outcome = StoreOutcome {
                content_hash: t.oid.clone(),
                size: t.size,
            };
            self.storage
                .promote_segments(&t.staging_key, parts, &key, &outcome)
                .await?;
        }
        if !store.complete_upload(&t.token_hash, holder).await? {
            return Err(busy());
        }
        Ok(())
    }

    /// `POST /_upload?token=…` (§5.6 P2): `parts` must be every part, in
    /// order, with the ETag each was answered; then, under the token's lease,
    /// the digest is checked and the object promoted. A retry after success
    /// answers `Ok` again.
    pub async fn hf_upload_complete(
        &self,
        registry: &str,
        token: &str,
        oid: &str,
        parts: &[(u32, String)],
    ) -> Result<(), CoreError> {
        let row = self.hf_token(registry, token).await?;
        if row.oid != oid {
            return Err(CoreError::InvalidInput(format!(
                "this upload is of {}, not {oid}",
                row.oid
            )));
        }
        if row.completed {
            return Ok(());
        }
        let count = hf_part_count(row.size);
        if parts.len() != count as usize {
            return Err(CoreError::InvalidInput(format!(
                "this upload has {count} parts; the completion lists {}",
                parts.len()
            )));
        }
        let unquote = |e: &str| e.trim_matches('"').to_owned();
        for (i, (n, etag)) in (1..).zip(parts) {
            if *n != i || unquote(etag) != unquote(&hf_part_etag(&row.token_hash, i)) {
                return Err(CoreError::InvalidInput(format!(
                    "part {i} is not listed with the ETag it was answered"
                )));
            }
        }
        if row.next_part != count + 1 {
            return Err(CoreError::InvalidInput(format!(
                "part {} was never received",
                row.next_part
            )));
        }
        let holder = uuid::Uuid::new_v4().to_string();
        let store = self.hf_upload_store().await;
        let t = match store
            .lease_upload(&row.token_hash, &holder, COMPLETE_LEASE)
            .await?
        {
            HfUploadLease::Granted(t) => t,
            HfUploadLease::Completed(_) => return Ok(()),
            HfUploadLease::Busy => return Err(busy()),
            HfUploadLease::Gone => return Err(gone()),
        };
        let result = match load_state(&t) {
            Ok(hasher) => self.hf_finish(&t, &holder, hasher).await,
            Err(e) => Err(e),
        };
        if result.is_err() {
            let _ = store.release_upload(&t.token_hash, &holder).await;
        }
        result
    }

    /// `POST <verify href>` (§4.4): `true` when `oid` of `size` is held in
    /// this repository, or was completed by the caller's own token for it
    /// (between upload and commit no repository holds it yet, and the client
    /// verifies right after uploading). Never another repository: the batch
    /// gives an object held elsewhere no `verify` to ask.
    pub async fn hf_lfs_verify(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
        (oid, size): (&str, u64),
        token: Option<&str>,
    ) -> Result<bool, CoreError> {
        self.hf_publishable(registry, name, identity).await?;
        if let Some(token) = token {
            if let Ok(t) = self.hf_token(registry, token).await {
                if t.completed
                    && t.repository == name
                    && t.oid == oid
                    && t.size == size
                    && identity.user_id.as_deref() == Some(t.publisher.as_str())
                {
                    return Ok(true);
                }
            }
        }
        if !is_sha256(oid) {
            return Ok(false);
        }
        self.hf_upload_store()
            .await
            .held_in(registry, oid, &[name.to_owned()])
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_are_8_mib_and_the_last_the_remainder() {
        let seg = FILL_SEGMENT_BYTES as u64;
        assert_eq!(hf_part_count(1), 1);
        assert_eq!(hf_part_count(seg), 1);
        assert_eq!(hf_part_count(seg + 1), 2);
        assert_eq!(part_size(seg + 1, 1), seg);
        assert_eq!(part_size(seg + 1, 2), 1);
        assert_eq!(part_size(5, 1), 5);
    }

    #[test]
    fn an_etag_is_stable_per_token_and_part() {
        assert_eq!(hf_part_etag("t", 1), hf_part_etag("t", 1));
        assert_ne!(hf_part_etag("t", 1), hf_part_etag("t", 2));
        assert_ne!(hf_part_etag("t", 1), hf_part_etag("u", 1));
        assert!(hf_part_etag("t", 1).starts_with('"'));
    }

    #[test]
    fn the_hash_state_round_trips_mid_block() {
        let mut h = Sha256::new();
        h.update(b"abc");
        let token = HfUploadToken {
            token_hash: String::new(),
            registry: String::new(),
            repository: String::new(),
            oid: String::new(),
            size: 0,
            publisher: String::new(),
            staging_key: String::new(),
            reserved_bytes: 0,
            next_part: 2,
            hash_state: Some((save_state(&h), HASH_STATE_VERSION)),
            completed: false,
            expired: false,
        };
        let mut back = load_state(&token).unwrap();
        back.update(b"def");
        assert_eq!(back.finalize(), Sha256::digest(b"abcdef"));
        let bad = HfUploadToken {
            hash_state: Some((vec![1, 2], HASH_STATE_VERSION)),
            ..token
        };
        assert!(load_state(&bad).is_err());
    }

    #[tokio::test]
    async fn a_part_whose_lease_lapsed_overwrites_nothing() {
        use super::super::test_support::{InMemBackend, MemStore};
        use crate::ports::StorageBackend;
        use futures::StreamExt;
        let storage = MemStore::arc();
        let svc = LocalRegistryService {
            backend: InMemBackend::arc(),
            storage: storage.clone(),
            hot: crate::services::hot_config::new_hot_lock(Default::default()),
            quota: None,
            ownership: None,
            team_namespace: None,
            sbom: None,
            explore_cache: None,
            package_repo: None,
            readme: None,
        };
        let body = Bytes::from_static(b"weights");
        let oid = hex::encode(Sha256::digest(&body));
        let token = crate::ports::new_secret_token();
        let token_hash = hash_upload_token(&token);
        let content = hf_content_key("hf", &oid);
        let store = svc.hf_upload_store().await;
        let issue = HfUploadIssue {
            staging_key: fill_staging_key(&token_hash, &content),
            token_hash: token_hash.clone(),
            repository: "acme/llm".to_owned(),
            oid,
            size: 7,
            publisher: "user-1".to_owned(),
            reserved_bytes: 7,
        };
        assert!(store.issue_upload_tokens("hf", &[issue], 64).await.unwrap());
        let write = |plan| match plan {
            HfPartPlan::Write(w) => *w,
            HfPartPlan::Replay(_) => panic!("a write"),
        };

        let late = write(svc.hf_part_begin("hf", &token, 1, 7).await.unwrap());
        // Its lease lapses while its body is read; another request takes the
        // part and completes the upload.
        store
            .release_upload(&token_hash, &late.holder)
            .await
            .unwrap();
        let first = write(svc.hf_part_begin("hf", &token, 1, 7).await.unwrap());
        svc.hf_part_write(first, body.clone()).await.unwrap();
        assert!(svc
            .hf_part_write(late, Bytes::from_static(b"garbage"))
            .await
            .is_err());

        let t = store.upload_token(&token_hash).await.unwrap().unwrap();
        assert!(t.completed);
        let mut stream = storage.retrieve(&content).await.unwrap().unwrap().stream;
        let mut held = Vec::new();
        while let Some(chunk) = stream.next().await {
            held.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(held, body);
    }

    #[test]
    fn a_token_is_64_hex_and_fresh() {
        let (a, b) = (
            crate::ports::new_secret_token(),
            crate::ports::new_secret_token(),
        );
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
    }
}
