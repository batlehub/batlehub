//! The OpenAPI document and the self-hosted Scalar reference that serves it.

use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::OpenApi;
use utoipa_actix_web::AppExt;
use utoipa_scalar::{Scalar, Servable as _};

use crate::collect_routes;

#[derive(OpenApi)]
#[openapi(
    info(
        description = "BatleHub — a caching proxy and private registry for package managers. `/proxy/{registry}/…` speaks each client's own protocol; `/api/v1/…` is the console and admin API.",
        contact(name = "BatleHub", url = "https://github.com/batlehub/batlehub"),
    ),
    tags(
        (name = "proxy/github",   description = "GitHub proxy — releases, assets, tarballs, raw files (also serves Forgejo/Gitea registries, which share this URL scheme)"),
        (name = "proxy/git",      description = "Git over smart HTTP (RFC 0056) — clones and fetches served from a forge registry's mirrors of the repositories `[registries.git].repos` lists; protocol v2, read-only"),
        (name = "proxy/gitlab",   description = "GitLab proxy — releases, release link assets, and source archives"),
        (name = "proxy/deb",      description = "Debian APT repository — proxy + local hosting (Packages/Release generation, Ed25519 OpenPGP signing)"),
        (name = "proxy/rpm",      description = "RPM/YUM repository — proxy + local hosting (repodata generation, Ed25519 OpenPGP signing)"),
        (name = "proxy/pacman",   description = "Arch Linux pacman repository — proxy + local hosting (.pkg.tar.zst, repo DB generation, Ed25519 OpenPGP signing)"),
        (name = "proxy/apk",      description = "Alpine apk repository — proxy with the index relayed byte-exact and a real coordinate on every .apk, plus local hosting with an RSA-signed APKINDEX"),
        (name = "proxy/npm",      description = "npm proxy — packuments, version metadata, tarballs"),
        (name = "proxy/cargo",    description = "Cargo proxy — sparse index, crate metadata, .crate downloads"),
        (name = "proxy/openvsx",  description = "OpenVSX & VS Code Marketplace — extension gallery (extensionquery, assets, item), the OpenVSX REST API, VSIX packages, and private extension publishing"),
        (name = "proxy/goproxy",    description = "Go module proxy — version info, go.mod, and zip downloads"),
        (name = "proxy/terraform",  description = "Terraform registry — provider and module proxy, private module/provider publishing"),
        (name = "proxy/rubygems",   description = "RubyGems registry — gem downloads, version listing, and private gem publishing"),
        (name = "proxy/pypi",       description = "PyPI registry — simple index proxy with URL rewriting, wheel/sdist downloads, and twine-compatible publish"),
        (name = "proxy/conda",      description = "Conda channel proxy — repodata.json, package downloads, and private channel publishing"),
        (name = "proxy/nuget",      description = "NuGet registry — service index, flat container, registration metadata, .nupkg download, and private package publishing"),
        (name = "proxy/jetbrains-marketplace", description = "JetBrains Marketplace — IDE-facing plugin API (search, compatible updates, meta.json, downloads), updatePlugins.xml custom repository, and marketplace-compatible plugin publishing"),
        (name = "proxy/generic",    description = "Generic file mirror — path-addressed proxy cache for upstreams with no package protocol (toolchain tarballs, vendor CDNs), restricted by a path_allow allowlist"),
        (name = "proxy/mise-versions", description = "mise's versions host (mise-versions.jdx.dev) — tool version lists filtered by the block list and the age gate, the install beacon absorbed on site, the GitHub mirror refused so mise asks the rerouted GitHub API (RFC 0043)"),
        (name = "proxy/mise-java",  description = "mise's JVM catalogue (mise's core:java) — mise-java.jdx.dev's metadata documents filtered by vendor_hosts, the block list and the age gate, and each row's archive fetched from its vendor over https, redirects checked against vendor_hosts and redirect_hosts, so a JDK can be blocked, age-gated and air-gapped (RFC 0048)"),
        (name = "proxy/godist",     description = "Go toolchain distribution (mise's core:go) — dl.google.com/go as a typed registry: each archive checked against go.dev's release document and verified at cache write, its .sha256 answered from that document, a blocked release refused on both, and the document served filtered as index.json"),
        (name = "proxy/nodedist",   description = "Node distributions (nvm, fnm, n, mise) — the nodejs.org/dist tree as a typed registry: filtered index.tab/index.json listings, per-release tarballs and SHASUMS256.txt byte-exact"),
        (name = "proxy/nix",        description = "Nix binary cache (nix, cachix-style substituters) — the substituter protocol as a registry kind: narinfos relayed with only `URL:` rewritten so every `Sig:` still verifies, a blocked store path absent as the protocol's own 404, NARs cached under a coordinate, and stale upstream-shaped NAR URLs resolved through a reverse index"),
        (name = "proxy/devfile",    description = "Devfile registries (Eclipse Che, registry-library, odo) — the stack catalogue as a registry kind: the legacy and v2 indexes filtered registry-wide, each stack version's devfile, OCI manifest and layers relayed byte-exact and verified, a digest served only when an allowed version names it"),
        (name = "proxy/caffeine",   description = "Caffeine pack registries (RFC 0055) — local only: a pack's versions and latest, each version's metadata (sha256, size, requires, yank reason, quarantine, provenance), the .tar.zst archive, and publish with server-side pack validation"),
        (name = "proxy/huggingface", description = "Hugging Face Hub (RFC 0058) — this instance as `HF_ENDPOINT`: the repository documents filtered by the registry's policy, files resolved at a commit through the cache, `whoami-v2`"),
        (name = "proxy/helm",       description = "Helm chart repositories (classic index.yaml) — the index filtered registry-wide with every chart URL rewritten to this instance, archives and .prov files relayed byte-exact from the URL the upstream index names, and ChartMuseum's upload API and listings in local mode"),
        (name = "proxy/galaxy",     description = "Ansible Galaxy — the collections API v3 as a registry kind: the versions list filtered and served as one page, download_url rewritten to this instance, collection publish with its import-task poll, and the v1 role surface behind `roles`"),
        (name = "proxy/rustup",     description = "Rust toolchains (rustup, mise) — the static.rust-lang.org tree as a typed registry: channel manifests filtered and their .sha256 recomputed, blocked releases refused or repaired, component archives cached per release"),
        (name = "proxy/sdkman",     description = "SDKMAN — the candidates API and the download broker as one registry: filtered versions/all, candidates/default and the rendered sdk list table, a blocked version answered `invalid` at candidates/validate, hook scripts relayed byte-exact, the broker's 302 followed server-side and cached"),
        (name = "front-office",     description = "User-facing package information"),
        (name = "user",             description = "Caller-scoped reads — quota, downloads and advisories for whoever holds the token, never for anyone else"),
        (name = "security",         description = "Supply-chain verdicts (RFC 0018) — what a held or warned version is held for, when it lifts, and a rescan request; what `batlehub why` and `batlehub wait` read"),
        (name = "explore",          description = "Package explorer — browse and search across registries"),
        (name = "nexus-compat",     description = "Nexus Repository REST v1 (RFC 0059) — status, repositories, components, assets and search, component upload and delete, on the main host, answering only about registries that declare a Nexus name"),
        (name = "orgs",           description = "Organisations (RFC 0015-bis) — a namespace with owners and members: pages, membership, attached namespaces, hand-over"),
        (name = "back-office",    description = "Admin management (requires Admin role)"),
        (name = "notifications",  description = "Inbound webhook receiver — accepts events from external systems"),
        (name = "proxy/maven",    description = "Maven repository — proxy and local hosting under `maven2/`, artifact upload"),
        (name = "proxy/composer", description = "Composer (Packagist) — packages.json, p2 metadata, dist ZIPs, security advisories, private package upload and yank"),
        (name = "proxy/forgejo",  description = "Forgejo/Gitea — the package-registry API and release assets by attachment uuid"),
        (name = "proxy/jetbrains", description = "JetBrains IDE archives — the download CDN as a path-addressed proxy cache, no local hosting"),
        (name = "air-gap",        description = "Air-gap sink (RFC 0008) — where a rewrite rule sends a host no mirror covers; never fetches, answers 501 and records the host"),
        (name = "banner",         description = "The global admin banner, readable without a token"),
    ),
    modifiers(&SecurityAddon),
)]
pub struct ApiDoc;

