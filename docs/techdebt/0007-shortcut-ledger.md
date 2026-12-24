# TD-0007 — The `shortcut:` ledger, ranked

| | |
| --- | --- |
| **Status** | Open: H1–H3, M1 (listings), M2, M3, M4, M5, M6 Paid |
| **Found** | 2026-11-30, a sweep of every `shortcut:` / `ponytail:` comment on `main` at `248e5a6d` |
| **Area** | registry clients, OpenPGP, auth middleware, caches, quotas, RPM publish, front office, CLI, UI |

## What was observed

The code marks a deliberate simplification with a `shortcut:` (or older
`ponytail:`) comment naming its limit and the trigger to revisit it. The sweep
found 41. Nine of them name no trigger because the answer is *never*: those are
decisions, not debt, and moved to [ADR-0001](/adr/0001-accepted-limits). The 32
below are owed, ranked by what they risk, plus two neighbours (L18, L19) the
H1 audit found.

Effort: **S** under half a day, **M** one or two days, **L** more, or a
migration.

## High — security, or holding up under attack

### H1. A redirect to a hostname that resolves privately was followed

`crates/adapters/src/registry/http_client.rs` — `guarded_redirect_policy`.

reqwest's redirect policy is synchronous, so it refused a hop to a private IP
*literal* but could not resolve a hostname: `302 Location: http://metadata.internal/`
was followed. Only a client carrying a credential header re-sent a cross-origin
hop through a resolver that refuses private addresses.

An audit of every client narrowed it: no client sends a URL taken from upstream
data to an unchecked host on its first request (each is pinned to the
configured origin or goes through `ssrf::fetch_following_redirects`). What was
left is the configured upstream itself answering `302` to a privately
resolving name, on every request of the 23 clients built by
`new_http_client`/`upstream_client`, plus goproxy's search client, which had no
redirect guard at all.

**Paid.** Every `UpstreamClient` now hands each cross-origin hop back to
`send`, which re-sends it with the public-only resolver, or without it when the
upstream's own host is private (an on-prem mirror redirecting to an on-prem
store, the rule the literal check already applied). goproxy's search client is
an `UpstreamClient` without credentials. Tests: a keyless hop to `localhost`
is refused (fails before the fix), a private upstream may still redirect to a
privately resolving name.

### H2. OpenPGP checked no expiry, revocation or key flags

`crates/core/src/services/openpgp/mod.rs`.

A Terraform provider's `SHA256SUMS` signature was accepted at upload when the
key matched, even if the key had expired, had been revoked, or carried no
signing flag. Less than first ranked: Terraform verifies again at
`terraform init` and go-crypto refuses all three, so this was the instance
accepting what every client would refuse, not a bypass.

**Paid.** The verifier reads the key block's self-signatures, revocations and
subkey bindings and refuses, after go-crypto's `checkSignatureDetails` and
`KeysByIdUsage` judged at now: a revoked or expired primary key or subkey, a
key whose self-signature withholds the signing flag, an expired signature. A
certify-only primary's subkeys stay usable. Self-signatures are read, not
verified: the key block is the one the namespace registered, and a forged one
could only refuse more. Tests build Ed25519 key blocks for each case.

### H3. The credential-rejection throttle was unbounded and swept on every insert

`crates/web/src/middleware/auth.rs` — `RejectionThrottle`, which writes one
`credential_rejected` audit row per source IP per minute.

Past `SWEEP_AT` entries every new IP ran a `retain` over the whole table.
Under a distributed spray every entry is recent, so the sweep freed nothing:
the table grew without bound and each rejected attempt cost O(n).

**Paid.** The table stops at `MAX_TRACKED` (100 000) and an IP past it is
written without being tracked, which is what its first attempt costs anyway; a
sweep runs at most once a second. Test: more IPs than the cap → size capped,
one sweep.

## Medium — data correctness, or stability under load

### M1. Sealed namespaces leak their counts

`crates/web/src/handlers/front_office/packages.rs`,
`crates/web/src/handlers/front_office/explore/list.rs`,
`crates/web/src/handlers/security.rs`.

Readability is filtered *after* SQL paginates: a page can be short, `total`
counts sealed packages, and the security counters include sealed versions.

**Risk.** A reader without the grant learns how many packages a seal hides.

**Plan.** Pass the namespaces the identity can read into
`list_packages`/`count_packages` as a `WHERE` filter instead of
`retain_readable` afterwards; same for the security counters; tests in
`namespaces_and_visibility.rs` and the Postgres suite. **Effort** M.

