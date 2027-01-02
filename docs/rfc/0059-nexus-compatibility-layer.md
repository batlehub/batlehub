# RFC 0059 — Nexus compatibility layer

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Implemented                                                   |
| Short       | Nexus compatibility                                           |
| Settles     | How a team moves from Nexus Repository to BatleHub without changing every client the same day |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | —                                                             |
| Created     | 2026-12-31                                                    |
| Supersedes  | —                                                             |
| Touches     | `crates/core` (search), `crates/adapters` (package queries), `crates/web` (middleware, compat handlers), `cli` (import), `ui` (explorer), docs |

---

## 1. Summary

Tracked by [issue #526](https://github.com/batlehub/batlehub/issues/526). Relates to RFC 0001 (host routing), RFC 0021 (the import report), RFC 0004-bis §13.4 and the ROADMAP item "Seed a registry from an incumbent".

Three layers, each usable on its own, so that a Nexus 3 installation can be switched off without a big-bang day:

1. **Nexus URLs.** `/repository/<nexus-name>/…` is served as an alias of a BatleHub registry, in the path layout Nexus uses for that format. A client configured for Nexus only changes the host, or nothing at all if the DNS name moves.
2. **Nexus REST API, a subset.** `/service/rest/v1/…` for the calls scripts and CI actually make: repositories, components, assets, search, upload and delete. These calls are answered from BatleHub's own data, under BatleHub's grants.
3. **Import, done by the CLI.** `batlehub-cli import nexus` reads a Nexus *hosted* repository and republishes each version into a `local` or `hybrid` registry through the ordinary publish routes, as the caller. The Nexus credential never reaches the server. The import can be re-run and reports what it skipped.

### Before / after

```text
# today: step 4 of migrate-from-nexus.md, every client edited
npm config set registry https://batlehub.example.com/proxy/npm-internal/
mvn … -Durl=https://batlehub.example.com/proxy/maven-internal/maven2/
curl …/service/rest/v1/components?repository=npm-hosted   # 404, the release script breaks

# with this change: DNS moves, the clients do not
npm config get registry   # https://nexus.example.com/repository/npm-group/, unchanged
mvn deploy                # distributionManagement unchanged
curl -u ci:$TOKEN https://nexus.example.com/service/rest/v1/components?repository=npm-hosted   # 200, from BatleHub
batlehub-cli import nexus --registry npm-internal   # the hosted history, copied
```

## 2. Motivation

The migration guide works, but its step 4 ("Move the clients") is where adoptions stall: every `settings.xml`, `.npmrc`, `pip.conf`, `NuGet.config`, Gradle script, Dockerfile and CI template carries `/repository/<name>/`. Release scripts and tools such as Terraform's `nexus` provider, `nexus-cli` and in-house jobs call `/service/rest/v1/components` and `/search/assets/download`. Today all of these have to change on the same day the server changes.

The hosted history is the other blocker: copying it is a shell loop in the guide (list with `continuationToken`, `wget`, republish with each client). ROADMAP already lists "Seed a registry from an incumbent" as *the* migration path; Nexus is the first incumbent worth doing.

## 3. Goals / non-goals

**Goals**

- A Nexus-shaped URL reaches the same handler, auth, grants, rate limit, metrics and audit trail as the `/proxy/…` one. No second code path per registry.
- Generated documents (npm packuments, NuGet service index, PyPI simple pages, Maven metadata) advertise URLs under `/repository/<nexus-name>/` when the client came in that way, because npm and NuGet scope credentials by URL prefix.
- The REST subset is enough for: inventory, listing a hosted repo, downloading the latest asset matching a search, uploading a component, deleting one.
- The import uses the publish machinery: quotas, ownership, `versioning` rules, signing, scans and SBOM all apply. It is idempotent and resumable.
- Search semantics match Nexus exactly, and they are implemented **in BatleHub's own search**, not in the compat layer: a Maven `group` filter and `sort=version` with each format's own version ordering. The native search API, the console and the compat layer all get them.

**Non-goals**

- Nexus formats BatleHub does not serve (`docker`, `r`, `conan`, `cocoapods`, `p2`, `bower`, `gitlfs`; `raw` *hosted*). These are answered with a clear 404 naming the format, never a guess.
- The Nexus *admin* API: security realms, roles, privileges, blob stores, tasks, scripts (`/service/rest/v1/security/**`, `/script`, `/tasks`, `/blobstores`). Config is TOML, access is grants; we emulate the reads that scripts depend on, not the admin surface.
- Nexus 2 (`/content/repositories/…`) and the internal `/service/extdirect` UI API.
- Importing Nexus users, roles or content selectors. Their mapping is a table in the guide, not code.
- Group *merging* of versions across members. A group maps to `hybrid` or multi-`upstreams` exactly as the guide says today, with the same documented difference.

## 4. User-facing design

### 4.1 Configuration

```toml
[compat.nexus]
enabled = true          # off by default; on, /repository/ and /service/rest/ are reserved

[[registries]]
type = "npm"
name = "npm-internal"
mode = "hybrid"
upstreams = ["https://registry.npmjs.org"]

[registries.compat]
nexus = ["npm-group", "npm-hosted"]   # Nexus repository names answered by this registry
```

- `[registries.compat] nexus` is a list because several Nexus repositories often collapse into one registry (the hosted repo and its group).
- Declaring a Nexus name while `[compat.nexus]` is off, on a kind without a layout, or on a registry with `path_routing = false` is a config error, as is a name claimed by two registries.
- A Nexus name is matched exactly, case-sensitively, as Nexus does. Names may contain `.`, `_` and `-`; anything else, an empty name or `.`/`..` is a config error.

### 4.2 Behaviour rules

- **Path mapping is per kind.** `/repository/<n>/<rest>` is rewritten to `/proxy/<registry>/<kind prefix><rest>`. The prefix is a constant per `RegistryKind`, so it is never inferred from the request:

  | Nexus format | BatleHub kind | Nexus `<rest>` | BatleHub path |
  |---|---|---|---|
  | `maven2` | `maven` | `org/acme/x/1.0/x-1.0.jar` | `maven2/org/acme/…` |
  | `npm` | `npm` | `@scope%2fpkg`, `pkg/-/pkg-1.0.0.tgz` | unchanged (root) |
  | `pypi` | `pypi` | `simple`, `simple/<pkg>/`, upload `POST /` | `simple/…`; the root is `legacy/` |
  | `nuget` (v3) | `nuget` | `index.json`, push `PUT /` | `nuget/v3/index.json`; the root is `nuget/api/v2/package/` |
  | `rubygems` | `rubygems` | `specs.4.8.gz`, `gems/…`, `api/v1/…` | unchanged |
  | `go` | `goproxy` | `<module>/@v/…` | unchanged |
  | `apt` | `deb` | `dists/…`, `pool/…` | `deb/…` |
  | `yum` | `rpm` | `<path>/repodata/…` | `rpm/…` |
  | `conda` | `conda` | `<channel>/<subdir>/…` | `<subdir>/…`: the channel segment is dropped |
  | `cargo` | `cargo` | `config.json`, `<index path>`, `api/v1/crates/…` | `registry/…`; `api/…` and `<crate>/<version>/download` unchanged |
  | `composer` | `composer` | `packages.json`, `p2/…`, `dist/…` | unchanged |
  | `raw` (proxy) | `generic` | `<path>` | `generic/<path>` |

  Each row is checked against a real client during implementation (§10). Every layout also passes its own native prefix through unchanged (`nuget/…`, `packages/…`), because the documents BatleHub generates for a Nexus-routed client advertise `/repository/<n>/` followed by the native path, and a client follows those links. A path no rule matches is a `404`, and so is an unknown name; a `.` or `..` segment, plain or percent-encoded, is a `400`.
  Nexus's own deeper paths (`packages/<name>/<version>/<file>`, NuGet's `v3/…`) have no rule. In the heavy run (`tests/heavy/nexus_compat.sh`, one phase per row), every client installed with only the rules above, following links from the documents BatleHub wrote, and no request of the run reached `/proxy/`. Two rows need to read the path: a conda URL names a channel and a BatleHub conda registry is one, so the segment before the platform directory (`noarch`, `<os>-<arch>`) is dropped; and cargo's downloads come back to the repository root through the `dl` template of `config.json`, told from an index file by their shape (`<crate>/<version>/download`, a version always has a `.`). The table is the spec and the code has one source for it, a `nexus_layout(kind)` function that is exhaustive over `RegistryKind`, so a new kind does not compile until it states whether it has a Nexus layout.
