# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

All task runner commands use `task` (Taskfile). `Taskfile.yml` is only the
includes and the shared vars; the tasks live in `.tasks/<domain>.yaml`
(`rust`, `test`, `coverage`, `security`, `ui`, `docs`, `helm`, `rfc`,
`compose`, `browser`, `dex`, `perf`, `release`) and are included with
`flatten: true`, so every task keeps its plain name — `task ui:dev`, not
`task ui:ui:dev`. Add a task to the file whose prefix it shares. `cde` and
`mise` are the two exceptions, included without `flatten` and so namespaced
(`task cde:…`, `task mise:…`).

The key ones:

```bash
# Build / check
cargo build --workspace
cargo check --workspace

# Tests
cargo test --workspace                              # all unit + in-process integration tests
cargo test --package batlehub-web nuget            # single package, filter by name
cargo test --package batlehub-adapters --lib rbac  # lib-only tests (no integration)
cargo test -p batlehub-cli --test it integration::      # CLI integration tests (subprocess binary)

# Housekeeping — cargo never garbage-collects target/
task clean:stale     # cargo sweep --time 1: drop artefacts not touched since yesterday

# Linting (CI fails on any warning)
cargo clippy --workspace -- -D warnings -D clippy::unwrap_used  # no bare unwrap in shipped code
cargo fmt --all --check

# Format
cargo fmt --all

# Coverage (requires Podman — starts Postgres + RustFS)
task coverage        # HTML report in coverage/html/
task coverage-check  # fails if line coverage < 80% or a .github/coverage-floors.txt floor is breached

# Integration tests that need real Postgres (via Podman)
task test:pg-cache
task test:pg-local-registry

# Integration test that needs real S3/RustFS
task test:s3

# Run server (requires Postgres)
cargo run -p batlehub-server -- --config config.example.toml

# Frontend
# Two dev servers; there is no /api proxy, each calls VITE_API_BASE_URL directly.
task ui:dev                   # 5173 → API via the workspace FQDN (`url back`), for a real browser
task ui:dev:local             # 5174 → API on localhost:8080, for in-pod tools and the rendered gates
# Both set VITE_API_BASE_URL explicitly: this Taskfile has `dotenv: [ .env ]`, and
# Vite prioritises process.env over its own .env files, so an inherited value in
# the repo-root .env otherwise wins and both fronts land on the same API.
cd ui && pnpm run generate    # regenerate TypeScript client from ui/openapi.json
task dump-spec                # refresh ui/openapi.json from running server

# Docs: every `batlehub-cli …` example parses with the CLI as built, none deprecated
task docs:cli-commands

# Mutation testing on tier 1 (.cargo/mutants.toml; CI: mutants.yaml, nightly + changed lines of a PR)
task mutants FILE=crates/core/src/rules/rbac.rs # one file
task mutants                                    # all of tier 1 — hours; the nightly shards it

# Fuzz
task fuzz:check                                 # every target compiles — the per-PR CI gate
task fuzz TARGET=fuzz_rbac_evaluate MAX_TIME=30 # actually fuzz one (nightly)

# Helm chart
task helm:docs        # regenerate helm/batlehub/README.md (helm-docs)
task helm:docs:check  # drift gate, mirrored by the `docs` job of helm-lint.yaml
task helm:lint        # helm dependency build + helm lint
```

## Architecture

### Crate layout

```
crates/core      — domain: entities, ports (traits), rules, services (no I/O)
crates/config    — TOML schema (AppConfig, RegistryConfig, …) + loader
crates/adapters  — infrastructure: HTTP registry clients, Postgres, Redis, S3, in-memory impls
crates/web       — actix-web handlers, middleware, extractors
crates/examples  — integration test helpers and smoke/real-proxy test binaries
server/          — binary: wires everything together; also owns the config → domain
                   translation (grants.rs, hot_config.rs), because only it and web
                   see batlehub_config; no other domain logic
cli/             — batlehub-cli binary: clap commands + reqwest API client + ratatui TUI
ui/              — Vue 3 + Vite SPA (TypeScript, Tailwind, shadcn-inspired components)
docs/            — the documentation: a VitePress site and the only documentation
                   tree (its own pnpm project; covered by `task docs:*`)
```

Registry adapters are gated behind `registry-*` cargo features (all on by default) declared in `crates/adapters/src/registry/mod.rs` and the `[features]` block of `crates/adapters/Cargo.toml`.

