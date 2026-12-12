-- What the package listing shows of a version's traffic, kept as it is
-- written: the download count, the last access and who made the last allowed
-- one. The listing used to read them from access_events with three lookups per
-- row, one of them walking up to 10 000 index entries (a culprit-sql finding
-- of the soak). Statement-level triggers on access_events keep the row in
-- step with every writer: the batched and the single insert, the retention
-- purge, and the audit trail's deletions and pseudonymisation.
-- The reverse is
--   DROP TRIGGER IF EXISTS access_stats_ins ON access_events;
--   DROP TRIGGER IF EXISTS access_stats_del ON access_events;
--   DROP TRIGGER IF EXISTS access_stats_upd ON access_events;
--   DROP TRIGGER IF EXISTS access_stats_trunc ON access_events;
--   DROP FUNCTION IF EXISTS batlehub_access_stats_ins(), batlehub_access_stats_del(),
--       batlehub_access_stats_upd(), batlehub_access_stats_trunc(),
--       batlehub_access_stats_refresh(TEXT[], TEXT[], TEXT[], BIGINT[]);
--   DROP TABLE IF EXISTS package_access_stats;
CREATE TABLE IF NOT EXISTS package_access_stats (
    registry          TEXT NOT NULL,
    package_name      TEXT NOT NULL,
    package_version   TEXT NOT NULL,
    access_count      BIGINT NOT NULL DEFAULT 0,
    last_accessed     TIMESTAMPTZ,
    last_allowed_at   TIMESTAMPTZ,
    last_accessed_by  TEXT,
    PRIMARY KEY (registry, package_name, package_version)
);

INSERT INTO package_access_stats
    (registry, package_name, package_version, access_count, last_accessed,
     last_allowed_at, last_accessed_by)
SELECT a.registry, a.package_name, a.package_version, a.n, a.last_at,
       la.created_at, la.user_id
FROM (
    SELECT registry, package_name, package_version, count(*) AS n, max(created_at) AS last_at
    FROM access_events
    WHERE registry IS NOT NULL AND package_name IS NOT NULL AND package_version IS NOT NULL
    GROUP BY registry, package_name, package_version
) a
LEFT JOIN (
    SELECT DISTINCT ON (registry, package_name, package_version)
           registry, package_name, package_version, created_at, user_id
    FROM access_events
    WHERE outcome = 'allowed'
      AND registry IS NOT NULL AND package_name IS NOT NULL AND package_version IS NOT NULL
    ORDER BY registry, package_name, package_version, created_at DESC
) la ON la.registry = a.registry AND la.package_name = a.package_name
    AND la.package_version = a.package_version
ON CONFLICT DO NOTHING;

-- Rows are upserted in key order, as every other writer locks them, so two
-- statements touching the same versions cannot deadlock.
CREATE OR REPLACE FUNCTION batlehub_access_stats_ins() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO package_access_stats AS s
        (registry, package_name, package_version, access_count, last_accessed,
         last_allowed_at, last_accessed_by)
    SELECT a.registry, a.package_name, a.package_version, a.n, a.last_at,
           la.created_at, la.user_id
    FROM (
        SELECT registry, package_name, package_version, count(*) AS n, max(created_at) AS last_at
        FROM new_rows
        WHERE registry IS NOT NULL AND package_name IS NOT NULL AND package_version IS NOT NULL
        GROUP BY registry, package_name, package_version
    ) a
    LEFT JOIN (
        SELECT DISTINCT ON (registry, package_name, package_version)
               registry, package_name, package_version, created_at, user_id
        FROM new_rows
        WHERE outcome = 'allowed'
        ORDER BY registry, package_name, package_version, created_at DESC
    ) la ON la.registry = a.registry AND la.package_name = a.package_name
        AND la.package_version = a.package_version
    ORDER BY a.registry, a.package_name, a.package_version
    ON CONFLICT (registry, package_name, package_version) DO UPDATE SET
        access_count = s.access_count + EXCLUDED.access_count,
        last_accessed = GREATEST(s.last_accessed, EXCLUDED.last_accessed),
        last_accessed_by = CASE
            WHEN EXCLUDED.last_allowed_at IS NOT NULL
             AND (s.last_allowed_at IS NULL OR EXCLUDED.last_allowed_at >= s.last_allowed_at)
            THEN EXCLUDED.last_accessed_by
            ELSE s.last_accessed_by END,
        last_allowed_at = GREATEST(s.last_allowed_at, EXCLUDED.last_allowed_at);
    RETURN NULL;
