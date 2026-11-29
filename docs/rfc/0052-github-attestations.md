---
reference: true
---

# RFC 0052 — GitHub artifact attestations through the `github` registry

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Implemented 2026-11-28 → 2026-11-29 (PR #436); §17 records where it differs, decision 8 included |
| Short       | GitHub attestations                                          |
| Settles     | How mise verifies a `github:` or `aqua:` tool's GitHub artifact attestations when the only host it can reach is BatleHub |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-11-28                                                    |
| Supersedes  | —                                                             |
| Touches     | `crates/core` (`ports/forge.rs`: an attestations method on `ForgeRegistry`; `services/mise_wire.rs`: one typed wire rule, and the base rule in classic mode only, behind a new `WireRegistry` field), `crates/adapters` (`registry/github/client.rs`, `models.rs`: one `attestations()` that `provenance()` reuses, the bundle fetch through `dl_plain`), `crates/web` (`handlers/proxy/github.rs` and `forge_api.rs`: the route in the Github scope, `forge_for` split from its `api_reads` gate; `lib.rs` registration order; `tests/authz_matrix.rs` both inventories; a new `tests/github_attestations.rs`; `crates/web/src/mise_wire.rs`, `tests/mise_java.rs` struct literals), `crates/config` (the `forge.anonymous-upstream` warning's text), `cli/src/api/` (`registry.rs`, `suggest.rs`, `client_setup.rs`: the flag, the rule), `perf/profile_routes.txt`, `ui/openapi.json`, `tests/heavy/closed_world.sh` (`phase_mise`), docs (`registries/github.md`, `use/mise.md`, the air-gap runbook) |
| Risk        | medium — §7 (a relay on the supply-chain verification path: a `404` mise did not get from GitHub silently turns verification off) |

---

## 1. Summary

mise verifies the GitHub artifact attestations of a `github:` or `aqua:` tool by
default. In a workspace whose only egress is BatleHub, the archive comes through
the `github` registry but the verification does not: it calls
`api.github.com` directly and fails on DNS. The documented workaround turns the
check off.

This RFC makes the `github` registry answer the one GitHub API call mise makes
for it, `GET /repos/{owner}/{repo}/attestations/{digest}`, with every bundle
**inlined**, because GitHub's own answer links each bundle to a pre-signed blob
host that mise fetches outside `url_replacements`. `setup apply` then routes
mise's attestation base URL to the registry, and only for a server that says it
serves the route.

One rule runs through the whole design: **mise reads a `404` from this endpoint
as "this tool has no attestations" and skips the check**
(`mise-sigstore/src/client.rs`: `NOT_FOUND` → `Ok(vec![])`). So BatleHub answers
`404` only when GitHub did, for a repository BatleHub's token can see, and every
other outcome is an error mise refuses to install on.

### Before / after

```mermaid
sequenceDiagram
    participant M as mise (workspace)
    participant B as BatleHub github registry
    participant G as api.github.com
    participant T as tmaproduction.blob.core.windows.net
    Note over M,G: Before
    M->>B: GET …/releases/download/v1/tool.tar.gz (rewritten)
    B->>G: fetch, cache
    B-->>M: 200 archive
    M-xG: GET api.github.com/repos/o/r/attestations/sha256:… (DNS refused)
    Note over M: install fails, or check disabled by MISE_*_GITHUB_ATTESTATIONS=false
    Note over M,T: After
    M->>B: GET {proxy}/repos/o/r/attestations/sha256:…?per_page=30 (base URL rewritten, no credential)
    B->>G: GET /repos/o/r/attestations/sha256:…?per_page=30 (registry token)
    G-->>B: 200 {bundle: null, bundle_url: pre-signed}
    B->>T: GET bundle_url (no token, no redirects)
    T-->>B: 200 bundle (snappy)
    B-->>M: 200 {attestations:[{bundle: {…}}]} (inlined)
    Note over M: verifies against its own trust roots
```

The proxy never vouches for anything: mise verifies each bundle against the
Sigstore roots it carries. What BatleHub adds is reachability, and what it must
never add is a `404` of its own.

## 2. Motivation

1. **`mise install github:junegunn/fzf` fails in a weebo-si workspace** with
   `GitHub artifact attestations verification error … error sending request for
   url (https://api.github.com/repos/junegunn/fzf/attestations/sha256:0d66…)`
   (survey of 2026-11-28). The archive itself came through BatleHub.
2. **The workaround removes a supply-chain check.** `MISE_GITHUB_ATTESTATIONS`,
   `MISE_GITHUB_GITHUB_ATTESTATIONS` and `MISE_AQUA_GITHUB_ATTESTATIONS` set to
   `false` are what the workspaces run today.
3. **The rule `setup` writes cannot match.** mise 2026.11.12 applies
   `url_replacements` to the API **base** URL and appends the path afterwards
   (`crates/mise-util/src/github/sigstore.rs`, `routed_api_url`, whose every
   caller builds an attestation client; `crates/mise-sigstore/src/client.rs`,
   `attestations_url` = `{base}/repos/{repo}/attestations/{digest}`, base
   trimmed of its trailing `/`). The typed rule `^https://api\.github\.com/repos/(.+)`
   (`services/mise_wire.rs:32`) never sees `/repos/` on a base URL.
4. **Even a matching rule would not be enough.** Probed 2026-11-28 on `cli/cli`'s
   latest `linux_amd64.tar.gz` (digest `sha256:a476449f…a033`): GitHub answers
   `200` with `"bundle": null` and a `bundle_url` on
   `tmaproduction.blob.core.windows.net`, pre-signed for one hour from its `st=`
   (it expired 45 minutes after the call that returned it),
   `Content-Type: application/x-snappy`, 4 763 bytes of raw Snappy decoding to a
   6 409-byte Sigstore bundle. mise fetches that URL with a plain client
   (`fetch_bundle_url`), outside `url_replacements`.

## 3. Goals / non-goals

**Goals**

- A `github:` or `aqua:` install verifies its GitHub attestations with
  `github_attestations` left on, through the `github` registry alone, in classic
  and in auto-wire mode (RFC 0045).
- No answer from BatleHub, and no stale rule pointing at it, makes mise skip a
  verification it would otherwise have done.

**Non-goals**

- **Mirroring the Sigstore TUF repository** (reversed by decision 8). mise routes
  `https://tuf-repo-cdn.sigstore.dev` through `url_replacements` too, but pins
  the embedded production root (`mise-sigstore/src/trust.rs`); SLSA and cosign
  already pass without a rule (survey, `aqua:jqlang/jq`).
- **Serving mise-versions' attestation endpoint**
  (`mise-versions.jdx.dev/api/github/repos/{o}/{r}/attestations/{d}`). mise
  stops using it the moment `url_replacements` reroutes GitHub
  (`versions_host::enabled_for_github_repo`). §7.1 still maps it, because a
  process without the rules does use it.
- **Reshaping attestations into a BatleHub type.** RFC 0019 keeps the forge API
  typed; this answer is GitHub's document with one field filled in, because mise
  parses it.
- **GitHub Enterprise Server.** The route takes the registry's upstream; a GHES
  base URL needs its own rule and is not tested here.
- **Air-gapped instances.** A bundle carries no attestations; an air-gapped mise
  keeps `github_attestations = false`, as the runbook says today.
- **What the weebo-si survey lists as items 2 to 4.** They already exist: the
  typed `mise-java` kind (RFC 0048) serves the Java catalogue and every vendor's
  archives; the `generic` `apache-archive` preset (RFC 0047) serves Maven from
  `archive.apache.org`, written by `registry suggest --mise` from a `mise.lock`
  (a directory listing there is a `400`, `registries/generic.md`). A workspace
  that lacks them needs those registries and, for Maven, a lock. The survey's
  `mvn dependency:get` acceptance line through the `maven` registry is not
  covered by any RFC here and stays a test to run.

## 4. User-facing design

### 4.1 Configuration

Nothing new. The route belongs to every `github` registry (decision 2). It uses
the registry's `[registries.upstream_auth]` token: GitHub serves the endpoint
anonymously too, within the 60-an-hour core budget shared with every other API
read. The existing `forge.anonymous-upstream` warning
(`crates/config/src/schema/warnings.rs`) already fires on a `github` registry
without a token; its text gains "attestation lookups" (decision 4).

On by default rather than opt-in, because off is not the safe side here: with
the route absent, mise's attestation call either fails the install (no rule) or
reads a route-not-found as "no attestations" (a rule pointing at a server
without it). §4.2 rules 5 and 8 are what keep the default safe.

### 4.2 Behaviour rules

1. `GET /proxy/{registry}/repos/{owner}/{repo}/attestations/{digest}` on a
   `github` registry, registered in the Github scope only (not the Forgejo
   scope `gh_routes` also serves) and before `download_raw`. The route pattern
   constrains `{digest}` to `sha256:` + 64 hex or `sha512:` + 128 hex.
2. **Who may read it.** mise sends no credential on this call: it drops its
   GitHub token when a rule changes the host (`routed_api_url`:
   `token.filter(|_| url.host() == original.host())`) and the attestation
   client reads no netrc. The read is authorised as anonymous
   `releases:read` on `owner/repo` through `forge_for`'s steps
   (`handlers/proxy/forge_api.rs`): coordinate validation,
   `authorize_grants_public`, RFC 0051's `authorize_name`. **No metadata
   resolve and no version rule runs**: the digest is not a release, and a
   release-by-tag lookup for `sha256:…` would answer `404`. A registry that
   grants no anonymous `releases:read` reports `attestations: false`
   (decision 6), so no client is pointed at a route it would refuse.
3. Upstream: `GET {upstream}/repos/{owner}/{repo}/attestations/{digest}` with
   the registry token, through `BudgetedApi`, forwarding `per_page` (a number,
   capped at 100) and `predicate_type` (a URI, at most 256 characters) when the
   client sent them, and nothing else.
4. Each entry with `bundle: null` and a `bundle_url` gets its bundle fetched and
   written into `bundle`; `bundle_url` is removed, since it expires within the
   hour and names a host the client cannot reach. An entry with an inline bundle
   is passed through. **If any bundle cannot be fetched or decoded, the whole
   answer is `502`**: mise silently drops an entry with neither field
   (`client.rs`), and an answer emptied that way reads as "none".
5. **`404` only when GitHub said `404` for a repository BatleHub can see.** On a
   GitHub `404`, the handler asks `GET /repos/{owner}/{repo}` with the same
   token: visible, the `404` is relayed; not visible (private to a token the
   registry lacks, or gone), the answer is `502`. mise applies the same caution
   to mise-versions' `404` (`verdict_after_attestation_404`). An unknown
   registry, a registry of another kind, a refusal and a spent budget are
   never `404` on this path: `503`, `403`, `502` respectively, the budget's
   `502` being what `BudgetedApi` already returns.
6. Cached by `(registry, owner/repo, digest, per_page, predicate_type)`: a
   non-empty `200` for the registry's metadata TTL (decision 3); a relayed `404`
   and an empty `200` for `[registries.upstream_detail] negative_ttl_secs`. A
   negative entry is never served stale during an upstream outage; a stale
   non-empty `200` may be, like any metadata under `serve_stale`.
7. One total deadline per request, below mise's own request timeout; bundles
   fetched concurrently, at most four at a time; a fill in progress is joined,
   not repeated, so mise's retries do not multiply upstream calls.
8. **The rule.** `setup apply` writes, in classic mode, one more mise rule for a
   `github` registry whose server reports `attestations: true`:
   `"regex:^https://api\.github\.com/?$" = "{proxy}"`, anchored so it rewrites
   the bare base and nothing else. In auto-wire mode the server's wire table
   gets one typed rule, `^https://api\.github\.com/repos/([^/]+)/([^/]+)/attestations/(.+)`
   → `{proxy}/repos/$1/$2/attestations/$3`, placed before `/repos/(.+)`, which
   would otherwise strip `repos/`. `registry suggest --mise` prints the same as
   `setup`, behind the same flag.
9. **A stale rule.** `setup env`, when it does reach the server, checks the flag
   again and reports a rule the server no longer backs; `setup status` shows it.
   Until `setup apply` runs again, the server's own answers (rule 5) keep a
   rolled-back or renamed registry from producing a `404` on this path, except
   for the one case no server code can cover: a server rolled back to a version
   without the route answers the scope's route-not-found `404`. The docs say to
   re-run `setup apply` after a downgrade, and recommend recording provenance in
   `mise.lock`, which turns "no attestations" into a hard error
   (`backend_github.rs`, "downgrade attack").

### 4.3 Validation

No configuration, so no hard error and no new warning: `forge.anonymous-upstream`
covers the anonymous case (§4.1).

### 4.4 API surface

The route answers GitHub's document, so its `utoipa` entry declares
`body = UpstreamDocument` (`handlers/schemas.rs`). `GET /api/v1/registries`
gains `attestations: bool` on every registry (`#[serde(default)]` in the CLI's
`RegistryInfo`, so an older server reads as `false`). It is `true` only on a
`github` registry that has `[registries.upstream_auth]` and grants anonymous
`releases:read` (decisions 6 and 7). `ui/openapi.json` is regenerated.

### 4.5 Mocks

mise's own output is the surface; the lines below are mise 2026.11.12's format
strings (`src/backend/github.rs`), checked against the source.

Nominal, a tool with attestations (exit 0): the progress line reads

```text
✓ GitHub artifact attestations verified
```

No attestations for that digest (exit 0): GitHub's relayed `404`; mise logs at
debug level only and moves on to SLSA when the tool declares a signer.

An attestation lookup BatleHub cannot answer (`502` or `503`), with `provenance_api_failures_fatal` at its default `true` (exit 1):

```text
mise ERROR GitHub artifact attestations verification error for github:cli/cli@<version>: GitHub API returned 502 Bad Gateway: {"error":"Bad Gateway","message":"<the upstream failure, without the bundle URL's query>"}
```

With `provenance_api_failures_fatal = false` the same lookup is a `WARN` and the
install goes on unchecked: that setting is the user's opt-out, and §7.1 records
it.

An unlisted repository is refused on the **download**, before mise ever asks for
attestations; the attestation route refuses it too, as defence in depth.

`setup apply` against a server without the route (exit 6, a warning like every
`setup` warning):

```text
warning: mise: github registry 'github': the server does not serve attestations; mise will reach api.github.com for them
```

## 5. Architecture

### 5.1 Why the base URL, and why anchored

mise rewrites the base URL once per attestation client and appends
`/repos/{repo}/attestations/{digest}` after the rewrite, so the server route
carries `repos/` in its path. The anchored pattern `^https://api\.github\.com/?$`
matches the base (`Url::parse` serialises it with the trailing `/`) and no real
request URL, so it cannot shadow the `/repos/(.+)` rule in either order. It lives
outside `typed_rules` and outside the wire table: its prefix would be the whole
host, and `WireTable::target` would then answer `NotWired` for every unmatched
`api.github.com` path instead of the air-gap sink. The auto-wire path gets the
dedicated typed rule of §4.2 rule 8 instead.

Route collisions: the new pattern has five segments after the registry with
`attestations` fourth and a constrained digest fifth. `download_raw`
(`{owner}/{repo}/raw/{git_ref}/{path:.*}`) can match a repository literally
named `raw`; registering the new route first, with the digest constraint, makes
the order explicit, and a test covers both directions.

### 5.2 Why inline

GitHub's answer is a pointer to a blob, signed for an hour, on a host the
workspace cannot reach and mise does not rewrite. Inlining turns two requests to
two hosts into one request to BatleHub, and the cached answer outlives the
signature it was fetched with (decision 1).

### 5.3 The invariant

Because the handler maps every failure to a status other than `404` (rule 5),
answers `404` only for a repository its token can see, never caches or serves
stale an empty answer for long (rule 6), and the CLI writes the rule only for a
server that reports the route (rule 8), **no state of a server that has this
route makes mise conclude "no attestations" for a tool GitHub has attestations
for.** The residuals, each in §7.1: a server rolled back below this RFC under a
rule written earlier, and a user who turned `provenance_api_failures_fatal` off.

## 6. Detailed design

### 6.1 `crates/adapters`

`GithubRegistryClient::attestations(owner, repo, digest, params)` returns the
raw document, `Ok(None)` on GitHub's `404`; the existing `provenance()`
(`registry/github/client.rs`) calls it instead of making its own request. The
bundle fetch uses the `dl_plain` client (no redirects, public-only DNS, no
default headers, so no token), `https://` on port 443 only, no userinfo, the one
host `tmaproduction.blob.core.windows.net` (decision 5), the compressed body read
bounded, and the decoded total bounded at 16 MiB, mise's own
`MAX_RESPONSE_BYTES`. Raw Snappy (`snap::raw`), with the declared decoded length
checked against the budget before allocation. Every error goes through
`to_registry_error` so the `sig=` query never reaches a log or a body.

### 6.2 `crates/core`

`ForgeRegistry` gains `attestations(...)`, so web reaches the adapter through
the port. `WireRegistry` gains `attestations: bool`; classic `select` emits the
base rule when it is set; `typed_rules(Github)` gains the wire rule of §4.2
rule 8. The upstream histogram records one new `operation="attestations"` value,
timed in core around the port call.

### 6.3 `crates/web`

The handler reuses `forge_for` with its `api_reads` gate split off. The route
joins both inventories of `tests/authz_matrix.rs` and `perf/profile_routes.txt`.
`tests/github_attestations.rs` drives it against a mock GitHub serving the
recorded `cli/cli` answer and blob.

### 6.P Proof against a real client

mise ≥ 2026.11.12 pinned in the suite (the base-URL routing is not shown to
exist in 2026.11.3, the floor `use/mise.md` names today), in
`tests/heavy/closed_world.sh`'s existing `phase_mise`, whose attestation arm
today asserts the opposite (`heavy_wire_not "/attestations/"`, "the check is
made to api.github.com directly") and is turned into the success path, with the
phase's config generated by `setup apply`:

1. `mise install github:cli/cli@<pinned>` with `github_attestations` on exits 0
   and prints `✓ GitHub artifact attestations verified`; the wire transcript
   shows `GET /proxy/github-*/repos/cli/cli/attestations/sha256:… -> 200` and no
   client-side request to `api.github.com` or the blob host.
2. `mise install aqua:<a tool with attestations>@<pinned>` exits 0 the same way,
   through the `predicate_type` path.
3. `mise install github:junegunn/fzf@0.75.0` exits 0; the transcript shows the
   attestation call `-> 404` (GitHub has none for that digest; probed with a
   token on 2026-11-28, to be re-probed anonymously when the phase lands).
4. **Refusal:** with `cli/cli` absent from a `package_allowlist`, the install
   exits 1 on the download's `403`, before any attestation call, and the
   server's upstream histogram shows neither.
5. **Downgrade guard:** against a registry list without `attestations`, `setup
   apply` writes no base rule, prints §4.5's warning, and the install fails on
   the DNS error, never on "no attestations".
6. The same as 1 with the server's auto-wire block instead of classic rules.

## 7. Security

**Rating: medium.** The relay sits on a verification path. It cannot forge a
bundle (mise verifies against roots it carries), but it can withhold one, and a
withheld bundle that reads as "none" turns the check off.

### 7.1 Threat model

```mermaid
flowchart LR
    M["mise (workspace), no credential"] -- "path, per_page, predicate_type" --> B["BatleHub github registry"]
    M -. "without the rules: mise-versions host" .-> V["mise-versions route on BatleHub"]
    B -- "registry token" --> G["api.github.com"]
    B -- "pre-signed URL from G, no token" --> T["blob host"]
    M -. "verifies bundles against embedded roots" .-> M
```

| STRIDE | Threat | Mitigation | Enforced by | Residual |
| --- | --- | --- | --- | --- |
| Tampering | BatleHub (or its cache) alters a bundle | mise verifies every bundle cryptographically | mise | none; accepted |
| DoS → elevation | a `404` from BatleHub reads as "no attestations" | rule 5; the repository-visibility check; unknown registry `503` | handler; `attestation_errors_are_never_404`, `private_repo_404_is_502`, `unknown_registry_is_503` | a server rolled back below this RFC; accepted, documented (rule 9) |
| DoS → elevation | an emptied or filtered answer reads as "none" | any failed bundle fails the whole answer; empty answers short-cached; `predicate_type` forwarded and keyed | handler, cache; `predicate_type_is_keyed`, `half_inlined_answer_is_502` | none |
| DoS → elevation | a refusal or outage passes as a warning | mise's `provenance_api_failures_fatal`, default `true` (mise `settings.toml`) | mise | a user who sets it `false`; their opt-out |
| Spoofing | `bundle_url` points the server at an internal host (SSRF) | `dl_plain`, port 443, no userinfo, the one exact host, `is_blocked_ip` | adapter; `bundle_url_off_host_is_refused` | GitHub moving host gives `502` until a release follows |
| Information disclosure | the registry token reaches the blob host or the client | the blob request carries no header; the answer echoes none | adapter; `blob_fetch_sends_no_token` | none |
| Information disclosure | the pre-signed `sig=` leaks | `to_registry_error` on every path | `sas_query_never_logged` | none |
| Elevation | an attestation read bypasses grants or the allowlist | `forge_for`'s grants and name check | `authz_matrix.rs` inventory | none |
| Elevation | a process without the rules trusts mise-versions' "none" through a `generic` registry | out of this RFC: RFC 0053 points platforms at the typed `mise-versions` kind, which answers `503` on `api/github/*` (RFC 0043) | RFC 0053 | a platform that keeps a `generic` mirror of that host |
| DoS | a flood of digests spends the token's budget | `BudgetedApi` reserve, rate limit, cache, joined fills | existing | an authenticated reader can still spend what a role's reserve leaves |

### 7.2 Authentication and authorisation

Anonymous `releases:read` on `owner/repo` (rule 2): mise sends nothing else, and
a reader who may install the tool anonymously may verify it. A credential in the
rule's URL is refused by `setup`: mise logs `GET {url}` at debug level.

### 7.3 Input handling and injection

`owner` and `repo` go through `forge_for`'s validation; `digest` through the
route constraint; `per_page` and `predicate_type` through rule 3's bounds.
Nothing else from the client reaches the upstream URL.

### 7.4 Secrets and cryptography

No new secret. The pre-signed `bundle_url` is a credential for one blob for an
hour; it is removed from the answer and never logged with its query.

### 7.5 Abuse and resource exhaustion

Bounded answer (16 MiB decoded), bounded entries (`per_page` ≤ 100), one total
deadline, four concurrent bundle fetches, joined fills, cached answers.

### 7.6 Existing defences that still hold

RFC 0051's name check, grants before any fetch, the access log entry for each
read.

## 8. Supply chain

Decoding `application/x-snappy` needs a Snappy decoder. None is in
`Cargo.lock` today. The dependency is `snap` (MIT/BSD-3-Clause, pure Rust, the
crate mise itself uses; decision 1); `task security` must stay green with it.

## 9. Data and privacy

The cache holds public attestation bundles keyed by repository and digest: no
personal datum. The access log records the read like any release read: the
caller (anonymous, rule 2), its address, the repository, the digest.

## 10. Operability

### 10.1 Observability

`batlehub_upstream_request_duration_seconds{operation="attestations"}`, and the
access log's status per read, so a rise in relayed `404`s (a skipped check,
rule 9) is visible. The budget gauges already exist.

### 10.2 Failure modes

GitHub down, the blob host down or the budget spent: `502`; mise fails the
install while `provenance_api_failures_fatal` is on (its default). BatleHub down:
the install fails as it does today. A stale non-empty answer may be served under
`serve_stale`; a negative one never is. A poisoned cache entry makes mise fail
verification until its TTL; `batlehub-cli admin cache` purges it.

### 10.3 Performance and capacity

One API call, one visibility call on a `404`, and up to `per_page` blob fetches
per new key, cached afterwards.

## 11. Other concerns

- **Accessibility, i18n**: no UI. The CLI warning in §4.5 is English, like
  every `setup` line.
- **Compliance**: strengthens supply-chain verification (CRA due diligence on
  third-party components) instead of disabling it.
- **Licensing**: §8.
- **Docs**: `registries/github.md` (the route; attestation reads share the
  token's budget), `use/mise.md` (the floor version; re-run `setup apply` after
  a downgrade; record provenance in `mise.lock`; the workaround kept for older
  servers and for air gap), the air-gap runbook.

## 12. Alternatives considered

- **Relay GitHub's answer byte-exact.** Rejected on the 2026-11-28 probe:
  `bundle` is `null` and `bundle_url` names a host the workspace cannot reach.
- **Rewrite `bundle_url` to a BatleHub route that relays the blob.** Keeps
  GitHub's stored bytes and adds no decoder, at the cost of a second route and of
  refreshing a signature that expires within the hour. Rejected by decision 1.
- **Keep `github_attestations` off.** Rejected: motivation 2.
- **Serve mise-versions' attestation endpoint instead.** Rejected: mise ignores
  it once GitHub is rerouted, which `setup` always does.
- **Put the base rule in `typed_rules`.** Rejected (§5.1): it would turn the
  whole `api.github.com` host into one wired prefix and change the air-gap sink
  for every other path.

## 13. Rollout and compatibility

Server first, CLI second, and the CLI only acts on `attestations: true`: an old
server gets no rule (today's behaviour), an old CLI writes no rule (today's
behaviour). Three changes users will notice:

- **Connected users** who verify against `api.github.com` today, with their own
  token or IP budget, go through the registry instead once both sides are
  upgraded, and only from a registry with a token (decision 7), so nobody
  trades their own GitHub budget for a shared anonymous 60 an hour.
- **A workspace whose platform sets `MISE_URL_REPLACEMENTS`** gets no `setup`
  rule at all until RFC 0053 ships; the workaround variables stay until then.
- The workaround variables can be removed once `mise settings get
  url_replacements` shows the base rule and §6.P observation 1 passes there.

## 14. Test plan

- Unit: the route constraint; rule 3's parameter bounds; the error-to-status
  mapping, one case per path through the handler
  (`attestation_errors_are_never_404`); the visibility check; snappy decoding of
  the recorded blob; both size bounds; the cache key with and without
  `predicate_type`.
- Adapter: recorded `cli/cli` answer and blob (mockito); off-host `bundle_url`
  refused; no `Authorization` on the blob request; `sig=` absent from errors.
- Web: `tests/github_attestations.rs`; both `authz_matrix.rs` inventories; a
  registry with a release-age gate and an integrity policy (no
  `releases/tags/` call, no `404`); a repository named `raw` in both
  directions; Forgejo scope does not serve the route.
- Core: `WireTable::target` sends an attestations URL to the route with `repos/`
  kept; the base rule appears in classic `select` only.
- CLI: the rule is written only with `attestations: true`; anchored, ordered
  after `/repos/(.+)`; `registry suggest --mise` agrees; a stale rule is
  reported.
- Heavy: §6.P.

## 15. Decisions and open questions

### Resolved

1. **Inline the bundle, with `snap`**, rather than rewrite `bundle_url` to a
   relay route. One request, a cache that outlives the one-hour signature, and a
   decoder mise already trusts (2026-11-28, as recommended).
2. **On by default for every `github` registry, with no switch to turn it
   off.** Off is not the safe side: mise then fails, or reads a route-not-found
   as "no attestations" (2026-11-28, as recommended).
3. **The registry's metadata TTL for a non-empty `200`; the negative TTL for a
   `404` or an empty `200`.** Revised by the last review: the "short negative
   TTL" is `[registries.upstream_detail] negative_ttl_secs`, 300 s by default,
   the same as the metadata TTL, and empty answers are short-cached too
   (2026-11-28).
4. **No new warning: `forge.anonymous-upstream` gains the attestation case.**
   Revised by the last review, which found that warning already fires on the
   same state (2026-11-28).
5. **The bundle host is the one measured, `tmaproduction.blob.core.windows.net`,
   with no configuration.** A host change by GitHub gives a visible `502`, never
   a skipped verification (2026-11-28, as recommended).

6. **A registry that grants no anonymous `releases:read` reports
   `attestations: false`.** mise sends no credential on this call, so such a
   registry could only refuse it; with no rule, mise fails on DNS as it does
   today and `setup` says why. A dedicated anonymous permission for attestation
   reads was rejected as a second door into the same data (raised by the last
   review, 2026-11-28, as recommended).
7. **Only a `github` registry with `[registries.upstream_auth]` reports
   `attestations: true`** (and decision 6's condition). Connected users keep verifying
   against GitHub with their own budget until the registry has a token to offer
   them (raised by the last review, 2026-11-28, as recommended).

8. **Sigstore's TUF repository goes through a `generic` registry, reached by
   an anchored rule on its base URL** (2026-11-28, measured; reverses the
   first non-goal). The first CI run of §6.P observation 1 reached the route
   (`200`, bundles inlined) and then failed on
   `GET https://tuf-repo-cdn.sigstore.dev/17.root.json`. mise routes that
   host through `url_replacements` (`mise-util` `routed_tuf_url`, present in
   2026.11.3 and 2026.11.12) but rewrites the **base** URL and appends each
   file's path afterwards, exactly as for the attestation API (§5.1), so a
   generic registry's `^{upstream}/(.+)` rule never matches. Measured with
   mise 2026.11.12 and an empty `$XDG_CACHE_HOME/sigstore-rust`: with
   `^https://tuf-repo-cdn\.sigstore\.dev/?$` sent to a relay standing in
   for a generic registry, `aqua:jqlang/jq` and `github:cli/cli` both verify
   (`✓ GitHub artifact attestations verified`); the relay served
   `17.root.json -> 404`, `timestamp.json`, `166.snapshot.json`,
   `14.targets.json` and the `trusted_root.json` target, and nothing went to
   the real host. Two earlier readings of the same failure were wrong and are
   not kept: a `/(.+)` rule that cannot match, and a probe that passed on a
   warm `~/.cache/sigstore-rust`. TUF signs every role and mise bootstraps a
   mirror from the root it carries (`mise-sigstore` `select_tuf_config`), so
   the mirror can withhold an update, never forge one. `setup apply` writes
   the anchored rule for a generic registry of that host and warns when it
   writes the attestation rule without one; `registry suggest` proposes the
   registry beside any `github` one. Direct egress to the host is not an
   option for the deployments this RFC is for.

### Still open

None.

## 16. Implementation phases

1. Server: the port method, the adapter call and inlining, the route and its
   funnel, the wire rule, authz and profile inventories, web and core tests, the
   registry info flag. Green on its own: no client writes the base rule yet.
2. CLI: the classic base rule behind the flag, the warning, the stale-rule
   check, `registry suggest`, the docs, the heavy phase.

## 17. Revision against the tree (2026-11-28)

Implemented in PR #436, phases 1 and 2, proven by the closed-world suite on
`e4a194e4` (all 100 checks green, SonarCloud gate OK). What the proof
observed, mise 2026.11.3, egress denied on the client side:

- **Observation 1** (`phase_mise`): `mise install github:cli/cli@2.60.0`
  with `github_attestations` on exits 0 (`CLOSED-WORLD-MISE-OK … attestations
  verified through the proxy`); the transcript shows
  `GET /proxy/github-…/repos/cli/cli/attestations/sha256:73ec…?per_page=30 -> 200 (10175B)`,
  then the trust-root refresh through the TUF mirror (decision 8):
  `17.root.json -> 404`, `timestamp.json`, `166.snapshot.json`,
  `14.targets.json` and the `trusted_root.json` target `-> 200`.
- **Observation 6** (auto-wire, the `mise-versions` phase): `aqua:jqlang/jq`
  installs through one rule, its attestations read at
  `…/_wire/api.github.com/repos/jqlang/jq/attestations/sha256:0204…?per_page=30 -> 200`.
  Before this RFC the same phase passed by skipping the check (a `404`).
- **Observations 2 to 5 were not encoded** as separate assertions: the
  `aqua:` path is observation 6's, the `404` and refusal arms are covered by
  `tests/github_attestations.rs`, and the downgrade guard by the CLI tests.

What shipped, and where it differs from the text:

1. **Rule 5's `503` for an unknown registry or another kind needed a second
   route.** Proxy routes live in one guarded scope per kind (TD-0004), so a
   request for a registry that is not `github` never reaches the Github
   scope's handler: it gets its own scope's route-not-found `404`, or the
   unknown-registry `404`. `lib.rs` registers the same path, digest-constrained,
   before the kind scopes, guarded on `routed_kind != Github`, answering `503`
   (`forge_api::attestations_unavailable`). Cost: a `generic` registry can no
   longer serve a file at exactly
   `repos/{o}/{r}/attestations/sha256:<64 hex>`.
2. **Rule 6 and rule 7, partly.** A non-empty `200` is cached for the
   metadata TTL through `cached_passthrough` and may be served stale; a `404`
   and an empty `200` are **not cached at all** rather than short-cached, so
   neither can be served stale (the safe side), at the cost of two upstream
   calls per lookup of a digest without attestations. Fills are **not
   joined**. Both are marked `shortcut:` in
   `crates/core/src/services/proxy/attestations.rs`. The deadline is 25 s and
   bundles are fetched four at a time, as written.
3. **The visibility check (rule 5) is in the adapter**, inside
   `GithubRegistryClient::attestations`, not in the handler: the port's
   `Ok(None)` already means "GitHub said `404` for a repository this client
   can see". `provenance()` reuses the raw lookup without it, so the scanner's
   `PROVENANCE_MISSING` is unchanged.
4. **The handler maps every `404` that is not GitHub's**: an authorisation
   step answering `404` (RFC 0051's withheld name) becomes `403`, a core error
   that maps to `404` becomes `502` (`never_404`).
5. **The bundle host is a client field** (`attestation_blob_origin`, default
   `tmaproduction.blob.core.windows.net`) so tests can point it at a mock;
   nothing in the configuration sets it. The check is a full origin match
   (scheme, host, port) plus no userinfo.
6. **Rule 9's stale-rule check is not a separate `setup env` step.** A
   re-plan without the flag drops the base rule, so `setup status` shows the
   mise file as changed and `setup apply` prints §4.5's warning.
7. **`registry suggest --mise` never writes the base rule**: it reads project
   files, not the server's registry list, so it never has the flag.
8. **§6.P: observation 1 only**, in `phase_mise`, with the rules written by
   hand (the base rule included) rather than generated by `setup apply`.
   Observations 2 to 6 are not encoded yet.
9. **Tests.** `tests/github_attestations.rs` (inlining, relayed `404`,
   private repo `502`, upstream `500` → `502`, unknown registry `503`, forgejo
   `503`, parameter bounds `400`, a repository named `raw`), the adapter's
   seven (`bundle_url_off_host_is_refused`, no `Authorization` on the blob,
   the `sig=` query absent from errors, decoded-size bound, entries with
   neither field), core's wire and classic-rule tests, and the CLI's
   `the_attestation_base_rule_follows_the_servers_flag`. The route is a
   `NoRow` in `authz_matrix.rs`: no test yet drives a grant refusing
   anonymous `releases:read` on it. The other direction of the `raw`
   collision (a raw file at that exact path) is ambiguous by construction and
   untested.
10. **§8:** `snap 1.1.2` (BSD-3-Clause), behind the `registry-github`
    feature; `cargo deny check advisories bans licenses` passes, the full `task security` was not run.
11. **Decision 8, after three CI runs.** The closed world gains a
    `sigstore-tuf` generic registry and the anchored rule; `phase_mise`
    asserts the trust-root refresh through it (`…/17.root.json -> 404`,
    `timestamp.json -> 200`). The suite stays on mise 2026.11.3, which
    already routes both base URLs; the floor §6.P names (2026.11.12) is not
    needed, and `setup` prints no 2026.11.12 floor. The auto-wire phase had
    failed the same way: before this change its `/repos/(.+)` rule sent the
    attestation call to a route that did not exist, a `404` mise read as "no
    attestations" and skipped.
