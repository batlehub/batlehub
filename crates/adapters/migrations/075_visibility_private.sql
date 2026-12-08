-- RFC 0015-bis phase 1: `local_packages.visibility` still refuses `private`,
-- which the Visibility enum and the `policy` table (043) already carry.
-- NOT VALID then VALIDATE keeps the table writable while existing rows are
-- scanned; the Galaxy `team_namespaces.separator` repair is done at startup
-- because the registry kind is configuration, not a column.
ALTER TABLE local_packages DROP CONSTRAINT IF EXISTS local_packages_visibility_check;
ALTER TABLE local_packages
    ADD CONSTRAINT local_packages_visibility_check
    CHECK (visibility IN ('public', 'internal', 'team', 'private')) NOT VALID;
ALTER TABLE local_packages VALIDATE CONSTRAINT local_packages_visibility_check;
