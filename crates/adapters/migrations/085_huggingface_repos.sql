-- RFC 0058 §5.6, §6.3: the hosted side of a `huggingface` registry
-- (crates/adapters/src/db/huggingface_hosted.rs). Only hashes are kept: a
-- commit row is everything its git object is rebuilt from, a tree row is one
-- entry of one directory, content-addressed and shared across the
-- repositories of a registry, so a commit writes only the trees on the paths
-- it changes (§14 q45). Every expiry is compared with NOW().
-- The reverse is
--   DROP TABLE IF EXISTS hf_publishers, hf_upload_tokens, hf_repo_objects,
--     hf_refs, hf_trees, hf_commits, hf_repositories;
CREATE TABLE IF NOT EXISTS hf_repositories (
    registry    TEXT NOT NULL,
    repository  TEXT NOT NULL,           -- the package name: org/name, datasets/org/name
    repo_type   TEXT NOT NULL,           -- model | dataset
    private     BOOLEAN NOT NULL DEFAULT FALSE,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (registry, repository)
);

CREATE TABLE IF NOT EXISTS hf_commits (
    registry         TEXT NOT NULL,
    repository       TEXT NOT NULL,
    commit_sha       TEXT NOT NULL,
    parent_sha       TEXT,
    tree_sha         TEXT NOT NULL,
    pseudonym        TEXT NOT NULL,      -- author and committer, <pseudonym>@<registry>
    committed_at     BIGINT NOT NULL,    -- seconds, +0000
    message          BYTEA NOT NULL,     -- the exact bytes the id hashes
    idempotency_key  TEXT NOT NULL,      -- (parent, header, operations), §14 q34
    created_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (registry, repository, commit_sha),
    UNIQUE (registry, repository, idempotency_key),
    FOREIGN KEY (registry, repository) REFERENCES hf_repositories (registry, repository)
        ON DELETE CASCADE
);

-- One row per entry; a subtree has no sha256 or size. A tree with no row is
-- either the empty tree or missing: readers check a tree against its id.
CREATE TABLE IF NOT EXISTS hf_trees (
    registry  TEXT NOT NULL,
    tree_sha  TEXT NOT NULL,
    name      TEXT NOT NULL,
    mode      TEXT NOT NULL,             -- 100644 | 40000
    oid       TEXT NOT NULL,             -- blob (LFS: pointer blob) or tree sha1
    sha256    TEXT,
    size      BIGINT,
    lfs       BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (registry, tree_sha, name)
);

-- A name is a branch or a tag, never both. Tags are insert-only: no
-- statement of the store updates a tag row.
CREATE TABLE IF NOT EXISTS hf_refs (
    registry    TEXT NOT NULL,
    repository  TEXT NOT NULL,
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL CHECK (kind IN ('branch', 'tag')),
    commit_sha  TEXT NOT NULL,
    PRIMARY KEY (registry, repository, name),
    FOREIGN KEY (registry, repository, commit_sha)
        REFERENCES hf_commits (registry, repository, commit_sha) ON DELETE CASCADE
);

-- Content a commit of the repository references, by SHA-256: `batch`'s
-- "already held in a repository the caller reads" (§14 q22) and the
-- unreferenced sweep (§5.6 P3) read it. Never removed by a later commit,
-- since history keeps the file.
CREATE TABLE IF NOT EXISTS hf_repo_objects (
    registry    TEXT NOT NULL,
    repository  TEXT NOT NULL,
    sha256      TEXT NOT NULL,
    size        BIGINT NOT NULL,
    PRIMARY KEY (registry, repository, sha256),
    FOREIGN KEY (registry, repository) REFERENCES hf_repositories (registry, repository)
        ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS hf_repo_objects_sha_idx ON hf_repo_objects (registry, sha256);

-- One row per object a batch lets upload (§5.6 P1, P2). Open: not completed,
-- a part within 6 h, issued within 24 h (§14 q39). One lease covers a part
-- or the completion, one at a time (§14 q56). A completed row stays until a
-- commit references its oid or the sweep drops it.
CREATE TABLE IF NOT EXISTS hf_upload_tokens (
    token_hash          TEXT PRIMARY KEY,   -- SHA-256 of the token, hex
    registry            TEXT NOT NULL,
    repository          TEXT NOT NULL,
    oid                 TEXT NOT NULL,
    size                BIGINT NOT NULL,
    publisher           TEXT NOT NULL,
    staging_key         TEXT NOT NULL,
    next_part           INTEGER NOT NULL DEFAULT 1,
    hash_state          BYTEA,
    hash_state_version  SMALLINT,
    lease_holder        TEXT,
    lease_expires_at    TIMESTAMPTZ,
    completed_at        TIMESTAMPTZ,
    last_part_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    issued_at           TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    reserved_bytes      BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS hf_upload_tokens_publisher_idx
    ON hf_upload_tokens (publisher) WHERE completed_at IS NULL;
CREATE INDEX IF NOT EXISTS hf_upload_tokens_oid_idx ON hf_upload_tokens (registry, oid);

-- The author line's pseudonym per principal (§9, §14 q26): an RFC 0036
-- erasure deletes the row, and the pseudonym then names no one.
CREATE TABLE IF NOT EXISTS hf_publishers (
    principal   TEXT PRIMARY KEY,
    pseudonym   TEXT NOT NULL UNIQUE,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
