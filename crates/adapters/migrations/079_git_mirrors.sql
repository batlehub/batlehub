-- RFC 0056 §5.4, §14 q11/q12: the mirror's head, its generations and the
-- packs being published (crates/adapters/src/git/head.rs).
--
-- The head is a row, not a storage object: the storage port has no atomic
-- conditional write. It moves by one statement that compares the generation
-- it replaces and requires the writer's `fill_leases` row live in the same
-- statement. Generation numbers come from the sequence, so no two writers
-- ever name the same `refs/{generation}.json`. The project has no down
-- migrations; the reverse is
--   DROP TABLE IF EXISTS git_mirror_publishing, git_mirror_generations, git_mirror_heads;
--   DROP SEQUENCE IF EXISTS git_mirror_generation_seq;
CREATE SEQUENCE IF NOT EXISTS git_mirror_generation_seq;

CREATE TABLE IF NOT EXISTS git_mirror_heads (
    registry      TEXT NOT NULL,
    repo          TEXT NOT NULL,                -- lowercased (q17)
    generation    BIGINT,                       -- NULL: nothing published yet
    fetched_at    TIMESTAMPTZ,
    last_attempt  TIMESTAMPTZ,
    last_error    TEXT,                         -- a fixed text, never an upstream message
    PRIMARY KEY (registry, repo)
);

CREATE TABLE IF NOT EXISTS git_mirror_generations (
    registry       TEXT NOT NULL,
    repo           TEXT NOT NULL,
    generation     BIGINT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    superseded_at  TIMESTAMPTZ,                 -- the sweep's grace runs from here
    PRIMARY KEY (registry, repo, generation)
);
CREATE INDEX IF NOT EXISTS git_mirror_generations_superseded_idx
    ON git_mirror_generations (superseded_at) WHERE superseded_at IS NOT NULL;

-- Keyed by key and fill id: a holder that took over a dead lease and uploads
-- the same `pack-{checksum}` keeps it alive (q12).
CREATE TABLE IF NOT EXISTS git_mirror_publishing (
    storage_key  TEXT NOT NULL,
    fill_id      UUID NOT NULL,
    lease_key    TEXT NOT NULL,
    started_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (storage_key, fill_id)
);
CREATE INDEX IF NOT EXISTS git_mirror_publishing_lease_idx
    ON git_mirror_publishing (lease_key, fill_id);
