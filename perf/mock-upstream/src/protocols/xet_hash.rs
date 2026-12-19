//! The Xet file hash, as the Hub names a Xet file (`xetHash`): the mock must
//! serve the real one, because the instance releases a file's last term only
//! once the bytes it reconstructed hash to it (RFC 0058 §5.4.2 I2).
//!
//! xet-core's batch form (`merklehash`, 499541e6), over the whole list of
//! chunk hashes; `batlehub-core`'s `xet_hash` folds the same tree as chunks
//! arrive. Both are checked against the vectors in its `testdata`.

type Hash = [u8; 32];

const DATA_KEY: Hash = [
    102, 151, 245, 119, 91, 149, 80, 222, 49, 53, 203, 172, 165, 151, 24, 28, 157, 228, 33, 16,
    155, 235, 43, 88, 180, 208, 176, 75, 147, 173, 242, 41,
];
const INTERNAL_NODE_KEY: Hash = [
    1, 126, 197, 199, 165, 71, 41, 150, 253, 148, 102, 102, 180, 138, 2, 230, 93, 221, 83, 111, 55,
    199, 109, 210, 248, 99, 82, 230, 74, 83, 113, 63,
];

fn word(h: &Hash, i: usize) -> u64 {
    u64::from_le_bytes(h[i * 8..i * 8 + 8].try_into().expect("8 bytes"))
}

/// Each little-endian word in turn, as xet-core prints a hash.
pub fn to_hex(h: &Hash) -> String {
    (0..4).map(|i| format!("{:016x}", word(h, i))).collect()
}

pub fn chunk_hash(chunk: &[u8]) -> Hash {
    *blake3::keyed_hash(&DATA_KEY, chunk).as_bytes()
}

/// xet-core's `next_merge_cut`: groups of 2 to 9, cut after a node at index
/// 2 or more whose last word is a multiple of 4.
fn cut(nodes: &[(Hash, u64)]) -> usize {
    if nodes.len() <= 2 {
        return nodes.len();
    }
    let end = nodes.len().min(9);
    (2..end)
        .find(|&i| word(&nodes[i].0, 3).is_multiple_of(4))
        .map_or(end, |i| i + 1)
}

fn merge(group: &[(Hash, u64)]) -> (Hash, u64) {
    let text: String = group
        .iter()
        .map(|(h, s)| format!("{} : {s}\n", to_hex(h)))
        .collect();
    let size = group.iter().map(|(_, s)| s).sum();
    (
        *blake3::keyed_hash(&INTERNAL_NODE_KEY, text.as_bytes()).as_bytes(),
        size,
    )
}

/// The file hash of the chunks `(hash, length)`, the root keyed with `salt`.
pub fn file_hash_with_salt(mut nodes: Vec<(Hash, u64)>, salt: &Hash) -> Hash {
    if nodes.is_empty() {
        return [0; 32];
    }
    while nodes.len() > 1 {
        let mut next = Vec::with_capacity(nodes.len() / 2 + 1);
        let mut rest = nodes.as_slice();
        while !rest.is_empty() {
            let (group, after) = rest.split_at(cut(rest));
            next.push(merge(group));
            rest = after;
        }
        nodes = next;
    }
    *blake3::keyed_hash(salt, &nodes[0].0).as_bytes()
}

/// The `xetHash` of the chunks `(hash, length)`.
pub fn file_hash(nodes: Vec<(Hash, u64)>) -> String {
    to_hex(&file_hash_with_salt(nodes, &[0; 32]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_hex(s: &str) -> Hash {
        let mut h = [0; 32];
        for i in 0..4 {
            let w = u64::from_str_radix(&s[i * 16..i * 16 + 16], 16).expect("hex");
            h[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        h
    }

    /// xet-core's own vectors, the file `batlehub-core` checks its fold by.
    #[test]
    fn the_hash_matches_xet_cores_reference_vectors() {
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../crates/core/src/services/protocols/huggingface/testdata/xet_hash_reference.json"
        ))
        .expect("the reference vectors");
        let doc: serde_json::Value = serde_json::from_str(&raw).expect("json");
        let cases = doc["cases"].as_array().expect("cases");
        assert!(!cases.is_empty());
        for case in cases {
            let nodes: Vec<(Hash, u64)> = case["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .map(|n| {
                    (
                        from_hex(n[0].as_str().expect("hex")),
                        n[1].as_u64().expect("size"),
                    )
                })
                .collect();
            for pair in case["salted"].as_array().expect("salted") {
                let salt = from_hex(pair[0].as_str().expect("salt"));
                let want = pair[1].as_str().expect("file");
                assert_eq!(to_hex(&file_hash_with_salt(nodes.clone(), &salt)), want);
            }
        }
    }
}
