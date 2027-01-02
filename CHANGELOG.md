# Changelog

All notable changes to BatleHub will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

---

## [Unreleased]

### Upgrade notes (read before upgrading from 1.11.x)

This release turns team namespace claims into organisations (RFC 0015-bis).
Four things to know before upgrading:

1. **Drain the 1.11 replicas before migration 076 runs.** A 1.11 replica
   left running keeps writing namespace claims to `team_namespaces`, which
   this release no longer reads, so a claim made there is silently lost.
2. **Rolling back to 1.11 needs a database restore.** Migrations 075 and 076
   ship in the same release as the migrator change that lets a binary start on
   a database one migration ahead of it, so a 1.11 binary refuses to start on
   the migrated database. Take a backup before upgrading; a rollback restores
   it (losing every organisation, membership and publish made since) and
   removes any `org_grants` key from the config, which 1.11 refuses.
3. **Every claim becomes an organisation with no owner.** One per group, the
   group as `maintainer` with its role's permissions **pending**: its members
   publish and read exactly as the claim let them, and gain the role's own
   permissions only once an owner or an administrator confirms the role. The
   packages under a claim keep their per-package owners until they are handed
   to the organisation. **Administration → Organisations** lists the ownerless
   ones: name an owner for each (**Add owner**), then **Hand to the org**.
4. **The namespace claim routes are deprecated** and answer for one more
   minor release, with a `Deprecation: @1796342400` header and a `Link` to
   `/api/v1/orgs`: `/api/v1/admin/registries/{r}/namespaces*` and
   `/api/v1/me/namespaces*`. `batlehub-cli namespace list|claim|remove` and
   `me namespaces` print a warning. `/my-namespace` and
   `/admin/access/team-namespaces` redirect to the new pages.