- **Advertised URLs follow the entry point.** A request that came in through `/repository/<n>/` carries a `NexusRoutedRegistry(n)` marker. `registry_public_base` returns `{origin}/repository/<n>` for it, so an npm tarball URL stays under the prefix npm sends the token to.
- **Main host only.** The `/repository/` and `/service/rest/` routes exist on the main host. On a registry host, every path belongs to that registry (RFC 0001), so they are not reserved there.
- **NuGet v2 is not served.** A Nexus NuGet v2 URL (`/repository/<n>/` answering OData) gets a 404 whose message points at the v3 `index.json`, because RFC 0032 (NuGet v2) was rejected.
- **The REST API answers only about registries that declare a Nexus name.** `repository=<n>` resolves through the same table, and an unknown name returns Nexus's own 404 shape.
- **Nexus responses keep Nexus shapes:** `items` plus `continuationToken`, component and asset `id` fields, `downloadUrl`, `checksum.{sha1,sha256,md5}` where we have them (`md5`/`sha1` only where the stored artifact already has them; we never compute new MD5s for this).

### 4.3 REST API subset

| Nexus endpoint | Served from | Grant |
|---|---|---|
| `GET /service/rest/v1/status`, `/status/writable` | health; `writable` pings the database | none |
| `GET /repositories`, `/repositories/{name}` | registry config | `catalogue:browse` on the registry, else omitted |
| `GET /components?repository=` (+ `continuationToken`) | the registry's published versions | `catalogue:browse`, then `releases:read` per version |
| `GET /components/{id}` | one version | as the listing |
| `DELETE /components/{id}` | local delete | `releases:delete` |
| `POST /components?repository=` (multipart, per-format fields `npm.asset`, `maven2.*`, `pypi.asset`, `nuget.asset`, `rubygems.asset`) | the kind's publish | `releases:publish` + ownership |
| `GET /assets?repository=`, `/assets/{id}` | the files of those versions | as the listing |
| `GET /search`, `/search/assets` (`q`, `repository`, `format`, `group`, `name`, `version` with `*` wildcards, `maven.groupId`, `maven.artifactId`, `maven.baseVersion`, `maven.extension`, `maven.classifier`, `sort`, `direction`) | the same listing, filtered, sorted by the format's version order (§4.5) | as the listing |
| `GET /search/assets/download` | 302 to the asset's `/repository/…` URL; 400 if the query matches more than one asset, as Nexus does | `releases:read` |

