# RFC 0052 — GitHub artifact attestations through the `github` registry

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Draft                                                        |
| Short       | GitHub attestations                                          |
| Settles     | How mise verifies a `github:` or `aqua:` tool's GitHub artifact attestations when the only host it can reach is BatleHub |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-11-28                                                    |
| Supersedes  | —                                                             |
| Touches     | `crates/adapters` (`registry/github.rs`: the attestations call and the bundle fetch), `crates/core` (`services/mise_wire.rs`: the base-URL rule; the coordinate of an attestation read), `crates/web` (`handlers/proxy/github.rs`: one route; `tests/authz_matrix.rs` inventory; a new `tests/github_attestations.rs`), `cli/src/api/` (the rule is emitted only for a server that advertises the route), `tests/heavy/closed_world.sh` (`phase_github` asserts a verified attestation), docs (`registries/github.md`, `use/mise.md`) |
| Risk        | medium — §7 (a relay on the supply-chain verification path: a wrong `404` silently turns verification off) |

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
serves the route: an older server's route-not-found `404` would read to mise as
"this tool has no attestations" and skip the check without a word.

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
    M->>B: GET {proxy}/repos/o/r/attestations/sha256:… (base URL rewritten)
    B->>G: GET /repos/o/r/attestations/sha256:… (upstream token)
    G-->>B: 200 {bundle: null, bundle_url: pre-signed}
    B->>T: GET bundle_url (snappy)
    T-->>B: 200 bundle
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
   (relevé 2026-11-28). The archive itself came through BatleHub.
2. **The workaround removes a supply-chain check.** `MISE_GITHUB_ATTESTATIONS`,
   `MISE_GITHUB_GITHUB_ATTESTATIONS` and `MISE_AQUA_GITHUB_ATTESTATIONS` set to
   `false` are what the workspaces run today.
3. **The rule `setup` writes cannot match.** mise 2026.11.12 applies
   `url_replacements` to the API **base** URL and appends the path afterwards
   (`crates/mise-util/src/github/sigstore.rs`, `routed_api_url`;
   `crates/mise-sigstore/src/client.rs`, `attestations_url` =
   `{base}/repos/{repo}/attestations/{digest}`). The typed rule
   `^https://api\.github\.com/repos/(.+)` (`services/mise_wire.rs`,
   `typed_rules(Github)`) never sees `/repos/` on a base URL.
4. **Even a matching rule would not be enough.** Measured 2026-11-28 on
   `cli/cli`'s latest `linux_amd64.tar.gz`: GitHub answers `200` with
   `"bundle": null` and a `bundle_url` on
   `tmaproduction.blob.core.windows.net`, pre-signed for one hour
   (`se=` one hour after the call), `Content-Type: application/x-snappy`, 4 763
   bytes decoding to a 6 409-byte Sigstore bundle. mise fetches that URL with a
   plain client (`fetch_bundle_url`), outside `url_replacements`.

## 3. Goals / non-goals

**Goals**

- A `github:` or `aqua:` install verifies its GitHub attestations with
  `github_attestations` left on, through the `github` registry alone.
- No answer from BatleHub can make mise skip verification it would otherwise
  have done.

**Non-goals**

- **Mirroring the Sigstore TUF repository.** mise also routes
  `https://tuf-repo-cdn.sigstore.dev` through `url_replacements`, but pins the
  embedded production root and keeps working offline without a rule; a mirror
  is a separate decision.
- **Serving mise-versions' attestation endpoint**
  (`mise-versions.jdx.dev/api/github/repos/{o}/{r}/attestations/{d}`). mise
  stops using it the moment `url_replacements` reroutes GitHub
  (`versions_host::enabled_for_github_repo`), which is exactly what `setup` does.
- **SLSA, cosign and minisign.** They already pass through the existing rules
  (relevé 2026-11-28, `aqua:jqlang/jq`).
- **Reshaping attestations into a BatleHub type.** RFC 0019 keeps the forge API
  typed; this answer is GitHub's own document with one field filled in, because
  mise parses it.
- **GitHub Enterprise Server.** The route takes the registry's upstream; a GHES
  base URL needs its own rule and is not tested here.
- **What the weebo-si todo lists as items 2 to 4** (the Java catalogue, the JDK
  vendors, Maven from `archive.apache.org`). They already exist: the typed
  `mise-java` kind (RFC 0048) and the `generic` `apache-archive` preset
  (RFC 0047). A workspace that lacks them lacks a registry in its
  configuration, not a feature.

## 4. User-facing design

### 4.1 Configuration

