//! The Xet file hash (RFC 0058 §5.4.2 I2): the name the Hub gives a Xet file
//! (`X-Xet-Hash`, the reconstruction id), computed from the file's chunks.
//!
//! A port of xet-core's `merklehash` (499541e6): each chunk is hashed with
//! keyed BLAKE3, the chunk hashes are folded into a Merkle tree whose groups
//! are cut by content, and the root is keyed once more with a zero salt.
//! [`XetFold`] folds as the chunks arrive, holding at most one unfinished
//! group per level, so a file of any size costs O(log n) memory.

/// A hash as xet-core lays it out: 32 bytes, read as four little-endian
/// `u64` words wherever it is printed or tested.
pub type XetHash = [u8; 32];

const DATA_KEY: [u8; 32] = [
    102, 151, 245, 119, 91, 149, 80, 222, 49, 53, 203, 172, 165, 151, 24, 28, 157, 228, 33, 16,
    155, 235, 43, 88, 180, 208, 176, 75, 147, 173, 242, 41,
];

const INTERNAL_NODE_KEY: [u8; 32] = [
    1, 126, 197, 199, 165, 71, 41, 150, 253, 148, 102, 102, 180, 138, 2, 230, 93, 221, 83, 111, 55,
    199, 109, 210, 248, 99, 82, 230, 74, 83, 113, 63,
];

/// Mean branching factor; a node whose last word is a multiple of it ends
/// its group.
const BRANCHING: u64 = 4;
const MIN_GROUP: usize = 2;
const MAX_GROUP: usize = 2 * BRANCHING as usize + 1;

/// The hash of one decompressed chunk.
pub fn chunk_hash(chunk: &[u8]) -> XetHash {
    *blake3::keyed_hash(&DATA_KEY, chunk).as_bytes()
}

fn word(h: &XetHash, i: usize) -> u64 {
    let mut w = [0; 8];
    w.copy_from_slice(&h[i * 8..i * 8 + 8]);
    u64::from_le_bytes(w)
}

/// The hash as xet-core prints it: each word in turn, most significant
/// nibble first. Not the byte order, which is why a plain hex encode differs.
pub fn to_hex(h: &XetHash) -> String {
    (0..4).map(|i| format!("{:016x}", word(h, i))).collect()
}

/// [`to_hex`]'s inverse; `None` for anything but 64 hex digits.
pub fn from_hex(s: &str) -> Option<XetHash> {
    if s.len() != 64 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut h = Vec::with_capacity(32);
    for i in 0..4 {
        let w = u64::from_str_radix(s.get(i * 16..i * 16 + 16)?, 16).ok()?;
        h.extend_from_slice(&w.to_le_bytes());
    }
    h.try_into().ok()
}

fn ends_group(h: &XetHash) -> bool {
    word(h, 3).is_multiple_of(BRANCHING)
}

/// xet-core's `next_merge_cut`, for the tail of a level once nothing more
/// will arrive on it.
fn tail_cut(nodes: &[(XetHash, u64)]) -> usize {
    if nodes.len() <= MIN_GROUP {
        return nodes.len();
    }
    let end = MAX_GROUP.min(nodes.len());
    (MIN_GROUP..end)
        .find(|&i| nodes.get(i).is_some_and(|n| ends_group(&n.0)))
        .map_or(end, |i| i + 1)
}

