-- RFC 0058 §5.4.2, §14 q60: the file pass verifies the Xet hash, and the
-- SHA-256 against `lfs.oid` becomes an audit behind it.
--
-- From here `sha_state` holds the Xet fold's checkpoint (`state_version` 2,
-- `XetFold::to_bytes`); a version-1 SHA-256 state left by an older replica
-- restarts the pass from offset 0. `verdict` is the Xet hash's.
--
-- The audit runs once `verdict` is 'verified', under the same lease columns:
-- `audit_offset` and `audit_state` (sha2's SerializableState of Sha256,
-- format `audit_state_version`) are its checkpoint, `audit_verdict` its end.
-- A SHA-256 mismatch sets both verdicts to 'mismatch'.
--
-- Every verdict recorded before this migration was a SHA-256 verdict, so it
-- is the audit's too.
-- The reverse is
--   ALTER TABLE hf_file_passes DROP COLUMN audit_offset,
--     DROP COLUMN audit_state, DROP COLUMN audit_state_version,
--     DROP COLUMN audit_verdict;
ALTER TABLE hf_file_passes
    ADD COLUMN IF NOT EXISTS audit_offset        BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS audit_state         BYTEA,
    ADD COLUMN IF NOT EXISTS audit_state_version SMALLINT,
    ADD COLUMN IF NOT EXISTS audit_verdict       TEXT;   -- NULL, 'verified' or 'mismatch'

UPDATE hf_file_passes SET audit_verdict = verdict
 WHERE verdict IS NOT NULL AND audit_verdict IS NULL;