Nothing new. The route belongs to every `github` registry. It uses the
registry's existing `[registries.upstream_auth]` token when there is one:
anonymous calls work (the endpoint answered `404` anonymously for fzf) but share
GitHub's 60-an-hour core budget, and the registry page already tells the
operator to configure the token.

On by default rather than opt-in, because off is not the safe side here: with
the route absent, mise's attestation call either fails the install (no rule) or
reads a `404` as "no attestations" (a rule pointing at a server without the
route). §4.2's rule 5 is what keeps the default safe.

### 4.2 Behaviour rules

1. `GET /proxy/{registry}/repos/{owner}/{repo}/attestations/{digest}` on a
   `github` registry. `{digest}` is `sha256:` or `sha512:` followed by the hex
   of that length; anything else is `400` before any upstream call.
2. Authorised as a read of the release coordinate `owner/repo`
   (`releases:read`), through the same funnel as an asset download, including
   RFC 0051's name check: an attestation of an unlisted repository is refused
   with the download.
3. Upstream: `GET {upstream}/repos/{owner}/{repo}/attestations/{digest}` with
   the registry token, through `BudgetedApi`.
4. Each entry with `bundle: null` and a `bundle_url` gets its bundle fetched,
   decoded when `application/x-snappy`, and written into `bundle`; `bundle_url`
   is removed, since it expires within the hour and names a host the client
   cannot reach. An entry with an inline bundle is passed through. The rest of
   the document is unchanged.
5. **`404` only when GitHub said `404`.** A refusal is `403`, a bundle that
   cannot be fetched or decoded is `502`, a spent budget is `503` with
   `Retry-After`. mise turns any of those into a failed verification, which is
   the closed side; it turns a `404` into "no attestations".
6. Cached by `(registry, owner/repo, digest)`, the inlined answer, for the
   registry's metadata TTL. A set of attestations for a digest only grows; a
   cached `404` is kept for the short negative TTL only.
7. `setup apply` writes one more mise rule for a `github` registry whose server
   advertises the route: `"regex:^https://api\.github\.com/?$" =
   "{proxy}"`, anchored so it rewrites the bare base and nothing else, and
   placed after the existing `/repos/(.+)` rule.

### 4.3 Validation

No configuration, so no hard errors. One warning, `github-attestations-anonymous`,
on a `github` registry with no `[registries.upstream_auth]`, in `batlehub
explain-config` and the config editor's warnings: attestation lookups then draw
on the 60-an-hour anonymous budget shared with every other API read.

### 4.4 API surface

The route answers GitHub's document, so its `utoipa` entry declares
`body = UpstreamDocument`, the shared marker for relayed upstream documents
(`handlers/schemas.rs`). `GET /api/v1/registries` gains `attestations: true` on
a `github` registry, which is how the CLI knows the server serves the route.

### 4.5 Mocks

mise's own output is the surface. What changes is that the error disappears:
the install exits 0 with `github_attestations` on, and the tool runs. The exact
success lines are recorded from the heavy run (§6.P) when the phase lands, not
written here from memory.

The refusal, for a repository the allowlist does not list, exits 1. Assembled
from mise 2026.11.12's format strings (`src/backend/github.rs`, "GitHub artifact
attestations verification failed for {tv}"; `mise-sigstore/src/client.rs`,
"GitHub API returned {status}: {body}"), the body being BatleHub's JSON error:

```text
mise ERROR GitHub artifact attestations verification failed for github:acme/tool@1.0.0
  GitHub API returned 403 Forbidden: {"error":"package allowlist: 'acme/tool' is not listed for registry 'github'", …}
```

A server without the route gets no rule, so mise reports the DNS error it
reports today rather than a silent skip; `setup apply` says why:

```text
note: github: the server does not serve attestations (BatleHub < this release); mise will reach api.github.com for them
```

## 5. Architecture

### 5.1 Why the base URL, and why anchored

mise rewrites the base URL once per verification and appends
`/repos/{repo}/attestations/{digest}` after the rewrite, so the server route
has to carry `repos/` in its path. The anchored pattern `^https://api\.github\.com/?$`
matches the base (`Url::parse` serialises it with the trailing `/`) and no real
request URL, so it cannot shadow the existing `/repos/(.+)` rule in either
order. The route `/proxy/{registry}/repos/{owner}/{repo}/attestations/{digest}`
has five segments after the registry, and no existing `github` route has the
literal `attestations` in fourth position, so an owner called `repos` does not
collide.

### 5.2 Why inline

GitHub's answer is a pointer to a blob, signed for an hour, on a host the
workspace cannot reach and mise does not rewrite. Inlining turns two requests to
two hosts into one request to BatleHub, and the cached answer outlives the
signature it was fetched with. The alternative, rewriting `bundle_url` to a
BatleHub route, keeps the bytes as GitHub stored them but needs a second route
and a way to refresh an expired signature; §12 weighs it.

