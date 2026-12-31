/**
 * The English navigation: the navbar and the page-grouped sidebars.
 *
 * These moved out of `config.ts` when the site gained a second locale. They are
 * a locale's property rather than the site's — VitePress resolves
 * `themeConfig.nav` and `themeConfig.sidebar` per locale, and between them they
 * hold every navigation label on the site, which is the largest single block of
 * translatable strings it has. `nav/fr.ts` is the same shape, translated.
 *
 * Two gates import this module rather than parsing the config for `link:`:
 * `check-audience.mjs` (one page, one sidebar *of its locale*) and
 * `check-links.mjs` (what the navigation makes reachable). Importing means a
 * typo here is a load error, where a regex over a moved literal quietly matches
 * nothing and reports every page as an orphan.
 */

// Navbar = top-level section entry points (a link, or a short dropdown). The detailed
// page tree for each section lives in the sidebar, so the two don't repeat
// the same items. Reference topics (Caching, Access Control, Package
// Explorer, SBOM, HA) are reached via the guide sidebar.
// No "Home" entry: the wordmark to its left already links there, and the
// navbar has exactly as much room as it has. Spending a slot on the one
// destination every visitor can already reach is what pushed the appearance
// toggle off the edge when the Config Generator was added.
export const nav = [
  // Five entries, one per space a visitor arrives for (RFC 0005-bis's spaces):
  // running the server, using it, a registry's snippet, operating it, and the
  // project. Seven flat entries — Install, Config Generator and Admin side by
  // side with the spaces they belong to — crowded the bar and forced the
  // hamburger at widths where five fit. The Config Generator stays one click
  // from the bar, next to Install, for the reason it was promoted: a visitor
  // who has decided to install needs a `config.toml` next.
  {
    text: "Server",
    items: [
      { text: "Install", link: "/guide/installation" },
      { text: "Config Generator", link: "/guide/config-generator" },
      { text: "Administration", link: "/guide/administration" },
    ],
    // Every /guide/ page except the roadmap, which is the project's.
    activeMatch: "^/guide/(?!roadmap)",
  },
  {
    text: "User Guide",
    link: "/use/",
    activeMatch: "/use/",
  },
  {
    text: "Registries",
    link: "/registries/",
    activeMatch: "/registries/",
  },
  {
    text: "Operations",
    link: "/operations/",
    activeMatch: "/operations/",
  },
  // About the project rather than about running it: nobody arrives at a
  // package proxy's documentation wanting the RFC index.
  {
    text: "Project",
    items: [
      { text: "Roadmap", link: "/guide/roadmap" },
      { text: "Contributing", link: "/contributing/" },
      { text: "Design history", link: "/rfc/" },
      { text: "Technical debt", link: "/techdebt/" },
      { text: "Architecture decisions", link: "/adr/" },
    ],
    activeMatch: "^/((contributing|rfc|techdebt|adr)/|guide/roadmap)",
  },
];