The dependency direction is strict: `core` ← `adapters` ← `web` ← `server`. The `config` crate is read only by `server` and `web`.

### Request lifecycle

1. **Auth middleware** (`crates/web/src/middleware/auth.rs`) — iterates `Vec<Arc<dyn AuthProvider>>`, resolves to an `Identity`, stores it in request extensions. `X-NuGet-ApiKey` is normalised to `Authorization: Bearer` in `extractors::raw_auth_from_request` before providers see it.

2. **Handler** (`crates/web/src/handlers/proxy/<registry>.rs`) — calls `require_registry_type` + `require_local_mode` guards, then either:
   - **Local/hybrid mode**: reads from `LocalRegistryService` (database-backed)
   - **Proxy/hybrid fallthrough**: delegates to `ProxyService::handle`

3. **ProxyService** (`crates/core/src/services/proxy.rs`) — acquires a short-lived read lock on `HotConfig` to clone the `Arc<RegistryClient>` and `Arc<RegistryPolicy>`, then:
   - Resolves metadata (cache-first, stale-on-error optional)
   - Evaluates rules (`RbacRule`, `DenyLatestRule`, `BlockListRule`, `ReleaseAgeGateRule`)
   - Streams artifact from upstream (or serves from storage cache)

### Config loading

`--config` is repeatable. Each further path is a layer merged over the ones
before it by `batlehub_config::load_layered`, which merges the TOML *documents*
(tables key by key, arrays of tables on `name` then `type`, everything else
replaced) before deserializing once. The single-file case deliberately keeps the
old `toml::from_str::<AppConfig>` path so its error spans survive. The first
layer is the only one the config editor reads or rewrites; every layer is
watched and re-read on reload. See `docs/guide/configuration.md § Layered config
files`.

The config has a JSON Schema (RFC 0049), derived by `schemars` from the
`schema/` structs and committed as `docs/public/schema/config*.schema.json`:
after changing a config struct, run `task docs:config-schema` and commit the
two files, or `cargo test` fails. A new `Deserialize` type in the config tree
also derives `schemars::JsonSchema` (behind the `schema` feature in `core`).

The file watcher watches each layer's **directory**, not the file: an atomic
rename and a Kubernetes `..data` symlink swap both replace the inode, so a
file watch is attached to something nothing writes to again. `is_relevant` in
`server/src/watcher.rs` is what keeps a directory watch from firing on every
build artefact beside a `config.toml`.

### Hot reload

`HotConfig` is wrapped in `Arc<RwLock<HotConfig>>` (`HotConfigLock`). Handlers snapshot the parts they need by cloning `Arc<>` before any `await`. A reload is **not** one atomic swap: `HotConfig`, `AccessConfig`, `[search]` and the routing tables (`RoutingMaps`, whose `replace_from` fixes the order — proxy trust before the host table it guards) are each replaced under their own lock, one after another, so a request landing in that window can see a mix of old and new. Handlers therefore read each piece they need once per request. In-flight requests finish with the snapshot they took.

### Adding a new registry adapter

1. **`crates/adapters/src/registry/<name>.rs`** (or `<name>/client.rs` — see below) — implement `RegistryClient` (`registry_type`, `resolve_metadata`, `fetch_artifact`; optionally `list_versions`, `search_packages`).
   - **Start as a single flat `<name>.rs` file** when the upstream's JSON responses are small enough to deserialize with a couple of private structs defined inline (see `NpmRegistryClient` in `npm.rs`, or `cargo.rs`, `openvsx.rs`).
   - **`PackageMetadata::checksum` must be bare hex or an SRI `<algo>-<base64>` token** — `integrity::parse_expected` reads nothing else, and a `"sha256:<hex>"` value silently disables cache-write verification with one `WARN` per download as its only symptom (RFC 0031 §13).
   - **Split into a `<name>/` directory** (`client.rs` + a dedicated `models.rs` for the upstream response DTOs, plus `tests.rs` once the test module gets long) once those DTOs would otherwise crowd out the request/auth logic in the client file, or the registry needs more than one protocol facet (e.g. `terraform/` has separate `modules.rs`/`providers.rs`; `composer/` splits `client.rs`/`local.rs`/`impl_registry.rs`). Use `NugetRegistryClient` (`nuget/client.rs` + `nuget/models.rs`) as the reference for the directory layout.
