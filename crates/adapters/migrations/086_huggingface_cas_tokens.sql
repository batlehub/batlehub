-- RFC 0058 §5.4.2, §6.3: the CAS tokens of the Xet read side
-- (crates/adapters/src/db/huggingface_hosted.rs). A token is 256 random bits
-- handed to the client once; only its SHA-256 is kept, so every replica can
-- check it and a dump holds none. It is bound to the identity it was issued
-- to, the registry, and one (repository, commit) pair, for 15 minutes; expiry
-- is compared with NOW(). Also the tree index's lookup by Xet hash, which
-- every reconstruction makes (§14 q32).
-- The reverse is
--   DROP TABLE IF EXISTS hf_cas_tokens; DROP INDEX IF EXISTS hf_tree_entries_xet_idx;
CREATE TABLE IF NOT EXISTS hf_cas_tokens (
    token_hash   TEXT PRIMARY KEY,       -- SHA-256 of the token, hex
    registry     TEXT NOT NULL,
    repository   TEXT NOT NULL,          -- the package name: org/name, datasets/org/name
    commit_sha   TEXT NOT NULL,
    identity     TEXT NOT NULL,          -- the caller's Identity, JSON
    expires_at   TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS hf_cas_tokens_expiry_idx ON hf_cas_tokens (expires_at);

CREATE INDEX IF NOT EXISTS hf_tree_entries_xet_idx
    ON hf_tree_entries (registry, repository, commit_sha, xet_hash)
    WHERE xet_hash IS NOT NULL;