// Page-grouped sidebars: each entry links a sibling *page*, not an in-page
// anchor. VitePress's on-this-page outline (right aside) covers the headings
// within a page, so they are not duplicated in the left sidebar.
export const sidebar = {
  "/registries/": [
    {
      text: "Registries",
      items: [{ text: "Overview & matrix", link: "/registries/" }],
    },
    {
      text: "Source hosting",
      items: [
        { text: "GitHub", link: "/registries/github" },
        { text: "Forgejo / Gitea", link: "/registries/forgejo" },
        { text: "GitLab", link: "/registries/gitlab" },
      ],
    },
    {
      text: "Language package managers",
      items: [
        { text: "npm", link: "/registries/npm" },
        { text: "Cargo", link: "/registries/cargo" },
        { text: "Go Modules", link: "/registries/goproxy" },
        { text: "Maven", link: "/registries/maven" },
        { text: "PyPI", link: "/registries/pypi" },
        { text: "Conda", link: "/registries/conda" },
        { text: "Composer", link: "/registries/composer" },
        { text: "RubyGems", link: "/registries/rubygems" },
        { text: "NuGet", link: "/registries/nuget" },
        { text: "Terraform", link: "/registries/terraform" },
        { text: "Ansible Galaxy", link: "/registries/galaxy" },
      ],
    },
    {
      text: "Editor extensions",
      items: [
        { text: "OpenVSX", link: "/registries/openvsx" },
        { text: "VS Code Marketplace", link: "/registries/vscode-marketplace" },
        { text: "JetBrains Marketplace", link: "/registries/jetbrains-marketplace" },
      ],
    },
    {
      text: "OS / system packages",
      items: [
        { text: "Debian / APT", link: "/registries/deb" },
        { text: "RPM / YUM / DNF", link: "/registries/rpm" },
        { text: "Pacman / Arch", link: "/registries/pacman" },
        { text: "Alpine / apk", link: "/registries/apk" },
      ],
    },
    {
      text: "Binaries & mirrors",
      items: [
        { text: "JetBrains IDEs", link: "/registries/jetbrains" },
        { text: "Generic mirror", link: "/registries/generic" },
      ],
    },
    {
      text: "Build caches",
      items: [{ text: "Nix binary cache", link: "/registries/nix" }],
    },
    {
      text: "Toolchains",
      items: [
        { text: "Node (nvm, fnm, n, mise)", link: "/registries/nodedist" },
        { text: "Go toolchain (mise)", link: "/registries/godist" },
        { text: "Java (mise)", link: "/registries/mise-java" },
        { text: "mise versions host", link: "/registries/mise-versions" },
        { text: "Rust toolchain (rustup)", link: "/registries/rustup" },
        { text: "Devfile registry (Che, odo)", link: "/registries/devfile" },
        { text: "SDKMAN", link: "/registries/sdkman" },
      ],
    },
    {
      text: "Kubernetes",
      items: [{ text: "Helm", link: "/registries/helm" }],
    },
    {
      text: "Pipeline packs",
      items: [{ text: "Caffeine packs", link: "/registries/caffeine" }],
    },
    {
      text: "AI models",
      items: [{ text: "Hugging Face Hub", link: "/registries/huggingface" }],
    },
  ],
  // I am installing it, by one method. The hub page that chooses between them
  // stays in `/guide/` — listing it here too would file one page under two
  // sidebars, which is the thing `check-audience.mjs` refuses.
  "/guide/install/": [
    {
      text: "Installation",
      items: [
        { text: "Docker Compose", link: "/guide/install/compose" },
        { text: "Container image", link: "/guide/install/container" },
        { text: "Pre-built binary", link: "/guide/install/binary" },
        { text: "From source", link: "/guide/install/source" },
        { text: "Helm chart", link: "/guide/install/helm" },
      ],
    },
    {
      text: "Try it",
      items: [{ text: "Deploying the demo", link: "/guide/install/demo" }],
    },
    {
      text: "Migration",
      items: [{ text: "Migrating from Nexus", link: "/guide/install/migrate-from-nexus" }],
    },
  ],

  // I run this server.
  "/guide/": [
    {
      text: "Getting started",
      items: [
        { text: "What it does", link: "/guide/features" },
        { text: "Installation", link: "/guide/installation" },
        { text: "Configuration reference", link: "/guide/configuration" },
        { text: "Worked examples", link: "/guide/configuration-examples" },
        { text: "Config Generator", link: "/guide/config-generator" },
      ],
    },
    {
      text: "Administration",
      items: [
        { text: "Overview", link: "/guide/administration" },
        { text: "Server configuration", link: "/guide/admin-config" },
        { text: "Storage & health", link: "/guide/admin-storage-health" },
        { text: "Policies & packages", link: "/guide/admin-policies" },
        { text: "Access & audit", link: "/guide/admin-access" },
      ],
    },
    {
      text: "Reference",
      items: [
        { text: "Caching", link: "/guide/caching" },
        { text: "Access Control", link: "/guide/access-control" },
        { text: "Security gates", link: "/guide/security-gates" },
        { text: "Host-based routing", link: "/guide/host-routing" },
        { text: "Private upstreams", link: "/guide/private-upstreams" },
        { text: "Hot reload", link: "/guide/hot-reload" },
        { text: "SBOM", link: "/guide/sbom" },
        { text: "High Availability", link: "/guide/high-availability" },
        { text: "Server binary subcommands", link: "/guide/server-cli" },
        { text: "Capacity planning", link: "/guide/capacity-planning" },
      ],
    },
  ],

  // I have a package manager and a token, and I need this to work.
  "/use/": [
    {
      text: "Using BatleHub",
      items: [
        { text: "Overview", link: "/use/" },
        { text: "Publishing packages", link: "/use/publishing" },
        { text: "Organisations", link: "/use/organisations" },
        { text: "Command-line client", link: "/use/cli" },
        { text: "Cloning with git", link: "/use/git" },
      ],
    },
    {
      text: "Package Explorer",
      items: [
        { text: "Overview", link: "/use/package-explorer" },
        { text: "Upstream search", link: "/use/package-explorer-search" },
        { text: "Access control", link: "/use/package-explorer-access" },
        { text: "Cache & API", link: "/use/package-explorer-cache" },
      ],
    },
    {
      text: "When something is wrong",
      items: [
        { text: "Refused downloads", link: "/use/refused-downloads" },
        { text: "Vulnerability proxy", link: "/use/vulnerability-proxy" },
        { text: "mise", link: "/use/mise" },
        { text: "Workspace platforms", link: "/use/workspaces" },
        { text: "Troubleshooting", link: "/use/troubleshooting" },
      ],
    },
  ],

  // Something is broken, or an auditor is asking.
  "/operations/": [
    {
      text: "Operations",
      items: [{ text: "Overview", link: "/operations/" }],
    },
    {
      text: "Runbooks",
      items: [
        { text: "Incident response", link: "/operations/incident-response" },
        { text: "Disaster recovery", link: "/operations/disaster-recovery" },
        { text: "What leaves this instance", link: "/operations/egress" },
        {
          text: "Production hardening",
          link: "/operations/production-hardening",
        },
        { text: "Registry health check", link: "/operations/check-registries" },
        { text: "Air gap", link: "/operations/air-gap" },
        { text: "Upstream disappearance", link: "/operations/upstream-disappearance" },
        { text: "The scan worker", link: "/operations/scan-worker" },
      ],
    },
    {
      text: "Compliance",
      items: [
        { text: "Overview", link: "/operations/compliance" },
        { text: "GDPR", link: "/operations/compliance-gdpr" },
        { text: "ISO/IEC 27001", link: "/operations/compliance-iso27001" },
        { text: "Cyber Resilience Act", link: "/operations/compliance-cra" },
        { text: "NIS2 and DORA", link: "/operations/compliance-nis2-dora" },
        { text: "Change management", link: "/operations/change-management" },
        { text: "SOC 2 checklist", link: "/operations/soc2-checklist" },
        { text: "SIEM integration", link: "/operations/siem" },
        { text: "MD5 and SHA-1", link: "/operations/weak-hashes" },
      ],
    },
  ],

  // Someone changing the code.
  "/contributing/": [
    {
      text: "Contributing",
      items: [
        { text: "Overview", link: "/contributing/" },
        { text: "Working on BatleHub", link: "/contributing/contributing" },
        { text: "Testing", link: "/contributing/testing" },
        { text: "Personas", link: "/contributing/personas" },
        { text: "Vulnerability scanning & SBOMs", link: "/contributing/security-scanning" },
        { text: "Translating the docs", link: "/contributing/translating" },
      ],
    },
    {
      text: "Extending",
      items: [
        { text: "Adding a registry", link: "/contributing/adding-a-registry" },
        {
          text: "Adding a vulnerability scanner",
          link: "/contributing/adding-a-vulnerability-scanner",
        },
      ],
    },
  ],

  // What is known to be owed: measured, not yet decided. Beside the RFCs
  // because an entry that needs a design becomes one.
  "/techdebt/": [
    {
      text: "Technical debt",
      items: [
        { text: "What this is", link: "/techdebt/" },
        {
          text: "TD-0001 — The fixed cost of a request",
          link: "/techdebt/0001-per-request-sql-and-profile-coverage",
        },
        {
          text: "TD-0002 — The feat/devfile review leftovers",
          link: "/techdebt/0002-feat-devfile-review-leftovers",
        },
        {
          text: "TD-0003 — The container build time",
          link: "/techdebt/0003-container-build-time",
        },
        {
          text: "TD-0004 — Routing, the audit write, the pool",
          link: "/techdebt/0004-request-routing-and-db-writes",
        },
        {
          text: "TD-0005 — Upstream URL segment encoding",
          link: "/techdebt/0005-upstream-url-segment-encoding",
        },
        {
          text: "TD-0006 — mise .NET install feed",
          link: "/techdebt/0006-mise-dotnet-install-feed",
        },
        {
          text: "TD-0007 — The shortcut: ledger, ranked",
          link: "/techdebt/0007-shortcut-ledger",
        },
        {
          text: "TD-0008 — Range on every kind",
          link: "/techdebt/0008-range-on-every-kind",
        },
        {
          text: "TD-0009 — Fill resume after takeover",
          link: "/techdebt/0009-fill-resume-after-takeover",
        },
        {
          text: "TD-0010 — Xet pass bound by one core",
          link: "/techdebt/0010-xet-pass-bound-by-one-core",
        },
        {
          text: "TD-0011 — No removal of a local repo object",
          link: "/techdebt/0011-no-removal-for-local-repo-objects",
        },
      ],
    },
  ],

  // Limits kept on purpose. Beside the debt they were sorted out of, because
  // the same sweep decides which side a limit lands on.
  "/adr/": [
    {
      text: "Architecture decisions",
      items: [
        { text: "What this is", link: "/adr/" },
        {
          text: "ADR-0001 — Limits accepted in the code",
          link: "/adr/0001-accepted-limits",
        },
        {
          text: "ADR-0002 — A blocked version is hidden from listings and still refused by name",
          link: "/adr/0002-a-blocked-version-is-hidden-from-listings-and-still-refused-by-name",
        },
      ],
    },
  ],

  // Someone asking why it is like this. Ordered oldest-first, because these
  // read as a sequence: each one argues with the state the previous left.
  "/rfc/": [
    {
      text: "Design history",
      items: [
        { text: "What these are", link: "/rfc/" },
        { text: "What is next", link: "/rfc/plan" },
      ],
    },
    // The shelves are sidebar *sections*, one level deep like every other space
    // here, rather than groups nested inside "Design history". A nested group is
    // the one shape VitePress renders as a `role="button"` heading wrapping a
    // focusable caret — `axe:nested-interactive` on all 126 RFC pages — with the
    // title as an `h3` at the sidebar's 14px, which is off the type ramp. Two
    // rendered-gate failures for a fold nobody asked for.
    // BEGIN rfc-sidebar — generated by `task rfc:index` from each RFC's header table — do not edit by hand
    {
      text: "In the works",
      items: [
        {
          text: "0018-bis — Worker under load",
          link: "/rfc/0018-bis-the-worker-under-load-invocations-slots-and-results-by-content",
        },
        {
          text: "0025 — Generic publish",
          link: "/rfc/0025-generic-local-mode",
        },
        {
          text: "0033 — Authenticated JetBrains access",
          link: "/rfc/0033-authenticated-jetbrains-marketplace-access",
        },
        {
          text: "0041 — Test depth and gate scale",
          link: "/rfc/0041-test-depth-and-security-gate-scale",
        },
      ],
    },
    {
      text: "Ready to build",
      items: [
        {
          text: "0057 — Publish audit",
          link: "/rfc/0057-publish-audit-events",
        },
        {
          text: "0059 — Nexus compatibility",
          link: "/rfc/0059-nexus-compatibility-layer",
        },
      ],
    },
    {
      text: "Settled",
      items: [
        {
          text: "0001 — Subdomain routing",
          link: "/rfc/0001-subdomain-routing",
        },
        {
          text: "0002 — Vulnerability flags",
          link: "/rfc/0002-vulnerability-flags-and-exposure",
        },
        {
          text: "0003 — UI rework",
          link: "/rfc/0003-ui-rework",
        },
        {
          text: "0004 — Admin composition",
          link: "/rfc/0004-admin-composition-and-api-surface",
        },
        {
          text: "0004-bis — What 0004 left",
          link: "/rfc/0004-bis-what-rfc-0004-left",
        },
        {
          text: "0005 — One documentation tree",
          link: "/rfc/0005-docs-site-design-system",
        },
        {
          text: "0005-bis — Two readers, one home each",
          link: "/rfc/0005-bis-audience-split-and-one-home",
        },
        {
          text: "0006 — A block every ecosystem can see",
          link: "/rfc/0006-blocked-versions-hidden-everywhere",
        },
        {
          text: "0007 — The README, per version",
          link: "/rfc/0007-package-readmes",
        },
        {
          text: "0007-bis — The three 0007 deferred",
          link: "/rfc/0007-bis-images-search-and-fetch",
        },
        {
          text: "0008 — mise in an air-gapped estate",
          link: "/rfc/0008-mise-in-an-air-gapped-estate",
        },
        {
          text: "0008-bis — Listings across the gap",
          link: "/rfc/0008-bis-listings-across-the-gap",
        },
        {
          text: "0009 — Every endpoint the client actually calls",
          link: "/rfc/0009-protocol-coverage",
        },
        {
          text: "0010 — The toolchain layer",
          link: "/rfc/0010-toolchain-managers",
        },
        {
          text: "0011 — Authenticated OpenVSX access",
          link: "/rfc/0011-openvsx-login",
        },
        {
          text: "0011-bis — Namespace-scoped visibility",
          link: "/rfc/0011-bis-namespace-scoped-visibility",
        },
        {
          text: "0012 — Signed URLs for the credential-less request",
          link: "/rfc/0012-signed-urls-for-terraform",
        },
        {
          text: "0013 — What the console owes a reader",
          link: "/rfc/0013-console-answers-for-a-package",
        },
        {
          text: "0014 — Upstream disappearance",
          link: "/rfc/0014-upstream-disappearance",
        },
        {
          text: "0015 — Grants on the hierarchy",
          link: "/rfc/0015-grants-on-the-resource-hierarchy",
        },
        {
          text: "0015-bis — Organisations",
          link: "/rfc/0015-bis-organisations",
        },
        {
          text: "0016 — Retention and tombstones",
          link: "/rfc/0016-retention-and-the-permanence-of-a-published-name",
        },
        {
          text: "0017 — Grants editor",
          link: "/rfc/0017-writing-grants-at-the-package-and-version-tiers",
        },
        {
          text: "0018 — Supply-chain quarantine and verdicts",
          link: "/rfc/0018-supply-chain-quarantine-and-verdicts",
        },
        {
          text: "0019 — Forge registries: refs, releases, raw",
          link: "/rfc/0019-git-forge-registries-refs-releases-raw",
        },
        {
          text: "0020 — Signed VSIX assets",
          link: "/rfc/0020-signing-at-the-vscode-marketplace-registry",
        },
        {
          text: "0021 — releases into registries",
          link: "/rfc/0021-forge-releases-into-registries",
        },
        {
          text: "0022 — Sandbox runtimes",
          link: "/rfc/0022-sandbox-runtimes",
        },
        {
          text: "0023 — che-code fork",
          link: "/rfc/0023-che-code-fork",
        },
        {
          text: "0024 — rustup dist",
          link: "/rfc/0024-rustup-dist",
        },
        {
          text: "0026 — Alpine apk",
          link: "/rfc/0026-alpine-apk",
        },
        {
          text: "0027 — Homebrew",
          link: "/rfc/0027-homebrew",
        },
        {
          text: "0028 — Nix binary cache",
          link: "/rfc/0028-nix-binary-cache",
        },
        {
          text: "0029 — Helm charts",
          link: "/rfc/0029-helm-charts",
        },
        {
          text: "0030 — JSR",
          link: "/rfc/0030-jsr",
        },
        {
          text: "0031 — Ansible Galaxy",
          link: "/rfc/0031-ansible-galaxy",
        },
        {
          text: "0032 — NuGet v2",
          link: "/rfc/0032-nuget-v2",
        },
        {
          text: "0034 — full-ICU node",
          link: "/rfc/0034-full-icu-node",
        },
        {
          text: "0035 — Devfile registries",
          link: "/rfc/0035-devfile-registry",
        },
        {
          text: "0036 — Regulatory alignment",
          link: "/rfc/0036-regulatory-alignment",
        },
        {
          text: "0037 — Config validation for another process",
          link: "/rfc/0037-config-validation-for-another-process",
        },
        {
          text: "0038 — client setup apply",
          link: "/rfc/0038-client-setup-apply",
        },
        {
          text: "0039 — Devfile publish",
          link: "/rfc/0039-devfile-local-mode",
        },
        {
          text: "0040 — CLI grammar and coverage",
          link: "/rfc/0040-cli-grammar-and-coverage",
        },
        {
          text: "0042 — Security console by verb",
          link: "/rfc/0042-security-console-by-verb",
        },
        {
          text: "0043 — mise versions host",
          link: "/rfc/0043-mise-versions-host",
        },
        {
          text: "0044 — Scan visibility and admin views",
          link: "/rfc/0044-scan-visibility-and-admin-views",
        },
        {
          text: "0045 — mise auto-wire",
          link: "/rfc/0045-mise-auto-wire",
        },
        {
          text: "0046 — Admin red paths",
          link: "/rfc/0046-admin-red-paths",
        },
        {
          text: "0047 — mise backends coverage",
          link: "/rfc/0047-mise-backends-coverage",
        },
        {
          text: "0048 — mise core toolchains",
          link: "/rfc/0048-mise-core-toolchains",
        },
        {
          text: "0048-bis — Cross-replica cold fill",
          link: "/rfc/0048-bis-cross-replica-cold-fill",
        },
        {
          text: "0049 — Config JSON Schema",
          link: "/rfc/0049-config-json-schema",
        },
        {
          text: "0050 — Security console and admin nav",
          link: "/rfc/0050-security-console-completion-and-admin-navigation",
        },
        {
          text: "0051 — Package allowlist",
          link: "/rfc/0051-package-allowlist",
        },
        {
          text: "0052 — GitHub attestations",
          link: "/rfc/0052-github-attestations",
        },
        {
          text: "0053 — mise bootstrap rules",
          link: "/rfc/0053-mise-bootstrap-url-replacements",
        },
        {
          text: "0054 — RPM epoch storage",
          link: "/rfc/0054-rpm-epoch-storage-path",
        },
        {
          text: "0055 — Caffeine packs",
          link: "/rfc/0055-caffeine-pack-registry",
        },
        {
          text: "0056 — Git smart HTTP proxy",
          link: "/rfc/0056-git-smart-http-mirrors",
        },
        {
          text: "0058 — Hugging Face Hub",
          link: "/rfc/0058-huggingface-hub",
        },
      ],
    },
    // END rfc-sidebar
  ],
};