struct SecurityAddon;

impl utoipa::Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer_token",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("token")
                    .build(),
            ),
        );
    }
}

/// Return the raw OpenAPI JSON spec (auto-collected from route registrations).
pub fn openapi_spec() -> utoipa::openapi::OpenApi {
    let (_, openapi) = actix_web::App::new()
        .into_utoipa_app()
        .openapi(ApiDoc::openapi())
        .configure(collect_routes)
        .split_for_parts();
    openapi
}

/// Where the self-hosted Scalar bundle lives, relative to this origin.
///
/// Written there by `ui/build/copy-scalar.mjs` from the `@scalar/api-reference`
/// devDependency, and served by the console's static-file mount. Under
/// `assets/`, which [`crate::spa`] treats as build-owned: a missing file stays a
/// `404` rather than falling through to `index.html`, which is what lets
/// [`scalar_bundle_present`] detect its absence rather than the browser
/// receiving HTML where a `.js` was expected.
///
/// # Why this is not a CDN URL any more
///
/// `utoipa-scalar`'s stock template requests
/// `https://cdn.jsdelivr.net/npm/@scalar/api-reference` — **no version, no
/// integrity** — so every future release of a third-party package executed
/// automatically on the origin the console keeps its bearer *and refresh* tokens
/// on. Pinning the URL with an SRI hash closed the integrity half. Self-hosting
/// closes the rest:
///
/// - a private registry is frequently run with **no egress at all**, and
///   `/scalar` was a blank page in every such deployment;
/// - every load leaked the operator's IP and referrer to a third party;
/// - the page no longer depends on a CDN's uptime for this server's own docs;
/// - `script-src` drops to `'self'` — no third-party script origin remains, and
///   the SRI hash is unnecessary because same-origin needs no vouching;
/// - the bundle's supply chain (25 direct dependencies, ~190 transitive) is now
///   declared in `ui/pnpm-lock.yaml`, so `pnpm audit`, postmortem and the SBOM
///   cover it. That code was always shipped to the browser; it was simply not
///   declared anywhere a scanner could see.
pub const SCALAR_BUNDLE_PATH: &str = "assets/scalar/standalone.js";