### 5.3 The invariant

Because the handler maps every failure but GitHub's own `404` to a `4xx` other
than `404` or to a `5xx`, and because `setup` writes the rule only for a server
that advertises the route, no state of BatleHub makes mise conclude "no
attestations" for a tool GitHub has attestations for.

## 6. Detailed design

### 6.1 `crates/adapters`

`GithubRegistryClient::attestations(owner, repo, digest)` returns
`Result<Option<serde_json::Value>, CoreError>`: `None` on GitHub's `404`. The
bundle fetch accepts only `https://` URLs on the hosts GitHub uses for them
(`*.blob.core.windows.net` today, held in one constant), bounded at 4 MiB
decoded per answer, the same budget mise applies (`MAX_RESPONSE_BYTES`).

### 6.2 `crates/core`

The rule joins `typed_rules(Github)` behind a flag the wire reads from
`attestations` in the registry info. The read builds a `PackageId` for
`owner/repo` with the digest as its version, so the rule chain, the allowlist
and the access log see a release read.

### 6.3 `crates/web`

One handler in `handlers/proxy/github.rs`; the route joins both inventories of
`tests/authz_matrix.rs`. `tests/github_attestations.rs` drives it against a
mock GitHub with a recorded answer and a recorded snappy blob.

### 6.P Proof against a real client

mise 2026.11.12, `tests/heavy/closed_world.sh github`, the workspace egress
reproduced by the suite's closed world:

1. `mise install github:cli/cli@<pinned>` with `github_attestations` on exits 0;
   the wire transcript shows `GET /proxy/github-*/repos/cli/cli/attestations/sha256:…
   -> 200` and no request to `api.github.com` or
   `tmaproduction.blob.core.windows.net` from the client side.
2. `mise install github:junegunn/fzf@0.75.0` exits 0; the transcript shows the
   attestation call `-> 404` (GitHub has none for that digest), and mise's log
   says it fell back to SLSA, as it does against GitHub.
3. **Refusal:** with `cli/cli` absent from a `package_allowlist`, the install
   exits 1 with mise's `403` text quoted in §4.5, and the server's upstream
   histogram shows no attestations call: refused before the dial.
4. **Downgrade guard:** against the same suite with the route disabled by a
   test-only switch, `setup apply` writes no base rule and the install fails on
   the DNS error, never on "no attestations".

## 7. Security

**Rating: medium.** The relay sits on a verification path. It cannot forge a
bundle (mise verifies against roots it carries), but it can withhold one, and a
withheld bundle that reads as "none" turns the check off.

### 7.1 Threat model

```mermaid
flowchart LR
    M["mise (workspace)"] -- "untrusted path segments" --> B["BatleHub github registry"]
    B -- "token" --> G["api.github.com"]
    B -- "pre-signed URL from G" --> T["blob host"]
    M -. "verifies bundles against embedded roots" .-> M
```

| STRIDE | Threat | Mitigation | Enforced by | Residual |
| --- | --- | --- | --- | --- |
| Tampering | BatleHub (or its cache) alters a bundle | mise verifies every bundle cryptographically; a changed bundle fails | mise `verify_github_attestation_with_attestations` | none; accepted |
| Denial of service → elevation | A `404` from BatleHub reads as "no attestations" and skips verification | only GitHub's `404` is relayed as `404` (§4.2 rule 5); no rule for a server without the route | handler mapping; `attestation_errors_are_never_404` | a GitHub `404` is relayed, as GitHub would have answered |
| Spoofing | `bundle_url` points the server at an internal host (SSRF) | `https://` only, host suffix allow-list, the existing `is_blocked_ip` guard | adapter; `bundle_url_off_list_is_refused` | none |
| Information disclosure | the registry token reaches the client or the blob host | the token goes to `api.github.com` only; the blob request carries none; the answer never echoes headers | adapter; `blob_fetch_sends_no_token` | none |
| Elevation | an attestation read bypasses grants or the allowlist | same funnel as a download (§4.2 rule 2) | `authz_matrix.rs` inventory | none |
| Denial of service | a flood of digests spends the token's budget | `BudgetedApi` reserve, the per-route rate limit, the cache | existing | an authenticated reader can still spend the share a role's reserve leaves |

### 7.2 Authentication and authorisation

`releases:read` on `owner/repo`, the action an asset download needs: a reader
who may install the tool may verify it, and nobody else may.

### 7.3 Input handling and injection