**Paid for the listings.** `Readable::scope` turns the readable set into a
`ReadableScope` (the registry default, the namespaces that decide in config
order, the granted packages), carried by `ExploreFilter::readable` and
`PackageFilter::readable`. Postgres applies it in the `WHERE` of the explore,
package-list and both count queries (a `jsonb` parameter and one predicate,
`readable_predicate`); the in-memory repository applies `ReadableScope::contains`.
The explore cache key carries a digest of it. The matrix that holds `Scope` to
`resolve` now holds `ReadableScope` to it too, and a Postgres test checks
page and total against a sealed namespace, a package grant inside it, a
proxied-only row and a `%` in a prefix.

Fixing the total exposed an older defect it had been hiding: since #404 the
explore catalogue was filtered by `releases:read`, so a caller holding only
`catalogue:browse` — the verb that opens it — saw an empty page, and the heavy
authz positive control passed on the leaked total. The readable set is now
built per verb (`readable_set_for`); explore filters by `catalogue:browse`, and
the control fails on an empty page whatever the total says.

**M1b, still open: the verdict summary's counts** (`handlers/security.rs`,
`verdict_summary`). A seal withdraws `quarantine:read` (it is not in the
administrative floor), but the per-registry counts include versions under
sealed namespaces. Retiring it needs a `Readable` built for `quarantine:read`
(today `readable_set` builds it for `releases:read` only) and a count of the
verdict store filtered by the same predicate. Only quarantine officers see
these numbers. **Effort** M.

### M2. Three caches clear wholesale when full

`crates/adapters/src/db/read_cache.rs`, `crates/adapters/src/db/artifact_meta.rs`,
`crates/core/src/services/explore_cache.rs`.

**Risk.** A cache cliff: near the size limit each overflow sends the whole load
to Postgres or the upstream at once, and `explore_cache` loses its
stale-on-error fallbacks with it.

**Plan.** LRU eviction (the `lru` crate is already in the lock file at the
`deny.toml` floor), an eviction counter per cache; check with `soak` and
`breaking-point`. **Effort** S.

**Paid.** `batlehub_core::services::bounded_map::make_room`: past the cap
the entries that can no longer answer go first (expired reads, lapsed touch
throttles), then the oldest half, picked in O(n) with `select_nth_unstable`.
No new dependency. The three caches use it.

### M3. Deleting a Maven version refunds one file's bytes

`crates/core/src/services/local_registry/lifecycle.rs`.

Only the main key's size goes back to the publisher's quota, not the POM,
sources or javadoc.

**Risk.** A publisher's byte counter only climbs and eventually hits its cap
with nothing stored.

**Plan.** Sum every key of the version; test publish-three-files-then-delete →
counter back to zero; decide whether to offer a recount command for existing
counters. **Effort** S (M with the recount).

**Paid.** The refund adds `stat_by_prefix("{key}/")` — every file under the
version — for a Maven registry, read before the bytes are dropped. Test:
publish, store a jar and a sources jar, refund = their bytes; a sibling
version's files are not counted.

### M4. Two RPM NEVRAs share one storage id

`crates/web/src/handlers/proxy/repo/publish.rs`.

`(epoch 389, ds-base)` and `(epoch 0, 389-ds-base)` map to the same file. The
sidecar detects it and the second publish is a `409`, so nothing is served
wrongly, but the first name blocks the second.

**Plan.** An epoch separator no RPM name can contain (`:`), a storage-key
migration of the epoch-bearing objects and their sidecars, a one-release read
fallback on the old key. Needs a short RFC. **Effort** L.

**Paid** by [RFC 0054](/rfc/0054-rpm-epoch-storage-path): a non-zero epoch
is its own path segment, `packages/<epoch>/<nevra>.rpm`, which no name can
reach since no field may contain a `/`; a background migration moves the
legacy objects, and their old path is served for one release. Test:
`crates/web/tests/rpm_epoch.rs`.

### M5. Duplicate fills

`crates/core/src/services/proxy/handle.rs` (TTL registries) and
`crates/core/src/services/proxy/attestations.rs`.

Two replicas can both fetch one cold artifact under a TTL; attestation fetches
have no single-flight and no negative cache.

**Risk.** Doubled upstream cost; a retry burst can spend the GitHub API budget
and turn attestations off for everyone.