Component and asset ids are opaque to clients. They are a versioned, base64url-encoded `(Nexus name, name, version[, path])`. Every read of one re-checks the grant: an id is never a capability. A `continuationToken` is an opaque offset into the listing, which is ordered by name and then publication time. A page holds 100 items, as Nexus has since 3.74.0; search pages hold 50.

**What a component is.** A component is a *locally published* version, one `local_packages` row, read through the same filters as the native whole-registry documents: visibility, grants, blocks, unlisting and the beta channel. So a proxy registry lists no components (its cache is not content it owns), and neither do `deb` and `rpm`, whose publishes write no version row. The assets of a version are the files its row records, at the path Nexus gives them (`org/acme/x/1.0/x-1.0.pom`, `pkg/-/pkg-1.0.0.tgz`, `packages/<name>/<version>/<file>`); each path is one the layout of §4.2 routes back to the native file, which a unit test checks for every format. A Maven row records only its POM, so the packaged file (`.jar`, `.war`, from `<packaging>`) is listed beside it without a digest or size. `checksum` carries the `sha256` the row records, and Composer's `sha1`; MD5 is never computed.

**Writes.** An upload is rewritten into the body the format's own client sends (an npm publish document built from the tarball's `package.json`, twine's form with the name and version read from the file name, NuGet's `package` part, the raw `.gem`, one Maven `PUT` per file with the POM last) and handed to that format's native publish path. It therefore meets every gate a native publish meets, and no format has a second publish implementation. A Maven coordinate comes from `maven2.groupId`, `artifactId` and `version`, or else from the uploaded POM. A minimal POM is written when none is uploaded or `maven2.generate-pom=true`. A delete is the local delete every other route uses. Both answer `204`, as Nexus does. A repository the caller may not browse is a `404`, and a format outside the five is a `400`.