fn merge(group: &[(XetHash, u64)]) -> (XetHash, u64) {
    let mut text = String::with_capacity(group.len() * 88);
    let mut size = 0u64;
    for (h, s) in group {
        text.push_str(&to_hex(h));
        text.push_str(" : ");
        text.push_str(&s.to_string());
        text.push('\n');
        size = size.wrapping_add(*s);
    }
    (
        *blake3::keyed_hash(&INTERNAL_NODE_KEY, text.as_bytes()).as_bytes(),
        size,
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Level {
    pending: Vec<(XetHash, u64)>,
    seen: u64,
}

/// The Merkle fold of a file's chunk hashes, fed in file order.
///
/// A group is cut as soon as it is decided: at a node at index 2 or more
/// that ends a group, or at nine nodes. Neither depends on what comes after,
/// so cutting early gives the tree xet-core builds from the whole list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XetFold {
    levels: Vec<Level>,
}

impl XetFold {
    pub fn push(&mut self, hash: XetHash, size: u64) {
        self.push_at(0, (hash, size));
    }

    fn push_at(&mut self, at: usize, node: (XetHash, u64)) {
        if self.levels.len() <= at {
            self.levels.resize_with(at + 1, Level::default);
        }
        let Some(level) = self.levels.get_mut(at) else {
            return;
        };
        level.pending.push(node);
        level.seen += 1;
        let n = level.pending.len();
        let decided = n == MAX_GROUP
            || (n > MIN_GROUP && level.pending.last().is_some_and(|l| ends_group(&l.0)));
        if decided {
            let group = std::mem::take(&mut level.pending);
            self.push_at(at + 1, merge(&group));
        }
    }

    /// The fold's state, for a checkpoint: per level its node count, then
    /// its unfinished group, each node 32 hash bytes and an 8-byte size.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for level in &self.levels {
            out.extend_from_slice(&level.seen.to_le_bytes());
            out.push(level.pending.len() as u8);
            for (h, size) in &level.pending {
                out.extend_from_slice(h);
                out.extend_from_slice(&size.to_le_bytes());
            }
        }
        out
    }

    /// [`Self::to_bytes`]'s inverse; `None` for bytes it did not write.
    pub fn from_bytes(mut bytes: &[u8]) -> Option<Self> {
        fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
            let (head, rest) = bytes.split_first_chunk::<N>()?;
            *bytes = rest;
            Some(*head)
        }
        let mut levels = Vec::new();
        while !bytes.is_empty() {
            let seen = u64::from_le_bytes(take(&mut bytes)?);
            let [n] = take::<1>(&mut bytes)?;
            if usize::from(n) >= MAX_GROUP || u64::from(n) > seen {
                return None;
            }
            let mut pending = Vec::with_capacity(usize::from(n));
            for _ in 0..n {
                let h = take::<32>(&mut bytes)?;
                pending.push((h, u64::from_le_bytes(take(&mut bytes)?)));
            }
            levels.push(Level { pending, seen });
        }
        Some(Self { levels })
    }

    /// The Merkle root, xet-core's `xorb_hash` when the chunks are a xorb's;
    /// all zeros for no chunk.
    pub fn root(mut self) -> XetHash {
        let mut at = 0;
        let mut levels = self.levels.len();
        while let Some(level) = self.levels.get_mut(at) {
            let top = at + 1 == levels;
            if top && level.seen == 1 {
                return level.pending.first().map_or([0; 32], |n| n.0);
            }
            let tail = std::mem::take(&mut level.pending);
            let mut rest = tail.as_slice();
            while !rest.is_empty() {
                let (group, after) = rest.split_at(tail_cut(rest));
                self.push_at(at + 1, merge(group));
                rest = after;
            }
            levels = self.levels.len();
            at += 1;
        }
        [0; 32]
    }

    /// The file hash: the root keyed with `salt`; all zeros for an empty file.
    pub fn file_hash_with_salt(self, salt: &[u8; 32]) -> XetHash {
        if self.levels.is_empty() {
            return [0; 32];
        }
        *blake3::keyed_hash(salt, &self.root()).as_bytes()
    }

    /// The hash the Hub names a Xet file by.
    pub fn file_hash(self) -> XetHash {
        self.file_hash_with_salt(&[0; 32])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::protocols::huggingface::chunk::RangeChecker;
    use sha2::{Digest, Sha256};

    #[derive(serde::Deserialize)]
    struct Reference {
        cases: Vec<Case>,
    }

    #[derive(serde::Deserialize)]
    struct Case {
        nodes: Vec<(String, u64)>,
        xorb: String,
        salted: Vec<(String, String)>,
    }

    fn hex(s: &str) -> XetHash {
        from_hex(s).expect("reference hex")
    }

    fn fold(nodes: &[(String, u64)]) -> XetFold {
        let mut f = XetFold::default();
        for (h, s) in nodes {
            f.push(hex(h), *s);
        }
        f
    }

    /// xet-core's own reference table: every tree shape it pins, from no
    /// chunk to a hundred, including the runs with no natural cut.
    #[test]
    fn the_fold_matches_xet_cores_reference_hashes() {
        let r: Reference = serde_json::from_str(include_str!("testdata/xet_hash_reference.json"))
            .expect("reference");
        assert_eq!(r.cases.len(), 18);
        for (i, c) in r.cases.iter().enumerate() {
            assert_eq!(to_hex(&fold(&c.nodes).root()), c.xorb, "case {i} root");
            assert_eq!(c.salted.len(), 3);
            for (salt, want) in &c.salted {
                let got = fold(&c.nodes).file_hash_with_salt(&hex(salt));
                assert_eq!(to_hex(&got), *want, "case {i} salt {salt}");
            }
        }
    }

    #[test]
    fn a_fold_resumed_from_its_bytes_ends_the_same() {
        let r: Reference = serde_json::from_str(include_str!("testdata/xet_hash_reference.json"))
            .expect("reference");
        let c = r
            .cases
            .iter()
            .max_by_key(|c| c.nodes.len())
            .expect("a case");
        let (head, tail) = c.nodes.split_at(37);
        let mut f = XetFold::from_bytes(&fold(head).to_bytes()).expect("round trip");
        for (h, s) in tail {
            f.push(hex(h), *s);
        }
        assert_eq!(to_hex(&f.root()), c.xorb);
        assert_eq!(XetFold::from_bytes(&[]), Some(XetFold::default()));
        assert!(XetFold::from_bytes(&[1, 0, 0, 0, 0, 0, 0, 0, 9]).is_none());
        assert!(XetFold::from_bytes(&[1, 0, 0]).is_none());
    }

    #[test]
    fn hex_reads_words_not_bytes() {
        // xet-core's test_hash_from_be_bytes: the hex is the words', little-endian in memory.
        let s = "d6834b04843aaf16f29903e2428a99be635099f9ea5056cc4e95e7ec8a41509f";
        let h = hex(s);
        assert_eq!(h[0], 22);
        assert_eq!(h[7], 214);
        assert_eq!(to_hex(&h), s);
        assert!(from_hex(&s[1..]).is_none());
        assert!(from_hex(&"g".repeat(64)).is_none());
    }

    /// The real file: `hf-internal-testing/tiny-random-gpt2`'s
    /// `model.safetensors` is one term, the fixture range; the Hub answers
    /// `X-Xet-Hash: f8accece…` and `X-Linked-Etag: 8111d5af…` for it.
    #[test]
    fn a_real_hub_file_hashes_to_its_xet_hash() {
        let range: &[u8] = include_bytes!("testdata/tiny-random-gpt2.model.safetensors.xorb");
        let mut checker = RangeChecker::default();
        let mut fold = XetFold::default();
        let mut sha = Sha256::new();
        checker
            .feed_each(range, |_, chunk| {
                fold.push(chunk_hash(chunk), chunk.len() as u64);
                sha.update(chunk);
            })
            .expect("range");
        assert_eq!(checker.finish().expect("whole").1, 453_864);
        assert_eq!(
            to_hex(&fold.file_hash()),
            "f8accece953fd366d4ce30597b97acc1ccedc3c785187a5ef6ecb4a8e1755122"
        );
        assert_eq!(
            hex::encode(sha.finalize()),
            "8111d5afb0715dbf5a31396d31432cb56370ba23f6650a035ea0fc8a20b4e500"
        );
    }
}