Two behaviours change for existing estates: a claim-group member who does not
own a package can no longer change its visibility (that takes `owners:write`
at the package, which an organisation's owners hold), and once an
organisation's packages are handed to it, every maintainer may publish the next
version of any of them, not only the package's first publisher.

**Local RPM registries with epoch-bearing packages (RFC 0054).** A package with
a non-zero `Epoch:` moves from `packages/<epoch>-<nevra>.rpm` to
`packages/<epoch>/<nevra>.rpm`. The proxies (not the scan workers) move the
stored objects in the background, at start and every 15 minutes, and log
`rpm epoch migration: <registry>: done, moved <n>`. Until then an epoch-0
publish that shares an old file name answers `409`, retry after the `done`
line. Watch `batlehub_rpm_epoch_legacy_objects{state="pending"|"held"}`: the
old path is served for this release only, so both must read 0 before the next
upgrade. An object reported `held` is removed with
`batlehub-cli rpm-set-aside delete <id> -r <registry>`; the rpm registry page
gives the remedy for each warning.

**Do not skip this release on the way to the one that audits publishes
(RFC 0057).** It reads an audit row whose action it does not know (one a newer
version wrote) as `other`, with the stored text in `action_raw`, instead of
failing the audit-log list, the export, sealing, retention and erasure for its
whole range. That is what lets a later release add the `publish` action and
still be rolled back to this one. A replica older than this one must not run
beside that later release. `batlehub_audit_unknown_action_rows_total` counts
the unknown rows read.

**Actions OIDC `{ref_name}` renders a tag as `tag~<name>`.** It used to strip
`refs/tags/` like `refs/heads/`, so a tag `main` received the group of the
`main` branch. A grant written on a tag's group (`ci/v1.2.3`) now needs the
new spelling (`ci/tag~v1.2.3`); branch groups do not change.

### Security

- **Helm: a chart could take over another chart's download.** A file name
  reads more than one way (`redis` at `7-1.0.0` and `redis-7` at `1.0.0` are
  both `redis-7-1.0.0.tgz`), the download served the shorter name first, and
  helm checks no index digest on a pull. A publish whose file name is already
  another chart's is now `409`, and a file name two held charts share is
  served for neither.
- **conda: the same take-over by file name.** `scikit` at `learn-1.3.0` spelled
  `scikit-learn`'s file, and the download answered with the first package that
  matched. A version or build containing `-` is refused at publish, as conda
  itself does, and the file name is read back from the right.
- **Go `.info`/`.mod`, npm version objects and the Terraform provider download
  document were served on the listing grant.** A caller holding
  `releases:list`, or `releases:read` on one version only (RFC 0017), read
  them for every version, blocked ones included. They now pass the artifact's
  own gates with `releases:read`.
- **cargo: the registry credential went to the host `config.json` names.** The
  `.crate` download carried the bearer token and `custom_header` to an
  off-origin `dl` host, with no private-address check. Downloads now go
  through the SSRF guard: credentials only on the API and index origins, every
  other hop public and anonymous. A private registry whose download host is a
  third host that wants the token no longer receives it.
- **Actions OIDC: a tag earned the group of the branch it is named after.**
  See the upgrade note above.

### Added

- **`next` images**: every push to `main` (a merge or a direct push) pushes
  `ghcr.io/batlehub/batlehub:next` and `next-<sha>`. They are amd64 + arm64,
  signed keyless with cosign, and Trivy-reported. Closing a pull request deletes
  its `pr-<number>` image. A daily `ghcr-gc.yaml` job plans the cleanup of the
  image packages by reachability. It keeps the releases, the ten newest
  `next-<sha>` and open pull requests' images, with their per-arch manifests and
  signatures. It is a dry run for now.
- **`batlehub-cli import nexus`** (RFC 0059 phase 5): copies a Nexus hosted
  Maven, npm, PyPI, NuGet or RubyGems repository into a registry, as the
  caller, through the ordinary publish routes. Assets are checked against the
  digest Nexus reports, versions go lowest first so `versioning.monotonic`
  accepts a whole history, a re-run skips what is already there, and
  `--since` resumes. The Nexus credential never reaches the server.

- **Nexus REST API** (RFC 0059 phases 3–4): `/service/rest/v1/` answers
  `status`, `repositories`, `components`, `assets`, `search`, `search/assets`
  and `search/assets/download` for the registries that declare a Nexus name,
  so a script that fetches "the latest jar" from Nexus keeps working. Components
  are the locally published versions, filtered as the native listings are.
  `POST /components` uploads a Maven, npm, PyPI, NuGet or RubyGems component
  through that format's own publish path, and `DELETE /components/{id}`
  deletes one.

- **Nexus Repository URLs** (RFC 0059 phases 1–2): with `[compat.nexus]`
  enabled, a registry answers the Nexus repository names it declares in
  `[registries.compat] nexus`, so `…/repository/npm-group/` keeps working for
  npm, Maven, pip/twine, NuGet, gem, go, apt, dnf, conda, cargo, Composer and
  a `raw` proxy. The documents it serves advertise URLs under
  the same prefix, so credentials scoped to it keep being sent. Main host only,
  off by default.

- **Filter the package catalogue by group** (RFC 0059 phase 0): a Maven
  `groupId`, an npm scope or a Composer vendor, matched exactly, in the
  console's **Group** field and as `GET /api/v1/explore/packages?group=`.

- **rpm: remove a pair the epoch migration set aside** (TD-0011).
  `DELETE /api/v1/admin/registries/{registry}/rpm/set-aside/{id}` and
  `batlehub-cli rpm-set-aside delete`, `releases:delete` at the instance
  tier; refused for a package the registry serves or one the migration still
  moves.
- **Organisations** (RFC 0015-bis). An organisation owns namespaces on local and
  hybrid registries, across registries, and has members — users and
  identity-provider groups — with an `owner`, `maintainer` or `member` role
  whose permissions apply at each of its namespaces. Under an attached
  namespace only its maintainers and owners write, whatever a registry-wide
  grant says; a release bot passes through a TOML grant written on the
  namespace itself. Creating one (`orgs:create`) and attaching a prefix
  (`namespaces:claim`) are administrator-only unless a grant opens them. The
  TOML stays the floor: a seal and the new `org_grants = false` switch the
  roles off on a namespace, and its `visibility` caps the organisation's
  default. `team` visibility now means the organisation's members, labelled
  *Organisation*; `private` joins it on packages. The console gains
  `/orgs/<slug>` (packages, members, namespaces, settings), `/me/orgs` and
  **Administration → Organisations**; the API `/api/v1/orgs*`,
  `/api/v1/me/orgs` and `/api/v1/admin/orgs`; the CLI `org` and `me orgs`. See
  [Organisations](docs/use/organisations.md) and
  [Access control § Organisations](docs/guide/access-control.md#organisations).

- **The `huggingface` registry kind** (RFC 0058). `hf`, `huggingface_hub`,
  `transformers` and `datasets` read models and datasets through the instance
  with `HF_ENDPOINT` set to the registry: proxy mode caches files from
  `huggingface.co`, Xet-stored files included (the instance answers `hf_xet`
  as the CAS and checks every file against its Xet hash before the last
  block is released); local and hybrid modes host repositories that
  `hf upload` publishes to. Pickle weights are refused or warned per
  `[registries.huggingface]`, and the console shows each commit's licence,
  gate, cached size and integrity check. Xet reads need a
  `[server.signed_urls]` secret. See
  [Hugging Face](docs/registries/huggingface.md).

### Changed

- **Versions are ordered by each format's own rules** (RFC 0059 phase 0):
  Maven's `ComparableVersion`, PEP 440, RubyGems, `dpkg` and `rpmvercmp`,
  where one generic order was used before. This changes, for those five
  formats, the console's version table and which version a package page opens
  on, the synthesised Maven, PyPI and RubyGems listings, Maven's
  `<latest>`/`<release>` after a block, retention's protected newest stable
  version, and `versioning.monotonic`. `monotonic` now accepts versions the
  generic order could not read and refused: a PyPI `1.0rc1` after `0.9` or
  `1.0.post1` after `1.0`, a gem `1.0.a` after `0.9`, a Maven `1.0-sp1` after
  `1.0`.

- **rpm: the epoch has its own storage path segment** (RFC 0054).
  `(389, ds-base)` and the Fedora package `(0, 389-ds-base)` no longer share
  `packages/389-ds-base-….rpm`, so both publish; the existing objects are
  migrated in place (see the upgrade notes).
- **Every kind: memory ceilings** (RFC 0058 §12). A `no-store` artifact above
  `[limits] no_store_buffer_bytes` (32 MiB) is refused instead of buffered
  whole; raise the setting where a registry needs more. The post-fill read for
  SBOM and README extraction stops at the new `[worker] scan_max_bytes`, whose
  default is today's scan cap, so neither is extracted above it; the scan
  worker records `skipped: too large` for such a file, which follows the
  `scanner_error` mode. `[server] memory_limit_bytes` (else the cgroup's)
  sizes one transfer budget shared by fills, Xet ranges and upload parts.
- **New config warnings** (RFC 0058 §4.3, §12). `storage.s3-part-ceiling`
  fires for a registry whose artifact limit is above 83.9 GB on S3, and such a
  file is now refused before its first byte instead of after a complete fill;
  the warning becomes a load error in the next release. `security.scan-buffer`
  fires when the worker scans bytes in a pod too small for its buffer, which
  the default chart is when a byte scanner is configured.
- **`license_gate`: a denied licence refuses any expression naming it.**
  `deny = ["GPL-3.0"]` now refuses `MIT OR GPL-3.0` and `GPL-3.0 AND MIT`,
  on every kind: an alternative no longer opts a package out of the deny
  list. A Hub model card listing several licences is read the same way. A
  licence with a `WITH` exception stays its own entry; the allow list is
  unchanged (a compound expression still matches no bare entry).
- **`batlehub_proxy_fill_active` has a `registry` label** (RFC 0058 §10.1).
  A query or alert on the bare series now sees one series per registry: use
  `sum(batlehub_proxy_fill_active)` for the old per-replica figure. New beside
  it: `batlehub_proxy_fill_bytes_in_flight{registry}`, the bytes running fills
  have received so far.
- **Dependencies, 2026-12-08.** In-range bumps across the Rust workspace, `fuzz/`,
  `ui/`, `docs/` and the mise toolchain (pnpm 11.29). Majors: `tikv-jemallocator`
  / `tikv-jemalloc-ctl` 0.8 (jemalloc 5.4), `metrics` 0.25 with
  `metrics-exporter-prometheus` 0.19, `serde-saphyr` 3, `puppeteer-core` 26.
  `tikv-jemalloc-ctl` 0.8 no longer depends on `paste`, so the `patches/paste`
  shim (RUSTSEC-2024-0436) is gone. The yanked `pin-project-lite` 0.2.18 and
  `sha2` 0.11.2 left the lockfile. TypeScript stays on 6: `typescript-eslint`
  supports `<6.1.0`.
- **Dependencies, 2026-12-24.** In-range bumps across the Rust workspace,
  `fuzz/`, `ui/` and `docs/`. `ammonia` 4.2.7 closes RUSTSEC-2026-0716 (XSS
  through namespace handling on `set`), and a `semver >= 7.8.6` override closes
  GHSA-rfgr-cjwv-66j6 (ReDoS) under `@hey-api/shared`, which pins 7.8.4. Majors:
  `quick-xml` 0.43, `mermaid` 13 (docs), pnpm 12. TypeScript stays on 6:
  `typescript-eslint` 8.77 still supports `<6.1.0`. Mermaid 13 draws every
  diagram as `<svg role="img">`, so the docs build now names each one after
  the heading it sits under (an `accTitle:` line, unless the fence has its
  own), and its labels are set to the 13 px Body step.

## [1.11.0] - 2026-11-30

### Upgrade notes (read before upgrading from 1.10.x)

The upgrade is rolling. Five changes can make a deployment that worked on
1.10 refuse to start or answer differently, each detailed below:

1. **`[cache] type` is checked at load.** A value other than `memory`,
   `postgres` or `redis` used to fall back to `memory` with one `WARN`; the
   server now refuses to start. Fix the spelling before upgrading — with
   several replicas, the old fallback meant each one had its own cache.
2. **`generic` registries: `*` in `path_allow` no longer crosses `/`.**
   Write `**` where a hand-written rule relied on it, or those paths answer
   `403`.
3. **The Helm chart validates `config` and `credentials.config`** against the
   server's schema and requires Helm 3.15 or later: a values file with a
   misspelt key or a wrong type now fails `helm upgrade`.
4. **The chart is installed from `oci://ghcr.io/batlehub/batlehub/charts`.**
   `batlehub.dev/charts` never served an `index.yaml` (#423).
5. **Rolling back to 1.10** needs `[stats] dashboard_url` and
   `registry_dashboard_url` removed, which 1.10 refuses. Migration 074 (eight
   redundant indexes dropped) needs no action either way.

### Security

- **The Setup Guide's Go and Composer snippets fetched around a refusal**
  (#444). `GOPROXY` ended in `,direct` and `GONOSUMDB` was `*`, and the
  `composer.json` left packagist.org enabled: a package BatleHub refused was
  fetched straight from the upstream. `GOPROXY` now has no fallback except on a
  local registry, private modules get a scoped `GONOSUMDB`, and packagist.org
  is turned off — as `batlehub-cli setup` already did; a test compares the two.
- **Composer `dist.url` reached any host with the upstream credential**
  (#424). The URL comes from the p2 document; it is now fetched through the
  same SSRF guard as PyPI, so the credential goes only to the configured
  origin and every other hop must be public.
- **Open VSX: attaching a signature skipped the namespace and owner gates**
  (#424), since the publish grant is registry-wide. They now run, and
  replacing an existing signature needs `releases:overwrite`.
- **PyPI's JSON route checked the grant before normalising the name** (#424),
  so a namespace seal on `acme-internal` did not hold for `Acme_Internal`.
- **Namespace handlers asked a narrower check than the permission engine**
  (#437); they now go through it, with one anonymous refusal shape.
- **Dependencies:** `cookie` 0.16 substituted by a re-export of 0.18.3
  (RUSTSEC-2026-0594, `patches/cookie`; the vulnerable `PrivateJar` was never
  compiled), `curve25519-dalek` 5.1.0 (RUSTSEC-2026-0620), `yara-x` 1.25.0 in
  the worker images.

- **A signed download URL minted for a user id holding a `:` came back as
  another identity** when no provider vouched for the id: the verifier read
  `a:b` as user `b` of provider `a`. A bare id is now written `:<id>`, and
  tokens minted before keep verifying. Found by `fuzz_signed_url`.
- **The mise wire accepted `.` and `..` as a host**, which then landed as a
  segment of the air-gap sink path (`/_air-gap/unmirrored/./…`). A host with
  an empty label is now refused as malformed. Found by
  `fuzz_mise_wire_target`.
- **A `?` or `#` in a package name, version or file name reached the
  upstream URL of 22 registry kinds** — the same defect as the forge one
  below, everywhere else. `%3F` / `%23` arrive decoded, and the npm, PyPI,
  cargo, Go, Maven, NuGet, RubyGems, conda, Composer, Terraform, Open VSX,
  VS Code Marketplace, nix, rustup, SDKMAN, Node.js, deb, rpm, pacman, apk,
  JetBrains and generic clients interpolated them raw: the upstream was asked
  about `pkg@1.0.0` for a request the rules judged as `pkg@1.0.0?`, so **a
  block on a version was bypassed by appending `%3F` to it**. A `400` now
  refuses both in a coordinate bound for an upstream, except where a kind
  puts one there itself: a forge's tag may hold `#` (the GitHub, Forgejo and
  GitLab clients encode it, so such a release is still served), SDKMAN,
  devfile and the JetBrains Marketplace name a document with the query their
  handler composes or relays, and Galaxy
  addresses a role as `role#<id>`. Every upstream client sits behind a guard
  that applies the same rule for the paths that skip the service's edge
  (warming, the scan worker, the upstream audit), and a test aims each kind's
  real client at a recorder to keep it so
  (`server/src/name_injection_probe.rs`).
- **Forge API reads could ask the forge about another repository than the
  one authorization checked** (inkdex VULN-SSRF, CWE-918; reported and fixed
  in PR #304). actix decodes `%3F` and `%23` in a path parameter and
  `validate_path_safe` lets `?` and `#` through, while the Forgejo and GitHub
  clients built their upstream URLs unencoded: `/proxy/<forge>/org/secret%3F/tags`
  was authorized as `org/secret?` and sent, with the instance token, as
  `/repos/org/secret`; a ref like `main%3Fx=1` injected a query. Every
  user-derived segment of those URLs is now percent-encoded (GitLab already
  was), and the forge API routes refuse an owner or repository that is not
  `[A-Za-z0-9._-]` with a `400`. A tag such as `name@1.2.3` is now sent as
  `name%401.2.3`, which GitHub answers on the API, the archive and the raw
  host alike.

### Added

- **Package allowlist** (RFC 0051): a `package_allowlist` rule serves only the
  packages listed, each optionally pinned to version ranges, and refuses the
  rest before any upstream fetch, on every read funnel and in listings. Names
  match the way the ecosystem spells them (PyPI normalisation, NuGet case,
  Go module case), a trailing namespace separator lists a whole scope, and the
  config refuses a malformed range and warns on a range over a mostly
  non-semver ecosystem. Documented in
  `docs/guide/security-gates.md § package_allowlist`.
- **GitHub attestations through a `github` registry** (RFC 0052):
  `GET /proxy/{registry}/repos/{owner}/{repo}/attestations/{digest}` answers
  mise's provenance lookup with every bundle inlined, so
  `github-attestations` verification works through the proxy. The registry
  list reports `attestations`; `setup apply` writes the anchored rule for it
  and for a `generic` mirror of Sigstore's TUF repository, which
  `registry suggest` now proposes beside any `github` registry. Measured with
  mise 2026.11.3 and later.
- **mise bootstrap rules** (RFC 0053): the conflict line names the fix when
  `MISE_URL_REPLACEMENTS` points at this server, the config warns when the
  mise table has no `mise-versions` rule, and `setup` counts a client as
  installed when a mise config declares one of its tools (`(mise: …)`).

- **`[console] accepted`**: a registry left unprotected on purpose
  (`coverage:<registry>`) or a config warning read and kept
  (`warning:<code>`) is no longer `ATTENTION` on the console; it stays
  named, marked as accepted, and the warning is logged at `INFO`. In the
  config so an acknowledgement is reviewed and shared; a typo is refused at
  load.

- **The security console is a space of its own** (RFC 0050): `/security` has
  its own sidebar — an overview, *Triage* (holds, findings, flags, exposure)
  and *Follow-up* (trends, coverage, scanners & worker) — and opens on a status
  strip that says, per domain, whether anything needs attention, then the few
  items that need a decision. A source that does not answer reads `UNKNOWN`,
  never `OK`. New: **daily trends** (`security_daily`, kept
  `[stats] security_history_retention_days`, 90 by default), **coverage** of
  every registry, protected or not, and **scanner and worker health** (live
  workers, the remaining queue, each scanner's last success and error class,
  the OSV breaker). `batlehub-cli security status` prints the same lines, with
  an exit code for scripts.
- **Instance security** (`/admin/instance-security`): rejected sign-ins, bans,
  tokens used from a new address, static tokens stored in clear, expiring
  exemptions and the security warnings of the configuration, in one admin
  section; *Blocked accounts & addresses* moved into it. A static token
  without an `$argon2` prefix now raises `auth.plain-static-token`.
- **The admin dashboard says whether anything security-wise is wrong**: holds,
  flags, scanners and the security config warnings, one line each, for the
  verbs the viewer holds.

- **`registry suggest --mise` knows eight more vendor hosts** (RFC 0047
  phase 2): `hashicorp-releases`, `hashicorp-api`, `k8s-dl`,
  `apache-archive`, `openshift-mirror`, `julia-dist`, `docker-dl` and
  `android-dl` (`dl.google.com/android/`, beside the `godist` kind on
  `/go/`), each with one literal product prefix per tool and its mutable
  documents under `revalidate`. A tool on a `storage.googleapis.com` or S3
  bucket gets a mirror of the locked file's directory, plus the version list
  mise reads from the same bucket, instead of the one file.

- **A JSON Schema for the config file, for editors** (RFC 0049). One
  `#:schema` line at the top of `config.toml` and an editor built on taplo
  (Even Better TOML in VS Code) completes keys and flags a mistyped one as you
  type. Each release attaches `config.schema.json` (a complete file) and
  `config-layer.schema.json` (a credentials file or any other layer, where
  nothing but an enum's tag is required), covered by `checksums.txt`;
  `batlehub dump-config-schema [--layer]` prints the schema of the exact
  binary. The example configs carry the line, and CI checks them and every
  `deploy/helm` render against the schema with taplo.

- **Scan visibility and admin views (RFC 0044).** Lists and the package page
  show where each version stands in scanning (`scan_status`: queued, scanning,
  failed, scanned · verdict), at the caller's tier; the package page has
  Overview, Versions, Security and Administration tabs. New admin pages:
  **Scans** (`GET /api/v1/admin/scans`: the queue, failures, verdicts by
  state), **Findings** (`GET /api/v1/admin/findings`: findings across the
  registries where you hold `findings:read`, by finding or by advisory, with
  [Exempt…]) and one page per **registry** (`GET /api/v1/admin/registries/{name}`:
  health, scanning, suggestions and an allow-listed view of its
  configuration). The verdict endpoint carries `scan_status` and, for
  `quarantine:read` at the instance tier, `next_rescan`. The Scans page and
  `next_rescan` follow RFC 0042's verb model (`quarantine:read`, instance
  tier), not `system:read`.
- **Fixed, from the review of #311**: RFC 0042's verdict listing and summary
  honour namespace and registry seals; `encode_path` makes a dots-only
  segment inert (`%2E%2E` was decoded back to `..`); the request-path
  access-event flush is bounded to 2 s and a connection failure is not
  retried row by row; the mise listing honours `deny_missing_timestamp`; the
  inkdex job fails without its token.
- **`[stats] dashboard_url` and `registry_dashboard_url`**: [Monitoring ↗]
  links on the Dashboard and on each registry page, validated at load and
  reloaded without a restart. **An older release refuses a config that sets
  either key**: remove them before rolling back. The shipped Grafana dashboard
  gains a `registry` variable; re-importing it overwrites local edits.

### Changed

- **Console, after the 2026-11-27 critique** (#428): the dashboard's security
  line follows `/security`'s rule, so it no longer says Holds/Scanners OK when
  no registry is protected; *Access check* is a form and a not-found says what
  to try next; the Setup Guide opens on the last tool used; "Download via
  proxy" and "Fetch this version" are named by outcome; on a phone a code
  block's Copy button no longer covers the code.
- **Infrastructure errors answer a fixed `503` body** (#437) instead of the
  database or storage error text.
- **Package lists stop counting a version's downloads at 10 000** (#434), so a
  very popular version reads `10000` there, with `access_count_capped: true`
  in `GET /api/v1/packages`. `blocked_versions` is served from the read cache.

- **The admin shell has no tab strips** (RFC 0050): the sidebar was repeated as
  tabs on twenty pages. Its groups now collapse, and the browser remembers
  which you opened; on a phone the menu lists every page. *Scans* and
  *Findings* moved to `/security/scanners` and `/security/findings`, *Access
  check* is Authorization's *Explain* panel, *Blocks* is under Instance
  security; every old address redirects, query and anchor kept. Reason codes,
  flag effects and audit actions read as translated labels with the raw code
  beside them, and dates read `2026-11-16 17:44` everywhere.

- **`generic` registries: `*` in `path_allow` no longer crosses `/`**
  (RFC 0047 §15 Q7). Only `**` does, so `go*` admits
  `go1.25.4.linux-amd64.tar.gz` and no longer `go1.25/sub/file`. **A
  hand-written `path_allow` that relied on `*` crossing a separator now
  answers `403` for those paths**: write `go*/**` (or whatever `**` form
  names the subtree) instead. The change fails closed — nothing is admitted
  that was refused — and touches `generic` only; `deb`, `rpm`, `pacman`,
  `jetbrains` and `apk` keep the old matching. A `revalidate` entry is
  checked against `path_allow` the same way.

- **The Helm chart validates `config` and `credentials.config` against the
  server's config schema** (RFC 0049). A values file with a misspelt key
  where the server refuses unknown keys, a wrong type, an unknown enum tag or
  a fraction on an integer field now fails `helm install` / `helm upgrade` /
  `helm template` instead of a pod that does not start; nothing is required,
  since either file may hold any part of the config. **An upgrade can now
  refuse a values file that installed before.** Helm 3.15 or later is
  required (tested from 3.15.2 to 4.3.1). To turn the check off:
  `--skip-schema-validation` (Helm 3.16+), or
  `spec.source.helm.skipSchemaValidation: true` in an Argo CD Application
  (2.14+).

### Fixed

- **Registry lists left out registries read through a grant** (#437):
  `/api/v1/registries` and the console now include a registry the caller
  reaches only through a grant, and `/admin/registries` fills the type and
  mode of the hybrids the legacy access table omits (#428).
- **Both VSIX publish routes notify subscribers** (#437); one of them did not.
  `batlehub-cli` reads subscriptions with the server's event names.
- **Config hot reload is tested on a real inotify watch** after `notify` 9
  (#424), so a backend change in what it emits cannot silently stop reloads.

- **`mise_java`: a vendor URL whose host is `.` (`https://./t7[`) was
  addressable**, and its index key began with a dot segment. The nightly fuzz
  run found it; `host_path` now refuses a host with an empty label.
- **Console:** Exposure filters as you change them, like every other console
  page (no *Apply*); Simulate names its verb field *Verb*, as Explain does; on
  Health, *Clear cache* comes last, after the safe action; the `npm` type
  badge no longer uses the crimson reserved for a view's primary action. A
  `flags:read`-only viewer reads who can see a version's downloads rather
  than a link to a page they cannot open.

- **Helm chart: an integer set from a values file rendered as a float, and the
  server refused to start.** Helm reads every YAML number as a float64, so
  `config.audit.access_retention_days: 30` reached `config.toml` as `30.0`.
  The chart turned back only the integer fields it listed, and 58 of 77 were
  missing (`audit.*`, `worker.*`, `database.min_connections`,
  `registries[].retention.*`, `security.*`, notification timeouts and more);
  `credentials.config` was converted for two fields only. Both files now go
  through one pass that turns every float with no fractional part into an
  integer, so there is no list left to fall behind the config. The one real
  f64 (`upstream_audit.outage_ratio`) is unaffected, since serde reads `1` as
  `1.0`, and a float with a fraction (`30.5`) is no longer truncated but
  reaches the server, which refuses it. A `--set` workaround can be dropped;
  `helm-lint.yaml` renders a values file across every shape the config has
  to keep it so.

- **A personal access token sent over HTTP Basic resolved to anonymous.**
  pip, and mise reading `~/.netrc` for a GitHub/Forgejo/GitLab registry, send
  only `Authorization: Basic`, with the token in its secret half. The static
  token provider has always read that; the PAT provider read `Bearer` only, so
  a PAT configured exactly where a static token works was silently dropped and
  the request went on as anonymous. The PAT provider now reads the token
  from a Basic header too, whatever the user name.

## [1.10.0] - 2026-11-09

### Upgrade checklist (RFC 0041 — read before upgrading from 1.9.x)

RFC 0041 planned two releases, one that *reads* the new reason codes and one
that *writes* them, so that a rolling upgrade never had an old replica meet a
code it does not know. Both ship together in 1.10.0, so the upgrade from 1.9.x
is **not rolling**.

0. **Stop every process of 1.9.x — proxies and workers — before starting
   1.10.0, and never roll back below 1.10.0.** A 1.9.x replica beside a 1.10.0
   one reads `KNOWN_MALICIOUS`, which only 1.10.0 writes, as a read error, and
   serves an unrated advisory that 1.10.0 refuses. Migration `065` is a marker
   and `066` adds the read cache's triggers: once 1.10.0 has migrated the
   database, a 1.9.x binary refuses to start against it, so a `helm rollback`
   is a loud boot failure rather than a silent downgrade.
1. **Check that every worker reaches OSV** (or the configured `api_url`): an
   unreachable or throttling OSV now *holds* a new version instead of reading
   as "no advisory". A version first seen during an outage waits up to 24
   hours on `SCAN_PENDING`, then gets `SCANNER_ERROR`, which the maturity
   bypass does not serve. `batlehub_scan_jobs_deferred` shows the jobs
   waiting.
2. **Decide `unknown_severity` per registry before starting**, or accept
   `"high"`. An advisory with no severity is now judged as `high`, so under
   the default `max_severity = "high"` and `mode = "block"` a version whose
   only advisory is unrated is **refused at its next download**, not at its
   next scan (see
   [Security gates § How a finding is rated](https://batlehub.dev/guide/security-gates#severity)).
   A Go registry is where it is most often lowered: the Go vulnerability
   database rates nothing, and `golang.org/x/net@0.22.0` alone carries 17
   `GO-` records with no rated twin. `unknown_severity = "unknown"` restores
   the old judgement on the next read, but it does not undo an escalation an
   unrated finding has already triggered (the escalated severity is stored),
   nor the new per-kind defaults below.
3. **Read the upgrade counts** at the first start: `grep batlehub::upgrade` on
   the logs gives one line per registry, zero included — how many versions
   and cached artifacts hold an unrated advisory. Those are the versions this
   release refuses under `unknown_severity = "high"`.
4. **Check registries in `mode = "warn"`**: they no longer serve OSV `MAL-`
   records, which are `KNOWN_MALICIOUS` and always refused. The only way to
   serve one is an administrator's per-version exemption on the gate
   `security_verdict`, which serves it `warned` with `ADMIN_OVERRIDE`.
5. **Check `cve_gate` rules with `block = true`**, including on registries
   without a `[registries.security]` profile (the Helm
   `values-restricted.yaml` profile has one, now with an explicit
   `unknown_severity: "high"`): they now refuse unrated advisories, and a
   `MAL-` advisory whatever `min_severity` says. Set
   `cve_gate.unknown_severity` to change the first.
6. **`scanner_error = "warn"` or `"ignore"`** on a `block` registry now raises
   the `security.scanner-error-open` config warning: until this release a
   failing OSV served the version silently, and those settings are now the
   only way to keep doing so.
7. **Rescan** each registry whose count in item 3 was not zero:
   `batlehub-cli verdict rescan -r <registry>`, repeated until it queues
   nothing (it reads 1 000 verdicts per state). It re-runs every scanner of
   the registry. Advisories with a CVSS vector then take their computed level
   instead of `high`. That is lower for most, but `critical` for a vector
   scoring 9 or more, so under `max_severity = "critical"` or
   `unknown_severity = "unknown"` a rescan can newly refuse a version.
   Progress is `batlehub_scan_jobs_queued{trigger="rescan"}`. A registry with
   a `cve_gate` and no security profile has no verdicts (`verdict rescan`
   answers 404 there); the periodic SBOM re-scan re-scores it instead, every
   `[vulnerability_scan] interval_secs` (daily by default).
8. **Behind a transaction-mode pooler** (PgBouncer), set
   `[database] listen_url` to a direct connection, or the new read cache
   stays off (see *High availability*). `[database] read_cache = false`
   turns it off on purpose.

### Changed

- **Unrated findings are judged as `high`** (RFC 0041 phase 1, decision 13).
  New key `[registries.security] unknown_severity` (`unknown`, `low`,
  `medium`, `high` or `critical`; absent means `high`), any other value
  refused at load. The stored finding keeps `unknown`; the verdict carries
  the substitute as `judged_as`, shown by the console's verdict panel and
  `batlehub-cli why`. The same level judges a pushed flag rated `unknown`.
  Setting it below `max_severity` on a `block` registry raises the config
  warning `security.unknown-served`; the default under
  `max_severity = "critical"` does not.
- **`cve_gate` has its own `unknown_severity`** (default `high`, decision 16).
  Its refusals now read `blocked: unrated vulnerability GO-… (judged as high
  by unknown_severity; minimum gated severity: high)` and `blocked: known
  malicious package MAL-…`. On a registry with a security profile the key is
  not read, and `security.rule-settings-ignored` names it.
- **OSV `MAL-` records are `KNOWN_MALICIOUS`** (decisions 18, 31, 36): read
  from the id and every alias, always denied, `mode = "warn"` included, and
  lifted only by a per-version `security_verdict` exemption. A finding stored
  before the upgrade is recognised when read, so cached malware is refused
  at its next download with no rescan.
- **OSV severities are read fully** (decision 21): CVSS v2, v3 and v4 vectors
  are scored; a score of 0.0 is `low`; an informational `RUSTSEC-` record
  (`unsound`, `unmaintained`, `notice`) is `low`; a `withdrawn` record is
  dropped; an unrated record takes the rating of its twins (the records it
  names as aliases or that name it).
- **One default severity per finding kind** when a scanner states none:
  malware signals and install hooks `high` (postmortem and socket said
  `medium`; no setting restores it, decision 19), typosquats and transitions
  `medium`, everything else `unknown`. Trivy's own `UNKNOWN` is now judged
  by `unknown_severity`.
- **The verdict's `policy_ref` ends with ` eval=2`** (decision 45): a version
  refused on read is saved once under the new evaluator, so listings,
  `verdict list --state denied`, the rescan by state and the transitions
  counter see it once the rollout is complete.

### Fixed

- A `[registries.security]` profile whose required scanner does not cover
  the registry's kind (the default `osv` on deb, rpm, pacman, jetbrains,
  generic, nodedist, sdkman, terraform, openvsx and the two marketplaces) held
  every version `SCAN_PENDING` for good, `mode = "warn"` included. Such a
  scanner now counts as answered, and the server warns at startup that the
  profile is judged by its other scanners only.
- **OSV fails closed** (RFC 0041 §6.8). A 429, a 5xx, a 401/403/407, a 200
  that is not JSON and a transport error used to read as "no advisory", so a
  throttled or unreachable OSV gave a clean verdict — a known-malicious
  package included. Only a 400, 404 or 422 is still "no data". A 429 or a 5xx
  opens a per-process circuit breaker (its `Retry-After`, or 60 s, at most an
  hour); `next_page_token` is followed, up to 20 pages; an answer over 16 MiB,
  a 21st page, or an SBOM with more than 2 000 component PURLs is a permanent
  `SCANNER_ERROR`.
- **A throttled SBOM re-scan no longer erases stored advisories.** When any
  component's lookup fails, the stored findings are kept and unioned with the
  new ones; removal waits for a pass where every PURL answered.
- **An exhausted scan job no longer drops a denied version's findings.** A
  required scanner that answered before is carried forward rather than marked
  done with nothing, so a lone `SCANNER_ERROR` can no longer be served by the
  maturity bypass. An exhausted rescan or backfill now leaves the verdict as
  it was.
- **A transient advisory-database error defers the job** instead of recording
  `SCANNER_ERROR`: OSV runs first, the job waits (1 minute doubling to 1 hour,
  or the upstream's `Retry-After`) with its attempt given back, for up to 24
  hours. A webhook, a flag or a block-list change promotes a deferred job.
  `batlehub_scan_jobs_queued` now counts only leasable jobs, so a deferral
  does not hold the worker autoscaler at its maximum.
- **An unknown stored reason code or severity no longer fails the read.** A
  code this release does not know reads as `UNRECOGNISED` (always refused,
  `X-BatleHub-Reason: UNRECOGNISED`, the row left untouched); an unparsable
  severity reads as `critical`.

### Added

- **A read cache for the per-download lookups**, kept coherent across replicas
  by Postgres: migration `066` adds triggers that `NOTIFY` a change to a
  block, a flag, a visibility, a token, a user block or a dedup mapping, and
  each replica `LISTEN`s and drops what changed. A cached download now costs
  one statement instead of five to seven, and `POST
  /api/v1/packages/access/batch` one per kind of read instead of four per item
  (200 for 50 items). The cache is on only while the listener has seen its own
  heartbeat delivered; behind a transaction-mode pooler set the new
  `[database] listen_url` to a direct connection, or the cache stays off
  (see *High availability*). Gauges `batlehub_read_cache_live`, counter
  `batlehub_read_cache_invalidations_total`. Without `listen_url` the listener
  holds one connection of the pool. A silently dead listener is noticed by its
  10-second heartbeat, so a stale answer lasts 20 s at most;
  `[database] read_cache = false` turns the cache off.
- `perf/scripts/gate_levels.sh`: what each level of security gating costs a
  request, on the profile harness.
- Reason codes `KNOWN_MALICIOUS` and `UNRECOGNISED`, both always refused, with
  their sections on the refusals page. This release never writes either.
- `batlehub_scan_jobs_deferred` gauge; `ScannerError` classes `rate_limited`,
  `transient` and `permanent` on `batlehub_scanner_errors_total`.

### Security

- **actix stack**: `actix-http` 3.20.3, `actix-web` 4.18.2 and `actix-files`
  0.7.4 fix RUSTSEC-2026-0443, -0446, -0447, -0448 and -0455 (request
  smuggling through chunked trailers, unbounded request decompression,
  hidden-file disclosure through Windows short names).
- **Worker images**: Trivy moves to v0.76.2, which carries `golang.org/x/net`
  v0.62.0 (CVE-2026-78661, HTML parser denial of service) and go-jose 4.1.6
  (CVE-2026-116587, whose `.trivyignore.yaml` entry is gone).
- **The CI supply-chain gate now fails closed** (RFC 0041 phase 2; this
  repository's CI only, nothing ships). Before, postmortem passed a lockfile
  when vuln.mlab.sh did not answer, when the scan was cut at 512 packages, or
  when its only problem was a known-malicious (`MAL-`) package. The verdict now
  comes from `.github/scripts/postmortem_new_risk.py`, run from the pull
  request's base. A pull request fails only on advisories against packages it
  adds or changes. Semgrep `WARNING`s now reach the Security tab. Three `cargo
  test` steps gained `--locked`, and the `npx` tools are pinned.
- **Dependency reputation now blocks a pull request** (RFC 0041 phase 4;
  this repository's CI only, Rust root first, `ui/` a week later). A change
  that adds a typosquat, a package under 7 days old or one with an install
  script, or that moves a dependency to a new publisher, a new install script
  or a release under 7 days old, fails `postmortem — Rust`; a maintainer's
  approving review of the head turns it into a report. postmortem 2.9.2 exits
  0 when GitHub does not answer; the gate now fails instead.
- **Mutation testing on tier 1** (RFC 0041 phase 5; CI only). `mutants.yaml`
  runs cargo-mutants nightly in 8 shards over the code that decides grant,
  deny or integrity (`.cargo/mutants.toml`), and on a pull request over the
  tier-1 lines it changes, reporting the survivors; `task mutants [FILE=…]`
  runs it locally. Its first finding is fixed: a bare-hex SHA-512 checksum
  was verified by no test. The coverage holes of §6.6 (the CLI's report
  renderers, galaxy's client, the JetBrains IDE listings, conda's local
  mode, the UI composables) gained their tests.
- **One required check per workflow** (RFC 0041 phase 6; CI only). Sixteen
  gated workflows now always run, applies its path filter in a first `gate`
  job, and ends with a `<file>.yaml / required` job, so a required check is
  never left "Expected". A Dependabot `Cargo.lock` bump without the
  `full-test` label now fails `test.yaml / required` instead of merging
  untested. The `main` ruleset that requires these checks is added by the
  maintainer.
- **Coverage floors in CI** (RFC 0041 phase 3; CI only). `coverage-report`
  now fails when a path of `.github/coverage-floors.txt` drops below its
  floor, the file read from the pull request's base; `task coverage-check`
  applies the same file. The UI's 80 % now covers the whole of `ui/src`, not
  only the files that have a test. Every gate script under `.github/scripts/`
  has tests, which found four silent failures, now fixed: the mise CVE
  report never asked mise for newer releases (`/dev/null` is not a config
  file mise accepts), `--write-budget` judged the run against the budget it
  had just replaced, `slim_sbom.py --chunk 0|-1` wrote an empty SBOM and
  exited 0, and `vex.py check` read only the first statement of a CVE.

## [1.9.0] - 2026-11-05

### Changed

- **`batlehub-cli` has one table of exit codes** (RFC 0040 §4.6). Every error
  used to be 1. A script can now branch on the code:

  | Case | Before | After |
  | --- | --- | --- |
  | HTTP 401 | 1 | 3 |
  | HTTP 403 | 1 | 4 |
  | HTTP 404, unknown registry | 1 | 5 |
  | HTTP 409 | 1 | 6 |
  | `wait`: waiting cannot help | 1 | 4 |
  | `wait`: timed out | 2 | 8 |
  | `setup`: `conflict` / `ambiguous` / `orphaned` | 3 | 6 |
  | `mise seed` / `mise import` with failures, a bulk operation with failed items | 1 | 7 |
  | a destructive command without a terminal and without `--yes` | ran | 9 |
  | a usage error (no registry for a bare name, an artifact to a terminal) | 1 | 2 |

  No switch restores the old codes.
- **Destructive commands confirm, and refuse without a terminal.** These used
  to run without asking: `version yank`, `admin bulk yank`/`delete`,
  `admin unlist`, `admin cache clear`/`evict`/`coherence`,
  `admin audit-log --purge-before`, `admin users block`, `admin gdpr erase`,
  `admin retention --reclaim`, `admin notifications delete`,
  `auth token revoke`, and `download` over an existing file. They now ask on a
  terminal. In a script they exit 9 and send nothing unless given the new
  global `-y/--yes`.
- **Errors have one shape**: `error: <the server's message>`, a `code:` line
  with its docs link when the server sent a reason code, and an optional
  `hint:`. Before, an error was `HTTP 403: {json}`. With `--format json` the
  error is also written to stdout as `{"error": {…, "exit": N}}`.
- **`-r/--registry` is honoured by every registry filter.** That covers
  `admin flags list`, `exposure`, `air-gap-missing`, `audit-log`,
  `access-check`, `export-audit-log`, `quota list` and `sbom export`, plus
  `verdicts list`/`backfill`/`rescan` and `audit pulls`. They used to declare
  their own `--registry`, and so ignored `BATLEHUB_REGISTRY` and the profile.
- **`admin sbom get/export --format` is now `--sbom-format`.** The global
  `--format` took its name. `admin export-audit-log --format json|csv` is now
  the global option, with the same spelling.
- **`why`, `wait`, `verdicts pullers` and `package readme` take
  `registry/name@version`.** A bare name goes to the default registry.
  `registry:name@version` is still read, with a warning.

- **The CLI's commands are grouped by object** (RFC 0040 §4.4). The `admin`
  catch-all is gone: its subcommands now live under `server`, `cache`,
  `quota`, `ip-block`, `user`, `grant`, `namespace`, `visibility`, `audit`,
  `gdpr`, `sbom`, `notification`, `retention`, `import`, `banner`,
  `exposure`, `flag`, `bundle` and `air-gap`. A version's lifecycle
  (`yank`, `unyank`, `delete`, `pin`, `unpin`, `deprecate`, `undeprecate`,
  `unlist`, `relist`) is under `package`, and every verb takes one
  coordinate or several (`registry/name@version`). The local configuration
  is `profile`.
- **The server's refusal hint names the real binary and the `/` form:**
  ``Run `batlehub-cli why npm/left-pad@1.3.1` for details.`` The CLI still
  reads the `:` form an older server prints.

- **A package's owner can yank and unyank it through the generic lifecycle
  endpoint** (`POST /api/v1/admin/registries/{r}/bulk-yank|bulk-unyank`, and so
  `batlehub-cli package yank`), on the kinds whose native client already lets an
  owner yank: cargo, composer, rubygems, terraform, nuget. The caller must be an
  explicit owner of **every** package in the request; a package with no owner
  counts as not owned, and a mixed request is refused whole. `delete` and `pin`
  stay instance-tier. Rolling the server back removes this permission.

- **`publish` uses the target registry's kind, not the file's extension.** A
  Helm chart `.tgz` used to be detected as npm and sent to npm's route. It now
  goes where the registry says. `-t` is checked against the registry and exits
  2 on a mismatch; it names the kind only for a token that may publish to the
  registry but not list it.

- **`GET /api/v1/packages/access` returns `404` for a package the caller may
  not see**, with the body an unknown package gets. It used to answer
  `200 {can_access: false, reason: "registry not accessible"}`, which confirmed
  that the registry existed. A registry the caller reads only through
  `[registries.grants]` (no `[registries.rbac]` role) is now visible to it, as it
  already was to the download.

### Removed

The old CLI spellings are gone in this release, not kept as aliases for one
more minor version: each one is now a usage error (exit 2). The full old → new
table is in the CLI reference, under *Removed spellings*.

- `admin …`, `version …`, `owners …`, `verdicts …` and `config …`;
- `registry info`, `auth token revoke` and `package versions <registry> <name>`;
- `--csv` (now `--format csv`), `gdpr erase --force` (now
  `--ignore-open-decisions`), `mise plan/export --out` (now `--output`);
- `package list --blocked-only` (now `--blocked`).

Two old spellings stay: `proxy serve --registry` and `vsx verify --registry`
(a URL) remain aliases of `--registry-url` for the editor extensions, and the
`registry:name@version` coordinate is still read, with a warning.

### Added

- **A Terraform provider published here installs** (issue #281). A local
  provider version now takes the publisher's `SHA256SUMS` and its detached GPG
  signature (`PUT /proxy/{registry}/v1/providers/{ns}/{type}/{version}/shasums`
  and `…/shasums.sig`), the download document names both on this host, and
  `batlehub-cli publish <dir>` sends a goreleaser directory's
  `_SHA256SUMS`/`.sig` after the archives. A list that does not match the
  version's manifest is refused with `400`. The signature is verified at
  upload against the namespace's key (`namespace signing-key set`), so a bad
  one is a `400` for the publisher rather than a failure at the first
  `terraform init`. The check covers RSA ≥ 2048 and Ed25519, through
  `aws-lc-rs`, and the `rsa` crate stays banned. A signature the instance
  cannot check is stored with a "stored unverified" answer. Before,
  `terraform init` refused every locally published provider with
  "checksum list has no SHA-256 hash".

- **The TUI speaks the CLI's grammar** (RFC 0040 §4.10). On a version: `w`
  opens a Why pane (`why`'s answer and your refusals of the package), `o` lists
  the owners, `d` deletes, `p`/`P` pin and unpin. `y` and `d` ask first in a
  modal. The login screen writes the `-P` profile and reconnects at once,
  where it used to write `default` and ask for a restart, and the publish
  form runs `publish` itself, after showing the name and version it read.
- **`batlehub-cli check`** (RFC 0040 §4.8): reads the project's lockfiles
  (`Cargo.lock`, `package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`, `uv.lock`,
  `poetry.lock`, pinned `requirements*.txt`, `go.sum`, `conda-lock.yml`,
  `composer.lock`, `Gemfile.lock`, `packages.lock.json`, `.terraform.lock.hcl`,
  `Chart.lock`, `mise.lock`, `.nvmrc`, `.sdkmanrc`, `rust-toolchain.toml`) and
  lists every pinned dependency that is not pullable, with its reason. It exits
  4 on a ⛔, or on a ⏳ with `--strict`, so a CI step before the install fails
  naming the dependency.
- **`POST /api/v1/packages/access/batch`**: the pullability of up to 50
  versions, answered from cached metadata only. A version not yet resolved
  here, or not answered within 10 seconds, is ⏳ "not yet resolved", and each
  item counts against the caller's rate limit as a download would.
- **`auth login` signs in through the browser and back** (RFC 0040 §4.9). The
  CLI listens on `127.0.0.1`, opens the browser at the server's sign-in with
  `return_to=http://127.0.0.1:<port>/callback`, and saves the token the server
  redirects back. Pasting a URL is now `--no-browser`. The server accepts that
  `return_to` and no other (migration 064), and the provider configuration does
  not change.
- **The CLI covers the journeys only the console had** (RFC 0040 §4.9):
  `package block/unblock`, `policy show/set/delete`,
  `exemption list/add/remove`, `server config pending/apply/discard/warnings`,
  `flag create/delete` (signed with the source's secret from
  `BATLEHUB_FLAG_SECRET`), `me show/quota/downloads/advisories/namespaces`,
  `upstream status/recheck/disappeared` and
  `namespace signing-key list/set/delete`.
- **`GET /api/v1/packages?blocked=true`** filters blocked versions on the
  server, so the page and the total count only include them.
  `package list --blocked` uses it. Before, the CLI filtered the page it had
  already fetched.

- **`publish` covers nine more kinds:** goproxy (a module directory, zipped and
  sent as one atomic `{version}.zip`), maven (jar, pom and checksum sidecars,
  resumable), terraform (a module tarball, or a provider directory of
  per-platform archives), galaxy, helm, apk, jetbrains-marketplace and
  vscode-marketplace. A nix registry is refused with the `nix copy --to`
  command to run instead.
- **`download <registry>/<name>@<version>`** fetches a version's one artifact by
  coordinate (npm, cargo, composer, rubygems, goproxy, nuget, the extension and
  plugin galleries, galaxy). It writes `<file>.part`, verifies it against the
  checksum the metadata advertises while it streams, and renames it only on a
  match. A mismatch, a refusal or Ctrl-C leaves nothing behind.
- **`package versions` lists every version, the upstream's included**, with the
  server's state for each, one page at a time (`--limit`, `--page`, `--all`,
  `--no-upstream`). It used to show only what was cached, and stopped at 200.
- **`publish` to npm now sends `dist.integrity` and `dist.shasum`**, as
  `npm publish` does, so the published packument carries a checksum clients can
  verify.
- **`setup apply` configures ten more clients:** conda (`~/.condarc`), composer
  (its `config.json`, managed only when setup created it), gem (`~/.gemrc`),
  dotnet/nuget (`NuGet.Config`, likewise), terraform/tofu (`~/.terraformrc`
  `network_mirror`), ansible-galaxy (`~/.ansible.cfg`), nix (`nix.conf`
  `extra-substituters`), sdkman (`env.sh`), and mise rules for gitlab. helm is
  reported as `manual`, with the `helm repo add` to run. apt, dnf, pacman, apk
  and devfile get a `print` snippet, since their files are root's. `setup detect`
  also recognises `galaxy.yml`/`requirements.yml`, `Chart.yaml`, `flake.nix` and
  `devfile.yaml`.
- **The CLI reference carries a per-kind coverage table** (RFC 0040 §4.7),
  generated from `cli/src/coverage.rs`. The build fails when a kind claims a
  capability that no test exercises.
- **`batlehub-cli why` explains every cause, not only the verdict** (RFC 0040
  §4.8). It prints a headline (✅ pullable now, ⏳ pullable from a given time, or
  ⛔ not pullable), then access, block, lifecycle, policy rules, the verdict and
  upstream, each with its reason code, docs link and next step. `why
  <registry>/<name>` names the version a client asking for the newest receives.
  `why --last` lists the caller's own recent refusals. A refused coordinate
  `download` prints the same answer. Exit codes: 0 for ✅/⏳, 4 for ⛔.
- **`GET /api/v1/packages/access` answers with `headline`, `until`, `causes`,
  `resolved_version` and `versions`**, and `version` is optional. It writes
  nothing: no scan is queued and no verdict or shadow evidence is recorded. The
  console's access-check page renders the causes.
- **`batlehub-cli package show <registry>/<name>[@<version>]`**: one version's
  state, source, licence and links, followed by `why`'s answer for it.
- **`GET /api/v1/registries` lists a registry the caller reads without being
  able to install from it** — a namespace-only grant (`@team/x`), or
  `releases:read` without `source:read` — with `installable: false`. `why`,
  `download` and the other coordinate commands no longer call it an unknown
  registry; `setup apply` still writes nothing for it.
- **`GET /api/v1/me/downloads?outcome=denied`** returns the caller's own refused
  downloads with their `reason_code`, a new nullable column on `access_events`
  (migration 063) that both funnels write on every refusal.
- **`profile list` and `profile use`.** `use` writes a top-level `current` key,
  so `-P` is needed only to leave the profile in use. An older CLI ignores the
  key.
- **`--format table|json|csv|raw`** (and `BATLEHUB_FORMAT`) on every command.
  `--json` is its short form, and is now honoured by `version`, `publish` and
  `download` too. `csv` works on every listing, with the JSON field names as
  headers.

### Fixed

- **The docs' CLI commands run as written.** 212 examples called the server
  binary (`batlehub why …`, `batlehub admin …`) instead of `batlehub-cli`, 172
  used a spelling RFC 0040 deprecated, and `incident-response` showed four
  commands that never existed (`admin ip-blocks add`, `admin token revoke`,
  `admin block`, `admin packages unlist`). Every command the published docs
  show now parses with the current CLI, in both languages. The console had the
  same slip: the devfile publish snippet, the version-grant hint and the
  "held until" note now name `batlehub-cli`, in its current grammar.

- **`--format json` prints one document when some items of a bulk `package`
  verb fail.** The outcome was followed by a second error document on stdout.

- **A hybrid terraform registry serves its upstream's providers.** The download
  documents point at this instance's artifact routes for every version, but
  those routes read local storage only, so `terraform init` got a `404` for any
  upstream provider archive. They now fall through to the upstream, for a name
  with no local version only: a provider or module published here is never
  completed from the upstream, whatever platform or version it lacks. An
  upstream *module* reaches its tarball the same way, but Terraform still
  cannot install it, because its archive format is not named in the URL.
- **A Go module whose path has an upper-case letter is served after a
  publish.** The upload was stored under the path as typed (`Acme`), and every
  Go client asks for the case-encoded one (`!acme`); in a hybrid registry the
  public module of that name answered instead. Both spellings are now stored
  under the encoded path.
- **A terraform module published here installs.** `X-Terraform-Get` named the
  archive route without a format, and Terraform parsed the tarball as an HTML
  page ("XML syntax error"). It now carries `?archive=tar.gz` for a version
  published here.
- **`batlehub-cli --format json` prints one document when a command answers and
  exits non-zero** (`why` on a refused version, `audit verify` with failures):
  no error object is appended after the answer.

## [1.8.3] - 2026-11-02

### Fixed

- **A namespace's gates now judge proxied packages too.** A
  `[[registries.namespaces.rules]]` override reached only the packages published
  locally: a proxied download was judged by the registry's own chain whatever
  its name, so `min_age_secs = 0` on `@acme/ci` held the proxied `@acme/ci`
  exactly as before. The access simulator answered from the same wrong chain.
- **Gate exemptions now apply to proxied downloads.** An exemption on
  `cve_gate`, `license_gate` or `flags` silenced its gate only on a locally
  published version, so "this CVE does not apply to how we use it" changed
  nothing for a package served from upstream. The store is read only when an
  exemptible gate refuses, so a served download costs no extra query.

### Added

- **`security.rule-settings-ignored` warning.** On a registry with
  `[registries.security]`, `cve_gate`, `license_gate`, `require_signed_release`
  and `trusted_publisher` run as scanners judged by the profile's
  `max_severity` and `mode`: their `bypass_roles`, `block = false`,
  `cve_gate.min_severity` and namespace overrides are not read, and a reload
  now says so instead of leaving them in place as though they did something.
- **Every reason code links to its explanation.** `batlehub why` prints a
  `docs` row per code, and each code badge on the console's verdict panel links
  to the same section of the new *Why a download was refused* page
  (`docs/use/refused-downloads.md`), in French when the console is. The
  operator's side — every gate, what it reads, what it does when the data is
  missing and how `[registries.security]` changes it — is the new *Security
  gates* page (`docs/guide/security-gates.md`).

### Changed

- **The documentation lives at `https://batlehub.dev/`.** The console's default
  `VITE_DOCS_URL`, the README, the chart README and the SIEM rules now point
  there, and an override written without a trailing slash no longer glues the
  host to the page path.

## [1.8.2] - 2026-11-01

### Added

- **Devfile registries in local and hybrid mode** (RFC 0039). A `devfile`
  registry can now host stacks of its own: `batlehub publish <stack dir>` packs
  a directory laid out as `registry-support` lays one out into a bundle and
  uploads it to `POST /proxy/{registry}/api/stacks`; the server derives the
  index entry and the OCI objects `registry-library` pulls from it once, at
  publish, so the manifest digest the publish answers with never changes. In
  `hybrid` a published stack owns its whole name — upstream's entries for it
  leave both indexes and none of its objects is fetched — and the first
  publish of a name upstream lists needs the new `devfile:stack:claim`
  permission, refused with a `503` when upstream cannot be asked. A name
  upstream starts listing later is logged once and counted on
  `batlehub_devfile_shadowed_upstream_stacks`.

### Changed

- **The worker images run postmortem 2.9.2** (was 2.4.0), the version the
  supply-chain CI gate and `mise.toml` now pin too, so the scanner the worker
  runs and the one the gate runs are the same binary. Its `scan` and
  `timeline` JSON are unchanged, and it still flags the canary packages of all
  seven ecosystems as RFC 0018's spike recorded.
- **November dependency round**: the Rust workspace, the console, the
  documentation site, the fuzz targets and the CI actions move to their current
  releases (#270).

## [1.8.1] - 2026-10-21

### Security

- **CVE-2026-111943: distrusted emSign intermediates are refused.** The server
  verified upstream TLS with `rustls-webpki` 0.103.15 and the `webpki-roots` /
  `webpki-root-certs` 1.0.9 trust store, which accepted certificate paths
  through emSign intermediates whose private keys are public
  (RUSTSEC-2026-0381/0382/0383); they are now 0.103.16 and 1.0.10. The worker
  images' Trivy moves to v0.76.1, built with Go 1.27.3, for the Go
  `crypto/x509` side of the same CVE. Stated `fixed` in
  `vex/batlehub.openvex.json`.

## [1.8.0] - 2026-10-21

### Added

- **Helm chart repositories as a registry kind** (`type = "helm"`, RFC 0029).
  The served `index.yaml` drops blocked versions and rewrites every chart URL
  to this instance, so `helm` sends its basic auth to the archives too; `.tgz`
  and `.prov` are relayed byte-exact, so `helm pull --verify` still works.
  `oci_entries = "drop"` (the default) or `"relay"` decides what happens to
  `oci://` entries. `local`/`hybrid` accept ChartMuseum's upload API and compose
  the index from published charts, local winning per `{name, version}`; an
  air-gapped instance composes it from the archives it holds.
  `batlehub-cli registry suggest` reads `Chart.lock` / `Chart.yaml`. See
  `docs/registries/helm.md`.
- **Config drift between replicas is reported.** Each replica stores a
  fingerprint of its merged configuration in PostgreSQL every fifteen seconds,
  and the Config Reload page shows a `config.replica-drift` warning while the
  replicas that reported in the last minute do not serve the same one. A
  reload still reaches only the replica that handled it — see
  `docs/guide/high-availability.md`, *Known limitations*.

### Fixed

- **The catalogue listed a newly proxied package only after ten minutes or a
  restart.** A package manager's download never cleared the catalogue cache;
  an artifact's first caching now does (a hit still does not). With a shared
  `[cache]`, a publish, a delete or a first caching clears the listings on
  every replica within fifteen seconds, and the catalogue page revalidates its
  cached copy on every visit instead of serving it for five minutes.
- **The health page read every registry's cache size as 0 B**, on every
  storage backend: Postgres returns `SUM` of a `bigint` as a `numeric`, the
  decode failed and the error was read as zero. It is now cast, and a decode
  error is reported rather than shown as 0 B.

## [1.7.0] - 2026-10-17

### Added

- **Helm: `writableConfig`.** The first `--config` file can live on a claim of
  its own (`<fullname>-writable-config`, kept on uninstall), seeded from the
  chart's `config` by a `seed-config` init container, so the config editor,
  `config/from-content` and an operator pushing its rendered configuration
  (weebo-batlehub's `manageConfig`) can rewrite it, and what they wrote
  survives a restart. `seed: IfNotPresent` (the default) seeds it once;
  `Always` puts the chart's copy back at every pod start. Off by default; the
  credentials layer and the worker keep their read-only config.

### Changed

- **`bypass_roles` means "this role or higher", on every gate.**
  `release_age_gate`, `cve_gate`, `license_gate`, `signed_release` and the
  integrity block's `require_metadata` used exact membership, so
  `bypass_roles = ["user"]` still gated an admin; they now read the list the
  way `deny_latest`, `version_gate` and `trusted_publisher` always did — the
  least-privileged listed role is the floor (`Role::clears_bypass`).
- **deb/rpm/pacman/apk packages now have owners.** These publishers wrote no
  version row, so the ownership gate never fired and any user could replace
  another's package. The first publish of a package claims it, atomically.
  **Upgrading:** packages already in such a registry have no owner yet, and
  the next identified publisher of each claims it. Set the owners of the ones
  that matter through the admin owners API before opening publishing.
- Re-uploading an existing deb/rpm/pacman/apk file with **different** bytes is
  a replace: it needs `releases:overwrite` and an `immutable` setting that
  allows it. The same `.deb` sent to a second suite is not a replace.
- Refused with **409**: a deb whose pool file another version (epoch) or
  another suite (different bytes) already holds; an rpm whose file id another
  NEVRA holds.
- Refused with **400**: coordinates that would collide in storage or re-cut an
  index — a version ending in `.sigzip`; `/` in a Terraform coordinate or a
  deb/pacman/apk name; `-` in a Terraform `os`; `_` in a deb name, version or
  arch; a pacman `pkgver` without exactly one `-`; a gem name, version or
  dependency outside the gemspec grammar; a repeated or empty deb control field.
- `GET`/`PUT`/`DELETE …/crates/{name}/owners` answer a crate the caller cannot
  read with the missing crate's 404.
- **OpenAPI spec linted in CI** (Spectral, `task openapi:lint`,
  `.spectral.yaml`). Its first run fixed three defects in `ui/openapi.json`:
  two duplicate `operationId`s, which the generated TypeScript client had
  turned into `listPackages2` and `downloadTarball2` (now
  `listVisiblePackages` for `GET /api/v1/packages` and
  `githubDownloadTarball`), and npm publish documented as
  `/proxy/{registry}/{name}` beside `GET /proxy/{registry}/{package}`. The
  spec is now at zero findings and the gate fails on any warning: six tags
  that were used but never declared, seven operations with no summary, an
  `info` with no description or contact, and `PUT …/dist-tags/{tag}`
  documenting a `200` it never returns are fixed too.

### Fixed

- The package listing (`/api/v1/packages`), the SBOM endpoint and the JetBrains
  `pluginsXMLIds.json` no longer show team-visible packages to non-members.
- SSRF guard: NAT64/6to4/Teredo, IPv4 multicast and several reserved ranges are
  blocked; an IPv6 literal (`[::1]`) is checked; the address dialled is the one
  checked (no DNS rebinding) for upstream-supplied URLs when no egress proxy is
  configured.
- rpm `primary.xml` stays well-formed with a control character in a summary;
  Maven `<latest>`/`<release>` no longer name a blocked version; RubyGems
  listings keep CRLF line endings; deleting a version no longer removes a
  nested package's files (npm `@corp` vs `@corp/lib`).

---

## [1.6.0] - 2026-10-14

A reload now says what it did. Every key of the configuration is *hot*,
*partial* or *restart*, and the reload diff lists the keys a candidate changes
in each — so a `database.url` change no longer stages, applies and reports
nothing, and a rotated upstream credential says that warming still uses the old
one. The library half lets a tool outside the server merge, validate and
classify a BatleHub configuration against the environment of the process that
will run it, not its own — RFC 0037, *Implemented*.

### Added

- **`applied`, `partially_applied` and `restart_required` on every reload
  diff** (RFC 0037 §6.5) — the pending reload, `config/validate`,
  `config/from-content` and the immediate reload. `restart_required` is
  compared with the configuration the process *started* on, so a restart owed
  by an earlier reload stays listed until the restart. The file watcher logs it
  at `WARN`, the Config Reload page shows the three lists and counts them in
  its Apply dialog, and `batlehub-cli admin config validate` and `from-file`
  print them. `changed_registries`, empty
  since it was added, now names each changed registry and its fields. The
  tiers and who reads each key: `docs/guide/hot-reload.md`, generated from
  `RELOAD_KEYS` and checked by `cargo test`.

- **`batlehub_config::validate_layers(layers, env)`**, `merge_layers(layers)`
  and `reload_keys::classify(before, after)`, for a tool that prepares a
  configuration for another BatleHub process. `validate_layers` reads `${VAR}`
  and the `PROXY_CACHE__*` overrides from the environment it is given and never
  from its own; `merge_layers` merges the layers with the server's own rules
  and keeps every `${VAR}` as written; `classify` sorts what changed between
  two merged documents into the three tiers.

- **`tests/heavy/reload.sh`** (`task test:reload-heavy`): a restart owed, a
  partial key that a cold `npm install` follows and warming does not, and a hot
  key, on a running server.

### Changed

- **A configuration whose `${VAR}` sits where the diff cannot keep it** —
  outside a one-line string value, in a key, in the `name` or `type` of a
  `[[…]]` entry — reloads exactly as before, and its diff reports
  `restart_required: ["*"]` with the reason, naming the side that could not be
  compared, in `restart_reason`. See `docs/guide/configuration.md` §5.1.

- The `[search] text_config` "applies after a restart" warning is gone: the
  diff lists `search.text_config` under `restart_required` instead, whenever it
  differs from the configuration the README column was built with.

- `batlehub-cli admin config from-file` says the config was *staged*, and how
  to apply it, instead of *"Config applied"*: it only ever staged a pending
  reload, which expires after 10 minutes.

- The immediate reload (`POST /api/v1/admin/config/reload`) answers with the
  diff of the reload it applied, not an empty one when the file watcher had
  already staged the same bytes.

- The server reads each `--config` file once at startup, so a FIFO or a
  `<(…)` process substitution works as a config source.

### Fixed

- **The config file watcher switched itself off after the first reload.**
  notify reports opening a file as an event, and the watcher counted it as a
  change — the reload's own read of the config included. Each reload triggered
  the next until the event limiter disabled automatic reload detection, logging
  *"too many reload events in a short time"*. Opening and reading the file are
  no longer changes; a write still is. Found by `tests/heavy/reload.sh`.

- The file watcher no longer logs *"config file event produced no change,
  nothing pending"* for a change that only a restart applies; it had staged a
  pending reload all along.

---

## [1.5.0] - 2026-10-13

A new registry kind, an audit trail an auditor can rely on, and the database,
measured. `devfile` proxies the catalogue Eclipse Che starts a
workspace from, so a stack version can be blocked. The audit trail now records
sign-ins and token lifecycle, expires and pseudonymises what it holds, answers
erasure and access requests, and is sealed in a signed hash chain — RFC 0036,
*Implemented*. And every critical request path has a statement budget checked
against a real server: a cached download costs 5 statements rather than 8, a
cache miss 12 rather than 21 and one write of the artifact rather than two, an
idle scan worker 11 statements a minute rather than 150.

### Added

- **Devfile registries** (RFC 0035, *Implemented*). `type = "devfile"` proxies
  `registry.devfile.io` — or any devfile registry — for Eclipse Che's *Get
  Started* page and for `registry-library`, the library the
  IDE plugins embed. The index documents are served with blocked stack versions
  removed; each version's devfile, OCI manifest and layers, and the starter
  projects, are relayed byte-exact and verified against their digest before a
  byte is stored or served. Proxy-only. `registry-library` asks for `/v2/…` at
  the root of the host it is given, so the registry wants a host of its own
  (`hosts = [...]`); the server warns, and the console's registry card says
  so, when it has none. Proven against real clients: `tests/heavy/devfile.sh`,
  a closed-world phase against `registry.devfile.io`, an air-gap phase through
  a signed bundle, and a Che dashboard backend. See
  `docs/registries/devfile.md`.

- **Open VSX: `GET …/api/-/query` and `…/api/v2/-/query`**, the routes Theia
  and Eclipse Che resolve an extension through. They answer with the same
  filtered document as `api/{ns}/{ext}/{v}`, so a version hidden there is
  hidden here too.

- **Sign-ins and tokens in the audit trail** (RFC 0036 phase 1, migration
  061). Successful and failed sign-ins, token creation and revocation, a
  rejected credential (one row per source IP per minute, with a count of what
  was suppressed) and `token_new_source` — a personal access token presented
  from an address it was never used from — are audit events. With
  `[logging] format = "json"` they are also a JSON stream on stdout.

- **Detection rules for the audit stream.** `deploy/siem/sigma/` carries
  eleven Sigma rules — credential and sign-in bursts, a token from a new
  source, a grant to anonymous, a blocked package pulled, an audit purge, a gap
  in the seal chain… — each replayed against fixtures by `task siem:check`.
  See `docs/operations/siem.md`.

- **Retention, pseudonymisation and data-subject requests** (`[audit]`).
  Download and metadata rows expire after `access_retention_days`, every other
  row after `security_retention_days`; after `pseudonymise_after_days` an
  access row's IP is truncated to /24 or /48 and its user agent dropped.
  `POST /api/v1/admin/gdpr/erase` replaces a subject with an HMAC pseudonym
  keyed by `erasure_key` — so their rows stay linkable to each other and to
  nobody — and `GET /api/v1/admin/gdpr/export` returns everything held about
  them; `batlehub-cli admin gdpr erase|export` drives both. With no `[audit]`
  block, nothing expires.

- **A sealed audit trail** (migration 062). Every `seal_interval_secs` the
  window just closed is hashed into a chain signed with `seal_signing_key`
  (Ed25519). `batlehub-cli admin audit verify` (`POST
  /api/v1/admin/audit/verify`) replays the chain and exits 1 naming the first
  window that does not verify; the `audit_chain_gap` Sigma rule catches a
  missing one. An edit to the trail is now detectable.

- **Compliance pages** for GDPR, ISO 27001, the Cyber Resilience Act and, as
  the next target, NIS2 and DORA — `docs/operations/compliance*.md`, in
  English and French: what the server does for each control, and what is left
  to the operator.

- **`batlehub-cli java`: the Java support of the VS Code extensions, with no
  editor** (batlehub-vsx RFC 0002 phase 6). `inspect` (text, JSON or SARIF,
  `--fail-on`), `fix`, `generate`, `rename`, `config --print` and `mcp` run
  over a real Java language server, reading only the repository's committed
  `.batlehub/java/` files — a CI gate and an agent's tools. The engine is
  batlehub-vsx's, built into the binary (`cli/assets/java-engine/`, refreshed
  by that repository's `task engine:sync`) and written to the cache on first
  use; it needs a `node` ≥ 22 on `PATH` and a JDK ≥ 21. Everything after
  `java` is the engine's, its exit code included.

- **Your own YARA rules over every artifact** (RFC 0036 phase 6).
  `[scanners.yara]` runs yara-x's `yr` — now on the worker image, pinned and
  checksum-verified — over the artifact as served and, when it is an archive,
  its extracted contents, inside the same `bwrap` sandbox as the other binary
  scanners and with no network. A match is a `MALWARE_SIGNAL` finding naming
  the rule and the file; its severity is the rule's `severity` meta, `high`
  when it has none, so an unannotated rule blocks under the default
  `max_severity`. The chart mounts a ConfigMap of rules with
  `worker.yaraRules.configMap`, and the worker refuses to start on a rules
  directory with no rule in it, which would otherwise answer clean for
  everything. RFC 0036 is now *Implemented*.

- **Statements per request, in production.** `/metrics` carries
  `batlehub_db_statements_total{verb}`,
  `batlehub_db_statement_duration_seconds{verb}` and
  `batlehub_db_statements_per_request{route}`, counted from the events sqlx
  already emits for every statement — so every query is covered without one of
  them being touched, and `RUST_LOG` cannot switch it off. `timed_query` keeps
  timing the few call sites it named; this covers the other hundred-odd.

- **A statement budget for the critical paths** (`tests/heavy/db_calls.sh`,
  `task test:db-calls-heavy`, a row of the `heavy-client` matrix). A real
  server on a real Postgres drives thirteen scenarios — proxy and local reads,
  cache miss and hit, publish, static token, PAT, the console's explore pages —
  three times each, and fails when one runs a statement its
  `db_calls.budget.json` entry does not allow, naming the statement. It also
  plans every statement it saw with `EXPLAIN (GENERIC_PLAN)` and
  `enable_seqscan = off`, so a query with no usable index fails the run however
  small the test tables are, and measures an idle scan worker against a
  ceiling. `-- --update` rewrites the budget from what was measured.

- **A CPU profile per request path.** The server's `profiling` feature (never
  in a published image) samples its own CPU; `perf/scripts/profile.sh` drives
  every soak arm alone under constant load and reports what one request costs
  on each path and where it is spent, against the last profile of `main`. The
  `Profile` workflow runs it on a `profile` label and is report-only;
  `profile_route_coverage.rs` checks its route inventory on every PR.

- **Migrating from Nexus** — `docs/guide/install/migrate-from-nexus.md`, in
  English and French: Nexus concepts side by side with BatleHub's, and a
  migration that keeps Nexus serving until the last client has moved.

- **The documentation is also published on GitHub Pages**
  (`docs-pages.yaml`).

### Changed

- **The database stops growing where nothing reads.** An hourly sweep
  (`batlehub_adapters::db::housekeeping`) deletes, in batches of 5 000, the
  rows every reader already ignored: expired metadata-cache entries, scan jobs
  finished over 7 days ago, inbound webhook events over 30 days, worker
  heartbeats over 7 days, expired IP blocks and IP violation windows over 30
  days. None of them was pruned before. The audit trail (`access_events`,
  `config_changes`) is untouched: its retention is RFC 0036 phase 4's.

- **Fewer indexes on the hot tables** (migration 060). Seven indexes that were
  a leading prefix of another index or of the primary key are dropped — three
  of them on `access_events`, which takes one insert per proxied read — and
  autovacuum is tuned per table so the audit trail's visibility map stays
  fresh for the index-only scans of migration 021 and the counter tables
  reclaim their churn. The drops are instant; the one index it builds is on
  `inbound_webhook_events` and takes that table's write lock for its build.

- **A cached download runs 5 statements, not 8** — 7 rather than 10 with a
  personal access token. The block check asks for the artifact and its bare
  version in one query rather than two; the storage lookup runs once rather
  than as an `exists` and then a `retrieve`, which also closes the window in
  which an entry could vanish between the two; and the audit row and the
  package's first-seen status row are written in one round trip.

- **`last_accessed_at` is written at most once a minute per artifact.** Every
  cache hit used to rewrite the row — a dead tuple and a WAL record per
  download of a popular artifact, on an indexed column. Eviction's
  least-recently-used order now has a one-minute grain.

- **A cache miss runs 12 statements, not 21, and writes the artifact once.**
  An artifact that is verified before it is served used to be staged under a
  temporary key *through* the deduplication tables — three transactions for a
  key that lived milliseconds — and then read back and written a second time
  under its real key. Staging keys now bypass deduplication and land on the
  backend their artifact will live on, and promoting one is a rename
  (`StorageBackend::promote`).

- **A package page runs the same number of statements at any length.** Its
  vulnerabilities, licence and SBOM formats were read once per version shown —
  three statements a row, about eighty for a full page. They are three reads
  for the page now (`SbomRepository::sbom_facts_for_versions`, and the existing
  batched vulnerability read).

- **A publish runs 15 statements, not 18.** The versioning policy is resolved
  once and reused for the visibility default, and the ownership check answers
  "no owners yet, the caller, or one of their groups" in one query.

- **An idle scan worker runs about 11 statements a minute, not 150.** Its
  heartbeat and queue-depth gauge run every 30 seconds rather than every 2, the
  exhausted-jobs sweep runs after a pass that did work, a drained queue is not
  leased twice, and the wait between empty polls doubles from 2 to 16 seconds.
  A job enqueued by the same process wakes the worker at once, so an embedded
  worker starts a scan sooner than it did; a worker running alone
  (`--roles worker`) now picks one up within 16 seconds rather than 2.

- **Refused requests are in the access log.** The request span used to open
  inside authentication, the user and IP blocks and the rate limiter, so a
  `401`, `403` or `429` answered by one of them had no access-log line and no
  trace, and the queries they ran belonged to no request. The span now wraps
  them; expect more log lines, all of them for requests that were already
  being refused.

### Security

- **Vulnerabilities are reported privately.** `SECURITY.md` asked reporters
  not to open a public issue and then pointed them at a public issue template;
  so did the console's *Report a security issue* link. Both now lead to
  GitHub's private vulnerability reporting, the template is gone from both
  forges, and the policy states response targets, a 90-day coordinated
  disclosure, advisories published with a CVE, and what is in scope.
  `docs/contributing/security-scanning.md` describes the release that carries
  a fix: the advisory, a `### Security` entry here and a VEX statement,
  together.

### Fixed

- **GDPR erasure left a subject's name in grants an admin wrote about them.**
  A `grant_write` or `grant_revoke` row sits under the admin's id and names
  the subject only as `subject=user:<id>` in its detail; erasure now renames
  it too, matching the whole id so `alice` never touches `alice2`.

- **Admin actions record where they came from.** A block, a grant, a purge,
  an IP block and every other admin action now carries the caller's address
  and user agent in the audit trail and on the SIEM stream, as sign-ins
  already did.

- **One spelling for "the process did it".** The audit lifecycle's own row
  was written with no user; it is `system` now, like an automatic IP ban.

- **A proxy-only pod refused a config naming `postmortem` or `guarddog`.**
  Their `command` was checked by config validation, which every process runs,
  and the proxy image carries no scanner. The worker checks it when it starts,
  and now also requires the file to be executable.

- **The incident playbook named an alert that does not exist.**
  `BatleHubHighDenyRate` is `BatleHubHighDeniedRequestRate` in
  `deploy/prometheus-alerts.yaml`, in the English and French pages alike.

---

## [1.4.0] - 2026-09-20

A documentation release. No registry kind, no request path and no
configuration key moved: what changed is the page someone installs from, the
files they install with, and the mark on the front of it.

### Added

- **Every Helm setup the documentation shows is a file you can install from.**
  `deploy/helm/` carries seven complete values files — `minimal`,
  `production`, `open`, `restricted`, `multi-replica`, `all-registries` and
  `external-secrets` — each a whole `my-values.yaml` rather than a fragment, so
  `helm install -f deploy/helm/values-production.yaml` is the documented path
  and not a transcription exercise.

  Two gates keep them honest, because a values file that stopped templating is
  copied verbatim and fails in someone else's cluster rather than in this one.
  `task helm:examples` renders each file against the chart, extracts the
  `config.toml` its Secret carries and feeds that to the server's own
  `explain-config` — reading the `!!` lines rather than the exit status, which
  is `0` for a config that loads with warnings. `task helm:examples:check`
  compares the inline recipes on the Helm page against the files they name: the
  file is canonical, and the page is written from it by
  `task helm:examples:sync`. Two places carrying the same YAML is the
  arrangement this repository keeps finding drifted — the two documentation
  trees RFC 0005 merged, the token copy nothing read.

- **One installation page per method.** `guide/install/` splits what was a
  578-line `installation.md` into `compose`, `container`, `binary`, `source`
  and `helm`, under a sidebar of their own. `installation.md` is 58 lines now
  and is the page that chooses between them — listed in `/guide/` alone, so no
  page sits under two sidebars, which is what `check-audience.mjs` refuses.
  The French tree has the same five pages.

### Changed

- **A new logo**, in three renditions — `logo.svg`, `logo-ink.svg` and
  `logo-cream.svg` — with a redrawn banner, across the console header, the
  documentation home and the README.

- **The display ramp is two steps, not four.** `--t-display` was
  56 → 72 → 88 → 104 px, authored for a full-bleed specimen head; every page
  title in the console uses that ramp now, and at 104 px a greeting or a
  package name with an ordinary number of glyphs is two lines of poster before
  it says anything. 7× and 9× are what the titles are uniform at. Silkscreen is
  drawn on an 8 px em, so the ramp stays discrete rather than becoming a
  `clamp()`.

- **The README is 92 lines rather than 496.** It is the quick start and a table
  of where everything else lives; the documentation site is the one home.

### Fixed

- **The secret scan read a Vault path as a credential.** The
  `remoteRef.key: batlehub/prod` of the three ExternalSecret manifests in the
  External Secrets example is where a secret lives, not a secret —
  `generic-api-key` reads `key: <value>` as an assignment and the slash carries
  it over the entropy floor. Allowlisted by value rather than by file, like the
  entries above it: the scan walks full history, so an inline `gitleaks:allow`
  would fix the working tree and leave the commit that introduced the line
  flagged forever, and allowlisting the file would let a real credential pasted
  into it pass.

---

## [1.3.0] - 2026-09-19

Four registry kinds, and the machinery that found out they worked. Every kind
this release adds was driven by its real package manager before it shipped, and
the suite built to do that — one closed-world phase per kind, with the client
able to reach nothing but this instance — then turned on the kinds that had
shipped green months ago. Three of them were unusable. Those, and the rest of
what a real client found, are in **Fixed** below.

### Added

- **Alpine `apk` (RFC 0026).** `type = "apk"` completes the OS family beside
  `deb`, `rpm` and `pacman`: in proxy mode a path tree per
  `{branch}/{repo}/{arch}` with `APKINDEX.tar.gz` and the `.apk` files under it;
  in `local`/`hybrid` mode a repository this instance hosts, regenerating and
  **signing** its index on every upload the way `pacman` regenerates
  `<repo>.db`.

  Two things decide the shape, and both were read out of apk-tools rather than
  remembered. The index cannot be a filtered listing: every shipping apk — 2.14
  on Alpine 3.21/3.22, 3.0.8 on 3.23, 3.24, `latest-stable` and `edge` —
  verifies Alpine's RSA signature before reading a byte of it and refuses an
  unverifiable index unless `--allow-untrusted` is on, which also switches off
  the package identity check. So the upstream index is relayed byte-exact and
  the block is enforced at the `.apk`, whose file name carries a real name and
  version. That makes `apk` the first member of the path-proxy family with a
  coordinate — a block list, an age gate, a row in explore — and the honest
  limit is that apk's solver still *selects* the blocked version and fails on
  the download, in its own words rather than as a not-found.

  Publishing signs with **RSA and without the banned crate**: apk 3.0.8 accepts
  exactly the `.SIGN.RSA*` entries 2.14 does and OpenSSL refuses an Ed25519 key
  for them, so "wait for an apk that takes Ed25519" was waiting for something
  that did not happen. The ban (RUSTSEC-2023-0071) is on the pure-Rust `rsa`
  crate's timing side channel, not on the algorithm, so signing goes through
  `aws-lc-rs` — already in the graph as this tree's TLS provider — and
  `cargo deny check` staying green is the regression test that nothing smuggled
  `rsa` back in. `[registries.apk_signing]` takes the key name and PEM, with
  `previous_keys` for rotation and `apk_unsigned` for a repository that is not
  signed at all.

- **Ansible Galaxy (RFC 0031).** `type = "galaxy"` serves the collections API
  v3: `/api/` is the discovery document, `v3/collections/{ns}/{name}/versions/`
  is the listing and the enforcement chokepoint, the version document carries
  `download_url` and `artifact.sha256`, and the `{ns}-{name}-{v}.tar.gz` tarball
  is the artifact. `local` and `hybrid` mode accept `ansible-galaxy collection
  publish` and answer the import-task poll the client makes afterwards. Roles
  (the v1 API) are served read-only. The client switch is `server_list` in
  `ansible.cfg`; `roles` selects the role mode.

  Three facts about `ansible-core` decide the design and all three came from its
  source. Every pagination link the client follows loses a path prefix —
  `get_collection_versions` does `urljoin(api_server, next_link)`, so an
  absolute-path `next` sends the following request to the root of the host
  rather than to `/proxy/{registry}/galaxy/…` — so every listing this instance
  serves is one page with its `next` null and the adapter walks upstream's pages
  itself. The client hashes the body against `artifact.sha256` from the version
  document. And the credential arrives under the `Token` scheme, which
  `raw_auth_from_request` now normalises.

- **Nix binary cache (RFC 0028).** `type = "nix"` serves the substituter
  protocol: `nix-cache-info`, one `{hash}.narinfo` per store path, and the NARs
  under `nar/`. In proxy mode it fronts `cache.nixos.org` (or any other cache),
  relaying every narinfo's `Sig:` lines byte-exact so the client's own
  `trusted-public-keys` keep doing the verifying, and rewriting the one field
  the signature does not cover — `URL:` — so the NAR is fetched under a
  coordinate this instance can block, cache and count. In `local`/`hybrid` mode
  it accepts `nix copy --to`, verifies what was uploaded and signs each narinfo
  with the registry's own Ed25519 key in the `name:base64` form `nix.conf`
  already expects. No OpenPGP, no `rsa`, and nothing upstream signed is
  re-signed.

  The package model is Nix's own: `builtins.parseDrvName` splits a store path's
  name at the first dash not followed by a letter, so `hello-1.0.0.2-doc` is
  package `hello` at version `1.0.0.2-doc`. A block makes every narinfo whose
  path parses to it answer `404`, which is the protocol's own "this cache does
  not have it" — Nix moves to the next substituter or builds from source, and
  says so itself.

- **Rust toolchains (`rustup`, RFC 0024).** A BatleHub instance proxied every
  crate a Rust build resolved and not the compiler it resolved them with: the
  dist tree is a file tree with no package protocol, so the only way through was
  a `generic` registry, which caches bytes and enforces nothing. `type =
  "rustup"` serves it as one package, `rust`, whose versions are rustup's own
  toolchain names — `1.98.1`, `beta-2026-09-11`, `nightly-2026-09-05` — plus a
  `rustup` package for the installer's self-update tree.

  The channel manifests are the filtered listing and the chokepoint, because
  rustup resolves **every** install through one: a blocked toolchain fails on
  rustup's own *"could not download nonexistent rust version"* with nothing
  downloaded. rustup verifies each manifest against its `.sha256` sidecar, so
  the sidecar this instance serves is always the hash of the bytes it serves —
  a filtered manifest with the upstream's sidecar would break every install.
  `deny_components` refuses a component (`rust-analyzer`, `miri`) across every
  toolchain.

- **Forgejo's attachment endpoint (RFC 0019 §4.2).** Forgejo gives every release
  asset a uuid and serves it from `{forge}/attachments/{uuid}`, a repository-less
  path beside the API. `mise`'s `forgejo:` backend builds that URL itself rather
  than following the `browser_download_url` in the release document — and *only*
  that — so rewriting the document's URLs, which is what routes every other
  forge client here, left that one going straight to the forge: a failure in a
  closed world, and a silent bypass of the policy, the cache and the audit trail
  in an open one. BatleHub answers the same shape. The uuid names no repository,
  so the coordinate is not read out of the request but remembered from the
  release document this proxy rewrote; a uuid nothing has been remembered for is
  a `404`, because the route resolves what this instance has served rather than
  relaying the forge's whole attachment space.

- **`batlehub registry suggest` derives the registries a project needs from what
  it actually downloads.** `mise.lock` is the precise input — it records the
  exact URL of every tool the project installs, per platform, and each URL maps
  either onto a typed registry (a `github.com` release asset → `type =
  "github"`) or, where the host speaks no package protocol at all, onto a
  `generic` mirror of it. `mise.toml` and the usual manifests are the
  best-effort fallback, mapped by backend prefix and tool name. The output is a
  set of `[[registries]]` blocks plus the client-side environment variables that
  point each toolchain at them, deduplicated by registry name.

- **The allocator's own accounting, as gauges.** RSS says how much memory this
  process holds and cannot say who holds it — and those differ exactly when the
  allocator keeps pages the program already freed, which is jemalloc by design
  and is what a leak looks like from outside. Five jemalloc series are exported
  now: `allocated` (the leak signal), `active`, `resident`, `mapped` and
  `retained`. Settling one 16.6% idle-RSS report against a server whose live
  heap never moved cost four ten-minute runs and two seventeen-minute builds
  because the process could not be asked. It can now.

- **A leak suite, a saturation suite and a per-release performance record.**
  `soak.yaml` runs a fixed arrival rate across the paths that allocate
  differently and, beside it, npm in a loop against a served upstream; both
  compare two *idle* windows, so what they report is what was not given back.
  `breaking-point.yaml` escalates the offered rate per backend until something
  gives and reports what every rate below the knee cost. Neither is scheduled —
  each is minutes to an hour of load answering a question no single commit
  changes the answer to — and both are run before a release. `perf-report.yaml`
  runs on the release tag, attaches the report and diffs it against the previous
  release's copy: a record rather than a gate, because a shared runner is too
  noisy for a threshold that would hold, but peak RSS doubling or a scenario
  that started erroring shows up in the shape.

- **One closed-world phase per registry kind, and two gates that keep it that
  way.** `tests/heavy/closed_world.sh` gives the package manager no egress at
  all while BatleHub keeps its own, so anything a phase obtains it obtained
  here, and asserts on the wire transcript rather than on the client's exit
  code. `registry_kind_coverage.rs` refuses a kind added to `RegistryKind::ALL`
  without a phase that drives it and an air-gap claim, checking both against the
  files rather than trusting the declaration; `soak_kind_coverage.rs` does the
  same for the soak arms, because a soak that drives npm alone would be just as
  green against a kind that leaked a megabyte per listing. Three more suites
  joined them: `hybrid.sh` (local shadows upstream, upstream fills the rest,
  with "never asked" as a count of zero), `backends.sh` (S3, Redis and a real
  OIDC issuer under real clients — the shape every deployment has and no other
  heavy suite ran), and `external_tests.sh`, which runs the Postgres/S3/Redis
  integration tests for real on a machine with no Podman, where they had been
  skipping silently and reporting green.

- **Two scanners for what the other one cannot see.** `vuln-scan.yaml` sends all
  four dependency roots to vuln.mlab.sh on every pull request, with `ui/` and
  `docs/` going through a CycloneDX SBOM because the endpoint has no pnpm
  parser. `mise-scan.yaml` scans the *installed* development toolchain, because
  the lockfile scan reads four of the forty-odd tools in `mise.lock` — the rest
  arrive as GitHub release assets and come back with no findings, which is
  indistinguishable from clean. A `trivy rootfs` over the same toolchain found
  854 findings, 461 of them fixable HIGH or CRITICAL, the day it was reported
  clean. Both are advisory and say why in their own headers. `vex/batlehub.openvex.json`
  is the OpenVEX document for findings that are not exploitable here, validated
  by `task vex`, which also checks that it and `.trivyignore.yaml` still agree.

- **`pr-checklist.yaml` posts what a diff implies.** A new `RegistryKind`
  variant owes nine things in eight files; a file under `migrations/` owes a
  `mig!` entry; a `values.yaml` edit owes a regenerated chart README. Advisory
  by design — a required check that turns green when somebody ticks a box
  measures the ticking — and one comment per pull request, edited in place.

- **Thirteen more fuzz targets**, taking the set from 7 to 20: bundle reads,
  escaping, image hosts, integrity parsing, listing filters, URL normalisation,
  path safety, release coordinates, SBOM and scanner extraction, signed URLs and
  version ordering.

- **`cargo_auth_required`.** Whether a cargo registry advertises itself as
  closed is derived from whether an anonymous caller can read it, and the
  derivation reads the *registry* tier — so a registry that closes the tier and
  re-opens one package to `*` through a grant was advertised as fully closed and
  cargo demanded a token for the open package too. The knob is the override for
  that case.

- **The config-change history is reachable by keyboard.** The row disclosure on
  the reload page was a `@click` on a `<tr>` with `cursor-pointer`, no
  `tabindex`, no `role` and no key handler: unreachable without a mouse and
  announcing nothing. It is a button in the first cell now, carrying the focus
  ring, Enter and Space, and `aria-expanded` — the chevron alone said the state
  only to a reader who could see it.

### Changed

- **Grants are evaluated before anything is fetched.** `authorize_grants_public`
  reads the request coordinate, the identity and the action, and nothing else —
  the answer is the same whether or not any package or version row exists — but
  it ran *after* the metadata resolve, so every refused request first fetched
  the artifact's metadata from upstream and filled the cache with it. An
  unauthenticated caller naming coordinates nobody had asked for could spend the
  upstream's rate limit and this instance's bandwidth one refusal at a time. The
  check now runs first in both funnels. Nothing about *what* is evaluated
  changes: the coordinate is not touched in between. The rule chain stays below
  the resolve, because it genuinely needs what the resolve produces — the
  release-age gate reads `published_at` off the metadata, and a `latest` request
  is only known to be blocked once it has resolved to a version.

- **conda's index is streamed, and cached as bytes.** `conda-forge/linux-64`'s
  `repodata.json` is 424 MiB of about 1.4 million small objects, and a
  `serde_json::Value` of that measured ~11.5 GB resident for a single request —
  past what a client will wait for and past what a 16 GB runner has. The block
  filter now reads the document and writes the filtered one at the same time,
  holding one package entry at a time, emitting the input's own keys, order and
  values so a solver still agrees with the artifacts behind it. The compressed
  index is cached as bytes in the storage backend rather than as base64 inside a
  metadata-cache entry: `repodata.json.zst` is 57 MiB, which held the old way
  was a 77 MiB string, a JSON document around it, a serialisation on every write
  and a decode on every read — paid several times over, because micromamba asks
  per subdir and per encoding. The cache entry is a pointer now and a hit
  streams out of storage.

- **A document parsed at a size that costs real memory says so.** No limit
  covered this — `[limits] max_artifact_size_bytes` applies to artifacts, not to
  documents — so the first symptom of the 424 MiB case was a client timing out
  with nothing in the log to explain it. Past 64 MiB, comfortably above every
  other listing this proxy serves and below the one that hurts, the parse is
  logged with the document named.

- **`paste` is substituted rather than suppressed.** The crates.io `paste` is
  archived upstream (RUSTSEC-2024-0436, "No safe upgrade is available!") and its
  only holder here is `tikv-jemalloc-ctl 0.7.0`, the latest release, which still
  requires `paste = "1"` — so there is nothing to upgrade to. `patches/paste` is
  a plain lib re-exporting `pastey`, the fork RustSec names as the drop-in
  replacement, which keeps `deny.toml`'s `ignore = []` empty. `tikv-jemalloc-ctl`
  uses the macro only for `[<$id _mib>]` identifier concatenation — no mallctl
  key string passes through it — so the substitution cannot change which key the
  stats reader looks up, and a mismatch would be a compile-time name-resolution
  error rather than a wrong key at run time.

### Security

- **Two routes reached the proxy funnel without a grant check.** The RubyGems
  gemspec route and the `generic` path mirror have no local branch at all, so
  neither passed through a `chain::*` funnel, and `RbacRule` is no longer in the
  rule chain — the rules below it judge only the artifact. Both were found by
  the route-by-route authorization matrix rather than by a test, which is the
  transferable part: a funnel the callers do not all pass through is not a
  funnel. Grants are resolved on the proxy path itself now.

- **An anonymous caller could park bytes in a `nix` registry's staging area.**
  `nix copy --to` sends a NAR *before* the narinfo that names it, so when the
  bytes arrive nothing is known about them — not the package, not the version —
  and the coordinate-scoped check had nothing to answer about. It authorized
  nothing instead: `PUT nar/… -> 200` followed by `PUT ….narinfo -> 403`, which
  the heavy suite caught. `holds_anywhere_in_registry` is the widest question
  that is still a question — *could this subject publish here at all?* — asked
  at the instance tier, the registry node and its namespaces. The
  coordinate-scoped check still runs when the narinfo arrives, so this narrows
  who may consume storage without widening what anyone may claim.

### Fixed

Most of these were found by a real client rather than by a test, in kinds that
had shipped with passing ones.

- **npm refused three packages outright.** A packument is not a schema: every
  version entry is the `package.json` it was published with, including shapes
  npm itself stopped accepting years ago. `tmp@0.0.4` (2012) spells `repository`
  as a one-element array of the object form, and `fs-extra@0.0.1`,
  `jsonfile@0.0.1` and their siblings spell `homepage` as a one-element array of
  the string. serde reads the whole document, so one such entry failed the
  *package* — `data did not match any variant of untagged enum NpmRepository`,
  surfaced as `502 malformed npm packument` — and every version of `tmp`,
  `fs-extra` and `jsonfile` was un-installable through this proxy. Both fields
  feed links on a metadata page and nothing else, so a shape neither reader
  understands is now dropped, the same as absent. A document a client asked for
  is never failed for a field no client reads.

- **Every editor got a gzip file named `.vsix`.** The VS Code gallery's
  `vspackage` endpoint answers `Content-Encoding: gzip` *unsolicited* — this
  client asks for no encoding and is sent one anyway — and a content encoding is
  a property of the transfer, not of the artifact. Relaying it as it came served
  a gzip stream wrapping the VSIX under a `.vsix` name, which every editor
  reported as `Could not find EOCD`, a zip's directory living at the end. The
  body is decoded now.

- **A pinned extension version was a `400`.** There is no version criterion in
  `extensionquery`: the filter types are a closed set naming extensions, and a
  body carrying one the API does not know is refused with *"Value does not fall
  within the expected range"* rather than returning nothing. A pinned version is
  asked for the way the editor asks for it — the extension's whole version list,
  picked from here.

- **Open VSX's asset URLs pointed at a route no `ovsx` client asks for.** Every
  `files.*` URL in an extension document is on the API host and answers `302` to
  the `openvsx.eclipsecontent.org` CDN. The linked-README read follows redirects
  hop by hop and re-checks the origin at each one, with credentials attached only
  while the chain stays on `base_url`; the CDN exception is granted only when the
  configured base really is public Open VSX, since a self-hosted instance serves
  its own files from its own origin and has no business being pointed at
  Eclipse's CDN by a response it proxies. Both fetch paths share one helper, so
  the origin check cannot be present on one and missing on the other — which is
  the shape this bug had.

- **GitLab answered `502` to every single-release read.** The typed route hands
  the client a `PackageId` with no selector on purpose — `proxy_release_document`
  wants the upstream document so it can repoint the asset URLs inside it — and
  the client refused that shape with *"fetch_artifact requires
  PackageId::artifact to be set"*. That is the first thing `mise`'s `gitlab:`
  backend asks for. The Forgejo and GitHub clients had carried the arm all
  along.

- **Forgejo's release listing was fetched from the instance root.** Every other
  API call here goes to `api_base_url`; this one went to `base_url`, so `mise`'s
  `forgejo:` backend asked codeberg.org for `/repos/forgejo/forgejo/releases` and
  was told `404` by the web host.

- **The JetBrains Marketplace could not resolve the only coordinate an IDE ever
  learns.** An IDE addresses a plugin as `/files/{pluginId}/{updateId}/…`, both
  numeric, while the published coordinate is `xmlId@version`. The numeric
  spelling is now recognised — all-digit segments are unambiguous, since an
  xmlId is reverse-DNS-ish and a version is dotted — and resolved through the
  plugin's updates listing plus the one field that listing does not carry, the
  `xmlId` itself.

- **conda paid 57 MiB per `HEAD`.** Clients probe before they fetch —
  micromamba sends a `HEAD` for every subdir and encoding it might use — and
  those were answered by pulling the body and discarding it. The probe is now
  the same question asked upstream, read off the `Content-Length` header rather
  than a decoded body. Any failure gives up probing rather than failing the
  request: plenty of CDNs answer `405` to a `HEAD` and S3-style backends answer
  `403` for a missing key, and propagating either turned a channel that serves
  fine over `GET` into a `502` for every probe.

- **PyPI could not serve a PEP 503-only index.** A missing
  `/pypi/{name}/{version}/json` was not distinguished from an upstream that has
  no JSON API at all, and only the latter should fall back to the simple page.
  The two answers are separate now, and the simple-page path reads what such a
  page can say about a file — its URL and the sha256 in the link's fragment —
  and nothing it cannot.

- **npm fetched each packument twice.** The document the artifact route needs is
  the one `resolve_metadata` already fetched and cached, and resolving the
  coordinate again on the tarball request cost two more upstream fetches per
  first read. The cached packument is read instead — except for a synthesised
  listing, whose URLs point back at this instance and would be refused by the
  origin check for reading the wrong document rather than for anything being
  wrong.

---

## [1.2.0] - 2026-09-09

### Added

- **Fetch a package from the catalogue, not only from its page (RFC 0007-bis
  §11 q3).** A search that finds a package upstream lists it as an `upstream`
  row, and that row was a wall: the only way to pull it was to open its page
  first. The row now carries a button naming the version the upstream search
  returned — **Fetch 4.17.21** — which runs the same download the package
  page's button runs, under the caller's own identity and through every gate,
  the quota and the audit. Cached rows are offered nothing, because there is
  nothing to go and get. Off with `console_fetch = false`, the same switch that
  governs the package page, and not offered where a version is not a single
  artifact.
- **An extension's SVG icon renders (RFC 0007-bis §11 q1).** The VS Code
  marketplace asset endpoint served every SVG icon as an opaque download, so
  the editor's Extensions view and the console both showed no icon at all —
  the only safe answer while nothing in the tree could vouch for a publisher's
  markup. The README image proxy's sanitiser is now a shared service rather
  than a detail of the README service, and the icon goes out sanitised, as an
  image, under the same sandbox policy. A document the sanitiser refuses is
  still an opaque download.
- **A disconnected instance answers the listing a client resolves through
  (RFC 0008-bis).** A bundle carries artifacts and the entry that finds
  them, never the document a package manager reads first, so `npm install
  left-pad@1.3.0` and `pip install six==1.17.0` used to stop at a `503`
  on an instance that held the very thing they wanted. An `[air_gap]`
  instance now composes that document from what it holds — one version per
  held key, nothing else — and marks it `X-BatleHub-Listing: synthesised`
  with the count in `X-BatleHub-Listing-Held`. Every kind with a listing is
  rendered in its own shape, including the four whose answer lives inside
  the artifact and is read at import (RubyGems' compact index, conda's
  `repodata.json`, NuGet's registration pages, Composer's `p2`) and
  Terraform's download document, composed from the held archive, checksum
  list and signature with the publisher's own keys carried on the manifest,
  since this instance signs nothing. A version the instance does not hold
  is absent from the listing rather than served, so the client fails the way
  it fails upstream. The miss log gained the version the client asked for
  and the versions held beside it, in the API, the CLI and the console.
  `synthesise_listings = false` restores the old refusal.

- **An editor with no credential hook can sign in to a private extension
  registry (RFC 0011).** A credential contract file, keyed by origin and
  described by a normative JSON Schema, carries a token or a path to one:
  `batlehub-cli auth token`, `auth write-token-file` and `auth status`
  write and read it, and `--kubernetes-token-path` turns the pod's own
  service-account token into an entry that is re-read per request. For an
  editor whose gallery URL can be repointed, `batlehub-cli proxy serve`
  binds a loopback gallery proxy that attaches the credential, rewrites
  absolute URLs and streams; with no credential it answers a search with
  exactly one entry, the sign-in bootstrap, instead of a blank view. A
  che-code patch in `patches/che-code/` reads the same file, origin-scoped,
  and retries once on `401`. `tests/heavy/vsx_login.sh` drives the real VS
  Code core through all of it, and the editor extension that pairs with it
  lives in the `batlehub-vsx` repository.

- **A security team can push a flag, and ask who already pulled it (RFC
  0002).** A `[[flag_sources]]` entry signs a batch to `POST
  /api/v1/flags/{source}` with `X-Hub-Signature-256`, one item per
  coordinate at an exact version or `*`, and `DELETE
  /api/v1/flags/{source}/{external_id}` revokes it. The effect is capped by
  the source's `max_effect` and scoped to the registries it names. On a
  registry with `[registries.security]` the flag becomes a finding of kind
  `SocVerdict`: a `hard_block` denies the stored verdict at once and
  re-derives on rescan, a `gate` is judged against the registry's
  `max_severity`, and the only relief is a `GateExemption`, since `flags`
  joined the exemptible gates. On a registry without a profile the same
  store is read by a rule of its own beside the block list. The inbound
  `security.verdict` webhook is the degenerate case of the same push and
  lands in the same table, so its name may not collide with a flag source.
  `GET /api/v1/admin/exposure` answers the question the flag raises: one row
  per consumer, coordinate and flag, with how many pulls preceded the flag,
  a coverage block saying what the report could not see, keyset paging and a
  CSV or JSON export. `batlehub admin flags list` and `batlehub admin
  exposure` are the terminal side, and the console carries the flags and
  exposure panels. Step 8 of `tests/heavy/quarantine.sh` drives the whole
  lifecycle with npm.

- **Git-forge registries serve refs, releases and raw content (RFC 0019).**
  `github`, `gitlab` and `forgejo` registries now take a tag, a branch or a
  commit where they used to take a release tag only. The ref is resolved
  once and the coordinate becomes its commit SHA, so a cache entry is a
  commit and never a name that moves; `X-BatleHub-Ref-Kind`,
  `-Commit`, `-Requested` and `-Previous-Commit` say what the name resolved
  to and what it answered last time. `[registries.refs]` sets the branch
  TTL and what a mutable ref costs (`MUTABLE_REF` warned by default, a
  moved tag and a replaced asset denied). `[registries.raw]` serves single
  files, off by default, bounded by size, allowlisted by repository glob and
  path, and refusing a shell script (`RAW_SCRIPT`) on any registry that
  opted into a quarantine. `[registries.api_reads]` turns on three typed
  read-only families — `tags`, `commits`, `branches` — with no wildcard
  passthrough, and every download URL in a release document is repointed at
  the proxy. The commit date, the publisher and the forge's own
  attestations and signatures ride the version into RFC 0018's verdict, and
  the console's package page shows the moving refs and the short SHA.
  `tests/heavy/mise.sh` drives a real `mise` through the whole of it.

- **A forge release becomes an installable package (RFC 0021).** CI builds an
  artifact and attaches it to a release; a `github`, `gitlab` or `forgejo`
  registry made that asset downloadable, and an editor still could not see it,
  because a gallery is served by a registry of its own kind. A
  `[[release_imports]]` block now names a repository, its asset globs and a
  target registry, and the instance publishes what the release carries into it:
  the extension appears in the Extensions view, signed at publish exactly as an
  uploaded one is, scanned and audited like any other version. An import **is**
  a publish, so every gate on that path applies and there is no second door.
  `POST /api/v1/admin/registries/{registry}/import` runs one now (`cache:warm`
  to ask; the configured principal's own `releases:publish` to do it), and
  `interval_secs` runs it on a schedule — free when nothing has been released,
  since a version the registry already holds is skipped. `latest` means the
  newest release that is neither a draft nor a pre-release; a draft is never
  imported. The publisher is a principal declared in the config, never an
  admin: an admin would skip the namespace-membership check and could publish
  into any namespace on the target, so the config refuses one at load. Beyond
  galleries, the coordinate comes from the asset's file name by the convention
  each ecosystem's own tooling produces — the rules `batlehub publish` has
  always used, now shared with the server rather than copied.

- **Signed VSIX assets for `openvsx` / `vscode-marketplace` registries (RFC 0020).**
  A current VS Code's Extensions view greys out Install on any gallery entry
  without a signature asset. A registry that holds an Ed25519 key
  (`[registries.vsx_signing] seed_hex`, `key_id`) now signs every VSIX it
  publishes and serves the signature in Open VSX's archive shape as
  `Microsoft.VisualStudio.Services.VsixSignature`, with the key as
  `…PublicKey` and at `GET …/api/-/public-key/{key_id}`; the Open VSX
  document carries `files.signature` and `files.publicKey`. Versions
  published before the key existed are signed on first request; a rotated
  key re-signs the same way. An upstream's own archive can be attached to a
  republished version instead (`PUT …/{ext}/{version}/vsix/signature`) and
  is served as-is — the marketplace's signature is the one a stock editor
  verifies. `batlehub-cli vsx keygen` prints a seed; `batlehub-cli vsx
  verify` checks a download against the served archive and key.
  `tests/heavy/vsx_view.sh` drives a real Extensions view through all of it.

- **Authorization became one vocabulary on a hierarchy (RFC 0015).** An operator
  who wrote `user = ["releases:read", "source:read"]` had configured half of one
  third of it: those two strings were the entire permission vocabulary, there was
  no write verb at all, and a grant could only attach to a whole registry, so
  "the payments team owns `@acme/billing-*`" was not expressible.
  `[registries.grants]` now attaches a grant at any level of registry →
  namespace → package → version and inherits it downward, the vocabulary
  includes the writes, and a namespace carries its own default visibility,
  immutability policy and gate overrides for everything published beneath it.
  The nine mechanisms that used to answer "who may do what" one at a time —
  ownership, visibility, versioning policy, quota, beta channels, console browse,
  `bypass_roles`, signed URLs, `firewall_only` — are that one model now.
  `batlehub authz explain` resolves what a subject may do and names the tier that
  granted each verb; `batlehub authz shadow` reports what the new decision would
  have refused while it is not yet enforcing.

  It absorbs **RFC 0011-bis**, which is why a team's packages are now visible to
  that team and to the groups it grants read to: the namespace claim knows each
  ecosystem's separator, so `digital` covers `digital.pipeline-tools`, and a PAT
  carries its creator's groups (`--groups` / `--all-groups`, and the group picker
  on the Tokens page), so automation sees what its owner sees rather than
  nothing. A PAT's expiry became mandatory with it — 1 to 90 days.

- **Grants at the package and version tiers have an editor (RFC 0017).** RFC 0015
  built the two deepest tiers and left nothing that could write to them: the only
  caller of `put_grant` was the ownership projection, and no code in the tree had
  ever written a version row. `grants:read` and `grants:write` join the
  vocabulary, `batlehub admin grants list|set|rm` and a console panel write
  either tier, and the per-version listing filter — written for RFC 0015 §4.4 and
  never called, because with no version row to differ from the package answer
  there was nothing to filter — ships in the same release as the writer that
  makes it load-bearing.

- **Retention, and a published name that can never mean two things (RFC 0016).**
  Nothing published locally was ever reclaimed, and nothing published was ever
  safe from being republished as different bytes. Delete is now a soft delete,
  and both follow from it. A retention policy attaches to the tier system —
  `keep_versions`, `keep_for`, and `keep_if_pulled` as a veto, so whatever anyone
  is actually using stays — and defaults to `dry_run = true`, which reports and
  reclaims nothing. A **tombstone** keeps the coordinate forever: a deleted
  `@acme/widgets@1.4.0` is permanently spent, so it cannot become different bytes
  for the next lockfile that asks. Retention's namespace and package tiers are
  described but not built; `NamespaceConfig` refuses a `retention` key outright
  rather than ignoring one.

- **An artifact is scanned before it is served (RFC 0018).** The proxy used to
  decide with a chain of independent gates, each looking at one signal and
  answering allow or deny into a free-form string most clients never display.
  There was no notion of an artifact *not yet known to be safe*. A per-registry
  `[registries.security]` profile now turns the proxy into a quarantine: what
  comes from upstream is scanned by a configurable set of scanners, the findings
  are evaluated into a persisted verdict — `allowed`, `warned`, `quarantined`,
  `denied` — and only the first two are served. Versions older than a
  configurable maturity age are served while their scan is pending, so the layer
  can be switched on over a live cache. The verdict carries machine-readable
  reason codes and reaches a reader through each registry's own protocol error,
  `batlehub why`, the Package Explorer and the notification channels, behind two
  new permissions: `quarantine:read` (that a version is held, and until when) and
  `findings:read` (why, in detail). Overriding one is an administrator action,
  and a signed inbound webhook lets a SOC push a rescan or a verdict of its own.

  Scanning runs in a **worker** role of the same binary. `[server] roles`
  defaults to `["proxy", "worker"]`, so a single process already runs one
  embedded; `--roles worker` and `--roles proxy` split them across deployments
  sharing nothing but the `scan_jobs` queue in Postgres. The proxy never blocks a
  request on the worker, so a dead or saturated one degrades the registries it
  covers rather than failing them. The scanner toolchains — bubblewrap,
  `postmortem`, the Trivy client, optionally GuardDog — live only in the worker
  image, which is why there are now two. See
  [The scan worker](docs/operations/scan-worker.md).

- **A block is now visible to every ecosystem, not only to npm (RFC 0006).**
  Blocking has two halves: the download gate, which has answered `403` with the
  operator's reason for every registry since the block list existed, and the
  listing half — leaving the version out of what a client is told exists, so a
  resolver never picks it. The second was built for npm and only for npm, and on
  the other twenty kinds the client read the upstream listing, resolved `latest`
  to the blocked version and the install *failed*. The block read as breakage
  rather than as policy. Every kind that has a listing document filters it now,
  the ones that cannot are stated rather than left to be discovered, and the
  coverage is compiler-enforced rather than a paragraph in the admin guide.

- **Every endpoint the client actually calls (RFC 0009).** `npm audit` was served
  at `/-/npm/v1/audit/bulk`; npm calls `/-/npm/v1/security/advisories/bulk`. Four
  tests asserted the first path, which is our route and has never been npm's.
  A survey of the other nineteen kinds found four more of the same class and a
  long tail — `openvsx` and `vscode-marketplace` cached VSIX bytes and served
  none of the gallery routes an editor calls, so BatleHub could not be an
  editor's marketplace at all. All of it is served, and two mechanisms keep the
  next invented endpoint from passing: a protocol conformance fixture per
  ecosystem, asserting the client's literal paths route, and generated endpoint
  tables in the registry pages with a drift check. Each ecosystem is now verified
  against its real client by a script in CI rather than by a transcript, which
  found six further shipped bugs.

- **Each version's own README, stored, rendered and shown (RFC 0007).** BatleHub
  received that text on four code paths and threw all four away, then rendered a
  package page that could say what a version costs, what it depends on and
  whether it is vulnerable, but not what it *is*. The README is stored per
  `(registry, name, version)` from whichever source the kind actually has,
  rendered to sanitised HTML on the server — allow-listed and fuzzed, because the
  console serves the console's own origin — and shown under a version selector,
  with the CLI able to print the source. The page also gained a **discovery
  read**: one bounded, cached upstream lookup on the console path, so a package
  this instance holds no bytes of has a version list and a README instead of
  "no versions yet", which is the state the console's own search leads to.

- **What the console owes a reader looking at one package (RFC 0013).** Eleven
  things the catalog and the package page knew and could not act on, or acted on
  and could not say. The search state survives a click rather than dying with the
  component. The version list keeps what you narrowed it to and which page you
  were on. The selected version is marked in something other than a 1.06:1 fill.
  A README rendered from markdown can be read as markdown, and fenced code keeps
  the language the sanitiser used to erase on the way out. The hosts an image may
  come from are stated. Two lists page on the operator's numbers rather than on a
  literal, and the **Fetch this version** button is no longer offered to a reader
  the endpoint would refuse — which it now does, having previously refused
  nothing at all.

- **The toolchain layer: the JDK and the Node runtime themselves (RFC 0010).**
  An instance could proxy every Maven artifact a JVM build resolves and none of
  the JVM, every npm package a Node build installs and not the Node. Two
  proxy-only kinds close that: `sdkman`, a protocol this server did not speak,
  and `nodedist`, a tree it already mirrored as `generic` and could enforce
  nothing on, because a path-addressed registry has no version to block. SDKMAN's
  `versions/all`, `candidates/default` and the rendered `sdk list` table are all
  filtered, and a blocked version is refused at `candidates/validate` so the
  client prints its own *"is not a valid … version"* rather than failing
  mid-download. Its broker answers `302` to third-party CDNs, so the redirect
  chain is followed server-side through the SSRF guard — otherwise the 200 MB JDK
  leaves the site anyway and the proxy has mediated the policy and none of the
  bytes. For `nodedist`, `index.tab` is the enforcement chokepoint every `nvm`
  install resolves through, and `SHASUMS256.txt` is passed through byte-exact
  because nvm verifies against it. `tests/heavy/nvm.sh` and
  `tests/heavy/sdkman.sh` drive the real clients.

- **`mise install` on a host with no route off the site (RFC 0008).** Pointing
  mise at BatleHub was already documented, and none of it was an air gap: it
  assumed the workstation could still reach whatever the rewrite table failed to
  mention. `mise.lock` — which already records the exact URL and checksum of
  every tool, per platform — becomes a plan the instance can be seeded from and
  audited against: `batlehub mise plan` writes it, `mise seed` fetches every
  entry through a connected instance and proves it matches the lock (non-zero on
  a miss or a disagreeing digest, so it is usable as a CI gate), `mise export`
  builds a signed, content-addressed bundle, and `mise import` verifies the
  signature before reading a single blob. `[air_gap] enabled = true` makes a
  proxy-mode registry never dial upstream: a miss fails fast, names itself and is
  recorded, so the list of what the next bundle needs is produced by the estate
  rather than guessed. `bundle_trusted_keys` is required with the mode, since an
  air-gapped instance whose only content path is unauthenticated is worse than
  one with no content path. Mise's own supply-chain verification — cosign, SLSA,
  GitHub attestations, all on by default and all unreachable offline — moves to
  the connected side, performed once at seed time and served as a verdict.

- **A package that vanishes upstream is noticed, held and reported (RFC 0014).**
  A proxy cache exists so an estate survives its upstreams, and this one survived
  an upstream that was *down* while missing one that had *changed its mind*: when
  a version was unpublished, BatleHub kept serving the cached artifact, said
  nothing, and then deleted it at the next TTL sweep, because eviction had no
  idea it was holding the last copy in the estate. A periodic audit now asks each
  proxy/hybrid upstream whether what we cached from it is still there, confirms a
  disappearance across several sweeps before believing it, notifies through the
  channels the admin already configured, and exempts a confirmed disappearance
  from TTL and idle eviction. What happens next is policy: `on_confirmed =
  "audit"`, the default, reports and holds and changes nothing about serving,
  while `on_confirmed = "block"` treats an unpublish as hostile and refuses it on
  the wire. The two are the two honest readings of an unpublish.

- **A closed registry can serve the one request that carries no credential
  (RFC 0012).** Terraform authenticates the two JSON documents of a provider
  install and then fetches the archive with no `Authorization` header — measured
  against a real client, not read, and not a configuration mistake, since the
  client has no mechanism to send one there. The documented workaround was
  `anonymous = ["releases:read", "source:read"]`, which is per registry: opening
  the last step of a provider install opened every read on it, every other
  provider, every version listing, and in hybrid mode everything published
  locally. `signed_downloads = true` on a registry now mints a signed, expiring,
  single-coordinate URL *inside the document that was already authenticated*, and
  the archive route accepts that signature as evidence of the authentication that
  happened. The signature carries the identity that fetched the document and
  verification runs the same rule chain as before: it authenticates a request, it
  authorises nothing. It requires `[server.signed_urls].secret`, and setting it
  without one is a startup error rather than a warning, because a registry that
  believes it is closed and is not is the failure the feature exists to prevent.

- **The documentation is published in French.** 66 pages under `/fr/` — the
  operator's guide, the package manager's guide, the registry pages and the
  operations runbooks. A translation lives at `docs/fr/<same path>` and declares
  in its frontmatter the page it translates and the revision it was translated
  from, so `task docs:i18n:check` fails when an English page moves ahead of its
  translation instead of letting the two drift silently. Three spaces stay in
  English by decision rather than by backlog: `contributing/`, read by people
  changing the code, `rfc/`, which is a record and gets quoted rather than
  rewritten in a second language, and the generated roadmap, whose French copy
  would be a second canonical roadmap no gate could keep true. VitePress does not
  fall back, so an untranslated page is linked at its English URL rather than
  omitted into a 404.

- **`--config` is repeatable, and each further file is a layer.** A deployment
  can keep its credentials in a file with a different lifecycle from the rest of
  its configuration — a Kubernetes Secret beside a ConfigMap, a `0600` file
  beside a readable one — without giving up hot reload on either. The merge is on
  the TOML *documents*, before deserialisation, so a later layer can complete a
  table an earlier one opened; tables merge key by key, arrays of tables match on
  `name` then `type`, everything else is replaced, and later layers win.
  `BATLEHUB_CONFIG` takes the same list separated by `:` where only environment
  variables are available. Every layer is watched and re-read on reload, and the
  first layer stays the only one the config editor reads or rewrites. The
  single-file case keeps its old code path deliberately, so its error spans
  survive.

### Changed

- **The upstream search's `limit` is capped at 100 per registry.** The search
  fans out across every registry the caller may browse, and each hit costs a
  coordinate in the "do we already hold this?" query, so an uncapped `limit` let
  one request size this instance's database work. Nothing observable changes
  today: every registry client already clamped the number lower before sending
  it upstream. A larger value is not an error, it is simply not honoured.

- **One documentation tree, and it wears the design system** (RFC 0005). The
  repository had two: `website/`, published, and `docs/`, in the repo and
  unpublished, with four documents maintained in both and drifted by up to 296
  lines. They are now one tree, `docs/`, split into spaces by *who reads it* —
  `guide/`, `registries/`, `operations/`, `contributing/`, `rfc/`, and an
  unpublished `internal/`.

  For a reader, the visible change is that things that were only in the
  repository are now on the site: the 3 666-line configuration reference (the
  most cross-referenced document in the project, and until now readable only by
  someone who had cloned it), the operations runbooks and compliance material,
  the contributor guides, and every RFC — each under a status banner generated
  from its own `Status` field, so a proposal is never published looking like a
  description of the product.

  **Published URLs do not change.** The merge only adds paths, and the publish
  prefix comes from `BASE_URL`, not from the directory name.

  For a contributor: the site builds from `docs/`, `task website:*` is now
  `task docs:*`, and two files in the tree are generated and must not be
  hand-edited — `docs/.vitepress/theme/tokens.css` (`task ui:tokens`) and
  `docs/guide/roadmap.md` (`task docs:roadmap`). Both have a drift check.

- **The public site now uses the design system, and is measured in a browser.**
  It had been carrying the world `DESIGN.md` replaced: its own colour tokens over
  the top of the real ones, an out-of-gamut crimson, glows and shadows and
  rounded corners in a system whose radius is zero, a sans face in a world with
  no sans, and — the only privacy-relevant part — a Google Fonts `@import`, so
  every reader's IP reached a third party before the first paragraph rendered.
  The fonts are self-hosted, the tokens are the console's, both light and dark
  are authored, and `task docs:design:rendered` measures every published page at
  two viewports in both renditions: axe at WCAG 2.2 AA, the type ramp, and the
  material rules.

- **The guide is split by audience, and every instruction has one home**
  (RFC 0005-bis). `docs/guide/` is now the operator's space — install, configure,
  administer — and the new `docs/use/` is for the person whose package manager
  talks to BatleHub: tokens, publishing, the CLI, the Package Explorer,
  troubleshooting. Pages that moved leave a redirect behind.

  Publishing instructions used to exist twice, sliced two ways: eleven numbered
  walkthroughs in one 1 118-line page, and a three-line section on each of the 21
  registry pages, with neither marked as the one to trust. The registry page is
  now the home and carries the walkthrough; the publishing page keeps only what
  is the same whatever you are publishing.

  The configuration reference gave up the six other documents it had become:
  worked examples, the server binary's subcommands, hot reload, private
  upstreams and capacity planning are pages now, and the SBOM section it
  duplicated is gone in favour of the SBOM page. It is 24% shorter and is only
  the reference.

  The home page opens with three cards instead of thirteen. Nothing was deleted
  — the full feature list is at [`docs/guide/features.md`](docs/guide/features.md).

### Security

- **The dependency invariants are enforced by a gate rather than by a comment.**
  Four constraints held this tree's supply chain in place and lived only in
  prose, so a routine bump could quietly undo one: `rsa` (RUSTSEC-2023-0071) kept
  out by stubbing `sqlx-macros` and `sqlx-mysql`, `aws-sdk-s3` and `aws-config`
  built without default features to avoid the legacy rustls line, `actix-web`
  built with its own default set **minus `http2`** — that feature is the only
  thing pulling `h2 0.3` (RUSTSEC-2026-0258), the fix is in 0.4.16, and there is
  no 0.3 backport — and a lockfile floor of `lru >= 0.18.2`
  (RUSTSEC-2026-0253). Nothing is lost with `http2`: this process never
  terminates TLS, so its HTTP/2 would only ever be h2c, and real deployments
  terminate it at the ingress. All four are now in the `[bans].deny` list of
  `deny.toml`, so a bump that drags one back into the tree fails `cargo deny`
  and CI rather than shipping.

- **CVE detection runs on every layer, and nothing is suppressed.** Rust
  dependencies through `cargo audit` and `cargo deny`, JavaScript through
  `pnpm audit` for both pnpm projects, the source-repo reputation and lockfile
  vulnerabilities of every dependency root through
  [postmortem](https://github.com/mlab-sh/postmortem) with its findings in Code
  Scanning, the built images through Trivy — the proxy image, the scan-worker
  image and its GuardDog variant — blocking on fixable HIGH and CRITICAL, and
  CodeQL, Semgrep and gitleaks over the source. The stance is no suppressions:
  `advisories.ignore` stays empty in `deny.toml` and in `.cargo/audit.toml`, so
  a finding is fixed or patched rather than muted. `task security` reproduces the
  dependency and SBOM gate locally, and
  [Security scanning](docs/contributing/security-scanning.md) carries the full
  matrix.

### Fixed

- **A package found by an upstream search was reported as not held, however
  often it had been pulled.** An upstream search is a relevance search: npm
  answers `left-pad` with `pad-left` and `lpad`, and neither contains the query.
  The catalogue decided "do we already have this?" by looking for packages whose
  name *contains the query*, so no fuzzy hit could ever be credited. It asks by
  the names that came back now.
- **A NuGet, PyPI or Go package the instance held was still reported as
  missing.** NuGet's search answers `Newtonsoft.Json` where `dotnet restore`
  stores `newtonsoft.json`, PyPI's answers `Pillow` where the simple index
  stores `pillow`, and pkg.go.dev answers `github.com/BurntSushi/toml` where the
  `go` client stores `github.com/!burnt!sushi/toml`. The catalogue compared the
  two spellings exactly, so it offered **Fetch** on a package it already had and
  the button answered `409`. Each kind's own naming rule now decides, and the
  read path's normalisers share that one definition.
- **A version fetched from the console stayed missing from the catalogue for ten
  minutes.** The listing is served from a cache invalidated on a publish and on
  a yank; a console fetch is a third write and was not on the list, so the row
  went on offering to fetch a version the instance already held, and a second
  press answered `409`. A package manager's download still does not invalidate
  it, deliberately.
- **Proxied extensions lost their upstream signature.** The gallery proxy
  re-rendered every entry with a fixed six-asset list, so an extension
  proxied from the Microsoft marketplace arrived unsigned and a current
  editor refused to install it. The upstream's `VsixSignature` (and Open
  VSX's `PublicKey`) are now relayed byte for byte, cached beside the VSIX,
  and never re-signed.

- **Setup snippets name the host the client actually talks to.** With host-based
  routing (RFC 0001) a registry answers on its own subdomain, and on that host
  the server prefixes `/proxy/{name}` to every path itself. Three things had not
  followed:

  - The Setup Guide's composite tabs (`mise`, and the `generic` mirror rules)
    rewrite downloads to several registries but printed a single `~/.netrc`
    stanza — the selected registry's. Every other host got no credentials and
    would have 401'd. They now print one stanza per host referenced.
  - Two snippets hand-built `https://{host}/proxy/{name}/…` (the pip.conf
    embedded-credentials line, the apt `sources.list` alternative), which on a
    registry host resolves to `/proxy/{name}/proxy/{name}/…` and 404s. Both now
    derive from the registry's own base URL.
  - `batlehub-cli setup detect` / `setup ide` ignored host routing entirely:
    they never read `public_url` and always printed `{server}/proxy/<registry>`.
    They now ask the server for the registry list, name the real registry, point
    at its own host when it has one, and end with the matching `~/.netrc`
    stanzas. `--offline` keeps the old placeholder output, which is also the
    fallback when the server cannot be reached.


- **Every hand-written table of contents in the documentation was broken, and
  had always been.** VitePress prefixes an anchor that starts with a digit with
  `_`, so every entry pointing at a numbered section — `#1-prerequisites` and its
  115 siblings — resolved to nothing and silently dropped the reader at the top
  of the page. Nothing checked fragments. All sixteen typed contents lists are
  gone (the theme draws the outline from the headings), the surviving
  cross-references were repaired, and `task docs:links` now checks anchors.

- Two documentation cross-references that had been dead
  (`docs/post-mortem-template.md`, `docs/monitoring.md`), an accessibility
  failure in every collapsible sidebar group (a focusable control inside a
  `role="button"`), code blocks that scrolled but could not be focused by
  keyboard, and syntax-highlighting colours that missed AA against the light
  ground. `task docs:links` and the rendered gate keep all of these from
  recurring.

## [1.1.0] - 2026-08-10

### Breaking

- **`[server].cors_allowed_origins` now defaults to same-origin only.** An empty
  or absent list previously meant `allow_any_origin()`: any website a visitor
  opened could issue cross-origin requests to this server and read the responses.
  Credentials are never sent cross-origin, so this was never a path to stealing a
  token — but for a registry proxy inside a private network it let a public page
  enumerate internal package metadata using the visitor's browser as its network
  position.

  **Nothing to do** if the UI is served from the same origin as the API — the
  default, and what every Helm-chart deployment does, since same-origin requests
  never consult CORS. If the UI lives on another origin, name it:

  ```toml
  [server]
  cors_allowed_origins = ["https://ui.example.com"]
  ```

  `cors_allowed_origins = ["*"]` restores the old behaviour verbatim and is now
  the explicit opt-out. It raises a `cors.any-origin` config warning, surfaced at
  `GET /api/v1/admin/config/warnings` and on the Config Reload page, so a
  wildcard copied forward from an old config does not stay invisible.

### Added

- **Host-based (subdomain) registry routing.** A registry can now be bound to one
  or more hostnames whose root serves it, in addition to `/proxy/{name}/…`:
  `https://npm.acme.io/lodash` means exactly what
  `https://hub.example.com/proxy/npm1/lodash` means. Configure a wildcard with
  `[subdomain_routing]` (`enabled` + `base_domain`), vanity hosts with a
  registry's `hosts = […]`, or both. Every self-referencing URL the server
  generates — npm `dist.tarball`, the NuGet service index and registration
  `@id`s, the PyPI simple index, Composer `metadata-url`/`dist`, the Terraform
  provider `download_url`, the cargo index `dl`/`api` — now reflects the ingress
  the client actually used. Off by default; with no hosts configured every
  generated URL is byte-identical to before. See the
  [Host-based routing guide](https://batleforc.git.batleforc.fr/batlehub/guide/host-routing).
- `registries[].path_routing = false` makes a registry reachable **only** through
  its host(s); `/proxy/{name}/…` then returns 404 (not 403 — a disabled ingress
  should look absent). A registry with no reachable ingress is a config error.
- `GET /api/v1/registries` gained `public_url`, the registry's hostname-rooted
  URL when it has one. The Setup Guide and namespace upload snippets use it.
- **`[server].trusted_proxies`** — one server-level CIDR list governing which
  peers may set `Forwarded` / `X-Forwarded-Host` / `X-Forwarded-Proto` /
  `X-Forwarded-For`. Previously the forwarded host and scheme were trusted
  unconditionally while only the client IP had a rule; now all three follow one
  verdict computed once per request. Bare IPs are accepted as `/32` (`/128`).
- **Config warnings** — `AppConfig::warnings()`, surfaced at
  `GET /api/v1/admin/config/warnings`, inline in the responses of
  `/config/validate` and `/config/from-content`, and rendered on the Config
  Reload admin page. First users: an unstated proxy-trust policy, a shadowed
  deprecated key, and a registry name that cannot become a DNS label.
- Helm: `ingress.extraHosts` for the additional hostnames, and a documented
  `config.server.trusted_proxies`.
- `pending_created` on the config-reload responses. `POST /config/from-content`
  answers `200` with an empty diff both when it stages a pending reload and when
  the submitted content is byte-identical to the last load attempt, in which case
  there is nothing to stage; the flag tells the two apart instead of leaving the
  caller to find out from a `404 No pending reload` at apply time. `false` for
  `/config/validate` (a dry run) and for `/config/reload` and
  `/config/pending/apply` (which consume a pending rather than leave one).
- **`GET /livez`** — unauthenticated liveness probe. Answers `200` with the running
  version as long as the process is up, and performs no I/O. `/healthz` remains the
  readiness endpoint: it checks database and storage and answers `503` when either
  is unreachable, which removes the pod from the Service without restarting it.
  Splitting the two matters because restarting a container reaches neither an
  unavailable database nor an unavailable object store — a dependency check on the
  liveness path turns a brief Postgres outage into a CrashLoopBackOff across every
  replica simultaneously.
- Helm: `podDisruptionBudget` (rendered only when `replicaCount > 1`, since a PDB
  over a single replica blocks node drains without buying availability) and an
  opt-in `networkPolicy`. The network policy is off by default because the correct
  egress set depends on which upstreams you proxy; when enabled it always emits a
  DNS egress rule first, as a default-deny policy without one breaks every upstream
  lookup. `podDisruptionBudget.maxUnavailable` takes precedence over `minAvailable`
  when set, including an explicit `0`.
- Helm: filesystem storage with `persistence.enabled: false` now mounts an
  `emptyDir` at the cache path, sized by `persistence.ephemeralSizeLimit`
  (default `1Gi`). The cache stays ephemeral as before, but `readOnlyRootFilesystem:
  true` means the container filesystem can no longer supply a writable path of its
  own, and without a mount every artifact write would fail.

### Changed

- `[server].trusted_proxies` is now hot-reloadable, and is swapped just before
  the host-routing table it guards. A reload that turns host routing on used to
  keep the startup trust policy until the process restarted, which left routing
  driven by `X-Forwarded-Host` from any peer — the state config validation exists
  to make unreachable.
- The rate limiter buckets anonymous clients on the same client IP the IP-block
  middleware bans, instead of the raw TCP peer. Behind a trusted proxy the two
  previously disagreed: one abusive client could exhaust a bucket shared by every
  anonymous user, and the resulting `429`s then counted as violations against
  each innocent client's own IP.
- Registry names are matched on the path actix routes on rather than the raw
  URI. Percent-encoding a character of the name (`/proxy/npm%32/…`) reached the
  registry's handler while slipping past both the `path_routing = false` 404 and
  the registry's rate limit.
- `ui/openapi.json` is tracked in git, so an API change shows up in review as a
  diff of the contract. Refresh it with `task dump-spec`, which needs no database.
  The generated TypeScript client under `ui/src/client/` stays untracked.

### Fixed

- **`X-Forwarded-For` is now read right to left**, skipping hops that fall inside
  `trusted_proxies`, instead of taking the left-most entry. Each hop appends the
  address it observed, so everything left of the entry our own proxy wrote is
  client-supplied: behind a trusted proxy, any client could name the IP that
  `[ip_blocking]` bans and the anonymous rate-limit bucket is keyed on — evading
  its own ban, or getting a third party blocked. Entries are parsed as IP
  addresses (the `ip:port` and `[ipv6]:port` forms included) and the walk stops
  at anything that does not parse, falling back to the TCP peer address rather
  than stepping over a hop it cannot classify. Deployments with no
  `trusted_proxies` list are unaffected — they still ignore the header entirely.
- The Setup Guide's `.netrc` block lists every host a client may authenticate
  against. `.netrc` entries are matched by hostname, so a guide naming only the
  main host meant no credentials were sent to a host-routed registry and every
  authenticated install failed with `401`.
- The Terraform `source` snippet drops the registry segment for a host-routed
  registry, where provider endpoints live at the root, and keeps the port, which
  `terraform init` needs on any deployment not served on 443.
- `POST /config/from-content` reports the warnings of the config submitted rather
  than of the one still in force when the content matches the last load attempt.
  An admin staging a config with warnings could see an empty warning panel.
- **The Helm chart's liveness and readiness probes no longer target an
  authenticated endpoint.** Both pointed at `GET /api/v1/admin/health`, which is
  `require_admin`-gated; the kubelet sends no credentials, so every probe was
  answered `403`. A fresh install never became Ready and liveness restarted the
  container on a loop. Readiness now uses `/healthz` and liveness the new
  `/livez`. A rendered-manifest check in CI (`.github/workflows/helm-lint.yaml`)
  fails the build if a probe path moves back under `/api/`.
- **The package explorer no longer lists packages the caller cannot download.**
  `GET /api/v1/explore/packages` and `/api/v1/explore/packages/{registry}/{name}`
  gated on *registry*-level access only, so the name, version count and download
  total of an `internal` or `team` package were visible to anyone who could explore
  that registry — even though the same caller got a `403` from the download path,
  where `check_visibility` has always been enforced. Artifact contents were never
  exposed; the leak was metadata, which for a private registry is often the
  sensitive part.

  The listing now applies the same three rules in SQL (`public` → everyone,
  `internal` → authenticated, `team` → member of the longest-prefix namespace
  claim, admins bypass), and the detail endpoint answers **404** rather than 403
  so a denial does not confirm the package exists. The paginated count query
  applies the identical predicate, so totals match the rows returned.

  The explore result cache is keyed on the viewer as well — without that, the
  first caller to populate an entry would have their filtered view served to
  everyone who followed.
- **Baseline security headers on every response** — `X-Content-Type-Options:
  nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`. Applied
  outside the IP-block and rate-limit layers so their `403`/`429` responses carry
  them too. A handler that sets its own value keeps it.
- **Streamed artifacts always declare a `Content-Type`.** Eight routes — raw
  repository files from GitHub, GitLab and Forgejo, npm tarballs, `.vsix` bundles,
  JetBrains plugin archives — passed `None` to `proxy_stream`, which sent no
  `Content-Type` at all, leaving the browser to MIME-sniff. Artifacts are served
  from the same origin as the admin SPA, which holds bearer tokens in
  `localStorage`, so a "raw file" containing HTML could execute as a document on
  that origin. `proxy_stream` now falls back to `application/octet-stream`, and
  `nosniff` removes the sniffing step entirely; the two together close the path.
- The SPA declares a `Content-Security-Policy` (`script-src 'self'`,
  `object-src 'none'`) in `ui/index.html`. It lives in the document rather than a
  response header because it must not apply to `/scalar`, whose bundle is loaded
  from a CDN. `frame-ancestors` is ignored in meta form, which is why
  `X-Frame-Options` is sent for every response instead.
- **Both container images now run as a non-root user** (`USER 65532:65532`). Neither
  `Containerfile` nor `Containerfile.hardened` declared a `USER`, so the server ran
  as root with a writable root filesystem and the full default capability set. The
  artifact-cache directory is copied in already owned by that UID; the binaries and
  the SPA bundle stay root-owned and read-only to the runtime user.
- **The Helm chart ships a real security context.** `podSecurityContext` and
  `securityContext` were both `{}`, so nothing stopped the workload from running as
  root even on a cluster that could have enforced otherwise. Defaults are now
  `runAsNonRoot` / `runAsUser: 65532` / `fsGroup: 65532` (so the cache PVC is
  writable) / `seccompProfile: RuntimeDefault`, plus `allowPrivilegeEscalation:
  false`, `readOnlyRootFilesystem: true` and `capabilities.drop: [ALL]`. The pod is
  admissible in a Pod Security Admission `restricted` namespace unmodified.
- Pinned `js-yaml` to `^4.3.1` and `nanoid` to `^3.3.17` in `ui/`. The existing
  `js-yaml: ^4.3.0` pin covered GHSA-52cp-r559-cp3m but still resolved 4.3.0,
  leaving GHSA-5p4m-2wfm-xmqj open; `nanoid` (GHSA-2v37-7h3g-55p8) had no pin and
  arrives through postcss on 27 paths. Both are build-time only, but the `ui` leg
  of `dep-audit-frontend` audits the whole tree, so the job was failing. `website/`
  gets the same `nanoid` pin so its green result does not depend solely on the
  `--prod` filter.

### Deprecated

- `[ip_blocking].trusted_proxies` — use `[server].trusted_proxies`. The old key
  keeps working (and now governs the forwarded host and scheme too, so an
  existing deployment can adopt host routing without touching it), but raises a
  config warning. When both are set, `[server]` wins. An entry of the old key
  that is not an IP or CIDR range is still dropped — with a
  `proxy-trust.invalid-deprecated-entry` warning — rather than failing the boot,
  since that key never validated its entries before.

## [1.0.0] - 2026-07-17

First stable release.

### Security

- **SSRF hardening** across registry adapters, including OpenVSX upstream requests
- **Signed-release enforcement** (`RequireSignedReleaseRule`) — optionally require GitHub/OpenVSX/VS Code Marketplace releases to carry verifiable signatures before they're served, with a role-based bypass
- Open-source release housekeeping: `LICENSE` (Apache-2.0), `SECURITY.md`, `CONTRIBUTING.md`

### Reliability

- Fixed the config hot-reload watcher retriggering without a real change; a reload loop that fires more than a few times within 30s without settling now stops and surfaces a warning instead of looping forever
- Large hardening/bug-fix pass across handlers and services following an in-depth code review

### Developer experience

- Frontend lint job added to CI (`front-test.yaml`)
- Dependency upgrades across the Rust workspace (including `sqlx`) and the UI toolchain
- Continued UI rework (routing, navigation) and codebase health cleanup (dead code, duplication)

## [0.5.0] - 2026-06-29

### Registry adapters

- **Arch Linux / Pacman** (`type = "pacman"`) — proxy upstream Arch mirrors **and** private hosting in `local`/`hybrid` mode: `.pkg.tar.{zst,xz,gz}` publish (metadata read from `.PKGINFO`), per-arch `<repo>.db`/`<repo>.files` database regeneration, Ed25519 OpenPGP-signed database (`<repo>.db.sig`) and packages (`.sig` + embedded `%PGPSIG%`) so `SigLevel = Required` works. Signing reuses the hand-rolled Ed25519 signer (the `rsa` crate is banned)

### Vulnerability management

- **OSV vulnerability scanning** — per-registry `cve_gate` rule (`min_severity`, `block`/warn-only, `bypass_roles`); periodic background re-scan via `[vulnerability_scan]` task; findings stored in `artifact_vulnerabilities` DB table; per-version CVE status surfaced in the Package Explorer and admin views
- **Go module vulnerability database proxy** — GOPROXY vuln endpoint (`/proxy/{reg}/goproxy/vuln/`) proxied so `govulncheck` and related tooling can query BatleHub directly without reaching the public database
- **NuGet vulnerability endpoint proxy** — NuGet v3 vulnerability endpoint wired into the service index so `dotnet restore` vulnerability checks flow through the proxy cache
- **Vulnerability scanner extension point** — documented API for adding custom vulnerability scanners (`docs/adding-a-vulnerability-scanner.md`); `docs/vulnerability-proxy.md` covers the proxy-side configuration

### Admin & security

- **User block management** — DB-backed user block list (`028_user_blocks` migration); `UserBlockMiddleware` evaluates the block list before any request handler and returns 403; admin API (`GET/POST/DELETE /api/v1/admin/users/blocks`); Admin Users page in the UI lists OIDC, Kubernetes, and static-token identities with block/unblock actions; fails open on DB errors to avoid locking out admins

### Developer experience

- **Eclipse Che workspace login** — login page detects Eclipse Che environment variables and displays pre-configured connection instructions for workspace-hosted instances
- **CLI download command** (`batlehub-cli download`) — downloads an artifact from any configured registry to a local file; auto-detects registry type and constructs the correct download URL
- **SonarCloud integration** — `.github/workflows/sonar.yaml` runs frontend (Vitest LCOV) and backend (cargo-llvm-cov LCOV, with Postgres/MinIO/Redis services) coverage and uploads both reports to SonarCloud on every push to `main`

### Bug fixes

- JetBrains artifact post-copy path handling corrected; improved `docs/path-mapper.md` to clarify URL routing for large IDE archives
- TOCTOU race condition fixes and general code-review hardening across several handler paths
- Correct handling of unreachable match arms and unused assigned values flagged by the compiler

### Code quality

- Code duplication reduced below 5% (tracked via SonarCloud)
- Container image updated to TiKV-based build; `Containerfile` and `Containerfile.hardened` both updated

---

## [0.2.0] - 2026-06-14

### Registry adapters

- **npm** — proxy with scoped package support; local/hybrid publish
- **Cargo** — sparse index proxy compatible with `cargo` sparse protocol; local/hybrid publish
- **GitHub Releases** — artifact download proxy for GitHub release assets
- **OpenVSX** — VS Code extension proxy for the open-source marketplace
- **VS Code Marketplace** — VSIX download proxy for the official marketplace
- **Go modules (GOPROXY)** — Go module proxy protocol (`$GOPROXY`); multi-segment module path routing via `{module:[^@]+}` pattern
- **Maven / Gradle** — Maven Central-compatible metadata XML + JAR / POM downloads; private publishing via `mvn deploy` (three-phase POM + JAR + checksum upload); dynamically generated `maven-metadata.xml` from DB; local/hybrid mode
- **Terraform** — provider and module proxy protocol; private module (tar.gz + `X-Terraform-Get` redirect) and provider (version manifest + per-platform binary) publishing; local/hybrid mode
- **RubyGems** — gem download and version listing; local/hybrid mode with yank / unyank
- **Composer** — Packagist v2 protocol (`packages.json`, p2 metadata, dist downloads); private package ZIP upload; local/hybrid mode
- **PyPI** — Simple API proxy with URL rewriting; private wheel / sdist publishing via `twine`; Simple API served from DB; local/hybrid mode
- **Conda / Anaconda** — `repodata.json` proxy and channel merging; `.tar.bz2` and `.conda` package parsing; private channel publishing; local/hybrid mode
- **NuGet** — NuGet v3 service index + flat container proxy; `.nupkg` and `.nuspec` downloads; private publishing via `dotnet nuget push`; `X-NuGet-ApiKey` normalised to `Authorization: Bearer`; local/hybrid mode

### Authentication

- **Static tokens** — plain-text Bearer tokens and Argon2id PHC hashes in `config.toml`; `batlehub hash-token <token>` CLI helper
- **OIDC** — JWT validation via OIDC discovery + JWKS; browser SSO (Authorization Code flow); role and group mapping from claims; namespaced group prefixes for multi-provider setups
- **Kubernetes service accounts** — TokenReview API validation; role and group mapping; in-cluster defaults
- **GitHub / Forgejo Actions OIDC** (`type = "actions-oidc"`) — short-lived JWT validation for workflow jobs; claim-to-group mapping (`repository`, `ref`, `environment`, `actor`, …) with static and dynamic templates; glob and regex pattern matching; AND / OR condition logic per rule

### Access control & policy

- **RBAC engine** — role/group rules per registry with `pull` / `push` / `admin` actions; evaluated by `RbacRule`
- **Built-in policy rules** — `DenyLatestRule` (block floating `latest` tags), `BlockListRule` (explicit package/version deny list), `ReleaseAgeGateRule` (reject versions younger than a configured age)
- **Rate limiting** — per-user and per-registry token-bucket rate limits; per-group shared pools; hard block or soft warn enforcement; `Retry-After` and `X-RateLimit-*` response headers; state resets on restart
- **IP blocking** — fail2ban-style blocking via `IpBlockStore`; configurable block duration and thresholds; outermost `actix_web::middleware::Condition` middleware
- **Publish quota** — per-user, per-group, and per-registry quotas on storage usage and package count; `X-Quota-*` response headers; admin API for viewing and resetting quotas; enforcement policies: block or warn

### Cache

- **Cache-Control honouring** — respects `no-cache`, `max-age`, and `no-store` from upstream responses
- **Eviction policies** — TTL-based expiry, "not accessed for N days", garbage-collect all versions except the latest N, storage-size cap with LRU eviction
- **Content-addressable deduplication** — identical artifact bytes stored once; ref-counted via `artifact_dedup_index` / `artifact_dedup_refs`; backwards-compatible with pre-dedup artifacts
- **Proactive cache warming** — pre-fetch known versions on startup and on demand via `POST /api/v1/admin/registries/{registry}/warm`; configurable `warm_packages`, `warm_latest_n`, `warm_concurrency`
- **Explore cache** — 10-minute in-memory cache for the explore list and stats; stale-on-DB-error fallback; admin invalidation via `POST /api/v1/admin/explore/invalidate`; auto-invalidated on local publish

### Private registry features

- Local and hybrid operating modes for all supported registry types
- **Ownership management** — per-package owner table (user/group; admin/maintainer roles); `initialize_owner` on first publish; `can_publish` check on subsequent publishes; admin API to list / add / remove owners
- **Versioning policies** — `enforce_semver`, `allow_prerelease`, `version_pattern` (regex) per registry; enforced at publish time with HTTP 422
- **Beta / pre-release channel** — per-registry allow-list of users or groups who may access unpublished versions (`BetaChannelPort`, DB-backed)
- **Artifact signing** — `X-Artifact-Signature` / `X-Signature-Type` headers at publish; signature stored in DB and returned on download; optional `signing.required` enforcement
- **Bulk operations** — `POST /api/v1/admin/registries/{registry}/bulk-yank|bulk-unyank|bulk-delete`

### SBOM

- Per-artifact SPDX 2.3 and CycloneDX 1.4 generation at proxy time and at publish time; archive manifest extraction (Cargo.toml, package.json, pom.xml, go.mod, requirements.txt, …)
- Upstream SBOM fetch from GitHub dependency graph API and npm `bom.json`
- Org-level SBOM export — all artifacts served in a time range as a single merged document (`GET /api/v1/sbom/export?from=…&to=…&format=spdx|cyclonedx`); admin UI at `/admin/sbom`
- `required = true` policy option in `[registries.sbom]` — deny publishing a private package when no manifest is found in the archive
- Per-artifact SBOM download buttons (SPDX and CycloneDX) in the Package Explorer version detail view

### Hot reload & dynamic config

- `HotConfig` behind `Arc<RwLock<HotConfig>>` — in-flight requests finish with the old snapshot; config swap is atomic
- File watcher (`notify` crate) — loads a pending reload; admin confirms via `POST /api/v1/admin/config/pending/apply` or discards with `DELETE /api/v1/admin/config/pending`
- Schema validation and upstream connectivity probes before storing a pending reload
- Config audit trail — every reload is recorded in `config_changes` table; retrievable via `GET /api/v1/admin/config/changes`
- **Global admin banner** — broadcast info / warning / error to all visitors; backed by in-memory, Redis, or PostgreSQL; `PUT/DELETE /api/v1/admin/banner`
- `BATLEHUB_DISABLE_HOT_RELOAD=1` env var — disables the file watcher and all reload endpoints (for read-only Kubernetes ConfigMap mounts)

### Webhooks & notifications

- Outbound notification channels: email (via `lettre`), Slack, Microsoft Teams, HTTP webhooks
- DB-backed subscriptions — subscribe to events per package, version, or registry (new version published, version deprecated, package removed)
- Fire-and-forget dispatch integrated into all publish and yank handlers
- Inbound webhook receiver — external systems (CI pipelines, security scanners) can push events into BatleHub

### Observability

- Prometheus metrics endpoint (`/metrics`) — request counts, cache hit/miss rates, latency percentiles, error rates per registry
- Health check endpoint (`/healthz`) — verifies connectivity to the database and all configured storage backends
- Stats dashboard on the admin home screen — hits/misses, bandwidth saved, per-registry and aggregate

### CLI (`batlehub-cli`)

- Full command tree: `registry list|info`, `package list|versions`, `version yank|unyank|delete`, `owners list|add|remove`, `publish`, `auth whoami|login|refresh`, `token list|create|revoke`, `admin`, `config init|show|set`, `completion`, `hash-token`
- `batlehub-cli publish <file>` — auto-detects registry type, package name, and version from the artifact (`detect_meta`); supports all local/hybrid registry types
- `batlehub-cli auth login` — OIDC Authorization Code browser flow with token caching; Kubernetes token path support; auto-refresh on startup
- Shell completion for bash, zsh, fish, and others via `batlehub-cli completion`
- Named profile config at `~/.config/batlehub/config.toml`; global flags `--profile`, `--server`, `--token`, `--registry`, `--json` and `BATLEHUB_*` env-var equivalents
- **TUI mode** (`batlehub-cli tui`) — ratatui / crossterm terminal UI with: registry list, package explorer with live search/filter, package detail (yank / unyank keybindings), publish form, setup wizard (scans local manifests and shows per-type config snippets + publish commands), login screen (OIDC / Kubernetes / static token)

### UI (Vue 3 SPA)

- **Package Explorer** (`/explore`) — collapsible registry catalog sidebar; search and sort across cached and upstream packages; per-package detail page with version history and gate/firewall status per version; independent search permissions via `[registries.rbac.explore]`
- **Setup Guide** — API-driven; tabs appear only for registry types configured on the server; per-type config snippets and client commands defined in `ui/src/config/registryTypes.ts`
- **Monofolio design system** — OKLCH colour tokens, 2 px sharp corners, crimson + copper palette, JetBrains Mono font, cyber-grid background, `text-copper` utility class
- **Admin pages** — config reload (pending/apply flow, audit log), global banner editor, SBOM org export, webhook / notification subscription management

### Infrastructure

- Helm chart for Kubernetes deployment (`helm/`)
- Hardened OCI container image (`Containerfile.hardened`) with minimal attack surface
- Forgejo CI/CD workflows — lint (`cargo clippy -D warnings`), format check, tests, ≥ 80% line coverage, container build
- `sqlx-macros` and `sqlx-mysql` patched to empty stubs in `[patch.crates-io]` to remove the `rsa` crate (RUSTSEC-2023-0071)
- `aws-sdk-s3` and `aws-config` with `default-features = false` to avoid `legacy-rustls-ring` (RUSTSEC-2026-0098 / 0099 / 0104)
- Fuzz targets for RBAC evaluation, cache key generation, deny-latest rule, and release age gate (`task fuzz`)

---

[Unreleased]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.11.0...HEAD
[1.11.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.10.0...v1.11.0
[1.10.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.9.0...v1.10.0
[1.9.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.8.3...v1.9.0
[1.8.3]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.8.2...v1.8.3
[1.8.2]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.8.1...v1.8.2
[1.8.1]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.8.0...v1.8.1
[1.8.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.7.0...v1.8.0
[1.7.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.6.0...v1.7.0
[1.6.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.5.0...v1.6.0
[1.5.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.4.0...v1.5.0
[1.4.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.3.0...v1.4.0
[1.3.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.2.0...v1.3.0
[1.2.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.1.0...v1.2.0
[1.1.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v1.0.0...v1.1.0
[1.0.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v0.5.0...v1.0.0
[0.5.0]: https://git.batleforc.fr/batleforc/batlehub/compare/v0.2.0...v0.5.0
[0.2.0]: https://git.batleforc.fr/batleforc/batlehub/releases/tag/v0.2.0