**Checked against the real thing.** The `rest` phase of `tests/heavy/nexus_compat.sh` runs the pinned Community Edition image, deploys the same Maven and npm artifacts to it and to BatleHub under the same names, uploads and deletes through the REST API on both, makes the same REST calls to both and compares the answers field by field (`tests/heavy/nexus_rest_diff.py`). Ids, timestamps and the origin of a URL are left out. Every other difference fails the phase unless `tests/heavy/nexus_rest_known.txt` names it with its reason. Lists are matched item by item on an asset's path or a component's coordinate. The first run against 3.99.3 settled what the documentation left open: an asset `path` starts with `/`, an unscoped npm component's `group` is the empty string, a 404 is Nexus's JSON fault document for any missing thing, the download's ambiguous 400 and empty 404 are `ValidationErrorXO{…}` text bodies, and `search` carries a `total`. What BatleHub does not hold is listed as known: no MD5 or SHA-512, no size, no digest of a Maven packaged file, no publisher address, no blob-store fields, and no checksum sidecars or `maven-metadata.xml` as stored assets, which a Nexus REST upload creates.

### 4.4 Import

```bash
export NEXUS_PASSWORD=…        # read by the CLI only, never sent to BatleHub
batlehub-cli import nexus \
  --from https://old-nexus.example.com --repository npm-hosted --nexus-user batlehub-reader \
  --registry npm-internal [--dry-run] [--since <continuationToken>]
```

The CLI walks the Nexus components API of the source repository page by page. It downloads each asset with the Nexus credential (from `NEXUS_PASSWORD`, or else the `.netrc` entry for the Nexus host; there is no prompt, so a run never waits on a terminal), checks the Nexus `sha256` (or `sha1` when Nexus reports no `sha256`), and publishes it through the same code as `batlehub-cli publish` for that kind, with the caller's BatleHub token. It prints the RFC 0021 report shape (`imported`, `skipped`, `errors`, `failures[]`), and the same shape as JSON under `--json`.

- **Re-running is the delta.** A version the registry already holds counts as `skipped`, so re-running the import catches what was published between the first copy and the switch. Scheduling is the operator's own cron or CI job. The server has no import scheduler for this.
- **Order is per-format version order, not date.** Versions are published lowest first, using the same version comparator as §4.5, so `versioning.monotonic` accepts a full history without being turned off. A version lower than one the registry already holds is still refused by `monotonic`. That is reported as a `failure` naming the rule; there is no bypass.
- **Resumable.** The last `continuationToken` processed is printed on interrupt and on each failure, and `--since` resumes from it.
- **Only hosted repositories, five formats.** A proxy or group repository is refused, since what it serves is not its own. The formats are the five with a REST upload (§4.3): Maven, npm, PyPI, NuGet and RubyGems.
- **No server surface.** No new route, config or credential on the server. What the server sees is ordinary publishes by the caller, audited as such.