/// The BatleHub skin for the reference, written beside the bundle by
/// `ui/build/copy-scalar.mjs` from the console's design tokens. Same-origin, so
/// `style-src 'self'` in [`API_DOCS_CSP`] admits it.
pub const SCALAR_THEME_PATH: &str = "assets/scalar/batlehub.css";

/// Whether the built bundle is present under `static_dir`.
///
/// `static_dir` is optional, and a deployment that serves the API without the
/// console has no bundle to load. Rather than fall back to the CDN — which would
/// silently reinstate everything above, on exactly the air-gapped deployments
/// least able to reach it — `/scalar` degrades honestly. See
/// [`scalar_unavailable_html`].
pub fn scalar_bundle_present(static_dir: Option<&std::path::Path>) -> bool {
    static_dir.is_some_and(|dir| dir.join(SCALAR_BUNDLE_PATH).is_file())
}

/// The `/scalar` document.
///
/// The `$spec` placeholder is substituted by `Scalar::to_html`. The block
/// holding it is `type="application/json"`, so it is data the bundle reads, not
/// script the browser executes — which is why the CSP on this route needs no
/// `'unsafe-inline'` for scripts.
///
/// # `data-configuration`
///
/// The bundle reads `#api-reference[data-configuration]` as JSON. Rendering this
/// page in a real browser showed it reaching **three** third-party origins, not
/// the one the script tag named, so two of them are turned off here:
///
/// - `withDefaultFonts: false` — the default theme `@font-face`s fourteen
///   `.woff2` files from `fonts.scalar.com`. A font carries no integrity
///   attribute, so that origin could never have been pinned the way the bundle
///   was; it is dropped instead and the system font stack renders the page.
/// - `proxyUrl: ""` — "Test Request" otherwise routes through
///   `proxy.scalar.com`, which would send an operator's request — URL, headers,
///   and any token pasted into the explorer — through a third party. Empty means
///   the browser calls the API directly, which is same-origin here: this page
///   documents the server serving it.
/// - `agent` / `mcp` — "Ask AI" sends the spec and the question to Scalar's
///   hosted agent, and the bundle turns it on by itself whenever the page is
///   served from `localhost`. Both are therefore `disabled` unless the operator
///   opts in with [`ScalarAgent`] (`[server.api_docs] ai_agent`); MCP stays off
///   either way.
/// - `theme: "none"` — no preset; [`SCALAR_THEME_PATH`] paints the page with
///   the console's tokens instead.
///
/// The third origin, `api.scalar.com/vector/registry/*`, is **not** fixable
/// here or by self-hosting: those URLs are hardcoded in the bundle and ignore
/// the `apiBaseUrl` setting that looks like it should govern them (tried, no
/// effect). They are stopped one level out, by `connect-src 'self'` in
/// [`API_DOCS_CSP`] — which is why that directive is not the `*` an API explorer
/// superficially wants.
fn scalar_html(agent: Option<&ScalarAgent>) -> String {
    let agent = match agent {
        None => serde_json::json!({ "disabled": true }),
        Some(ScalarAgent { key: None }) => serde_json::json!({}),
        Some(ScalarAgent { key: Some(key) }) => serde_json::json!({ "key": key }),
    };
    let configuration = serde_json::json!({
        "withDefaultFonts": false,
        "proxyUrl": "",
        "theme": "none",
        "agent": agent,
        "mcp": { "disabled": true },
    })
    .to_string()
    // The value sits in a single-quoted attribute; an operator-supplied key
    // must not be able to close it.
    .replace('&', "&amp;")
    .replace('\'', "&#39;");
    format!(
        r#"<!doctype html>
<html>
<head>
    <title>BatleHub API</title>
    <meta charset="utf-8"/>
    <meta name="viewport" content="width=device-width, initial-scale=1"/>
    <link rel="stylesheet" href="/{SCALAR_THEME_PATH}"/>
</head>
<body>
<script id="api-reference"
        type="application/json"
        data-configuration='{configuration}'>
    $spec
</script>
<script src="/{SCALAR_BUNDLE_PATH}"></script>
</body>
</html>
"#
    )
}

