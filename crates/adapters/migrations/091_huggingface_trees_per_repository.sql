-- RFC 0058 §16: a hosted tree's rows are its repository's own. A git tree id
-- does not fix its files' SHA-256, size or LFS flag (an LFS file and a
-- regular file holding its pointer text share a blob id, and a SHA-1 can be
-- collided), so rows shared per registry let one repository's commit decide
-- what another serves. Each repository's trees are copied to it, walking
-- every commit's tree down its subtrees; the rows go with the repository.
-- The reverse is the per-registry table of 085, keyed (registry, tree_sha,
-- name), filled with DISTINCT ON (registry, tree_sha, name) from this one.
CREATE TABLE hf_trees_by_repo (
    registry    TEXT NOT NULL,
    repository  TEXT NOT NULL,
    tree_sha    TEXT NOT NULL,
    name        TEXT NOT NULL,
    mode        TEXT NOT NULL,
    oid         TEXT NOT NULL,
    sha256      TEXT,
    size        BIGINT,
    lfs         BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (registry, repository, tree_sha, name),
    FOREIGN KEY (registry, repository) REFERENCES hf_repositories (registry, repository)
        ON DELETE CASCADE
);

INSERT INTO hf_trees_by_repo
WITH RECURSIVE reach (registry, repository, tree_sha) AS (
    SELECT DISTINCT c.registry, c.repository, c.tree_sha FROM hf_commits c
    UNION
    SELECT r.registry, r.repository, t.oid
    FROM reach r
    JOIN hf_trees t ON t.registry = r.registry AND t.tree_sha = r.tree_sha
    WHERE t.mode = '40000'
)
SELECT r.registry, r.repository, t.tree_sha, t.name, t.mode, t.oid, t.sha256, t.size, t.lfs
FROM reach r
JOIN hf_trees t ON t.registry = r.registry AND t.tree_sha = r.tree_sha
ON CONFLICT DO NOTHING;

DROP TABLE hf_trees;
ALTER TABLE hf_trees_by_repo RENAME TO hf_trees;