### 4.5 Search: `group` and version order, globally

Nexus semantics are matched exactly. They live in core, not in the compat layer, so every native surface gets them first (phase 0):

- **`group`** is what Nexus calls it: a Maven `groupId` (`org.acme`), an npm scope without its `@` (`acme`), a Composer vendor (`acme`). Every other format has none. It is read out of the package name, where these formats already keep it, by `services::package_group`. That function is exhaustive over `RegistryKind`, so a new kind states whether it has groups. It is a filter of the native listing (`GET /api/v1/explore/packages?group=`) and of the console's catalogue (a field beside the search box, kept in the URL), and phase 3 makes it a filter of the compat `/search`.
  - The match is exact: `org.acme` is not `org.acmecorp`, because the separator (`:` or `/`) is part of the prefix.
  - The filter is per registry. A list of `registry/prefix` entries is matched with `starts_with`, never `LIKE`, so `_` and `%` are characters. A Composer vendor `acme/` and a Hugging Face repository `acme/model` share a prefix, but only the first is a group.
  - A group asked only of formats without groups answers an empty list, never the whole catalogue.
- **Version order** follows each format's own rules: Maven `ComparableVersion`, PEP 440, RubyGems `Gem::Version`, `dpkg --compare-versions` and `rpmvercmp` with epoch. The semver-shaped formats (npm, cargo, Composer, Go, Terraform, Helm, NuGet's four-part versions) keep the generic `version_order::newest_first`, which already reads them correctly. `VersionScheme::of(kind)` is exhaustive over `RegistryKind`.
  - It is used **everywhere this server states an order**, not only in search: the console's version table and the cap applied to it (`capped`), the synthesised Maven, PyPI and RubyGems listings, Maven's `<latest>`/`<release>` after a block, the README picked for a package, warming's newest N, retention's protected newest stable version, and `versioning.monotonic`. Before this, one generic order said `1.0-M1` was a release, put `1.10` below `1.9` in Maven metadata, and let `monotonic` accept a PyPI `1.0.dev1` after `1.0`.
  - Each comparator carries the reference implementation's own fixtures (Maven's `ComparableVersionTest`, PEP 440's ordering example, `test_gem_version.rb`, dpkg's and rpm's test tables). A test checks that each scheme is a total order over a mixed corpus.
  - The REST `sort=version&direction=` of phase 3 is this order. Phase 3's REST diff against the pinned Nexus Community Edition measures any difference left between it and Nexus's own sort. It is reported there, not assumed away here.
  - conda (`VersionOrder`), apk and pacman (`vercmp`) still sort generically. Each gets a scheme when its order is needed for a listing or a refusal.

## 5. Architecture

- **Inbound:** the same pattern as RFC 0001. `HostRoutingMiddleware` rewrites the URI before routing and is outermost, so auth, the rate limiter's `extract_registry_from_path`, spans and metrics labels see `/proxy/<registry>/…`. The Nexus alias is a second, path-based lookup in that middleware: `/repository/<n>/` is looked up in the Nexus name table of `RegistryHostMap`, built from config with the host table and replaced with it on reload, so a reload never leaves one without the other. None of the ~249 `/proxy/{registry}` routes change.
- **Outbound URLs:** `registry_public_base` gains the `NexusRoutedRegistry` case, next to `HostRoutedRegistry`.
- **REST API:** a new `crates/web/src/handlers/compat/nexus/` module of thin handlers over `AdminService`, `LocalRegistryService` and search, with Nexus DTOs in its own `models.rs`. No new port, and no domain logic beyond the id and cursor codecs, which live in `core`.
- **Search:** `services::package_group` and `version_order::VersionScheme` live in core. The group filter is a field of `ExploreFilter`, applied by the Postgres and in-memory repositories and keyed by the explore cache, so every caller gets them.
- **Import:** CLI only, in `cli/src/cli/import_nexus.rs`. It has a small Nexus API client (paging, download, checksum) and reuses `publish.rs` per kind and the existing `ImportReportDto`. A Maven version goes as `publish maven` sends it, each file with the `.sha1` and `.md5` it computes, because a local Maven registry computes none and the `.sha1` of the POM is what tells a re-run the version is already there.

