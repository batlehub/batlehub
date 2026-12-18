-- RFC 0058 §14 q63: the file pass keeps the Xet hash of every chunk it
-- verifies, keyed by (registry, xorb, chunk index), and a xorb range staged
-- later (after an eviction, a purge, or under another block's byte range) is
-- checked chunk by chunk against them before it is stored.
--
-- One row per term of a file: `hashes` is the 32-byte hashes of chunks
-- `first_chunk..` of `xorb`, concatenated, as `file_hash`'s pass computed
-- them. Eviction never deletes a row; a failed pass deletes its own.
--
-- Every file verified before this migration has no hashes, so its Xet verdict
-- is reopened: its next read runs the pass again and holds its last term.
-- The reverse is
--   DROP TABLE IF EXISTS hf_xet_chunk_hashes;
CREATE TABLE IF NOT EXISTS hf_xet_chunk_hashes (
    registry     TEXT NOT NULL,
    xorb         TEXT NOT NULL,
    first_chunk  BIGINT NOT NULL,
    file_hash    TEXT NOT NULL,
    hashes       BYTEA NOT NULL,
    PRIMARY KEY (registry, xorb, first_chunk, file_hash)
);

CREATE INDEX IF NOT EXISTS hf_xet_chunk_hashes_file
    ON hf_xet_chunk_hashes (registry, file_hash);

UPDATE hf_file_passes
   SET verdict = NULL, "offset" = 0, sha_state = NULL, state_version = NULL,
       holder = NULL, lease_until = NULL
 WHERE verdict = 'verified';
