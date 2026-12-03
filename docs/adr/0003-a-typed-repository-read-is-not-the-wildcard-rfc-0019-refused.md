# ADR-0003 — A typed repository read is not the wildcard RFC 0019 refused

| | |
| --- | --- |
| **Status** | Accepted |
| **Date** | 2026-12-03 |
| **Context** | [RFC 0019](/rfc/0019-git-forge-registries-refs-releases-raw) §2 and §11 q11, issue #458 |

## Context

RFC 0019 §11 q11 settled the forge API as **no wildcard**: three typed,
read-only, opt-in families (`tags`, `commits`, `branches`), and never
`contents` or `git/blobs`, which return file bytes and would be raw content
by another door. A family answers BatleHub's own shape, so it has no upstream
URL to rewrite and nowhere to grow into a passthrough.

postmortem's `tree --online` (the scanner's online mode, issue #458) asks
GitHub `GET /repos/{owner}/{repo}` for each package's repository and reads
five fields by name: `stargazers_count`, `created_at`, `pushed_at`, `archived`,
`language`. A fleet of scan workers asking api.github.com directly spends the
anonymous 60 requests an hour within minutes. postmortem lets each service's
base URL be overridden (`network.endpoints.github`), so BatleHub can answer
instead, from its own token and its own cache. It also asks
`raw.githubusercontent.com/{owner}/{repo}/HEAD/package.json` for npm packages
(`network.endpoints.github_raw`).

## Decision

- A fourth family, `repository`, at `GET /proxy/{registry}/repos/{owner}/{repo}`.
  It is opt-in under `[registries.api_reads].families`, GitHub only, checked
  for `releases:read` like the other three, and cached for the registry's
  passthrough TTL.
- Its body is typed (`ForgeRepositoryResponse`): those five fields, plus
  `full_name` and `default_branch`, **in GitHub's field names**. This is the one
  departure from "BatleHub's own shape". The client reads the fields by name,
  and the set is closed: nothing else of GitHub's document is carried, and no
  URL is in it. That is what q11 refused to allow.
- `github_raw` is served at `GET /proxy/{registry}/raw.githubusercontent.com/{owner}/{repo}/{ref}/{path}`,
  which is the existing raw route under raw.githubusercontent.com's path shape,
  with `HEAD` resolved to the default branch through the same cached document.
  It is not an API read: `[registries.raw]` governs it like every raw file, and
  it is off unless that section turns raw on.

## Alternatives considered

- **Relay GitHub's repository document verbatim**, as the RFC 0052
  attestations route relays its document. Rejected: the repository document
  carries dozens of URLs and owner details nothing here needs, and it would be
  the first untyped relay of a repository-level document, which is the first
  step toward the passthrough q11 refused.
- **Leave `github` and `github_raw` direct, behind `github_token` and
  postmortem's on-disk cache.** That still works, and it is what an operator
  gets without the family. But each worker then spends its own budget, and an
  air-gapped worker has no GitHub at all.
- **A generic `{owner}/{repo}/{ref}/{path}` raw alias without a prefix.** It
  would claim every three-segment GitHub path (`releases/…`, `tarball/…`).
  The `raw.githubusercontent.com` segment cannot be a GitHub login, because a
  login has no dot.

## Consequences

- `repos` as an owner name is shadowed under a github registry's scope, for
  `repos/{x}` as it already is for `repos/{x}/attestations/…` (RFC 0052). A
  GitHub user called `repos` loses `/proxy/{reg}/repos/{repo}` to this route;
  their releases and archives are unaffected.
- A Bearer token postmortem sends to its `github` endpoint reaches BatleHub as
  a BatleHub token: `github_token` holds a BatleHub token when the endpoint
  points here, and never a GitHub one.
- A forge client that does not implement `repository` (Forgejo, GitLab)
  answers `404` for the family, as it does for `tags`. postmortem reads
  Codeberg and GitLab through their own endpoints, in other field names.

Revisit if a client needs a field outside the seven. The answer is to add it
to the type, never to relay the document.
