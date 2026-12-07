-- The storage router's prefix queries (`storage_key LIKE 'prefix%'`,
-- `logical_key LIKE 'prefix%'`) cannot use a TEXT primary key's btree under a
-- non-C collation such as en_US.utf8, so each was a sequential scan: one per
-- registry on the health page, and one per deb/rpm/apk publish.
-- text_pattern_ops compares byte-wise, which is what a LIKE prefix needs.
CREATE INDEX IF NOT EXISTS idx_artifact_storage_key_prefix
    ON artifact_storage (storage_key text_pattern_ops);
CREATE INDEX IF NOT EXISTS idx_dedup_refs_logical_key_prefix
    ON artifact_dedup_refs (logical_key text_pattern_ops);
