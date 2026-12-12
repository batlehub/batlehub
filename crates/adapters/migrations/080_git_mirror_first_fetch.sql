-- RFC 0056 §6.3, §14 q24: at most 20 repositories a registry has never
-- mirrored are fetched per hour. A head row is claimed before a first fetch
-- (crates/adapters/src/git/head.rs `claim_first_fetch`); this is when, so the
-- quota is a count over the rows of the last hour, shared by every replica.
-- A remembered failure keeps its row and so counts once. Rows that predate
-- this migration count from the migration, which only delays new mirrors.
-- The reverse is
--   DROP INDEX IF EXISTS git_mirror_heads_first_attempt_idx;
--   ALTER TABLE git_mirror_heads DROP COLUMN IF EXISTS first_attempt;
ALTER TABLE git_mirror_heads
    ADD COLUMN IF NOT EXISTS first_attempt TIMESTAMPTZ NOT NULL DEFAULT NOW();

CREATE INDEX IF NOT EXISTS git_mirror_heads_first_attempt_idx
    ON git_mirror_heads (registry, first_attempt);
