-- RFC 0015-bis phase 2: organisations — a namespace with owners, members and a page.
--
-- One transaction (the migrator wraps each file): either the tables and the data
-- move both land, or neither does and the old claims keep working.
-- `team_namespaces` stays, untouched and no longer read, until the next minor.

CREATE TABLE organisations (
    slug               TEXT PRIMARY KEY CHECK (slug ~ '^[a-z0-9][a-z0-9-]{0,38}$'),
    name               TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 100),
    description        TEXT NOT NULL DEFAULT '' CHECK (char_length(description) <= 1000),
    default_visibility TEXT CHECK (default_visibility IN ('public', 'internal', 'team', 'private')),
    created_by         TEXT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- born from a team-namespace claim: an admin may rename it once while it has no owner
    migrated           BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE TABLE org_members (
    org_slug  TEXT NOT NULL REFERENCES organisations (slug) ON UPDATE CASCADE ON DELETE CASCADE,
    -- `user:<provider>:<id>` or `group:<provider>:<name>` (`group::<name>` for a
    -- group string that carries no provider), as RFC 0015's subject spelling.
    subject   TEXT NOT NULL CHECK (subject LIKE 'user:%' OR subject LIKE 'group:%'),
    role      TEXT NOT NULL CHECK (role IN ('owner', 'maintainer', 'member')),
    -- moved from a claim and not yet confirmed: the role passes the write gate
    -- but grants none of its verbs, as the claim granted none (RFC §15 d. 15)
    verbs_pending BOOLEAN NOT NULL DEFAULT FALSE,
    added_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (org_slug, subject)
);
CREATE INDEX idx_org_members_subject ON org_members (subject);

CREATE TABLE org_namespaces (
    org_slug   TEXT NOT NULL REFERENCES organisations (slug) ON UPDATE CASCADE,
    registry   TEXT NOT NULL,
    prefix     TEXT NOT NULL CHECK (prefix <> ''),
    -- Stored per row, as migration 045 put it on the claim, so no SQL derives it.
    separator  TEXT NOT NULL DEFAULT '/' CHECK (length(separator) = 1),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT uq_org_namespace UNIQUE (registry, prefix)
);
CREATE INDEX idx_org_namespaces_org ON org_namespaces (org_slug);

-- A slug is never reused once deleted or renamed away (the RFC 0016 rule for names).
-- `created_by` is the deleted organisation's creator, so the per-creator cap
-- still counts it; NULL for a slug renamed away (the organisation lives on).
CREATE TABLE org_slug_tombstones (
    slug       TEXT PRIMARY KEY,
    retired_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_by TEXT
);

-- ── data move ────────────────────────────────────────────────────────────────
-- One organisation per distinct space-stripped group id (today's matching rule,
-- so `Platform Team` and `PlatformTeam` stay one). No owner: migration cannot
-- guess who leads a team (RFC §15 decision 15).
--
-- Slugs are collision-free by construction (`slugify`/`slug_with_suffix` in
-- `entities/organisation.rs` are the Rust twin): a base collapses every
-- `[^a-z0-9]` run to one `-`, so it never contains `--`; the empty fallback and
-- the de-duplicating suffix are both `…--<n>`, `n` unique per group. No base can
-- equal a suffixed slug, and no two suffixed slugs share an `n`. A plain `-<dup>`
-- suffix collided with a group literally named `<base>-2` and aborted the move.
CREATE TEMP TABLE _org_groups ON COMMIT DROP AS
WITH g AS (
    SELECT replace(group_id, ' ', '') AS key,
           row_number() OVER (ORDER BY replace(group_id, ' ', '')) AS n,
           min(claimed_by) AS claimed_by
    FROM team_namespaces
    GROUP BY replace(group_id, ' ', '')
), s AS (
    SELECT key, n, claimed_by,
           COALESCE(NULLIF(trim(both '-' from left(trim(both '-' from
               regexp_replace(lower(key), '[^a-z0-9]+', '-', 'g')), 39)), ''), 'org--' || n) AS base
    FROM g
), d AS (
    SELECT key, n, claimed_by, base,
           row_number() OVER (PARTITION BY base ORDER BY n) AS dup
    FROM s
)
SELECT key, claimed_by,
       CASE WHEN dup = 1 THEN base
            ELSE rtrim(left(base, 39 - length(n::text) - 2), '-') || '--' || n END AS slug
FROM d;

-- An all-spaces claim body was stored as an empty group: its organisation is
-- named after its slug, and gets no member, since that claim matched nobody.
INSERT INTO organisations (slug, name, created_by, migrated)
SELECT slug, COALESCE(NULLIF(left(key, 100), ''), slug), claimed_by, TRUE FROM _org_groups;

-- The claim group is a maintainer, spelled exactly as the claim matched it:
-- `provider:name` when it carries a provider, a bare string otherwise. Every raw
-- spelling is a member, so `Platform Team` and `PlatformTeam` both keep access.
-- Verbs pending: it passes the write gate as the claim did, and publishes only
-- where a grant already let it, until an owner or admin confirms the role.
INSERT INTO org_members (org_slug, subject, role, verbs_pending)
SELECT DISTINCT og.slug,
       CASE WHEN tn.group_id LIKE '%:%' THEN 'group:' || tn.group_id
            ELSE 'group::' || tn.group_id END,
       'maintainer', TRUE
FROM team_namespaces tn
JOIN _org_groups og ON og.key = replace(tn.group_id, ' ', '')
WHERE og.key <> '';

INSERT INTO org_namespaces (org_slug, registry, prefix, separator)
SELECT og.slug, tn.registry, tn.prefix, tn.separator
FROM team_namespaces tn
JOIN _org_groups og ON og.key = replace(tn.group_id, ' ', '');