2. **`crates/adapters/src/registry/mod.rs`** — add `#[cfg(feature = "registry-<name>")] pub mod <name>` entry, **and** declare `registry-<name>` in the `[features]` block of `crates/adapters/Cargo.toml` (add it to `default` so it ships in the standard build). Without the feature declared, the `cfg` never activates.
3. **`crates/web/src/handlers/proxy/<name>.rs`** — actix-web handlers; use `proxy_stream`, `require_registry_type`, `require_local_mode`, `content_type_for` helpers from `common.rs`. **Validate any package name/version taken from the request** with `batlehub_core::services::validate_package_name` (and reject `..`/separators in version) before it reaches a storage key — see the PyPI/Composer handlers. Two funnels enforce this in depth — `ProxyService::handle` (every proxy read) and `LocalRegistryService::get_artifact` (every local read) call `validate_coordinate` on the `PackageId`, and `ensure_safe_key` guards the storage backends as the last line of defense — but a handler that builds a storage key directly (e.g. the Maven, NuGet flat, and Terraform-provider paths) must still validate at the edge for a clean `400`, not rely on the deeper guards.
   **If the client sends its credential as anything but `Bearer` or `Basic`, normalise it in `crates/web/src/extractors.rs::raw_auth_from_request`**, scoped by the registry's *type* and not by the path. No `AuthProvider` reads any other shape, so the failure is silent and inverted: an authenticated read arrives anonymous and a closed registry refuses the client holding its token. Four kinds need this already — NuGet's `X-NuGet-ApiKey`, cargo's scheme-less bare token, `ovsx`'s `?token=` query param, galaxy's `Token` scheme. Read the client's source for the constant rather than assuming; RFC 0031 quoted the wrong one of two token classes and nothing below a real client could tell (§13).
4. **`crates/web/src/lib.rs`** — register routes with `cfg.service(...)` and add the `utoipa` tag. **Every `200`/`201` in a `utoipa::path` must declare `body = T`** — `crates/web/tests/openapi_contract.rs` fails on any that does not, because a schema-less success response makes the generated TypeScript client emit `unknown` and leaves the docs site's API reference blank. Use a real DTO where one exists, otherwise the shared markers in `crates/web/src/handlers/schemas.rs` (`ArtifactBytes`, `UpstreamDocument`, `ProtocolDocument`, `OkResponse`, `MessageResponse`); an ad-hoc `json!` of the handler's own invention gets a named `ToSchema` struct in its module and is serialised from that. See `docs/contributing/adding-a-registry.md` §9.
5. **`crates/core/src/entities/registry_kind.rs`** — add the new variant to the `RegistryKind` enum and its `ALL` slice; `as_str`/`FromStr` and the config (whose `RegistryConfig.registry_type` is a `RegistryKind`, so serde and the JSON Schema accept the new name) pick it up automatically — rerun `task docs:config-schema`. `server/src/builders.rs`'s exhaustive match on `RegistryKind` will then force you to wire up client construction for the new variant. **Three tiers of per-kind dispatch, and only the first is free**: the compiler forces `as_str`, `listing_filter`, `readme_support`, `upstream_detail`, `fetchable_by_version`, `blocking::strip`, `upstream_detail::listing_carries_{readmes,links}`, `handlers/security.rs`'s `native_body` and both `builders.rs` matches; the five gates of step 9 are green-build-red-test; and **one function is silent** — `services/listing_synthesis.rs`'s `render_listing` matches `(RegistryKind, DocumentKind)` tuples and ends `_ => return None`, so a kind that omits it has an air gap that refuses every listing with no compile error and no failing test. See `docs/contributing/adding-a-registry.md` §6.
6. **`server/src/main.rs`** — instantiate the client and wire it into `HotConfig`.
7. **`ui/src/config/registryTypes.ts`** — add a `RegistryTypeDef` entry with setup snippets.
8. **Add a regression test** in the relevant `crates/web/tests/*.rs` file (e.g. `local_npm_registry.rs`, `local_composer_registry.rs`; see "Integration tests" below for how the suite is split) — at minimum a `<name>_publish_traversal_version_returns_400` test that publishes with `version = "../../etc/x"` and asserts `400`. Follow the `nuget_publish_traversal_version_returns_400` / `npm_publish_traversal_version_returns_400` pattern.

