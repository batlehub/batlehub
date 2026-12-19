-- RFC 0058 §5.7, RFC 0016: a hosted Hugging Face repository deleted here
-- keeps its name spent. The repository's own rows go (hf_repositories and,
-- by cascade, its commits, refs and object rows); this row is what is left,
-- read where the repository row was: a hybrid registry's routing never sends
-- the name to the Hub, and creation refuses it. The RFC 0016 tombstone in
-- local_packages records the deletion for the audit and ownership views.
-- The reverse is
--   DROP TABLE IF EXISTS hf_deleted_repositories;
CREATE TABLE IF NOT EXISTS hf_deleted_repositories (
    registry    TEXT NOT NULL,
    repository  TEXT NOT NULL,
    deleted_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (registry, repository)
);