`owner` and `repo` go through the registry's existing coordinate validation;
`digest` is matched against `^(sha256:[0-9a-f]{64}|sha512:[0-9a-f]{128})$`.
Nothing from the client reaches the upstream URL unvalidated. The snappy
decoder is bounded by the declared decoded length checked against the budget
before allocation, the attack mise's own code guards against.

### 7.4 Secrets and cryptography

No new secret. The pre-signed `bundle_url` is a credential for one blob for one
hour; it is removed from the answer and never logged with its query.

### 7.5 Abuse and resource exhaustion

Bounded answer size (4 MiB decoded), bounded entries (the `per_page` mise asks
for, 30 by default), the existing upstream timeout, cached answers.

### 7.6 Existing defences that still hold

RFC 0051's name check, grants before any fetch, the access log entry for each
read.

## 8. Supply chain

Decoding `application/x-snappy` needs a Snappy decoder. None is in
`Cargo.lock` today. The candidate is `snap` (MIT/BSD-3-Clause, pure Rust, the
crate mise itself uses); `task security` must stay green with it. §15 q1 keeps
the alternative that adds nothing.

## 9. Data and privacy

The cache holds public attestation bundles keyed by repository and digest: no
personal datum. The access log records the read like any release read: the
caller's identity, the repository, the digest.

## 10. Operability

### 10.1 Observability

`batlehub_upstream_request_duration_seconds{operation="attestations"}` and
`{operation="attestation_bundle"}`; the budget gauges already exist. One access
log entry per read, with the refusal's reason code when refused.

### 10.2 Failure modes

GitHub down or the budget spent: `502`/`503`, mise fails the install (closed).
The blob host down: `502`, closed. BatleHub down: the install fails as it does
today. None of them fails open.

### 10.3 Performance and capacity

One API call and one blob fetch per new digest, cached afterwards. A workspace
install of a tool asks once per artifact.

## 11. Other concerns

- **Accessibility, i18n**: no UI. The CLI note in §4.5 is English, like every
  `setup` line.
- **Compliance**: strengthens supply-chain verification (CRA due diligence on
  third-party components) instead of disabling it.
- **Licensing**: §8.
- **Docs**: `registries/github.md` (the route, the token), `use/mise.md` (remove
  the workaround once shipped).

## 12. Alternatives considered

- **Relay GitHub's answer byte-exact.** Rejected on the 2026-11-28 probe:
  `bundle` is `null` and `bundle_url` names a host the workspace cannot reach.
- **Rewrite `bundle_url` to a BatleHub route that relays the blob.** Keeps
  GitHub's stored bytes and adds no decoder, at the cost of a second route and of
  refreshing a signature that expires in an hour (re-asking the attestations
  endpoint on every expired fetch). Kept as §15 q1.
- **Keep `github_attestations` off.** Rejected: motivation 2.
- **Serve mise-versions' attestation endpoint instead.** Rejected: mise ignores
  it once GitHub is rerouted, which `setup` always does.

## 13. Rollout and compatibility

Server first, CLI second, and the CLI only acts on `attestations: true`, so any
mix of versions is safe: an old server gets no rule (today's behaviour), an old
CLI writes no rule (today's behaviour). The workaround variables can be removed
from a workspace once both are deployed and §6.P observation 1 passes there.

## 14. Test plan

- Unit: digest validation; the error-to-status mapping (one case per §4.2 rule 5
  outcome, `attestation_errors_are_never_404`); snappy decoding of the recorded
  blob; the size bound.
- Adapter: recorded `cli/cli` answer and blob (mockito); `bundle_url` off the
  allow-list refused; the blob request carries no `Authorization`.
- Web: `tests/github_attestations.rs`; the route in both `authz_matrix.rs`
  inventories; allowlist refusal before the dial.
- CLI: the rule is written only with `attestations: true`; anchored, ordered
  after `/repos/(.+)`.
- Heavy: §6.P, in `closed_world.sh github`.

## 15. Decisions and open questions

### Resolved

None yet.

### Still open

1. **Inline the bundle (adds `snap`) or rewrite `bundle_url` to a relay route
   (adds a route and signature refresh)?** Recommendation: inline. One request,
   a cache that outlives the signature, and a decoder mise already trusts.
2. **On by default for every `github` registry?** Recommendation: yes (§4.1);
   the opt-in alternative leaves mise failing, which is closed but unhelpful.
3. **Cache TTL for the inlined answer.** Recommendation: the registry's metadata
   TTL; a digest's attestations only grow, and mise asks GitHub again when a
   verification fails.

## 16. Implementation phases

1. Server: adapter call, inlining, route, authz inventory, web tests, registry
   info flag. Green on its own: no client uses it yet.
2. CLI: the anchored rule behind the flag, its tests, the docs, the heavy
   assertion.
