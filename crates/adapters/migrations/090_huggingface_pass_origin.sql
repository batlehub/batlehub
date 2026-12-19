-- RFC 0058 §4.5, §14 q61: the console lists the file passes, so a pass
-- keeps the file it was asked for: the repository, commit, path and size of
-- the latest read that took its lease. A Xet file shared by two commits
-- keeps one row; the commit's own badge reads it through hf_tree_entries.
-- NULL on a row older than this migration until its next read.
-- The reverse is
--   ALTER TABLE hf_file_passes DROP COLUMN repository, DROP COLUMN commit_sha,
--     DROP COLUMN path, DROP COLUMN size;
ALTER TABLE hf_file_passes
    ADD COLUMN IF NOT EXISTS repository  TEXT,
    ADD COLUMN IF NOT EXISTS commit_sha  TEXT,
    ADD COLUMN IF NOT EXISTS path        TEXT,
    ADD COLUMN IF NOT EXISTS size        BIGINT;
