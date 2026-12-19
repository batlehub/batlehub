-- RFC 0058 §5.4.2, §6.3: the file pass of the Xet read side, and the
-- upstream reconstruction's immutable terms
-- (crates/adapters/src/db/huggingface.rs).
--
-- hf_file_passes: one row per (registry, Xet file hash). The pass walks the
-- file's reconstruction and hashes it with SHA-256; `offset` and `sha_state`
-- (sha2's SerializableState of Sha256, format `state_version`) are its
-- checkpoint, so a restart resumes it; `verdict` is 'verified' or 'mismatch'
-- once it ends; the lease (`holder`, `lease_until`) makes one replica run it.
--
-- hf_xet_terms: the reconstruction of one block of a file as upstream answered
-- it, its signed URLs removed (they expire in an hour; the terms never do), so
-- a cached file is answered with no upstream call. No TTL.
-- The reverse is
--   DROP TABLE IF EXISTS hf_file_passes; DROP TABLE IF EXISTS hf_xet_terms;
CREATE TABLE IF NOT EXISTS hf_file_passes (
    registry       TEXT NOT NULL,
    file_hash      TEXT NOT NULL,
    "offset"       BIGINT NOT NULL DEFAULT 0,
    sha_state      BYTEA,
    state_version  SMALLINT,
    verdict        TEXT,                    -- NULL while running, 'verified' or 'mismatch'
    holder         TEXT,
    lease_until    TIMESTAMPTZ,
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (registry, file_hash)
);

CREATE TABLE IF NOT EXISTS hf_xet_terms (
    registry   TEXT NOT NULL,
    file_hash  TEXT NOT NULL,
    block      TEXT NOT NULL,               -- the asked Range, `S-E`
    terms      TEXT NOT NULL,               -- the reconstruction, JSON, no URL
    PRIMARY KEY (registry, file_hash, block)
);
