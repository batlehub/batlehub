# ADR-0002 — A blocked version is hidden from listings and still refused by name

| | |
| --- | --- |
| **Status** | Accepted |
| **Date** | 2026-08-16 |
| **Context** | [RFC 0006](/rfc/0006-blocked-versions-hidden-everywhere) §3, §4.2 and §8, recorded after the fact on 2026-12-01 |

## Context

A block has two halves. A client *resolves* a version from a listing
(`npm install` reads `dist-tags.latest`, pip a range, cargo the index), then
*fetches* it by exact coordinate. A lockfile skips the first half and goes
straight to the second.

Both halves can be made to agree in two ways: drop the version everywhere, so
an exact request answers `404` like a version that never existed, or drop it
from listings only and keep the exact request answering. This rule was stated
in RFC 0006 and then repeated, word for word, above one test per registry kind
in `crates/web/tests/`. This ADR is now its one home.

## Decision

Hiding governs resolution, not diagnosis.

- A blocked version is absent from every listing whose protocol has one, in
  the shape that protocol's clients read, and each protocol's "newest" is
  repaired to an allowed version.
- A request for the blocked version by exact coordinate (a pinned lockfile, a
  `go.mod`, an `.sdkmanrc`, a direct URL) still reaches the download gate and
  gets `403` with the reason the operator recorded.

Each registry kind carries a test asserting the second half; it points here.

## Alternatives considered

- **`404` for a blocked version.** Rejected in RFC 0006 §8: it hides the
  operator's reason and makes a policy decision look like a missing or yanked
  package. The reason is what turns a failed install into a question someone
  can answer.
- **Delete blocked cargo versions from the index instead of marking them
  `yanked`.** Rejected in RFC 0006 §8: cargo then reports the crate as never
  having had the version, which breaks lockfile diagnostics. `yanked` is the
  protocol's own word for "exists, do not select".

## Consequences

- A pinned build fails loudly with an explanation instead of silently picking
  another version or reporting a version that never existed.
- The block's existence is visible to whoever names the version. Where the
  caller may not see the version at all (a beta channel, a sealed namespace),
  visibility answers first and the result is the not-found an unknown name
  gets; this ADR does not override that.
- Every new registry kind owes both halves: a listing filter and a direct-request
  test that still expects `403`.

Revisit if a protocol's clients treat a `403` on an exact coordinate as fatal
for the whole repository rather than for the one version.
