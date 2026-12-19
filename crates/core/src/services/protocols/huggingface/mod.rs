//! The Hugging Face Hub kind's protocol services (RFC 0058).

pub mod chunk;
pub mod git;
pub mod tree_build;
pub mod tree_index;
pub mod xet_hash;

/// `rev` as the Hub names it bare: `refs/heads/main` is `main` and
/// `refs/tags/v1.0` is `v1.0`, so a block, a stored resolution and the
/// `tag_moved` check see one ref whichever spelling the client sent.
pub fn canonical_ref(rev: &str) -> &str {
    rev.strip_prefix("refs/heads/")
        .or_else(|| rev.strip_prefix("refs/tags/"))
        .unwrap_or(rev)
}

#[cfg(test)]
mod tests {
    use super::canonical_ref;

    #[test]
    fn canonical_ref_strips_heads_and_tags_only() {
        assert_eq!(canonical_ref("refs/heads/main"), "main");
        assert_eq!(canonical_ref("refs/tags/v1.0"), "v1.0");
        assert_eq!(canonical_ref("main"), "main");
        assert_eq!(
            canonical_ref("refs/convert/parquet"),
            "refs/convert/parquet"
        );
    }
}