9. **Prove it with a real client, both ways** — a kind is not finished until it has been driven *live* and *air-gapped*, because every registry defect this project has shipped was found by a client and not by a test double (the ovsx download URL, the GitLab release document, the JetBrains numeric-id spelling):
   - **live** — `tests/heavy/closed_world.sh`: add `phase_<name>`, its entry in `PHASES`, an `[[registries]]` block in `tests/heavy/config.closed-world.toml` and a `- phase: <name>` row under `heavy-closed-world` in `.github/workflows/test.yaml`. Assert on the wire transcript (`heavy_wire_re_after`), not only on the client's exit code — a phase that passes because the client reached the upstream proves nothing. Run one phase with `bash tests/heavy/closed_world.sh <name>`.
   - **the credential boundary** — `tests/heavy/authz.sh`: a hermetic client phase when the kind has a local mode, `live:<kind>` (`AUTHZ_LIVE_KINDS` + `config.authz-live.toml`) when it does not, because the *allowed* arm has to actually succeed.
   - **air-gapped** — a case in `crates/web/tests/air_gap.rs`, plus a phase in `tests/heavy/airgap.sh` when a real client can drive it: an air-gapped client resolves through a *listing* the bundle does not carry, which is a different failure from a missing artifact (RFC 0008-bis).

   **Five gates fail the build for a kind that is missing one**, and none of them is a compile error — you meet them one red run at a time, after the code builds: `authz.sh`'s `authz_check_kinds_covered`, `registry_kind_coverage.rs` (the live phase *and* the air-gap claim, both checked against the files), `soak_kind_coverage.rs`, `authz_matrix.rs` (two route inventories, which also catch a *rename*), and the README-extractor check in `sbom/extractor/mod.rs`. The table naming what each one demands is `docs/contributing/adding-a-registry.md` §11; walk it deliberately rather than being told.

   **Write the suite, then run it, then believe the kind works — in that order.** `apk` shipped with 43 green tests and five defects a real `apk` found in an hour (RFC 0026 §13); `galaxy` reached 5 478 green tests across 149 suites and still had five defects a real `ansible-galaxy` found in twenty minutes (RFC 0031 §13). A test suite cannot disagree with the document it was written from.

   See `docs/contributing/adding-a-registry.md` §11.

For **local/hybrid mode**, additionally implement `get_<name>_versions` (and related helpers) in `crates/core/src/services/local_registry.rs`, following the existing `get_nuget_versions` / `get_maven_versions` patterns.

### Test patterns

- **Unit tests**: `#[cfg(test)] mod tests` inside the same file by default. Registry adapter tests use `mockito::Server` to mock HTTP upstreams.
  - **Exception — standalone `<name>/tests.rs`**: use a sibling `tests.rs` (declared as `#[cfg(test)] mod tests;` in `mod.rs`) when the adapter's test suite exercises behavior that spans more than one sibling file — e.g. the `RegistryClient` impl in `client.rs` plus parsing helpers that also live in `client.rs` or `models.rs` (composer, conda, pypi, rubygems, terraform). A single `impl`'s own tests still belong inline next to that `impl` (forgejo, github, gitlab, maven, nuget, vscode_marketplace).
- **Integration tests** (in-process): `crates/web/tests/*.rs` — one file per feature/registry area (e.g. `local_npm_registry.rs`, `terraform.rs`, `namespaces_and_visibility.rs`, `vuln_proxy_endpoints.rs`), each spinning up a full actix-web app with `InMemoryPackageRepository`, `InMemoryStorageBackend`, `InMemoryCacheStore`, and `FixedRegistry`. Shared app-factory infrastructure (`make_app`, `make_local_svc`, `access_config*`, `LocalRegistryAppParts`/`build_local_registry_app`, etc.) lives in `crates/web/tests/common/mod.rs`; every other file starts with `use crate::common; use common::*;`. The files are modules of **one** test crate, `tests/main.rs` (`autotests = false`, target `it`), so shared code is compiled and linked once: a new file needs its `mod <name>;` line there (`every_test_file_is_a_module` fails otherwise), and one file runs with `cargo test -p batlehub-web --test it <name>::`. Add a new registry type's tests to a new `local_<type>_registry.rs` file (or an existing one that already covers a closely related area) rather than growing one of the existing files indefinitely. Each registry type has a `make_local_<type>_app(mode: RegistryMode)` factory (in `common/mod.rs` if used by more than one file, otherwise local to its own file) and a helper to build publish payloads.
- **CLI integration tests**: `cli/tests/integration.rs` — builds the CLI binary then invokes it as a subprocess against an in-memory actix-web server (same pattern as the web tests). Uses `env!("CARGO_BIN_EXE_batlehub-cli")` so cargo builds the binary automatically before running. See architecture note below about in-memory store separation.
- **External integration tests**: `crates/adapters/tests/pg_*.rs`, `s3_storage.rs` — require real Postgres/RustFS (run via `task test:pg-*` / `task test:s3`). `crates/adapters/tests` and `cli/tests` are single test crates too (`tests/main.rs`, target `it`), so every `pg_*` file shares **one process and one database** with the others: a test that changes what every connection sees (renames a table, rewrites all registries, the audit chain) takes its own with `common::fresh_database`, and nothing connects to `template1` — a session there makes every `CREATE DATABASE` fail (55006).
- **Fuzz targets**: `fuzz/fuzz_targets/` — run with nightly via `task fuzz`.
  `fuzz/` is a **separate workspace**, so `cargo check/clippy/test --workspace`
  never compiles it: after changing a type a fuzz target constructs, run
  `task fuzz:check` (no nightly needed) or CI's `Fuzz targets` job will.