/// The `/scalar` document when the bundle is not on disk.
///
/// Honest degradation, chosen over a CDN fallback: falling back would reinstate
/// the third-party script exactly where it is least wanted, and would do it
/// silently — the page would look fine to anyone with egress and fail for
/// everyone else, which is how the original problem stayed unnoticed.
///
/// The spec is still embedded, in the same `type="application/json"` block the
/// working page uses, so `curl <this url>` remains a way to get the OpenAPI
/// document out of a server with no console assets. The page says so.
///
/// No script and no external reference of any kind, so it renders identically
/// under [`API_DOCS_CSP`].
fn scalar_unavailable_html() -> String {
    format!(
        r#"<!doctype html>
<html>
<head>
    <title>BatleHub API</title>
    <meta charset="utf-8"/>
    <meta name="viewport" content="width=device-width, initial-scale=1"/>
</head>
<body>
<h1>API reference unavailable</h1>
<p>
    The interactive reference is served from this origin rather than a CDN, and
    its bundle is part of the console's build output. This server is running
    without it &mdash; either <code>[server] static_dir</code> is not configured,
    or the directory it points at does not contain
    <code>{SCALAR_BUNDLE_PATH}</code>.
</p>
<p>
    Build the console (<code>pnpm --dir ui install &amp;&amp; pnpm --dir ui run
    build</code>) and point <code>static_dir</code> at <code>ui/dist</code>.
</p>
<p>
    The OpenAPI document itself is unaffected: it is embedded in this page, so
    <code>curl</code> on this URL still yields it, and
    <code>batlehub dump-spec</code> writes it to a file.
</p>
<script id="api-reference" type="application/json">
    $spec
</script>
</body>
</html>
"#
    )
}