## 6. Security considerations

- **Off by default.** Enabling it reserves `/repository/` and `/service/rest/` on the main host. Config validation refuses a registry whose `path_routing = false` while it declares a Nexus name, because that would open a path the operator closed.
- **One trust boundary.** The alias is a rewrite, never a proxy hop, so there is no second auth or grant path to get wrong. The REST handlers check the same `Action`s the native routes check, per item. A search never reveals a package the caller cannot `releases:list` (no count leak either: the `total` a search returns counts only what the caller may read, as its pages do).
- **Injection through the name:** the Nexus name is matched against config, never spliced from the request. The rewritten URI is built with the `is_routable_registry_name` and raw-`path_and_query` rules of host routing, so `%2f`, `..` and `?` behave exactly as they do there. A test for each is copied over.
- **Import credentials:** the Nexus credential stays on the machine running the CLI. It is read from the environment, a prompt or `.netrc`, never from a flag value, so it stays out of shell history. It is only ever sent to the `--from` origin; a redirect to another origin is followed without it. Downloads are size-capped and checksum-verified before publish, and a mismatch is a `failure`, not a publish.
- **Supply chain:** an imported artifact *is* a client publish, so it goes through every scan, signing, SBOM and `versioning` gate with no exception.
- **Audit and privacy:** REST deletes write `access_events` rows like their native equivalents. Imports are publishes by the caller and are audited as such. No Nexus user data is imported.

## 7. Alternatives considered

- **A reverse-proxy rewrite (nginx or ingress) documented in the guide.** It needs no code, but it cannot fix advertised URLs, so npm and NuGet credentials break. It also leaves the REST API and the import unsolved. It stays in the guide as the fallback for formats without a Nexus layout.
- **Server-side import** (a `[registries.import.nexus]` block with an interval, like RFC 0021). This would give server-recorded provenance and scheduled re-runs. It was rejected because it puts a credential to the old system on the new server, and because the CLI import with the operator's own cron covers the side-by-side weeks.
- **Accepting any `/repository/<name>/` where `<name>` equals the registry name.** This is zero config, but in practice Nexus names (`maven-public`, `npm_group`) are rarely valid as BatleHub names, and it would silently open a route on upgrade.

## 8. Rollout and compatibility

- The config is additive and off by default, so `CURRENT_CONFIG_VERSION` does not move and the JSON Schema is regenerated with `task docs:config-schema`.
- The OpenAPI spec gains a `nexus-compat` tag. Each `200` declares its body (`openapi_contract.rs`); `task dump-spec` and `task ui:generate` follow.
- `migrate-from-nexus.md` is rewritten around the three layers. Step 4 becomes "move the DNS name", step 3 becomes `batlehub-cli import nexus`, and the "turn monotonic off" warning goes. The French page follows.
- `setup` and the Setup Guide snippets are unchanged; the native URLs remain canonical.

## 9. Test plan