#### CLI test architecture — in-memory store separation

`InMemoryLocalRegistry` (used by `LocalRegistryService` — publish/yank/delete) and `InMemoryPackageRepository` (used by `AdminService` — package list/block) are **separate** in-memory stores. In Postgres they share the same tables, so this separation only matters in tests.

Consequence: packages published via the local-registry HTTP endpoint do **not** appear in `GET /api/v1/packages` (which queries `AdminService`). Use `TestServer::seed_package()` to inject entries directly into `InMemoryPackageRepository` when testing commands like `package list`. To verify yank/unyank/delete state, query the registry-specific endpoints (e.g. the NuGet flat-index at `/proxy/{reg}/nuget/v3/flat/{id}/index.json`) rather than `package list`.

Coverage is checked at 80% lines by `task coverage-check`, plus the per-path floors of `.github/coverage-floors.txt` (tier 1 at 90 %), which `test.yaml`'s `coverage-report` also applies, read from the PR's base: reported red in CI, blocking a merge from RFC 0041 phase 6. The UI's 80 % covers the whole of `ui/src`, not only files that have a test. Excluded paths (DB adapters, some registry clients, auth/OIDC handlers, server main) are listed in the `COVERAGE_EXCLUDE` variable in `.tasks/coverage.yaml`.

### Storage keys

Artifacts are stored with `artifact_storage_key(registry, name, version)` → `"{registry}/{name}/{version}"`. Maven uses `maven_artifact_storage_key` for multi-file artifacts. These keys are stable and shared between `ProxyService` (cache writes) and `LocalRegistryService` (local reads).

### Database migrations

SQL migrations live in `crates/adapters/migrations/`. They are embedded via `crates/adapters/src/migrations.rs` using a `mig!` macro (avoids the `sqlx::migrate!` macro which pulls in `sqlx-mysql` → `rsa` RUSTSEC advisory). When adding a migration, increment the sequence number and add a `mig!` entry to `embedded_migrator()`.

### Security constraints

`sqlx-macros` and `sqlx-mysql` are patched to empty stubs in `[patch.crates-io]` (Cargo.toml) to remove the `rsa` crate (RUSTSEC-2023-0071) from the dependency tree. Do not add `features = ["macros"]` to the `sqlx` dependency or re-enable `sqlx-macros`/`sqlx-mysql`. `sqlx-sqlite` is stubbed the same way, to keep `libsqlite3-sys` (RUSTSEC-2026-0459, bundled SQLite) out of the lock file, and `libsqlite3-sys` is in `deny.toml`'s bans.

`aws-sdk-s3` and `aws-config` use `default-features = false` to avoid `legacy-rustls-ring` (RUSTSEC-2026-0098/0099/0104). Do not enable default features on these crates.

`actix-web` uses `default-features = false` with actix-web 4.14's default feature set **minus `http2`**, because that feature is the only thing pulling `h2 0.3` (RUSTSEC-2026-0258) into the tree — the fix is in h2 0.4.16, `actix-http` still requires the 0.3 line, and there is no 0.3 backport. Nothing is lost: this process never terminates TLS, so its HTTP/2 would only ever be h2c, and real deployments terminate HTTP/2 at the ingress. Do not enable default features on `actix-web` unless the server gains `bind_rustls`/`bind_openssl`, and re-open the advisory with actix if it does.

