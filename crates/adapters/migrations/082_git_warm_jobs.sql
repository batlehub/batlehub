-- RFC 0056 §6.5, §14 q19: the admin warm path's jobs. A job runs in the
-- background on the replica that accepted it; its progress lives here so a
-- poll that lands on another replica, or after a restart, finds it. The
-- items are written whole on every step (a job holds the repos entries of
-- one registry, a few dozen at most). Jobs older than a week are dropped
-- when the next one is written.
-- The reverse is
--   DROP TABLE IF EXISTS git_warm_jobs;
CREATE TABLE IF NOT EXISTS git_warm_jobs (
    id          TEXT PRIMARY KEY,
    registry    TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL,
    finished_at TIMESTAMPTZ,
    items       JSONB NOT NULL
);

CREATE INDEX IF NOT EXISTS git_warm_jobs_created_at_idx ON git_warm_jobs (created_at);
