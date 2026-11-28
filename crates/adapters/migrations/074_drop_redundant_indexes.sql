-- Eight indexes whose keys are the leading columns of a unique index on the
-- same table (one of them, idx_user_tokens_hash, is the UNIQUE index's exact
-- twin). Every seek they serve, the unique index serves too, so they only cost
-- a second index write on every insert and update. Found by a culprit-sql scan
-- of a heavy-suite database (2026-11-28) and checked against pg_indexes: all
-- btree, none partial, same column order.
--
-- A plain DROP inside the migration transaction (CONCURRENTLY cannot run in
-- one): dropping is a catalog change and a file unlink, not a rebuild, so the
-- exclusive lock is held for milliseconds whatever the table size.
DROP INDEX IF EXISTS idx_user_tokens_hash;                -- = user_tokens_token_hash_key
DROP INDEX IF EXISTS idx_local_packages_registry_name;    -- ⊂ uq_local_package
DROP INDEX IF EXISTS idx_package_owners_lookup;           -- ⊂ uq_package_owner
DROP INDEX IF EXISTS idx_beta_channel_registry;           -- ⊂ uq_beta_channel_member
DROP INDEX IF EXISTS idx_team_namespaces_registry;        -- ⊂ uq_team_namespace
DROP INDEX IF EXISTS idx_artifact_sboms_key;              -- ⊂ uq_sbom
DROP INDEX IF EXISTS idx_artifact_vulns_key;              -- ⊂ uq_artifact_vuln
DROP INDEX IF EXISTS idx_provider_signing_keys_lookup;    -- ⊂ uq_signing_key