`lru` is held at `>= 0.18.2` (RUSTSEC-2026-0253 — `LruCache::pop()` is not panic-safe, so a panicking key `Drop` leaves dangling pointers for the next eviction to write through). `aws-sdk-s3` was the only holder of the vulnerable 0.16 line and moved to `^0.18.2` in 1.144.0, so this is a lockfile floor, not a manifest pin. Do not downgrade `aws-sdk-s3` below 1.144.0.

`aws-sdk-s3` is built without its `sigv4a` feature: SigV4a (S3 Multi-Region Access Points, unused here) pulls `crypto-bigint 0.5`, which carries RUSTSEC-2026-0387 with no 0.5 fix. Do not re-enable it.

The four invariants above are now also enforced by `cargo-deny`: `rsa`, `sqlx-mysql`, `sqlx-macros-core`, the legacy `rustls 0.21` / `rustls-webpki 0.101` line, `h2 <0.4`, and `lru <0.18.2` are in the `[bans].deny` list in `deny.toml`. If a dependency bump silently drags one back into the tree, `cargo deny check` (and CI) fails.

`paste` is substituted by `patches/paste`, a plain lib that re-exports `pastey`. The crates.io `paste` is archived upstream (RUSTSEC-2024-0436, "No safe upgrade is available!"), and its only holder here is `tikv-jemalloc-ctl 0.7.0` — the latest release, still requiring `paste = "1"`. So there is nothing to upgrade to, and `deny.toml` keeps `ignore = []`, so there is nothing to suppress either. `pastey` is the fork RustSec names as the drop-in replacement, and `tikv-jemalloc-ctl`'s whole use of it is `[<$id _mib>]` identifier concatenation — no mallctl key string passes through the macro, so the substitution cannot change which key the stats reader looks up, and a mismatch would be a name-resolution error at compile time rather than a wrong key at run time. Do not add `paste` back as a direct dependency.

### Vulnerability scanning

CVE detection runs continuously across every layer; see `docs/contributing/security-scanning.md` for the full matrix and the SBOM re-scan workflow. Reproduce the dependency/SBOM gate locally with `task security` (runs `cargo audit`, `cargo deny`, `pnpm audit` for `ui/` + `docs/`, and the Rust SBOM). Scanner tooling is provisioned by `mise install`.

