//! The upstream Xet reconstruction document (RFC 0058 §5.4.2), as
//! `cas-server.xethub.hf.co` answers `v2/reconstructions/{file_hash}` and
//! `hf_xet` 1.8.2 reads it (`cas_types/mod.rs:202-277`). Serialisable both
//! ways: the relay stores its terms (`hf_xet_terms`) and answers the client
//! with the same shape, its URLs rewritten.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// The largest xorb range fetched or stored: a xorb's own ceiling
/// (`constants.rs:17`). A signed range above it is refused before the fetch.
pub const MAX_XORB_BYTES: u64 = 64 * 1024 * 1024;

/// The blocks of one file whose terms `hf_xet_terms` keeps: a block is the
/// client's `Range`, so without a cap a client asking distinct ranges grows
/// the table without end. 500 GB in the pass's 4 GiB blocks is 117, plus the
/// client's own.
pub const MAX_TERM_BLOCKS: u32 = 256;

/// The 32-byte chunk hashes of `rows` (`(first chunk, hashes)`, as
/// `hf_xet_chunk_hashes` keeps them) whose index falls in `chunks`, by index.
pub fn chunk_hashes_in(
    rows: impl IntoIterator<Item = (u32, Vec<u8>)>,
    chunks: XetChunkRange,
) -> HashMap<u32, [u8; 32]> {
    let mut out = HashMap::new();
    for (first, hashes) in rows {
        for (at, hash) in (first..).zip(hashes.as_chunks::<32>().0) {
            if (chunks.start..chunks.end).contains(&at) {
                out.insert(at, *hash);
            }
        }
    }
    out
}

/// A range of chunk indices in a xorb, `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct XetChunkRange {
    pub start: u32,
    pub end: u32,
}

/// A byte range, both ends inclusive, as an HTTP `Range` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct XetHttpRange {
    pub start: u64,
    pub end: u64,
}

impl XetHttpRange {
    /// The number of bytes; never zero.
    pub fn length(&self) -> u64 {
        self.end.saturating_sub(self.start).saturating_add(1)
    }

    /// `bytes=S-E`.
    pub fn header(&self) -> String {
        format!("bytes={}-{}", self.start, self.end)
    }
}

/// One term of a file: chunks `range` of xorb `hash`, decompressing to
/// `unpacked_length` bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XetTerm {
    pub hash: String,
    pub unpacked_length: u32,
    pub range: XetChunkRange,
}

/// One byte range of a xorb a signed URL covers, and the chunks it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XetRangeDescriptor {
    pub chunks: XetChunkRange,
    pub bytes: XetHttpRange,
}

/// A signed URL and the ranges of one xorb it serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XetMultiRangeFetch {
    pub url: String,
    pub ranges: Vec<XetRangeDescriptor>,
}

/// `v2/reconstructions/{file_hash}` for one `Range` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XetReconstruction {
    /// Where the asked block starts in the first term's decompressed bytes.
    pub offset_into_first_range: u64,
    pub terms: Vec<XetTerm>,
    /// Keyed by xorb hash.
    pub xorbs: HashMap<String, Vec<XetMultiRangeFetch>>,
}

/// How long a CAS token lives (RFC 0058 §5.4.2).
pub const CAS_TOKEN_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// How long a xorb URL this instance hands out lives, from its
/// reconstruction: the upstream URL it stands for is kept this long, under the
/// Hub's hour. Not the CAS token's 15 min, as the Hub's own xorb URLs are not:
/// a 16 GB block in high-performance mode can take longer than that to fetch
/// (heavy case 26 at 20 GB), so the token's row is redeemable this long after
/// it expires, through a URL signed under it only.
pub const XORB_URL_TTL: std::time::Duration = std::time::Duration::from_secs(50 * 60);

/// A CAS token as stored: its SHA-256, never the token, bound to the identity
/// it was issued to, the registry and one `(repository, commit)` pair.
#[derive(Debug, Clone)]
pub struct HfCasToken {
    pub token_hash: String,
    pub registry: String,
    /// The canonical package name: `org/name` or `datasets/org/name`.
    pub repository: String,
    pub commit: String,
    pub identity: crate::entities::Identity,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// How a file pass ended (§5.4.2 I2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HfPassVerdict {
    /// The reconstructed bytes hash to the tree's `lfs.oid`.
    Verified,
    /// They do not: the file's ranges are purged, its final block refused.
    Mismatch,
}

impl HfPassVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Mismatch => "mismatch",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "verified" => Some(Self::Verified),
            "mismatch" => Some(Self::Mismatch),
            _ => None,
        }
    }
}

/// A file pass as stored (`hf_file_passes`): the Xet hash's checkpoint — the
/// bytes folded so far and the fold's state, with its format version — and
/// verdict, then the SHA-256 audit's, which runs once the first is
/// `Verified` (§14 q60).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HfFilePass {
    pub offset: u64,
    pub sha_state: Option<(Vec<u8>, i16)>,
    pub verdict: Option<HfPassVerdict>,
    pub audit_offset: u64,
    pub audit_state: Option<(Vec<u8>, i16)>,
    pub audit_verdict: Option<HfPassVerdict>,
}