/// The operator's opt-in to Scalar's hosted "Ask AI" agent on `/scalar`
/// (`[server.api_docs] ai_agent`). Its presence as app data is also what lets
/// [`middleware::protocol_document_csp`] send [`API_DOCS_AI_CSP`] instead of
/// [`API_DOCS_CSP`], since the agent cannot reach its backend otherwise — but
/// only where the bundle will show the agent: with a [`key`](Self::key), or on
/// a `localhost`-like host. A keyless agent on any other host is hidden, and
/// the strict policy stays.
#[derive(Clone, Debug, Default)]
pub struct ScalarAgent {
    /// Required by the bundle anywhere but `localhost`.
    pub key: Option<String>,
}

/// Return a Scalar API docs service using the provided OpenAPI spec.
///
/// `static_dir` is the configured console directory, if any; it decides which of
/// the two templates is served. See [`SCALAR_BUNDLE_PATH`] for why the bundle is
/// local, and [`scalar_unavailable_html`] for why there is no CDN fallback. The
/// route's `Content-Security-Policy` is applied by
/// [`middleware::protocol_document_csp`], which sends [`API_DOCS_CSP`] on this
/// prefix, or [`API_DOCS_AI_CSP`] where the [`ScalarAgent`] can show.
pub fn scalar(
    openapi: utoipa::openapi::OpenApi,
    static_dir: Option<&std::path::Path>,
    agent: Option<&ScalarAgent>,
) -> Scalar<utoipa::openapi::OpenApi> {
    let html = if scalar_bundle_present(static_dir) {
        scalar_html(agent)
    } else {
        scalar_unavailable_html()
    };
    Scalar::with_url("/scalar", openapi).custom_html(html)
}

#[cfg(test)]
mod scalar_tests {
    use super::*;

    /// The finding this replaces: an unpinned, unchecked third-party script on
    /// the origin that holds the console's tokens. Now there is no third-party
    /// script at all.
    #[test]
    fn the_reference_loads_nothing_from_a_third_party() {
        for html in [scalar_html(None), scalar_unavailable_html()] {
            assert!(
                !html.contains("//"),
                "no protocol-relative or absolute external URL may appear: {html}"
            );
            assert!(!html.contains("cdn.jsdelivr.net"));
            assert!(!html.contains("scalar.com"));
            assert!(!html.contains("http:") && !html.contains("https:"));
        }
    }