- **Unit:** `nexus_layout` per kind (exhaustive), id and cursor codecs (round-trip and tamper), name validation, the rewrite (encoded slashes, `..`, query preserved, unknown name → 404 and not passthrough).
- **In-process (`crates/web/tests/nexus_compat.rs`):** every row of §4.2 resolves to the native handler, advertised URLs under `/repository/<n>/`, each REST endpoint with an allowed and a denied caller, search hiding what `releases:list` does not grant, and a multipart upload per format.
- **Authorization of the REST reads:** `authz_matrix.rs` inventories the `/proxy/{registry}` routes, which the REST routes are not, so their allowed and denied callers are in `nexus_compat.rs`: a repository the caller may not browse is a `404` from every endpoint, and its components are absent from search.
- **Version ordering:** a case table per format from its reference implementation (Maven `ComparableVersion`'s own tests, PEP 440's, `Gem::Version`'s, dpkg's, rpm's `rpmvercmp`), plus a check that each scheme is a total order over a mixed corpus.
- **Group filter:** in-process (`explore.rs`: exact scope, a format without groups, an empty group) and against real SQL (`pg_explore_group.rs`: list and count agree, `_`/`%` literal, a prefix bound to its registry).
- **Import (CLI tests):** against a `mockito` Nexus and the in-memory server: paging, a checksum mismatch, a re-run giving `skipped`, the version-ordered publish passing `monotonic`, a lower version refused and reported, a quota refusal reported, the credential never sent off-origin, and `--since` resuming.
- **Heavy, real clients:** `tests/heavy/nexus_compat.sh`. npm, Maven, pip/twine, dotnet and gem are configured with **unchanged Nexus-style URLs** against BatleHub; each installs and publishes, and the assertions are on the wire (`heavy_wire_re_after`). Then a real **Nexus Repository Community Edition** container (`sonatype/nexus3`, the latest release, pinned by tag and digest and bumped by hand) is seeded and imported by `batlehub-cli import nexus`, and the imported packages are reinstalled through BatleHub. The real Nexus also serves as the reference: the same REST calls are recorded against it and diffed against ours, field by field, for the subset in §4.3.

## 10. Implementation phases

0. **Search, globally:** the `group` filter in the native listing and the console, and `VersionScheme` everywhere an order is stated (§4.5). This phase ships useful on its own.
1. **URLs.** `[compat.nexus]`, `[registries.compat]`, the Nexus name table, the rewrite, `registry_public_base`, and `nexus_layout` for npm, maven, pypi and nuget. Heavy phase with the four real clients. Guide step 4 updated.
2. **The rest of the layout table:** rubygems, goproxy, deb, rpm, conda, cargo, composer and generic, each proven with its client.
3. **REST reads:** status, repositories, components, assets, search, and `search/assets/download`, diffed against the pinned Community Edition (`sonatype/nexus3:3.99.3`, by digest).
4. **REST writes:** upload and delete, done the same way to the pinned Community Edition in the `rest` phase before the diff.
5. **Import:** `batlehub-cli import nexus`, the heavy round trip from a real Community Edition, and the guide's step 3 rewritten. This closes the Nexus half of the ROADMAP "Seed a registry" item. The heavy round trip imports into registries with `monotonic` on, re-runs to check every version is `skipped`, and compares the bytes read back through BatleHub with those deployed to Nexus.

Phases 0, 1 and 2 ship on their own. Phase 3 needs phase 0, and 4–5 can follow in any order.

## 11. Decisions and open questions

### Resolved

Settled with the author on 2026-12-31.

1. **Main host only.** The Nexus routes are not reserved on registry hosts, where every path belongs to the registry (RFC 0001).
2. **The import runs in the CLI.** The Nexus credential never reaches the server, there is no server config or route for it, and an import is ordinary publishes by the caller.
3. **No server-side schedule.** A re-run is the delta, and scheduling it is the operator's cron or CI job.
4. **NuGet v2 gets a 404** pointing at v3, since RFC 0032 was rejected.
5. **The reference is the latest Nexus Repository Community Edition**, pinned by tag and digest in the heavy suite and bumped by hand. The REST diff runs against it.
6. **Search matches Nexus exactly, implemented globally:** the `group` filter and per-format `sort=version` are core search features (§4.5, phase 0), not compat-layer special cases.

### Still open

None.