impl HfFilePass {
    /// Whether a pass still has work: the Xet hash, or the audit behind it.
    pub fn open(&self) -> bool {
        match self.verdict {
            None => true,
            Some(HfPassVerdict::Verified) => self.audit_verdict.is_none(),
            Some(HfPassVerdict::Mismatch) => false,
        }
    }

    /// Where the console places the pass (§14 q61).
    pub fn integrity(&self) -> HfIntegrityState {
        use HfPassVerdict::{Mismatch, Verified};
        match (self.verdict, self.audit_verdict) {
            (Some(Mismatch), Some(Mismatch)) => HfIntegrityState::Sha256Mismatch,
            (Some(Mismatch), _) => HfIntegrityState::XetHashMismatch,
            (None, _) => HfIntegrityState::Verifying,
            (Some(Verified), None) => HfIntegrityState::Auditing,
            (Some(Verified), Some(_)) => HfIntegrityState::Verified,
        }
    }

    /// The bytes the running stage has hashed (as of its last checkpoint).
    pub fn progress(&self) -> u64 {
        match self.integrity() {
            HfIntegrityState::Verifying => self.offset,
            HfIntegrityState::Auditing => self.audit_offset,
            _ => 0,
        }
    }
}

/// A file pass as the console shows it, ordered so the smallest is the one
/// a commit's badge shows: a failure first, then the least advanced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HfIntegrityState {
    XetHashMismatch,
    Sha256Mismatch,
    Verifying,
    Auditing,
    Verified,
}

impl HfIntegrityState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::XetHashMismatch => "xet_hash_mismatch",
            Self::Sha256Mismatch => "sha256_mismatch",
            Self::Verifying => "verifying",
            Self::Auditing => "auditing",
            Self::Verified => "verified",
        }
    }
}

/// The file a pass was asked for, kept on its row for the console's list
/// (§14 q61); the same Xet file in another commit keeps the latest asker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HfPassOrigin {
    pub repository: String,
    pub commit: String,
    pub path: String,
    pub size: u64,
}

/// One file pass, with the file it was read for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfIntegrityRow {
    pub registry: String,
    pub file_hash: String,
    pub origin: HfPassOrigin,
    pub pass: HfFilePass,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// 64 lowercase hex: every Xet hash this instance keys a storage object or a
/// URL path on.
pub fn is_xet_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl XetReconstruction {
    /// What upstream JSON must hold before anything is built from it: hashes
    /// of 64 hex (they become storage keys), non-empty ranges, no byte range
    /// above [`MAX_XORB_BYTES`], every term's xorb listed with its URLs.
    pub fn validate(&self) -> Result<(), String> {
        for t in &self.terms {
            if !is_xet_hash(&t.hash) {
                return Err(format!("term hash '{}' is not 64 hex", t.hash));
            }
            if t.range.start >= t.range.end {
                return Err(format!("term of {} has an empty chunk range", t.hash));
            }
            if !self.xorbs.contains_key(&t.hash) {
                return Err(format!("no fetch entry for xorb {}", t.hash));
            }
        }
        for (hash, fetches) in &self.xorbs {
            if !is_xet_hash(hash) {
                return Err(format!("xorb hash '{hash}' is not 64 hex"));
            }
            for r in fetches.iter().flat_map(|f| &f.ranges) {
                if r.chunks.start >= r.chunks.end || r.bytes.start > r.bytes.end {
                    return Err(format!("xorb {hash} has an empty range"));
                }
                if r.bytes.length() > MAX_XORB_BYTES {
                    return Err(format!(
                        "xorb {hash} range of {} bytes is above {MAX_XORB_BYTES}",
                        r.bytes.length()
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &str = include_str!(
        "../../services/protocols/huggingface/testdata/tiny-random-gpt2.model.safetensors.reconstruction.json"
    );

    #[test]
    fn the_real_document_parses_and_validates() {
        let r: XetReconstruction = serde_json::from_str(REAL).unwrap();
        r.validate().unwrap();
        assert_eq!(r.terms.len(), 1);
        let d = &r.xorbs[&r.terms[0].hash][0].ranges[0];
        assert_eq!(d.chunks, r.terms[0].range);
        assert_eq!(d.bytes.length(), 417_284);
        assert_eq!(d.bytes.header(), "bytes=486722-904005");
    }

    #[test]
    fn hostile_documents_are_refused() {
        let base: XetReconstruction = serde_json::from_str(REAL).unwrap();
        let hash = base.terms[0].hash.clone();
        let mut r = base.clone();
        r.terms[0].hash = "../../etc".into();
        assert!(r.validate().unwrap_err().contains("64 hex"));
        let mut r = base.clone();
        r.xorbs.clear();
        assert!(r.validate().unwrap_err().contains("no fetch entry"));
        let mut r = base.clone();
        r.xorbs.get_mut(&hash).unwrap()[0].ranges[0].bytes.end = MAX_XORB_BYTES * 2;
        assert!(r.validate().unwrap_err().contains("above"));
        let mut r = base;
        r.terms[0].range.end = r.terms[0].range.start;
        assert!(r.validate().unwrap_err().contains("empty"));
    }
}