**Plan.** Measure `batlehub_proxy_fill_*` and the budget gauges first. Then a
single-flight per digest for attestations (the `FlightGuard` pattern in
`upstream_detail/coordinator.rs`) with a short negative cache, and tell
expired from absent in the TTL fill check. **Effort** S + M.

**Paid.** Attestations: the single-flight of the discovery read
(`UpstreamDetailCoordinator::claim`) joins a running lookup, and a `404` or an
empty `200` is cached for `negative_ttl_secs` under a key read only fresh —
RFC 0052 rules 6 and 7 as written, which the first implementation had marked
"partly". TTL registries: the miss path tells an expired copy from an absent
one, so only an expired copy skips R5's "already stored by another replica?"
check. Tests for both fail without their fix.

### M6. The Go release document is read whole, then capped

`crates/adapters/src/registry/godist.rs`.

**Risk.** A hostile upstream sends an unbounded body into memory.

**Plan.** Cap while streaming; test with a body of limit + 1 bytes.
**Effort** S.

**Paid.** `fetch_document_bytes_within` reads chunk by chunk and stops past
the cap (and refuses a `Content-Length` over it up front); godist and mise-java,
which had the same read-whole-then-cap, use it.

## Low

| # | Where | What would retire it | Effort |
| --- | --- | --- | --- |
| L1 | `adapters/registry/http_client.rs` — `plain` hop count | Thread the hop count from the credentialed client into `plain`, so a chain takes the exact limit, not up to twice it. | S |
| L2 | `adapters/registry/nuget/client.rs` — semver1 | Read the SemVer 2.0.0 hive from the upstream's service index when it has one. | S |
| L3 | `adapters/vulnerability/osv.rs` — `Retry-After` | Parse the HTTP-date form (`parse_http_date` exists). | S |
| L4 | `adapters/vulnerability/osv.rs` — name decoding | Percent-decode the name; harmless today, crates.io names never need it. | S |
| L5 | `core/services/protocols/devfile.rs` | A real YAML parser; there is no YAML crate in the tree, so weigh it against `cargo deny`. | M |
| L6 | `core/services/protocols/mise_versions.rs` | Drop unreadable lines in `strip_versions_toml` under `deny_missing_timestamp`. | S |
| L7 | `core/services/proxy/handle.rs` — revalidation | A conditional GET on the stored ETag. | S |
| L8 | `core/services/metrics.rs`, `server/src/watcher.rs` | Make thresholds configurable at the first operator who needs it; otherwise move to an ADR. | S |
| L9 | `web/handlers/proxy/helm.rs` | Cache the rendered index by blocked-set fingerprint for `metadata_ttl` (RFC 0029 §4.4) when a fleet's `repo update` shows in the profile. | S |
| L10 | `web/handlers/proxy/mise_versions.rs` — air gap | Blocked on RFC 0043 §4.3: a bundle cannot carry this index yet. | — |
| L11 | `web/handlers/proxy/mise_versions.rs` — GET only | Widen if a client POSTs elsewhere; otherwise move to an ADR. | S |
| L12 | `web/handlers/security_console.rs` | Page the `SOC_VERDICT` holds past the limit. | S |
| L13 | `cli/src/local/suggest.rs` — plugin list | Turn the manual grep at each mise bump into a test over the embedded Lua. | S |
| L14 | `cli/src/cli/java.rs` | Prune older CLI versions' engine directories at start, keeping the running one. | S |
| L15 | `ui/src/components/admin/ConfigReadOnlyView.vue` | An event from `CodeBlock` instead of polling for the line. | S |
| L16 | `ui/src/lib/configLocate.ts` | A span-preserving TOML parser for inline tables. | M |
| L17 | `ui/src/pages/HomePage.vue` | Measure the name's width instead of a length threshold. | S |
| L18 | `web/lib.rs` (`audit_client`), `web/services/reload/routing.rs` (`VulnDbMap`), `web/handlers/proxy/mise_versions.rs` (`archive_client`) | Found by the H1 audit: reqwest's default or `limited` redirect policy, no SSRF guard, on operator-configured URLs. Build them as `UpstreamClient`s. | S |
| L19 | `adapters/registry/terraform/client.rs` | Found by the H1 audit: the ssrf path's `plain` client has no `public_only_dns`, so the address checked can differ from the one dialled (DNS rebinding), and it drops TLS and proxy options. Build it with `no_redirect_client_pair`. | S |

## Order

M1b (verdict-summary counts) waits on the `quarantine:read` readable set. Low as the code is next touched.
