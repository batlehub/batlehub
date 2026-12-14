-- RFC 0058 §5.2, §14 q45, q57: the per-path index of a proxied Hugging Face
-- commit (crates/adapters/src/db/huggingface.rs). One walk per commit,
-- cluster-wide, writes its tree page by page under the lease of its
-- `hf_tree_commits` row; the cursor is persisted with every page so a
-- takeover continues. Until `complete` a missing row is not an absence.
-- A commit past 1 000 000 entries keeps its row with `refused` and no
-- entries; a commit unread for the registry's `idle_days` is evicted whole.
-- Every expiry is compared with NOW() here, never with a replica's clock.
-- The reverse is
--   DROP TABLE IF EXISTS hf_tree_entries; DROP TABLE IF EXISTS hf_tree_commits;
CREATE TABLE IF NOT EXISTS hf_tree_commits (
    registry          TEXT NOT NULL,
    repository        TEXT NOT NULL,
    commit_sha        TEXT NOT NULL,
    complete          BOOLEAN NOT NULL DEFAULT FALSE,
    refused           BOOLEAN NOT NULL DEFAULT FALSE,
    cursor            TEXT,
    lease_holder      TEXT,
    lease_expires_at  TIMESTAMPTZ,
    entry_count       BIGINT NOT NULL DEFAULT 0,
    last_accessed_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (registry, repository, commit_sha)
);
CREATE INDEX IF NOT EXISTS hf_tree_commits_idle_idx
    ON hf_tree_commits (registry, last_accessed_at);

CREATE TABLE IF NOT EXISTS hf_tree_entries (
    registry    TEXT NOT NULL,
    repository  TEXT NOT NULL,
    commit_sha  TEXT NOT NULL,
    path        TEXT NOT NULL,
    size        BIGINT NOT NULL,
    git_oid     TEXT NOT NULL,   -- the git blob SHA-1
    lfs_oid     TEXT,            -- the LFS SHA-256, NULL for a file in git
    xet_hash    TEXT,
    PRIMARY KEY (registry, repository, commit_sha, path)
);
