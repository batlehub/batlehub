-- RFC 0056 §4.2: `owner_repo` is stored lowercased. Every forge resolves a
-- repository path regardless of case, and the git route (which lowercases)
-- and the tarball route (which kept the URL's spelling) must read and write
-- the same row, or a tag moved under one spelling is first-seen under the
-- other. Of rows that collide once lowercased, the newest resolution stays.
-- There is no reverse: the original spelling is not kept.
DELETE FROM ref_resolutions a
USING ref_resolutions b
WHERE a.registry = b.registry
  AND a.git_ref = b.git_ref
  AND lower(a.owner_repo) = lower(b.owner_repo)
  AND a.owner_repo <> b.owner_repo
  AND (a.resolved_at, a.owner_repo) < (b.resolved_at, b.owner_repo);

UPDATE ref_resolutions SET owner_repo = lower(owner_repo)
WHERE owner_repo <> lower(owner_repo);