END
$$;

-- The versions a statement removed or rewrote: recount what went, and read
-- the last access again from what is left (one index entry each).
CREATE OR REPLACE FUNCTION batlehub_access_stats_refresh(
    regs TEXT[], names TEXT[], vers TEXT[], removed BIGINT[]
) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM package_access_stats s
    JOIN unnest(regs, names, vers) AS t(registry, package_name, package_version)
      ON t.registry = s.registry AND t.package_name = s.package_name
     AND t.package_version = s.package_version
    ORDER BY s.registry, s.package_name, s.package_version
    FOR UPDATE OF s;

    UPDATE package_access_stats s SET
        access_count = GREATEST(s.access_count - t.n, 0),
        last_accessed = (
            SELECT max(ae.created_at) FROM access_events ae
            WHERE ae.registry = s.registry AND ae.package_name = s.package_name
              AND ae.package_version = s.package_version),
        (last_allowed_at, last_accessed_by) = (
            SELECT ae.created_at, ae.user_id FROM access_events ae
            WHERE ae.registry = s.registry AND ae.package_name = s.package_name
              AND ae.package_version = s.package_version AND ae.outcome = 'allowed'
            ORDER BY ae.created_at DESC LIMIT 1)
    FROM unnest(regs, names, vers, removed) AS t(registry, package_name, package_version, n)
    WHERE t.registry = s.registry AND t.package_name = s.package_name
      AND t.package_version = s.package_version;
END
$$;

CREATE OR REPLACE FUNCTION batlehub_access_stats_del() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM batlehub_access_stats_refresh(
        array_agg(registry), array_agg(package_name), array_agg(package_version), array_agg(n))
    FROM (
        SELECT registry, package_name, package_version, count(*) AS n
        FROM old_rows
        WHERE registry IS NOT NULL AND package_name IS NOT NULL AND package_version IS NOT NULL
        GROUP BY registry, package_name, package_version
    ) d;
    RETURN NULL;
END
$$;

CREATE OR REPLACE FUNCTION batlehub_access_stats_upd() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM batlehub_access_stats_refresh(
        array_agg(registry), array_agg(package_name), array_agg(package_version),
        array_agg(0::BIGINT))
    FROM (
        SELECT DISTINCT registry, package_name, package_version
        FROM new_rows
        WHERE registry IS NOT NULL AND package_name IS NOT NULL AND package_version IS NOT NULL
    ) d;
    RETURN NULL;
END
$$;

CREATE OR REPLACE FUNCTION batlehub_access_stats_trunc() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    TRUNCATE package_access_stats;
    RETURN NULL;
END
$$;

DROP TRIGGER IF EXISTS access_stats_ins ON access_events;
CREATE TRIGGER access_stats_ins AFTER INSERT ON access_events
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION batlehub_access_stats_ins();
DROP TRIGGER IF EXISTS access_stats_del ON access_events;
CREATE TRIGGER access_stats_del AFTER DELETE ON access_events
    REFERENCING OLD TABLE AS old_rows
    FOR EACH STATEMENT EXECUTE FUNCTION batlehub_access_stats_del();
DROP TRIGGER IF EXISTS access_stats_upd ON access_events;
CREATE TRIGGER access_stats_upd AFTER UPDATE ON access_events
    REFERENCING NEW TABLE AS new_rows
    FOR EACH STATEMENT EXECUTE FUNCTION batlehub_access_stats_upd();
DROP TRIGGER IF EXISTS access_stats_trunc ON access_events;
CREATE TRIGGER access_stats_trunc AFTER TRUNCATE ON access_events
    FOR EACH STATEMENT EXECUTE FUNCTION batlehub_access_stats_trunc();