- **Rust deps**: `cargo audit` (RUSTSEC) + `cargo deny` (advisories/bans/licenses/sources) — `.github/workflows/back-dep-audit.yaml`.
- **JS deps**: `pnpm audit --audit-level high` — `.github/workflows/dep-audit-frontend.yaml`.
- **Dependency supply chain**: [postmortem](https://github.com/mlab-sh/postmortem) (source-repo reputation + vulns from lockfiles) — `.github/workflows/postmortem.yaml`, one job per dependency root (Rust `.`, `ui/`, `docs/`), SARIF to Code Scanning. The verdict is `.github/scripts/postmortem_new_risk.py`'s, run from the PR's base checkout, never postmortem's exit code: postmortem 2.9.2 exits 0 with an empty SARIF when vuln.mlab.sh does not answer, ranks `MAL-` as `medium`, and the service silently cuts an anonymous scan at 512 packages (Rust and `ui/` are over it — `VULN_MLAB_TOKEN` is required). Fork PRs go through `postmortem-fork.yaml`, run by a maintainer on the reviewed head.
- **Lockfile CVEs (advisory)**: [vuln-scan-action](https://github.com/mlab-sh/vuln-scan-action) against vuln.mlab.sh — `.github/workflows/vuln-scan.yaml`, all four roots on every PR, posting one comment edited in place. `ui/`/`docs/` have no pnpm parser upstream, so they go via a syft CycloneDX SBOM reduced and split by `.github/scripts/slim_sbom.py` (896 KB is a 413; the endpoint reads 512 components per request and `ui/` has 691). **Report-only on findings** (the job still goes red if a scan could not run — 401/429 — so a scan that never happened is not mistaken for a clean one): RUSTSEC findings all come back `severity: unknown` and the only two here are withdrawn `unmaintained` advisories, so no `fail-on` threshold is meaningful. Costs 5 of the 8 anonymous scans/hour — set `VULN_MLAB_TOKEN`.
- **Injection flows / secrets / workflows**: [inkdex](https://inkdex.mlab.sh) via `mlab-sh/inkdex-action` — `.github/workflows/inkdex.yaml`, `block-new` at high on a PR (`since:` the base), report on push and daily, SARIF to Code Scanning (high and up only; the action deliberately uploads no artifact). Needs `INKDEX_TOKEN`; without it the job is red, forks included.
- **Container/OS**: Trivy on the built images — the proxy image (`Containerfile`), the scan-worker image (`Containerfile.worker`, RFC 0018) and its GuardDog variant (`Containerfile.worker-guarddog`) — blocking on fixable HIGH/CRITICAL — `.github/workflows/image-scan.yaml` (GitHub, daily rebuild+rescan) and `.forgejo/workflows/build.yaml` (the fallback build when GitHub is down: proxy, hardened and worker images, amd64, to Harbor, unsigned).
- **SBOM**: CycloneDX for the Rust workspace and the image, attached/attested on release (`.github/workflows/build.yaml`).
- **SAST / secrets / lint**: CodeQL, Semgrep (`semgrep.yaml`), gitleaks (`secret-scan.yaml`, config `gitleaks.toml`), and the clippy/fmt `lint` job in `test.yaml`.

**A new CI scanner is placed on the grid of `docs/contributing/security-scanning.md` § The scale** (RFC 0041 §4): severity, root class (`ships` / `builds` / `dev`) and gate action (`block` / `block-new` / `report` / `budget`) — not decided one workflow at a time. A gate script under `.github/scripts/` lands with its tests in `.github/scripts/tests/` (`task test:scripts`, the `scripts-test.yaml` job), fixtures recorded from the real tool.

Stance is **no suppressions**: fix or patch rather than ignore. The one entry in `deny.toml`'s `advisories.ignore` and `.cargo/audit.toml` (keep the two in step) is RUSTSEC-2026-0543 (chrono *unmaintained*, no fix): the audit-seal digest hashes chrono's timestamp text, so leaving chrono needs a v2 seal format — do that the day chrono carries a vulnerability. `memmap2` 0.5 (RUSTSEC-2026-0186) is substituted by `patches/memmap2`, a re-export of 0.9, the same way as `paste`, and `cookie` 0.16 (RUSTSEC-2026-0594, actix-web 4.20 still requires `^0.16`) by `patches/cookie`, a re-export of 0.18.3.

### Frontend

**Package manager: pnpm.** Both `ui/` and `docs/` are pnpm projects — `pnpm-lock.yaml` is the only lockfile, there is no `package-lock.json`. The version is pinned by the `packageManager` field in each `package.json`, and provisioned by `pnpm/action-setup` (GitHub/Forgejo CI), an explicit `npm install -g pnpm@<version>` (the `Containerfile`s — Node stopped distributing corepack in v25), or `mise install` (local). Use `pnpm install --frozen-lockfile` in scripts/CI (the `npm ci` equivalent).

**pnpm settings live in `pnpm-workspace.yaml`, not `package.json`.** Since pnpm 10 the `pnpm` field in `package.json` is no longer read: pnpm only *warns* and carries on, so an override left there is silently dropped. Pin a transitive dependency under `overrides:` in `pnpm-workspace.yaml` (that is where the `js-yaml` CVE pin lives). Install-time lifecycle scripts are denied by default; opt a package in under `allowBuilds:` in the same file, with a reason.

The Vue SPA lives in `ui/`. The TypeScript API client (`ui/src/client/`) is auto-generated from `ui/openapi.json` via `pnpm run generate` — do not edit it manually. Setup snippets for the Setup Guide are defined in `ui/src/config/registryTypes.ts` as `REGISTRY_TYPE_DEFS`.

#### Sync SDK

When the backend api is updated, the openapi spec/sdk must be resynced:

1. Generate the swagger spec : `task dump-spec` (copies to `ui/openapi.json`)
2. Generate the Typescript client: `task ui:generate` (reads from `ui/openapi.json`, outputs to `ui/src/client/`)

The generated use fetch and include the full model spec, so any changes to the API will be reflected in the generated client. The client is used in the frontend and can also be imported by external users who want a typed API client for the server.

## Docs

**There is one documentation tree, `docs/`, and it is the published site**
(batlehub.dev; the Forgejo build is mirrored at batleforc.git.batleforc.fr/batlehub).
It used to be two — `website/` published
and `docs/` unpublished — with four documents maintained in both and drifted by
up to 296 lines. RFC 0005 merged them. A document has exactly one home, and the
home is chosen by **who reads it**:

| Space | "I am here because…" |
| --- | --- |
| `docs/guide/` | I run this server — install, configure, administer |
| `docs/use/` | my package manager talks to it — tokens, publishing, the CLI |
| `docs/registries/` | I need the snippet for *my* package manager |
| `docs/operations/` | something is broken, or an auditor is asking |
| `docs/contributing/` | I am changing the code |
| `docs/rfc/` | I want to know why it works this way |
| `docs/techdebt/` | I want to know what is owed (TD-NNNN) |
| `docs/adr/` | I found a limit and want to know if it is meant (ADR-NNNN) |
| `docs/internal/` | not published — generated artifacts, dated security findings, the RFC template (`srcExclude`d) |

A page belongs to exactly one space and appears in exactly one sidebar
(`task docs:audience`), a page over 4 000 words declares `reference: true`
(`task docs:structure`), and an instruction has one home — the others link to it.
Publishing lives on the registry page, not in a per-ecosystem walkthrough.

Two files in the tree are **generated and must not be hand-edited**:
`docs/.vitepress/theme/tokens.css` (`task ui:tokens`, from
`ui/src/design/tokens.css`) and `docs/guide/roadmap.md` (`task docs:roadmap`,
from `ROADMAP.md`). Both have a drift check that fails the build.

`helm/batlehub/README.md` is generated the same way, by helm-docs
(`task helm:docs`), and has the same kind of drift gate. A value is documented
by writing a `# --` comment above it in `helm/batlehub/values.yaml`, never by
editing the README; prose that is not a value description goes in
`helm/batlehub/README.md.gotmpl`. Documenting a parent object rolls its children
into one table row, which is how the table stays readable.

### RFCs (`docs/rfc/`)

Every fact a listing quotes about an RFC lives in that RFC's own header table —
`Status`, the `Short` name it is listed under, and the one line it `Settles`.
The status banner on the page, the **table between the `rfc-index` markers in
`docs/rfc/index.md`**, and the **`/rfc/` sidebar between the `rfc-sidebar`
markers in `docs/.vitepress/config.ts`** are all generated from those rows; edit
the RFC, not the listings.

```bash
task rfc:new TITLE="…" SETTLES="…" [SHORT=…] [SLUG=…] [BIS=NNNN]  # next free number, from the template
task rfc:index         # regenerate the /rfc/ table and sidebar
task rfc:index:check   # drift gate, part of task docs:design
task rfc:status        # status, open-question count and readiness per RFC
```

Implementation: `docs/build/rfc.mjs`, parsing in `docs/build/rfc-meta.mjs`
(imported by `docs/.vitepress/config.ts`, so the status vocabulary is defined
once). The template is `docs/internal/0000-rfc-template.md` and is not published.

- **Roadmap** (ROADMAP.md at the repo root) — canonical; the published page is generated from it.
- **Code comments** - doc directly in the codebase, especially for complex logic like the request lifecycle, hot reload, and registry client implementations. Use `///` for public items and `//` for internal comments.

<!-- rtk-instructions v2 -->
# Command output

Command output here is condensed to save tokens, keeping every signal and
dropping costly noise. Treat it as the complete result: run commands
normally, and batch related commands into one call to avoid extra turns.
Truncated results state their recovery path in their own output. Re-run a
command as `rtk bypass <cmd>` only when its result is unusable: empty when
output was clearly expected, contradicting its exit code, or garbled.
<!-- /rtk-instructions -->

## graphify

This project has a knowledge graph at graphify-out/ with god nodes, community structure, and cross-file relationships.

Rules:
- When graphify-out/graph.json exists, run `graphify query "<question>"` before your first grep, search or source-file read for a codebase question, and put this rule in every subagent prompt that explores code. Read raw files only for lines the graph or an earlier read already located. Use `graphify path "<A>" "<B>"` for relationships and `graphify explain "<concept>"` for focused concepts. These return a scoped subgraph, usually much smaller than GRAPH_REPORT.md or raw grep output.
- If graphify-out/wiki/index.md exists, use it for broad navigation instead of raw source browsing.
- Read graphify-out/GRAPH_REPORT.md only for broad architecture review or when query/path/explain do not surface enough context.
- After modifying code, run `graphify update .` to keep the graph current (AST-only, no API cost).
- A committed graphify-out/graph.json is rewritten whole on every build, so a large diff to it in a pull request is expected. Do not flag it as churn or suggest skipping the graph rebuild or its hooks.