    /// The bundle is same-origin, so it needs no `integrity`/`crossorigin` — and
    /// must not silently regain an absolute `src`.
    #[test]
    fn the_bundle_is_referenced_by_a_root_relative_path() {
        let html = scalar_html(None);
        assert!(html.contains(&format!(r#"<script src="/{SCALAR_BUNDLE_PATH}">"#)));
        assert!(!html.contains("integrity="));
        assert!(!html.contains("crossorigin="));
    }

    /// `withDefaultFonts` and `proxyUrl` are what stop `fonts.scalar.com` and
    /// `proxy.scalar.com`; both were confirmed in a browser.
    #[test]
    fn the_reference_turns_off_the_two_configurable_third_party_calls() {
        let html = scalar_html(None);
        assert!(html.contains(r#""withDefaultFonts":false"#));
        assert!(html.contains(r#""proxyUrl":"""#));
    }

    /// "Ask AI" and the MCP button talk to Scalar's hosted services; the
    /// bundle enables the agent on its own for any `localhost` URL.
    #[test]
    fn the_reference_turns_off_the_hosted_ai_features() {
        let html = scalar_html(None);
        assert!(html.contains(r#""agent":{"disabled":true}"#));
        assert!(html.contains(r#""mcp":{"disabled":true}"#));
    }

    /// Opting in enables the agent (and carries the key), never MCP.
    #[test]
    fn the_operator_can_turn_the_agent_on() {
        let html = scalar_html(Some(&ScalarAgent { key: None }));
        assert!(html.contains(r#""agent":{}"#));
        assert!(html.contains(r#""mcp":{"disabled":true}"#));

        let html = scalar_html(Some(&ScalarAgent {
            key: Some("k-1".into()),
        }));
        assert!(html.contains(r#""agent":{"key":"k-1"}"#));
    }

    /// The key is operator input written into a single-quoted attribute.
    #[test]
    fn an_agent_key_cannot_break_out_of_the_attribute() {
        let html = scalar_html(Some(&ScalarAgent {
            key: Some("x'><script src=/evil.js></script>".into()),
        }));
        assert!(!html.contains("x'>"));
        assert!(html.contains("x&#39;>"));
    }

    /// The skin is same-origin and replaces the presets rather than layering
    /// over one.
    #[test]
    fn the_reference_is_skinned_with_the_console_tokens() {
        let html = scalar_html(None);
        assert!(html.contains(&format!(
            r#"<link rel="stylesheet" href="/{SCALAR_THEME_PATH}"/>"#
        )));
        assert!(html.contains(r#""theme":"none""#));
    }

    /// `Scalar::to_html` substitutes `$spec`; losing the placeholder would serve
    /// an empty reference that still looks fine. Both templates carry it — the
    /// degraded one deliberately, so `curl` still yields the document.
    #[test]
    fn both_templates_keep_the_spec_placeholder() {
        assert!(scalar_html(None).contains("$spec"));
        assert!(scalar_unavailable_html().contains("$spec"));
    }

    /// The degraded page must not be a blank or misleading success — it has to
    /// say what is missing and how to fix it.
    #[test]
    fn the_degraded_page_explains_itself() {
        let html = scalar_unavailable_html();
        assert!(html.contains("static_dir"));
        assert!(html.contains(SCALAR_BUNDLE_PATH));
        assert!(
            !html.contains("<script src="),
            "the degraded page must load no script at all"
        );
    }

    /// Absence must be detected, not assumed: an unconfigured `static_dir`, a
    /// directory without the bundle, and a directory with it are three different
    /// answers.
    #[test]
    fn bundle_presence_follows_the_file_not_the_config() {
        let dir = tempfile::tempdir().expect("tempdir");

        assert!(
            !scalar_bundle_present(None),
            "no static_dir means no bundle"
        );
        assert!(
            !scalar_bundle_present(Some(dir.path())),
            "a static_dir without the bundle is not a bundle"
        );

        let bundle = dir.path().join(SCALAR_BUNDLE_PATH);
        std::fs::create_dir_all(bundle.parent().expect("parent")).expect("mkdir");
        std::fs::write(&bundle, b"/* bundle */").expect("write");
        assert!(scalar_bundle_present(Some(dir.path())));
    }

    /// A directory at the bundle's path is not a bundle, and `is_file` is what
    /// makes that true — `exists()` would have been satisfied by it.
    #[test]
    fn a_directory_at_the_bundle_path_is_not_a_bundle() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(SCALAR_BUNDLE_PATH)).expect("mkdir");
        assert!(!scalar_bundle_present(Some(dir.path())));
    }

    /// The service picks its template from the same predicate.
    #[test]
    fn the_service_serves_the_degraded_page_without_a_bundle() {
        let spec = openapi_spec();
        let rendered = scalar(spec, None, None).to_html();
        assert!(rendered.contains("API reference unavailable"));
        assert!(!rendered.contains("<script src="));
    }
}
