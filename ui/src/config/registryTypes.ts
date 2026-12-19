import type { MeResponse } from "@/client/types.gen";

export interface SnippetContext {
  /** Origin of the BatleHub API itself — the main host. */
  base: string;
  registryName: string;
  /**
   * Base URL clients should use for `registryName`: its own hostname-rooted URL
   * (`https://npm.acme.io`) when one is configured, otherwise
   * `${base}/proxy/${registryName}`. Snippets append paths to this and never
   * write a literal `/proxy/` — where the registry lives is not their business.
   */
  registryUrl: string;
  /** {@link registryUrl} for *another* registry, by name. */
  urlFor: (name: string) => string;
  mode: string;
  isAuthenticated: boolean;
  token: string;
  netrcHost: string;
  netrcLogin: string;
  identity: MeResponse | null;
  /** All configured registries keyed by API type — used by composite tabs like mise. */
  selectedNames: Record<string, string>;
  /**
   * Whether the selected registry mints signed download URLs (RFC 0012).
   *
   * Terraform fetches the provider archive with no `Authorization` header and
   * cannot send one, so this page used to tell every Terraform operator to grant
   * anonymous reads across the whole registry. When the registry signs, that
   * advice is wrong — and telling someone to open a registry that is already
   * closed and working is the kind of wrong that gets followed.
   */
  signedDownloads: boolean;
  /**
   * The selected registry's `[git]` facet (RFC 0056 §14 q20): the `repos`
   * entries the reader may clone and the forge host the rules rewrite;
   * absent when git is off or the reader reaches no entry.
   */
  git?: { repos: string[]; remote: string } | null;
}

export interface SnippetDef {
  key: string;
  label?: string;
  lang: string;
  /** Trusted internal HTML displayed below the code block. */
  note?: string | ((ctx: SnippetContext) => string);
  template: (ctx: SnippetContext) => string;
  showWhen?: (ctx: SnippetContext) => boolean;
}

/** Setup-page families, in the order the page lists them. */
export const REGISTRY_GROUPS = [
  "languages",
  "toolchains",
  "system",
  "ide",
  "infra",
  "forges",
  "ai",
] as const;
export type RegistryGroup = (typeof REGISTRY_GROUPS)[number];

export interface RegistryTypeDef {
  id: string;
  label: string;
  /** The family the setup page lists it under. */
  group: RegistryGroup;
  fileHint?: string;
  /** Trusted internal HTML for the card description. */
  description: string;
  /** API `type` values that activate this tab. Defaults to `[id]`. */
  apiTypes?: string[];
  snippets: SnippetDef[];
}

/**
 * The `insteadOf` rules of RFC 0056 §4.1, one per `repos` entry: the exact URL
 * for `owner/repo`, the owner prefix for `owner/*`, the whole forge for
 * `*` + `/*`. An entry that starts with a glob cannot be a prefix and gets none.
 */
export function gitRules(ctx: SnippetContext): { to: string; from: string }[] {
  const git = ctx.git;
  if (!git) return [];
  let remote = git.remote;
  while (remote.endsWith("/")) remote = remote.slice(0, -1);
  const rules: { to: string; from: string }[] = [];
  for (const entry of git.repos) {
    let path: string;
    if (entry === "*/*") path = "";
    else if (entry.endsWith("/*") && !entry.slice(0, -2).includes("*")) path = entry.slice(0, -1);
    else if (entry.includes("*")) continue;
    else path = entry;
    rules.push({ to: `${ctx.registryUrl}/${path}`, from: `${remote}/${path}` });
  }
  return rules;
}

const hasGit = (ctx: SnippetContext) => gitRules(ctx).length > 0;

/** The git tab of a forge registry with `[git]` enabled (RFC 0056 §4.4). */
function gitSnippets(prefix: string): SnippetDef[] {
  return [
    {
      key: `${prefix}-git-config`,
      label: "global gitconfig",
      lang: "bash",
      showWhen: hasGit,
      template: (ctx) => {
        const rules = gitRules(ctx);
        const lines = [
          ...rules.map((r) => `git config --global url."${r.to}".insteadOf "${r.from}"`),
          ...rules.map((r) => `git config --global url."${r.from}".pushInsteadOf "${r.from}"`),
        ];
        if (ctx.isAuthenticated) {
          lines.push(
            ``,
            `# only when the registry is not anonymous-readable`,
            `git config --global credential."https://${ctx.netrcHost}".helper store`,
            String.raw`printf 'protocol=https\nhost=${ctx.netrcHost}\nusername=token\npassword=%s\n\n' "${ctx.token}" | git credential approve`,
          );
        }
        return lines.join("\n");
      },
      note: (ctx) => {
        const globs = (ctx.git?.repos ?? []).filter((e) => e.includes("*"));
        return (
          `Entries you cannot read are not shown. Each rule has a <code>pushInsteadOf</code> ` +
          `beside it, so a push still goes to the forge.` +
          (globs.length
            ? ` <code>${globs.join("</code>, <code>")}</code>: a glob is ruled by its owner ` +
              `prefix; one that starts with a glob gets no rule.`
            : "")
        );
      },
    },
    {
      key: `${prefix}-git-ci`,
      label: "CI environment",
      lang: "bash",
      showWhen: hasGit,
      template: () => `eval "$(batlehub-cli setup env --only git)"`,
      note:
        `Prints the same rules as <code>GIT_CONFIG_KEY_n</code>/<code>GIT_CONFIG_VALUE_n</code>, ` +
        `numbered after any <code>GIT_CONFIG_COUNT</code> already set, and the token as ` +
        `<code>http.&lt;url&gt;.extraHeader</code>. For cargo, ` +
        `<code>CARGO_NET_GIT_FETCH_WITH_CLI=true</code> if it does not pick them up.`,
    },
  ];
}

const isPublishMode = (ctx: SnippetContext) => ctx.mode === "local" || ctx.mode === "hybrid";

/** Returns the user's token when authenticated, or a placeholder for unauthenticated previews. */
const authTokenOrPlaceholder = (ctx: SnippetContext) =>
  ctx.isAuthenticated ? ctx.token : "<your-token>";

/** Builds `registry=<url>` plus an optional `_authToken` line for npm-compatible `.npmrc` files. */
function buildNpmAuthLines(ctx: SnippetContext): string[] {
  const regUrl = `${ctx.registryUrl}/`;
  const lines = [`registry=${regUrl}`];
  if (ctx.isAuthenticated) {
    try {
      const { host, pathname } = new URL(regUrl);
      lines.push(`//${host}${pathname}:_authToken=${ctx.token}`);
    } catch {
      /* skip */
    }
  }
  return lines;
}

/** Embeds `netrcLogin`/`token` as HTTP Basic Auth credentials in `rawUrl`, when authenticated. */
function withCredentials(rawUrl: string, ctx: SnippetContext): string {
  if (!ctx.isAuthenticated) return rawUrl;
  try {
    const u = new URL(rawUrl);
    u.username = ctx.netrcLogin;
    u.password = ctx.token;
    return u.toString();
  } catch {
    return rawUrl;
  }
}

/**
 * `https://host/path` → `https://login:password@host/path`.
 *
 * Unlike {@link withCredentials} this keeps `login`/`password` literal, so a
 * `<your-token>` placeholder stays readable instead of being percent-encoded by
 * the URL parser.
 */
function embedCredentials(rawUrl: string, login: string, password: string): string {
  return rawUrl.replace(/^(https?:\/\/)/i, `$1${login}:${password}@`);
}

/** Hostname of `url`; falls back to the input when it does not parse. */
export function hostOf(url: string): string {
  try {
    return new URL(url).hostname;
  } catch {
    return url;
  }
}

/**
 * Every host a client may have to authenticate against: the main host, plus the
 * host of each registry that is advertised on one of its own (`public_url`,
 * i.e. host-based routing — RFC 0001).
 *
 * `.netrc` entries are matched by hostname, so a file that lists only the main
 * host sends no credentials to a registry the setup snippets point at by
 * subdomain, and every authenticated install would 401.
 */
export function netrcHostsFor(
  base: string,
  registries: ReadonlyArray<{ public_url?: string | null }>,
): string[] {
  const hosts = [hostOf(base)];
  for (const registry of registries) {
    if (!registry.public_url) continue;
    const host = hostOf(registry.public_url);
    if (!hosts.includes(host)) hosts.push(host);
  }
  return hosts;
}

/**
 * The commented-out `machine / login / password` stanzas for a `~/.netrc`.
 *
 * One stanza per **distinct host**, deduplicated in order. `.netrc` is matched
 * by hostname, so a snippet that rewrites downloads to several registries needs
 * an entry for each of them once they are host-routed onto their own subdomain
 * (RFC 0001) — a single stanza would leave every other host unauthenticated,
 * and the install would 401 on the first package it did not fetch from the one
 * host that was listed. Without host routing the hosts collapse to the main
 * one and this emits exactly the single stanza it always did.
 */
function netrcStanzas(hosts: string[], ctx: SnippetContext): string[] {
  const distinct = [...new Set(hosts.filter(Boolean))];
  if (distinct.length === 0) distinct.push(ctx.netrcHost);
  return distinct.flatMap((host, i) => [
    ...(i > 0 ? [`#`] : []),
    `# machine ${host}`,
    `# login ${ctx.netrcLogin}`,
    `# password ${ctx.token}`,
  ]);
}

/**
 * A coordinate each registry type would actually ask for, as a form's example
 * text. Access Check offered `owner/repo` and `v1.0.0` for every type — a forge
 * coordinate shown to someone whose `npm install` failed on `@scope/pkg`.
 * One table, with a neutral fallback, so a new type needs no entry to work.
 */
export const EXAMPLE_COORDINATES: Record<string, { name: string; version: string }> = {
  npm: { name: "@scope/package", version: "1.2.3" },
  cargo: { name: "serde", version: "1.0.200" },
  pypi: { name: "requests", version: "2.32.3" },
  maven: { name: "org.slf4j:slf4j-api", version: "2.0.13" },
  nuget: { name: "Newtonsoft.Json", version: "13.0.3" },
  goproxy: { name: "github.com/pkg/errors", version: "v0.9.1" },
  rubygems: { name: "rails", version: "7.1.3" },
  composer: { name: "monolog/monolog", version: "3.6.0" },
  conda: { name: "numpy", version: "1.26.4" },
  terraform: { name: "hashicorp/aws", version: "5.50.0" },
  helm: { name: "ingress-nginx", version: "4.10.1" },
  caffeine: { name: "notify", version: "2.1.0" },
  galaxy: { name: "community.general", version: "9.0.0" },
  openvsx: { name: "redhat.java", version: "1.30.0" },
  "vscode-marketplace": { name: "redhat.java", version: "1.30.0" },
  "jetbrains-marketplace": { name: "org.rust.lang", version: "0.4.220" },
  github: { name: "owner/repo", version: "v1.0.0" },
  gitlab: { name: "group/project", version: "v1.0.0" },
  forgejo: { name: "owner/repo", version: "v1.0.0" },
  deb: { name: "hello", version: "2.10-3" },
  rpm: { name: "htop", version: "3.3.0" },
  apk: { name: "curl", version: "8.7.1-r0" },
  pacman: { name: "jq", version: "1.7.1" },
};
export const FALLBACK_COORDINATE = { name: "package", version: "1.0.0" };

// Written as whole template strings rather than the line arrays of the other
// kinds: same output, and the table no longer repeats one shape forty times.
const godistClientSetup = (
  ctx: SnippetContext,
) => `# ~/.config/mise/config.toml — mise downloads go{v}.{os}-{arch}.tar.gz
# and its .sha256 from go.download_mirror; this rule sends both here.
[settings.url_replacements]
"regex:^https://dl\\\\.google\\\\.com/go/(.+)" = "${ctx.registryUrl}/godist/$1"

# Off the versions host, mise lists Go with git ls-remote on go.repo;
# this registry answers it, blocked releases removed.
[settings.go]
repo = "${ctx.registryUrl}/godist"`;

const godistServerConfig = (ctx: SnippetContext) => `[[registries]]
name      = "${ctx.registryName}"
type      = "godist"
mode      = "proxy"                        # the only mode: no publish protocol
upstreams = ["https://dl.google.com/go"]  # the default: archives and .sha256
# metadata_url = "https://go.dev/dl/?mode=json&include=all"  # the default

[registries.rbac]
anonymous = ["releases:read", "releases:list"]

# No release_age_gate: Go's release document carries no date, so the server
# refuses one here rather than let it pass every version.`;

const GODIST: RegistryTypeDef = {
  id: "godist",
  group: "toolchains",
  label: "Go toolchain (mise)",
  fileHint: "go.mod",
  description:
    `Go's toolchain distribution (<code>dl.google.com/go</code>) as a typed registry, so a ` +
    `Go release can be <em>blocked</em>: every archive is checked against ` +
    `<code>go.dev</code>'s release document and verified against its <code>sha256</code> ` +
    `before it is cached, and its <code>.sha256</code> is answered from that document. ` +
    `Read by mise's <code>core:go</code>. Proxy-only: there is no publish protocol.`,
  snippets: [
    {
      key: "godist-mise",
      label: "Client setup",
      lang: "toml",
      template: godistClientSetup,
      note: (ctx: SnippetContext) =>
        (ctx.isAuthenticated
          ? `mise sends the <code>~/.netrc</code> entry for this host on every URL a rule ` +
            `rewrote, so a <code>machine</code> line with your token is the credential. `
          : ``) +
        `mise lists Go versions through its versions host, or with <code>git ls-remote</code> ` +
        `on <code>go.repo</code> when it does not use it: this registry answers the second, ` +
        `and a blocked release is refused with a <code>403</code> when mise downloads it.`,
    },
    { key: "godist-config", label: "Server config", lang: "toml", template: godistServerConfig },
  ],
};

// The default vendor_hosts (RFC 0048 §6.1): one mise rule each, onto `dl/`.
// `batlehub-cli setup apply --only mise` writes the registry's own list.
const MISE_JAVA_VENDOR_HOSTS = [
  "aka.ms/download-jdk",
  "cache-redirector.jetbrains.com/intellij-jbr",
  "cdn.azul.com/zulu",
  "cdn.azul.com/zulu-embedded",
  "corretto.aws/downloads",
  "d3pxv6yz143wms.cloudfront.net",
  "developers.redhat.com/content-gateway",
  "download.bell-sw.com/vm",
  "download.java.net/java",
  "download.oracle.com/graalvm",
  "download.oracle.com/java",
  "gds.oracle.com/download",
  "github.com/SAP",
  "github.com/Tencent",
  "github.com/TravaOpenJDK",
  "github.com/adoptium",
  "github.com/bell-sw",
  "github.com/dragonwell-project",
  "github.com/graalvm",
  "github.com/ibmruntimes",
];

const tomlRegex = (s: string) => s.replace(/[.]/g, "\\\\.");

const miseJavaClientSetup = (ctx: SnippetContext) =>
  [
    "# ~/.config/mise/config.toml — mise reads its JVM catalogue from",
    "# mise-java.jdx.dev and downloads each row's URL from its vendor; these rules",
    "# send both here. Keep them BEFORE any github rules: mise applies the first",
    "# match, and only this registry can block a JDK.",
    "[settings.url_replacements]",
    `"regex:^https://mise-java\\\\.jdx\\\\.dev/(.+)" = "${ctx.registryUrl}/mise-java/$1"`,
    ...MISE_JAVA_VENDOR_HOSTS.map(
      (h) => `"regex:^https://${tomlRegex(h)}/(.+)" = "${ctx.registryUrl}/mise-java/dl/${h}/$1"`,
    ),
  ].join("\n");

const miseJavaServerConfig = (ctx: SnippetContext) => `[[registries]]
name = "${ctx.registryName}"
type = "mise-java"
mode = "proxy"                              # the only mode: no publish protocol
# upstreams = ["https://mise-java.jdx.dev"]  # the default
# release_types = ["ga"]                     # the default; "ea" is opt-in
# vendor_hosts / redirect_hosts default to the measured vendor set

[registries.rbac]
anonymous = ["releases:read", "releases:list"]`;

const MISE_JAVA: RegistryTypeDef = {
  id: "mise-java",
  group: "toolchains",
  label: "Java (mise)",
  fileHint: "mise.toml",
  description:
    `mise's JVM catalogue (<code>mise-java.jdx.dev</code>) as a typed registry, so a JDK can ` +
    `be <em>blocked</em> and age-gated: each metadata document is filtered by vendor host, ` +
    `block list and age gate, and each archive is fetched from its vendor over https and ` +
    `verified against its row before it is cached. Read by mise's <code>core:java</code>. ` +
    `Proxy-only: there is no publish protocol.`,
  snippets: [
    {
      key: "mise-java-mise",
      label: "Client setup",
      lang: "toml",
      template: miseJavaClientSetup,
      note: (ctx: SnippetContext) =>
        (ctx.isAuthenticated
          ? `mise sends the <code>~/.netrc</code> entry for this host on every URL a rule ` +
            `rewrote, so a <code>machine</code> line with your token is the credential. `
          : ``) +
        `A blocked JDK leaves the document, so mise answers <code>no metadata found</code>; ` +
        `a lock that pins its URL is refused with a <code>403</code> at the download.`,
    },
    {
      key: "mise-java-config",
      label: "Server config",
      lang: "toml",
      template: miseJavaServerConfig,
    },
  ],
};

export const REGISTRY_TYPE_DEFS: RegistryTypeDef[] = [
  // ── mise (composite: github + npm + cargo) ─────────────────────────────────
  {
    id: "mise",
    group: "toolchains",
    label: "mise",
    fileHint: "mise.toml",
    description:
      `URL replacements intercept all HTTP requests made by mise (aqua, ubi, and other backends). ` +
      `Add to your global <code>~/.config/mise/config.toml</code> ` +
      `or a project-local <code>mise.toml</code>.`,
    apiTypes: ["github", "npm", "cargo"],
    snippets: [
      {
        key: "mise",
        lang: "toml",
        template: (ctx) => {
          const { urlFor, isAuthenticated, selectedNames } = ctx;
          const gh = selectedNames["github"];
          const np = selectedNames["npm"];
          const cg = selectedNames["cargo"];
          const lines: string[] = [];
          if (isAuthenticated) {
            lines.push(
              `# Authentication: mise reads ~/.netrc for HTTP Basic Auth`,
              // One stanza per registry host: these three rules can point at
              // three different subdomains.
              ...netrcStanzas(
                [gh, np, cg].filter(Boolean).map((n) => hostOf(urlFor(n))),
                ctx,
              ),
              ``,
            );
          }
          lines.push(`[settings.url_replacements]`);
          if (gh) {
            lines.push(
              ``,
              `# ── GitHub (registry: ${gh}) ─────────────────────────────────────────────────`,
              `# API (release listings, tag metadata, asset lists)`,
              String.raw`"regex:^https://api\\.github\\.com/repos/(.+)" = "${urlFor(gh)}/$1"`,
              ``,
              `# Release asset binaries (browser_download_url from API responses)`,
              String.raw`"regex:^https://github\\.com/([^/]+)/([^/]+)/releases/download/([^/]+)/(.+)" = "${urlFor(gh)}/$1/$2/releases/download/$3/$4"`,
              ``,
              `# Source tarballs`,
              String.raw`"regex:^https://github\\.com/([^/]+)/([^/]+)/archive/(?:refs/tags/)?(.+?)\\.tar\\.gz" = "${urlFor(gh)}/$1/$2/tarball/$3"`,
              String.raw`"regex:^https://codeload\\.github\\.com/([^/]+)/([^/]+)/tar\\.gz/(?:refs/tags/)?(.+)" = "${urlFor(gh)}/$1/$2/tarball/$3"`,
              ``,
              `# Zip archives`,
              String.raw`"regex:^https://github\\.com/([^/]+)/([^/]+)/archive/(?:refs/tags/)?(.+?)\\.zip" = "${urlFor(gh)}/$1/$2/zipball/$3"`,
              ``,
              `# Raw files (install scripts, manifests, …)`,
              String.raw`"regex:^https://raw\\.githubusercontent\\.com/([^/]+)/([^/]+)/([^/]+)/(.+)" = "${urlFor(gh)}/$1/$2/raw/$3/$4"`,
            );
          }
          if (np) {
            lines.push(
              ``,
              `# ── npm (registry: ${np}) ───────────────────────────────────────────────────`,
              String.raw`"regex:^https://registry\\.npmjs\\.org/(.+)" = "${urlFor(np)}/$1"`,
            );
          }
          if (cg) {
            lines.push(
              ``,
              `# ── Cargo (registry: ${cg}) — downloads only, use .cargo/config.toml for full support`,
              String.raw`"regex:^https://static\\.crates\\.io/crates/([^/]+)/([^/]+)/.+\\.crate" = "${urlFor(cg)}/$1/$2/download"`,
            );
          }
          return lines.join("\n");
        },
      },
    ],
  },

  // ── npm ────────────────────────────────────────────────────────────────────
  {
    id: "npm",
    group: "languages",
    label: "npm",
    fileHint: ".npmrc",
    description:
      `Sets the registry for all packages. Place in your project root or ` +
      `<code>~/.npmrc</code> for global use.`,
    snippets: [
      {
        key: "npmrc",
        label: "npm / npm workspaces",
        lang: "ini",
        template: (ctx) => buildNpmAuthLines(ctx).join("\n"),
        note: (ctx) =>
          `To route only a specific scope through the proxy, use ` +
          `<code>@myorg:registry=${ctx.registryUrl}/</code> instead.`,
      },
      {
        key: "yarn",
        label: "Yarn Berry (.yarnrc.yml)",
        lang: "yaml",
        template: (ctx) => {
          const lines = [`npmRegistryServer: "${ctx.registryUrl}/"`];
          if (ctx.isAuthenticated) lines.push(`npmAuthToken: "${ctx.token}"`);
          return lines.join("\n");
        },
      },
      {
        key: "pnpm",
        label: "pnpm (.npmrc)",
        lang: "ini",
        template: (ctx) => buildNpmAuthLines(ctx).join("\n"),
      },
      {
        key: "npm-audit",
        label: "npm audit",
        lang: "bash",
        template: () => [`npm audit`, `npm audit --fix`].join("\n"),
        note:
          `Both audit modes (<code>quick</code> and ` +
          `<code>bulk</code>) are proxied automatically ` +
          `once the registry is configured — no extra setup needed.`,
      },
    ],
  },

  // ── Cargo ──────────────────────────────────────────────────────────────────
  {
    id: "cargo",
    group: "languages",
    label: "Cargo",
    fileHint: ".cargo/config.toml",
    description:
      `Replaces crates.io as the default source. Cargo fetches the sparse index and ` +
      `<code>.crate</code> files through the proxy. ` +
      `Add to your project's <code>.cargo/config.toml</code> ` +
      `or the global <code>~/.cargo/config.toml</code>.`,
    snippets: [
      {
        key: "cargo",
        lang: "toml",
        template: (ctx) => {
          const lines = [
            `[source.crates-io]`,
            `replace-with = "batlehub"`,
            ``,
            `[source.batlehub]`,
            `registry = "sparse+${ctx.registryUrl}/registry/"`,
            ``,
            // `cargo publish --registry batlehub` needs the index on the named
            // registry, not only on the source replacement.
            `[registries.batlehub]`,
            `index = "sparse+${ctx.registryUrl}/registry/"`,
          ];
          if (ctx.isAuthenticated) {
            lines.push(`token = "${ctx.token}"`);
          }
          return lines.join("\n");
        },
        note: (ctx) =>
          `The proxy implements the ` +
          `<a href="https://doc.rust-lang.org/cargo/reference/registry-protocols.html#sparse-protocol">` +
          `sparse registry protocol</a>. ` +
          `Checksums from the index match the cached <code>.crate</code> files, ` +
          `so <code>cargo verify-project</code> continues to work.` +
          (ctx.isAuthenticated
            ? ` <strong>When this registry refuses anonymous callers</strong> the proxy ` +
              `advertises <code>auth-required</code> in the sparse index's ` +
              `<code>config.json</code>, and cargo then sends this token on index reads and ` +
              `<code>.crate</code> downloads as well as on publish. Without that field cargo ` +
              `sends it on publish only, and every read arrives anonymous.`
            : ``),
      },
    ],
  },

  // ── OpenVSX ────────────────────────────────────────────────────────────────
  {
    id: "openvsx",
    group: "ide",
    label: "OpenVSX",
    fileHint: "OpenVSX",
    description:
      `Proxy VS Code extension downloads from ` +
      `<a href="https://open-vsx.org">open-vsx.org</a>. ` +
      `Extension IDs follow the <code>publisher.name</code> convention.`,
    snippets: [
      {
        key: "openvsx-gallery-proxy",
        label: "Local gallery proxy - for an editor that cannot send a credential",
        lang: "sh",
        template: (ctx) =>
          [
            `# Stock VS Code has nowhere in product.json to put a token. Run the proxy,`,
            `# then point the editor at the loopback URL it prints (RFC 0011 4.4).`,
            `batlehub-cli --server ${ctx.base} auth login`,
            `batlehub-cli --server ${ctx.base} auth write-token-file`,
            `batlehub-cli proxy serve --registry ${ctx.registryUrl}`,
          ].join("\n"),
        note:
          `The proxy holds the credential; the editor only ever knows a loopback ` +
          `URL, which is per run. While no credential resolves it answers a search ` +
          `with a single <strong>Sign in to BatleHub</strong> entry whose details ` +
          `are these steps, instead of the empty gallery an anonymous editor sees. ` +
          `It re-reads the credential file on every request, so a login lands ` +
          `without restarting anything.`,
      },
      {
        key: "openvsx-direct",
        label: "Direct VSIX download URL",
        lang: "text",
        template: (ctx) => `${ctx.registryUrl}/{publisher}.{extension}/{version}/vsix`,
        note:
          `Example: download and install via CLI — ` +
          `<code>` +
          `curl -L {proxy}/ms-python.python/2024.0.0/vsix -o ext.vsix &amp;&amp; code --install-extension ext.vsix` +
          `</code>`,
      },
      {
        key: "openvsx-mise",
        label: "mise — URL replacement to intercept VSIX downloads",
        lang: "toml",
        template: (ctx) => {
          const lines: string[] = [];
          if (ctx.isAuthenticated) {
            lines.push(
              `# Authentication: mise reads ~/.netrc for HTTP Basic Auth`,
              `# machine ${ctx.netrcHost}`,
              `# login ${ctx.netrcLogin}`,
              `# password ${ctx.token}`,
              ``,
            );
          }
          lines.push(
            `[settings.url_replacements]`,
            ``,
            `# ── OpenVSX VSIX downloads ────────────────────────────────────────────────────`,
            `# Intercepts VSIX file downloads from open-vsx.org and routes them through the proxy.`,
            `# The extension ID is joined as publisher.name to match the proxy convention.`,
            String.raw`"regex:^https://open-vsx\\.org/api/([^/]+)/([^/]+)/([^/]+)/file/.+\\.vsix$" = "${ctx.registryUrl}/$1.$2/$3/vsix"`,
          );
          return lines.join("\n");
        },
      },
      {
        key: "openvsx-vscodium",
        label: "VSCodium / Code - OSS extension gallery (product.json)",
        lang: "jsonc",
        template: (ctx) =>
          [
            `// ~/.config/VSCodium/User/product.json  (or merge into existing product.json)`,
            `{`,
            `  "extensionsGallery": {`,
            `    "serviceUrl": "${ctx.registryUrl}/vscode/gallery",`,
            `    "itemUrl": "${ctx.registryUrl}/vscode/item",`,
            `    "resourceUrlTemplate": "${ctx.registryUrl}/vscode/unpkg/{publisher}/{name}/{version}/{path}"`,
            `  }`,
            `}`,
          ].join("\n"),
        note: (ctx) =>
          `The editor sends no credentials to its gallery, and ` +
          `<code>product.json</code> has nowhere to put a token — so this ` +
          `registry needs <code>anonymous = ["releases:read", "source:read"]</code> ` +
          `under <code>[registries.rbac]</code>, or an ingress that authenticates ` +
          `in front of BatleHub. Without it the editor finds no extensions. ` +
          `An editor that cannot read anonymously reaches this registry through ` +
          `the <strong>local gallery proxy</strong> tab instead. This registry ` +
          `can also sign what it hosts (<code>[registries.vsx_signing]</code>): ` +
          `a current editor offers Install only on an entry that carries a ` +
          `signature asset, and <code>batlehub-cli vsx verify</code> checks a ` +
          `download against the registry key.` +
          (ctx.isAuthenticated
            ? ` VSCodium does not support HTTP Basic Auth in ` +
              `<code>product.json</code>. ` +
              `Add your credentials to <code>~/.netrc</code> — see the <strong>.netrc</strong> tab.`
            : ""),
      },
    ],
  },

  // ── VS Code Marketplace ────────────────────────────────────────────────────
  {
    id: "vscode-marketplace",
    group: "ide",
    label: "VS Code Marketplace",
    fileHint: "marketplace.visualstudio.com",
    description:
      `Proxy VS Code extension downloads from Microsoft's ` +
      `<a href="https://marketplace.visualstudio.com">Visual Studio Marketplace</a> ` +
      `(marketplace.visualstudio.com). Use this for extensions that are only on the Microsoft marketplace and not mirrored on open-vsx.org. ` +
      `Extension IDs follow the <code>publisher.name</code> convention.`,
    snippets: [
      {
        key: "vscode-marketplace-gallery-proxy",
        label: "Local gallery proxy - for an editor that cannot send a credential",
        lang: "sh",
        template: (ctx) =>
          [
            `# Stock VS Code has nowhere in product.json to put a token. Run the proxy,`,
            `# then point the editor at the loopback URL it prints (RFC 0011 4.4).`,
            `batlehub-cli --server ${ctx.base} auth login`,
            `batlehub-cli --server ${ctx.base} auth write-token-file`,
            `batlehub-cli proxy serve --registry ${ctx.registryUrl}`,
          ].join("\n"),
        note:
          `The proxy holds the credential; the editor only ever knows a loopback ` +
          `URL, which is per run. While no credential resolves it answers a search ` +
          `with a single <strong>Sign in to BatleHub</strong> entry whose details ` +
          `are these steps, instead of the empty gallery an anonymous editor sees. ` +
          `It re-reads the credential file on every request, so a login lands ` +
          `without restarting anything.`,
      },
      {
        key: "vscode-marketplace-direct",
        label: "Direct VSIX download URL",
        lang: "text",
        template: (ctx) => `${ctx.registryUrl}/{publisher}.{extension}/{version}/vsix`,
        note:
          `Example: download and install via CLI — ` +
          `<code>` +
          `curl -L {proxy}/ms-python.python/2024.0.0/vsix -o ext.vsix &amp;&amp; code --install-extension ext.vsix` +
          `</code>. Use <code>latest</code> as the version to fetch the newest release.`,
      },
      {
        key: "vscode-marketplace-mise",
        label: "mise — URL replacement to intercept VSIX downloads",
        lang: "toml",
        template: (ctx) => {
          const lines: string[] = [];
          if (ctx.isAuthenticated) {
            lines.push(
              `# Authentication: mise reads ~/.netrc for HTTP Basic Auth`,
              `# machine ${ctx.netrcHost}`,
              `# login ${ctx.netrcLogin}`,
              `# password ${ctx.token}`,
              ``,
            );
          }
          lines.push(
            `[settings.url_replacements]`,
            ``,
            `# ── VS Code Marketplace VSIX downloads ────────────────────────────────────────`,
            `# Intercepts VSIX downloads from marketplace.visualstudio.com and routes them`,
            `# through the proxy. The publisher and extension name are joined as publisher.name.`,
            String.raw`"regex:^https://marketplace\\.visualstudio\\.com/_apis/public/gallery/publishers/([^/]+)/vsextensions/([^/]+)/([^/]+)/vspackage$" = "${ctx.registryUrl}/$1.$2/$3/vsix"`,
          );
          return lines.join("\n");
        },
      },
      {
        key: "vscode-marketplace-vscodium",
        label: "VS Code / VSCodium extension gallery (product.json)",
        lang: "jsonc",
        template: (ctx) =>
          [
            `// ~/.config/VSCodium/User/product.json  (or merge into existing product.json)`,
            `{`,
            `  "extensionsGallery": {`,
            `    "serviceUrl": "${ctx.registryUrl}/vscode/gallery",`,
            `    "itemUrl": "${ctx.registryUrl}/vscode/item",`,
            `    "resourceUrlTemplate": "${ctx.registryUrl}/vscode/unpkg/{publisher}/{name}/{version}/{path}"`,
            `  }`,
            `}`,
          ].join("\n"),
        note: (ctx) =>
          `The editor sends no credentials to its gallery, and ` +
          `<code>product.json</code> has nowhere to put a token — so this ` +
          `registry needs <code>anonymous = ["releases:read", "source:read"]</code> ` +
          `under <code>[registries.rbac]</code>, or an ingress that authenticates ` +
          `in front of BatleHub. Without it the editor finds no extensions. ` +
          `An editor that cannot read anonymously reaches this registry through ` +
          `the <strong>local gallery proxy</strong> tab instead. This registry ` +
          `can also sign what it hosts (<code>[registries.vsx_signing]</code>): ` +
          `a current editor offers Install only on an entry that carries a ` +
          `signature asset, and <code>batlehub-cli vsx verify</code> checks a ` +
          `download against the registry key.` +
          (ctx.isAuthenticated
            ? ` VSCodium does not support HTTP Basic Auth in ` +
              `<code>product.json</code>. ` +
              `Add your credentials to <code>~/.netrc</code> — see the <strong>.netrc</strong> tab.`
            : ""),
      },
    ],
  },

  // ── JetBrains Marketplace ──────────────────────────────────────────────────
  {
    id: "jetbrains-marketplace",
    group: "ide",
    label: "JetBrains Marketplace",
    fileHint: "plugins.jetbrains.com",
    description:
      `Proxy the <a href="https://plugins.jetbrains.com">JetBrains Marketplace</a> ` +
      `plugin ecosystem — IDE search, compatible updates, and plugin downloads — with local/hybrid publishing. ` +
      `Distinct from the <code>jetbrains</code> IDE-archive type.`,
    snippets: [
      {
        key: "jbm-host",
        label: "Full replacement — idea.plugins.host custom property",
        lang: "properties",
        template: (ctx) =>
          [
            `# Help → Edit Custom Properties… (idea.properties)`,
            `# Replaces plugins.jetbrains.com entirely for this IDE.`,
            `idea.plugins.host=${ctx.registryUrl}`,
          ].join("\n"),
      },
      {
        key: "jbm-custom-repo",
        label: "Additive — Manage Plugin Repositories URL",
        lang: "text",
        template: (ctx) => `${ctx.registryUrl}/updatePlugins.xml`,
        note:
          `Settings → Plugins → ⚙ → <strong>Manage Plugin Repositories…</strong> → add the URL above. ` +
          `Lists plugins published to this registry alongside the public marketplace.`,
      },
      {
        key: "jbm-download",
        label: "Direct plugin download",
        lang: "bash",
        template: (ctx) =>
          `curl -L "${ctx.registryUrl}/plugin/download?pluginId={xmlId}&version={version}" -o plugin.zip`,
      },
      {
        key: "jbm-publish",
        label: "Publish a plugin (marketplace-compatible upload)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `curl -X POST "${ctx.registryUrl}/api/updates/upload" \\`,
            `  -H "Authorization: Bearer ${authTokenOrPlaceholder(ctx)}" \\`,
            `  -F "xmlId={xmlId}" \\`,
            `  -F "channel=" \\`,
            `  -F "file=@my-plugin.zip"`,
          ].join("\n"),
        note:
          `Also works with JetBrains' <code>plugin-repository-rest-client</code> ` +
          `and the Gradle <code>publishPlugin</code> task pointed at this host.`,
      },
    ],
  },

  // ── Go ─────────────────────────────────────────────────────────────────────
  {
    id: "goproxy",
    group: "languages",
    label: "Go",
    fileHint: "Go",
    description:
      `Set <code>GOPROXY</code> to route ` +
      `Go module downloads through this proxy. Modules are cached after the first download. ` +
      `There is no <code>,direct</code> fallback: a module the proxy refuses fails ` +
      `instead of being fetched around it. A <code>local</code> registry is the one ` +
      `exception, since it serves only what was published to it.`,
    snippets: [
      {
        key: "go",
        label: "Environment variables",
        lang: "bash",
        template: (ctx) => {
          const proxyUrl = withCredentials(`${ctx.registryUrl}`, ctx);
          return [
            `# Shell / CI environment — set before running go commands`,
            // A local registry holds only what was published to it: a project's
            // public modules have nowhere to come from but their origin. Every
            // other mode proxies them, so a refusal must fail (RFC 0038 §4.2).
            ...(ctx.mode === "local"
              ? [
                  `# A local registry serves only modules published here, so public`,
                  `# modules fall back to their origin.`,
                  `export GOPROXY="${proxyUrl},direct"`,
                ]
              : [`export GOPROXY="${proxyUrl}"`]),
          ].join("\n");
        },
        note:
          `The proxy implements the ` +
          `<a href="https://go.dev/ref/mod#goproxy-protocol">GOPROXY protocol</a>, ` +
          `checksum database included, so public modules keep being verified. ` +
          `For private modules published here, set <code>GONOSUMDB</code> to their path ` +
          `prefix (e.g. <code>example.com/internal/*</code>), not to <code>*</code>. ` +
          `Module zip archives are cached permanently after first download. ` +
          `<code>@latest</code> and ` +
          `<code>@v/list</code> responses are also cached — ` +
          `clear the proxy storage if you need to pick up newly published versions immediately.`,
      },
      {
        key: "govulncheck",
        label: "govulncheck",
        lang: "bash",
        template: (ctx) => {
          const proxyUrl = withCredentials(`${ctx.registryUrl}`, ctx);
          const lines = [
            `# Point govulncheck at BatleHub (same base URL as GOPROXY)`,
            `export GOVULNDB="${proxyUrl}"`,
            `govulncheck ./...`,
          ];
          if (ctx.isAuthenticated) {
            lines.push(
              ``,
              `# Or put credentials in ~/.netrc so govulncheck picks them up:`,
              `# machine ${ctx.netrcHost}`,
              `# login ${ctx.netrcLogin}`,
              `# password ${ctx.token}`,
            );
          }
          return lines.join("\n");
        },
        note:
          `BatleHub proxies the ` +
          `<a href="https://vuln.go.dev">Go Vulnerability Database</a> ` +
          `(<code>/v1/index.json</code>, ` +
          `<code>/v1/ID/{id}.json</code>, ` +
          `<code>POST /v1/query</code>) so ` +
          `<code>govulncheck</code> works without direct internet access. ` +
          `The upstream vuln DB URL defaults to ` +
          `<code>https://vuln.go.dev</code> and can be ` +
          `overridden per-registry with <code>vuln_db_url</code> in ` +
          `<code>config.toml</code>.`,
      },
    ],
  },

  // ── Maven ──────────────────────────────────────────────────────────────────
  {
    id: "maven",
    group: "languages",
    label: "Maven",
    fileHint: "Maven",
    description:
      `Route Maven/Gradle dependency downloads through this proxy, or publish private artifacts ` +
      `(<code>mvn deploy</code>) when the registry ` +
      `is configured in <code>Local</code> ` +
      `or <code>Hybrid</code> mode.`,
    snippets: [
      {
        key: "maven-settings",
        label: "~/.m2/settings.xml — proxy all Maven dependencies",
        lang: "xml",
        template: (ctx) => {
          const { registryUrl, registryName: reg, isAuthenticated, token, netrcLogin } = ctx;
          const lines = [`<!-- ~/.m2/settings.xml -->`];
          if (isAuthenticated) {
            lines.push(
              `<settings>`,
              `  <servers>`,
              `    <server>`,
              `      <id>batlehub-${reg}</id>`,
              `      <username>${netrcLogin}</username>`,
              `      <password>${token}</password>`,
              `    </server>`,
              `  </servers>`,
              `  <mirrors>`,
              `    <mirror>`,
              `      <id>batlehub-${reg}</id>`,
              `      <name>BatleHub Maven Proxy</name>`,
              `      <url>${registryUrl}/maven2/</url>`,
              `      <mirrorOf>*</mirrorOf>`,
              `    </mirror>`,
              `  </mirrors>`,
              `</settings>`,
            );
          } else {
            lines.push(
              `<settings>`,
              `  <mirrors>`,
              `    <mirror>`,
              `      <id>batlehub-${reg}</id>`,
              `      <name>BatleHub Maven Proxy</name>`,
              `      <url>${registryUrl}/maven2/</url>`,
              `      <mirrorOf>*</mirrorOf>`,
              `    </mirror>`,
              `  </mirrors>`,
              `</settings>`,
            );
          }
          return lines.join("\n");
        },
      },
      {
        key: "maven-publish",
        label: "pom.xml — publish private artifacts (Local / Hybrid mode)",
        lang: "xml",
        showWhen: isPublishMode,
        template: (ctx) => {
          const { registryUrl, registryName: reg } = ctx;
          return [
            `<!-- pom.xml — add <distributionManagement> inside <project> -->`,
            `<distributionManagement>`,
            `  <repository>`,
            `    <id>batlehub-${reg}</id>`,
            `    <url>${registryUrl}/maven2/</url>`,
            `  </repository>`,
            `</distributionManagement>`,
            ``,
            `<!-- Then publish with: -->`,
            `<!-- mvn deploy -->`,
          ].join("\n");
        },
        note:
          `The registry must be configured with <code>mode = "local"</code> or ` +
          `<code>mode = "hybrid"</code> in ` +
          `<code>config.toml</code> to accept publishes. ` +
          `The <code>server</code> id in ` +
          `<code>settings.xml</code> must match the ` +
          `<code>repository id</code> in ` +
          `<code>distributionManagement</code>.`,
      },
    ],
  },

  // ── Terraform ──────────────────────────────────────────────────────────────
  {
    id: "terraform",
    group: "infra",
    label: "Terraform",
    fileHint: "Terraform",
    description:
      `Proxy Terraform provider downloads via network mirror, or publish private modules ` +
      `and providers when the registry is configured in ` +
      `<code>Local</code> ` +
      `or <code>Hybrid</code> mode.`,
    snippets: [
      {
        key: "terraformrc",
        label: "~/.terraformrc — provider network mirror",
        lang: "terraform",
        template: (ctx) => {
          const { registryUrl, isAuthenticated, token } = ctx;
          // Terraform keys its credentials block by hostname, which is the
          // registry's own host when it has one.
          let hostPart = registryUrl;
          try {
            hostPart = new URL(registryUrl).hostname;
          } catch {
            /* keep */
          }
          const lines = [
            `# ~/.terraformrc`,
            `provider_installation {`,
            `  network_mirror {`,
            `    url = "${registryUrl}/"`,
            `  }`,
            `}`,
          ];
          if (isAuthenticated) {
            lines.push(``, `credentials "${hostPart}" {`, `  token = "${token}"`, `}`);
          }
          return lines.join("\n");
        },
        note: (ctx) =>
          `The <code>network_mirror</code> block redirects all ` +
          `provider downloads through this proxy. Providers are cached after first download in ` +
          `Proxy/Hybrid mode, or served entirely locally in Local mode.` +
          (ctx.signedDownloads
            ? ` This registry <strong>signs its download URLs</strong>, so it can ` +
              `stay closed: Terraform fetches the provider archive without ` +
              `credentials, and the signature inside the document it did ` +
              `authenticate stands in for the header. No <code>anonymous</code> ` +
              `grant is needed.`
            : ` Terraform fetches the provider archive <strong>without ` +
              `credentials</strong> and has no way to send any, so this registry ` +
              `needs <code>anonymous = ["releases:read", "source:read"]</code> ` +
              `under <code>[registries.rbac]</code> — or set ` +
              `<code>signed_downloads = true</code> on it and keep it closed.`),
      },
      {
        key: "terraform-module",
        label: "Upload a private module (Local / Hybrid mode)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) => {
          const { registryUrl } = ctx;
          return [
            `# Upload a module (tar.gz archive)`,
            `curl -X POST \\`,
            `  -H "Authorization: Bearer ${authTokenOrPlaceholder(ctx)}" \\`,
            `  -H "Content-Type: application/gzip" \\`,
            `  --data-binary @module.tar.gz \\`,
            `  "${registryUrl}/v1/modules/namespace/name/provider/1.0.0"`,
            ``,
            `# Download artifact URL returned as X-Terraform-Get header:`,
            `# ${registryUrl}/v1/modules/namespace/name/provider/1.0.0/artifact`,
          ].join("\n");
        },
        note:
          `The response includes an ` +
          `<code>X-Terraform-Get</code> ` +
          `header pointing to the artifact download URL. Modules can also be yanked via the admin API.`,
      },
    ],
  },

  // ── RubyGems ───────────────────────────────────────────────────────────────
  {
    id: "rubygems",
    group: "languages",
    label: "RubyGems",
    fileHint: "RubyGems",
    description:
      `Mirror rubygems.org through this proxy for Bundler and the gem CLI. ` +
      `Gems are cached after the first download. Publish private gems with ` +
      `<code>gem push</code> when the registry ` +
      `is configured in <code>Local</code> ` +
      `or <code>Hybrid</code> mode.`,
    snippets: [
      {
        key: "gemsrc",
        label: "Bundler mirror / gem CLI source",
        lang: "bash",
        template: (ctx) => {
          const { registryUrl } = ctx;
          const proxyUrl = withCredentials(`${registryUrl}/`, ctx);
          return [
            `# Bundler — mirror rubygems.org through the proxy`,
            `# Run once, or commit to .bundle/config`,
            `bundle config set mirror.https://rubygems.org/ ${proxyUrl}`,
            ``,
            `# gem CLI — replace the default source`,
            `# gem sources --remove https://rubygems.org/`,
            `# gem sources --add ${proxyUrl}`,
          ].join("\n");
        },
        note:
          `The <code>bundle config</code> mirror setting ` +
          `intercepts all rubygems.org requests transparently — no changes to your ` +
          `<code>Gemfile</code> needed.`,
      },
      {
        key: "gem-publish",
        label: "Publish a private gem (Local / Hybrid mode)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) => {
          const { registryUrl, isAuthenticated, token } = ctx;
          const lines = [
            `# Publish a gem (local / hybrid mode only)`,
            `gem push name-version.gem --host ${registryUrl}`,
          ];
          if (isAuthenticated) {
            lines.push(
              ``,
              `# Credentials: set GEM_HOST_API_KEY or pass --key`,
              `export GEM_HOST_API_KEY="${token}"`,
            );
          }
          return lines.join("\n");
        },
        note:
          `The registry must be configured with <code>mode = "local"</code> or ` +
          `<code>mode = "hybrid"</code> in ` +
          `<code>config.toml</code> to accept publishes.`,
      },
    ],
  },

  // ── Composer ───────────────────────────────────────────────────────────────
  {
    id: "composer",
    group: "languages",
    label: "Composer",
    fileHint: "Composer",
    description:
      `Proxy PHP Composer package downloads from ` +
      `<a href="https://packagist.org">Packagist</a> ` +
      `or publish private packages via ZIP upload when the registry is configured in ` +
      `<code>Local</code> ` +
      `or <code>Hybrid</code> mode. ` +
      `Authentication uses <code>auth.json</code> ` +
      `(HTTP Basic) rather than a token header — this is a Composer convention.`,
    snippets: [
      {
        key: "composer-json",
        label: "composer.json — add the proxy as a repository",
        lang: "jsonc",
        template: (ctx) => {
          const { registryUrl, isAuthenticated, token } = ctx;
          const lines = [
            `// composer.json — add inside the root object. packagist.org is turned off`,
            `// so a package the proxy refuses fails instead of falling back to it.`,
            `"repositories": {`,
            `  "batlehub": {`,
            `    "type": "composer",`,
            `    "url": "${registryUrl}/"${isAuthenticated ? "," : ""}`,
          ];
          if (isAuthenticated) {
            lines.push(
              `    "options": {`,
              `      "http": {`,
              `        "header": ["Authorization: Bearer ${token}"]`,
              `      }`,
              `    }`,
            );
          }
          lines.push(`  },`, `  "packagist.org": false`, `}`);
          return lines.join("\n");
        },
      },
      {
        key: "composer-auth",
        label: "auth.json — credentials (never commit this file)",
        lang: "jsonc",
        template: (ctx) => {
          // The credentials are scoped to the host Composer actually talks to,
          // which is the registry's own host when it has one.
          let hostPart = ctx.registryUrl;
          try {
            hostPart = new URL(ctx.registryUrl).hostname;
          } catch {
            /* keep */
          }
          return [
            `// auth.json — project root or ~/.config/composer/auth.json`,
            `// Never commit this file!`,
            `{`,
            `  "http-basic": {`,
            `    "${hostPart}": {`,
            `      "username": "${ctx.isAuthenticated ? (ctx.netrcLogin ?? "user") : "user"}",`,
            `      "password": "${ctx.isAuthenticated ? ctx.token : "<your-token>"}"`,
            `    }`,
            `  }`,
            `}`,
          ].join("\n");
        },
        note:
          `Place <code>auth.json</code> in your project root or ` +
          `<code>~/.config/composer/auth.json</code> for global use. ` +
          `When present, Composer sends HTTP Basic credentials automatically — no ` +
          `<code>options.http.header</code> needed in ` +
          `<code>composer.json</code>.`,
      },
      {
        key: "composer-audit",
        label: "composer audit",
        lang: "bash",
        template: () => `composer audit`,
        note:
          `<code>composer audit</code> queries the ` +
          `<code>/api/security-advisories/</code> endpoint on the ` +
          `configured repository. BatleHub proxies this request to upstream Packagist automatically — ` +
          `no extra configuration needed once the repository is set up.`,
      },
      {
        key: "composer-publish",
        label: "Publish a private package (Local / Hybrid mode)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) => {
          const { registryUrl } = ctx;
          const tok = authTokenOrPlaceholder(ctx);
          return [
            `# Publish a package (Local / Hybrid mode only)`,
            `# ZIP must contain composer.json with "name" (vendor/pkg) and "version"`,
            `zip -r vendor-pkg-1.0.0.zip vendor-pkg-1.0.0/`,
            ``,
            `curl -X POST \\`,
            `  -H "Authorization: Bearer ${tok}" \\`,
            `  -H "Content-Type: application/zip" \\`,
            `  --data-binary @vendor-pkg-1.0.0.zip \\`,
            `  "${registryUrl}/api/upload"`,
            ``,
            `# Yank a version`,
            `curl -X DELETE \\`,
            `  -H "Authorization: Bearer ${tok}" \\`,
            `  "${registryUrl}/api/packages/vendor/pkg/versions/1.0.0"`,
          ].join("\n");
        },
        note:
          `The ZIP must contain a valid <code>composer.json</code> ` +
          `at its root or inside a single top-level directory (GitHub archive layout). ` +
          `The <code>name</code> field must use the ` +
          `<code>vendor/package</code> format and the ` +
          `<code>version</code> field determines the published version.`,
      },
    ],
  },

  // ── PyPI ───────────────────────────────────────────────────────────────────
  {
    id: "pypi",
    group: "languages",
    label: "PyPI",
    fileHint: "PyPI",
    description:
      `Proxy <a href="https://pypi.org">PyPI</a> ` +
      `through BatleHub for pip, uv, Poetry, and other Python package managers. ` +
      `Wheels and source distributions are cached after the first download. ` +
      `Publish private packages with <code>twine upload</code> ` +
      `when the registry is configured in <code>Local</code> ` +
      `or <code>Hybrid</code> mode.`,
    snippets: [
      {
        key: "pip-conf",
        label: "~/.pip/pip.conf — global pip configuration",
        lang: "ini",
        template: (ctx) => {
          const { registryUrl, isAuthenticated, token, netrcLogin } = ctx;
          const simpleUrl = `${registryUrl}/simple/`;
          const lines = [
            `# ~/.pip/pip.conf  (Linux/macOS)`,
            String.raw`# %APPDATA%\pip\pip.ini  (Windows)`,
            `[global]`,
            `index-url = ${simpleUrl}`,
          ];
          if (isAuthenticated) {
            lines.push(
              ``,
              `# Credentials: use ~/.netrc (recommended) or embed in the URL:`,
              `# index-url = ${embedCredentials(simpleUrl, netrcLogin, token)}`,
            );
          }
          return lines.join("\n");
        },
        note:
          `Alternatively, pass <code>--index-url</code> ` +
          `on the command line or set the ` +
          `<code>PIP_INDEX_URL</code> environment variable.`,
      },
      {
        key: "uv-index",
        label: "pyproject.toml — uv index configuration",
        lang: "toml",
        template: (ctx) => {
          const { registryUrl, isAuthenticated, token, netrcLogin, netrcHost } = ctx;
          const lines = [
            `# pyproject.toml — add inside [tool.uv]`,
            `[[tool.uv.index]]`,
            `name = "batlehub"`,
            `url = "${registryUrl}/simple/"`,
            `default = true`,
          ];
          if (isAuthenticated) {
            lines.push(
              ``,
              `# Credentials: uv reads ~/.netrc automatically`,
              `# machine ${netrcHost}`,
              `# login ${netrcLogin}`,
              `# password ${token}`,
            );
          }
          return lines.join("\n");
        },
      },
      {
        key: "twine-publish",
        label: "Publish a private package (Local / Hybrid mode)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) => {
          const { registryUrl } = ctx;
          const tok = authTokenOrPlaceholder(ctx);
          return [
            `# Publish a wheel or sdist (Local / Hybrid mode only)`,
            `# Build first: python -m build`,
            ``,
            `twine upload \\`,
            `  --repository-url ${registryUrl}/legacy/ \\`,
            `  --username __token__ \\`,
            `  --password ${tok} \\`,
            `  dist/*`,
            ``,
            `# Or via ~/.pypirc:`,
            `# [batlehub]`,
            `# repository = ${registryUrl}/legacy/`,
            `# username = __token__`,
            `# password = ${tok}`,
          ].join("\n");
        },
        note:
          `The registry must be configured with ` +
          `<code>mode = "local"</code> or ` +
          `<code>mode = "hybrid"</code>. ` +
          `The filename, name, and version are derived from the wheel or sdist metadata automatically.`,
      },
    ],
  },

  // ── Conda ──────────────────────────────────────────────────────────────────
  {
    id: "conda",
    group: "languages",
    label: "Conda",
    fileHint: "Conda",
    description:
      `Proxy conda channels (conda-forge, defaults, or custom) through BatleHub. ` +
      `<code>repodata.json</code> and package files ` +
      `are cached after the first request. Publish private conda packages in ` +
      `<code>Local</code> ` +
      `or <code>Hybrid</code> mode — packages ` +
      `appear in the channel's <code>repodata.json</code> automatically.`,
    snippets: [
      {
        key: "condarc",
        label: "~/.condarc — point conda at the proxy",
        lang: "yaml",
        template: (ctx) => {
          const { registryUrl, isAuthenticated, token, netrcLogin, netrcHost } = ctx;
          const lines = [
            `# ~/.condarc  (or .condarc in the project root)`,
            `channels:`,
            `  - ${registryUrl}`,
            `  - nodefaults`,
          ];
          if (isAuthenticated) {
            lines.push(
              ``,
              `# Credentials: conda reads ~/.netrc automatically`,
              `# machine ${netrcHost}`,
              `# login ${netrcLogin}`,
              `# password ${token}`,
            );
          }
          return lines.join("\n");
        },
        note:
          `Credentials are read automatically from ` +
          `<code>~/.netrc</code>. ` +
          `Set <code>ssl_verify: false</code> ` +
          `only for development with self-signed certificates.`,
      },
      {
        key: "conda-env",
        label: "environment.yml — reproducible environment",
        lang: "yaml",
        template: (ctx) =>
          [
            `# environment.yml`,
            `channels:`,
            `  - ${ctx.registryUrl}`,
            `  - nodefaults`,
            `dependencies:`,
            `  - python=3.11`,
            `  - numpy`,
          ].join("\n"),
      },
      {
        key: "conda-publish",
        label: "Publish a private conda package (Local / Hybrid mode)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) => {
          const { registryUrl } = ctx;
          const tok = authTokenOrPlaceholder(ctx);
          return [
            `# Publish a conda package (Local / Hybrid mode only)`,
            `# Build first: conda build my-recipe/`,
            ``,
            `curl -X POST \\`,
            `  -H "Authorization: Bearer ${tok}" \\`,
            `  -H "Content-Type: application/octet-stream" \\`,
            `  --data-binary @my-pkg-1.0.0-py311h0_0.tar.bz2 \\`,
            `  "${registryUrl}/linux-64/"`,
            ``,
            `# Verify: repodata.json will list your package`,
            `curl -s "${registryUrl}/linux-64/repodata.json" | \\`,
            `  python3 -c "import sys,json; d=json.load(sys.stdin); print(list(d['packages'].keys())[:5])"`,
          ].join("\n");
        },
        note:
          `Both <code>.tar.bz2</code> and ` +
          `<code>.conda</code> package formats are supported. ` +
          `The name, version, and build string are extracted from ` +
          `<code>info/index.json</code> inside the archive.`,
      },
    ],
  },

  // ── NuGet ──────────────────────────────────────────────────────────────────
  {
    id: "nuget",
    group: "languages",
    label: "NuGet",
    description:
      `Configure <code>dotnet</code> or ` +
      `<code>nuget.config</code> to use this proxy as a ` +
      `NuGet package source. Compatible with ` +
      `<code>dotnet add package</code>, ` +
      `<code>dotnet restore</code>, and ` +
      `<code>dotnet nuget push</code>.`,
    snippets: [
      {
        key: "nuget-source",
        label: "Add NuGet source (CLI)",
        lang: "bash",
        template: (ctx) => {
          const { registryUrl, registryName: reg, isAuthenticated } = ctx;
          const tok = authTokenOrPlaceholder(ctx);
          const lines = [
            `# Register the proxy as a NuGet source`,
            `dotnet nuget add source \\`,
            `  "${registryUrl}/nuget/v3/index.json" \\`,
            `  --name ${reg}`,
          ];
          if (isAuthenticated) {
            lines.push(
              ``,
              `# Or with authentication`,
              `dotnet nuget add source \\`,
              `  "${registryUrl}/nuget/v3/index.json" \\`,
              `  --name ${reg} \\`,
              `  --username __token__ --password ${tok}`,
            );
          }
          return lines.join("\n");
        },
      },
      {
        key: "nuget-config",
        label: "nuget.config (XML)",
        lang: "xml",
        template: (ctx) =>
          [
            `<?xml version="1.0" encoding="utf-8"?>`,
            `<configuration>`,
            `  <packageSources>`,
            `    <add key="${ctx.registryName}" value="${ctx.registryUrl}/nuget/v3/index.json" />`,
            `  </packageSources>`,
            `</configuration>`,
          ].join("\n"),
        note:
          `Place <code>nuget.config</code> in your project root ` +
          `or user profile (<code>~/.nuget/NuGet/NuGet.Config</code>).`,
      },
      {
        key: "nuget-vulnerable",
        label: "dotnet list package --vulnerable",
        lang: "bash",
        template: () =>
          [
            `# Check all packages in the solution for known vulnerabilities`,
            `dotnet list package --vulnerable`,
            ``,
            `# Include transitive dependencies`,
            `dotnet list package --vulnerable --include-transitive`,
          ].join("\n"),
        note:
          `BatleHub exposes a ` +
          `<code>VulnerabilitiesUrl/6.7.0</code> resource in the ` +
          `v3 service index, so <code>dotnet list package --vulnerable</code> ` +
          `discovers and queries the vulnerability catalogue automatically through the proxy. ` +
          `No extra configuration needed.`,
      },
      {
        key: "nuget-publish",
        label: "Publish a package (Local / Hybrid mode only)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) => {
          const { registryUrl } = ctx;
          const tok = authTokenOrPlaceholder(ctx);
          return [
            `# Publish a .nupkg (Local / Hybrid mode only)`,
            `dotnet nuget push MyLib.1.0.0.nupkg \\`,
            `  --api-key ${tok} \\`,
            `  --source "${registryUrl}/nuget/v3/index.json"`,
            ``,
            `# Yank a version`,
            `curl -X DELETE \\`,
            `  -H "Authorization: Bearer ${tok}" \\`,
            `  "${registryUrl}/nuget/v2/package/mylib/1.0.0"`,
          ].join("\n");
        },
        note:
          `The registry accepts <code>.nupkg</code> files ` +
          `via <code>multipart/form-data</code> ` +
          `(as sent by <code>dotnet nuget push</code>). ` +
          `The <code>.nuspec</code> is automatically ` +
          `extracted from the archive to record package metadata.`,
      },
    ],
  },

  // ── GitHub (git mirrors) ─────────────────────────────────────────────────────
  {
    id: "github",
    group: "forges",
    label: "GitHub",
    fileHint: "git",
    description:
      `Clone the repositories a <a href="https://github.com">GitHub</a> registry mirrors ` +
      `with <code>[git]</code> enabled through this instance. Releases and archives are ` +
      `configured in the mise tab.`,
    snippets: gitSnippets("github"),
  },

  // ── Forgejo / Gitea (releases) ───────────────────────────────────────────────
  {
    id: "forgejo",
    group: "forges",
    label: "Forgejo",
    fileHint: "Releases",
    description:
      `Proxy release assets, source archives, and raw files from a ` +
      `<a href="https://forgejo.org">Forgejo</a> ` +
      `or Gitea instance. Forgejo registries reuse the GitHub-style URL scheme.`,
    snippets: [
      ...gitSnippets("forgejo"),
      {
        key: "forgejo-curl",
        label: "Download release assets & archives",
        lang: "bash",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}`;
          const auth = ctx.isAuthenticated ? ` \\\n  -H "Authorization: Bearer ${ctx.token}"` : "";
          return [
            `# List releases for owner/repo`,
            `curl${auth} ${reg}/<owner>/<repo>/releases`,
            ``,
            `# Release metadata by tag`,
            `curl${auth} ${reg}/<owner>/<repo>/releases/tags/v1.0.0`,
            ``,
            `# Download a release asset by filename`,
            `curl -L -O${auth} ${reg}/<owner>/<repo>/releases/download/v1.0.0/app.tar.gz`,
            ``,
            `# Source tarball / zip for a tag, branch, or commit`,
            `curl -L -O${auth} ${reg}/<owner>/<repo>/tarball/v1.0.0`,
            `curl -L -O${auth} ${reg}/<owner>/<repo>/zipball/v1.0.0`,
            ``,
            `# Raw file`,
            `curl -L${auth} ${reg}/<owner>/<repo>/raw/main/README.md`,
            ``,
            `# Package registry passthrough (generic packages)`,
            `curl -L -O${auth} ${reg}/api/packages/<owner>/generic/<name>/<version>/<file>`,
          ].join("\n");
        },
        note:
          `Configure the upstream instance URL (e.g. ` +
          `<code>https://codeberg.org</code>) as the ` +
          `registry's upstream. The same adapter serves both Forgejo and Gitea. For ecosystem ` +
          `package registries (npm, Maven, PyPI, …) use the matching typed adapter pointed at the ` +
          `<code>/api/packages/{owner}/{type}</code> endpoint.`,
      },
    ],
  },

  // ── GitLab (releases) ────────────────────────────────────────────────────────
  {
    id: "gitlab",
    group: "forges",
    label: "GitLab",
    fileHint: "Releases",
    description:
      `Proxy GitLab releases, release link assets, and source archives. Project paths ` +
      `may include nested groups; the release sub-path is separated by ` +
      `<code>/-/</code>, mirroring GitLab's own URLs.`,
    snippets: [
      ...gitSnippets("gitlab"),
      {
        key: "gitlab-curl",
        label: "Download releases & archives",
        lang: "bash",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}`;
          const auth = ctx.isAuthenticated ? ` \\\n  -H "Authorization: Bearer ${ctx.token}"` : "";
          return [
            `# List releases for a project (nested groups allowed)`,
            `curl${auth} ${reg}/<group>/<project>/-/releases`,
            ``,
            `# Release metadata by tag`,
            `curl${auth} ${reg}/<group>/<project>/-/releases/v1.0.0`,
            ``,
            `# Download a release link asset (matched by link name)`,
            `curl -L -O${auth} ${reg}/<group>/<project>/-/releases/v1.0.0/downloads/app.bin`,
            ``,
            `# Source archive for a tag (format inferred from the extension)`,
            `curl -L -O${auth} ${reg}/<group>/<project>/-/archive/v1.0.0/source.tar.gz`,
            ``,
            `# Raw file from the repository`,
            `curl -L${auth} ${reg}/<group>/<project>/-/raw/main/README.md`,
            ``,
            `# Package registry passthrough (generic packages)`,
            `curl -L -O${auth} ${reg}/api/v4/projects/<id>/packages/generic/<name>/<version>/<file>`,
          ].join("\n");
        },
        note:
          `GitLab personal access tokens use the ` +
          `<code>PRIVATE-TOKEN</code> header — configure ` +
          `it as a custom upstream auth header on the registry. Set the upstream URL to your ` +
          `instance root (e.g. <code>https://gitlab.com</code>). ` +
          `For ecosystem package registries (npm, Maven, PyPI, …) use the matching typed adapter.`,
      },
    ],
  },

  // ── Debian APT (deb) ─────────────────────────────────────────────────────────
  {
    id: "deb",
    group: "system",
    label: "Debian (APT)",
    fileHint: "/etc/apt/sources.list.d/",
    description:
      `Proxy and host Debian/Ubuntu APT repositories. In local/hybrid mode, publish ` +
      `<code>.deb</code> packages and BatleHub ` +
      `regenerates the <code>Packages</code>/` +
      `<code>Release</code> indexes (Ed25519 ` +
      `OpenPGP-signed when a key is configured).`,
    snippets: [
      {
        key: "apt-source",
        label: "APT source",
        lang: "bash",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/deb`;
          if (isPublishMode(ctx)) {
            // Local/hybrid: BatleHub signs Release with its own key (served at /key.gpg).
            return [
              `# Import BatleHub's repository signing key`,
              `curl -fsSL ${reg}/key.gpg | sudo tee /usr/share/keyrings/${ctx.registryName}.asc >/dev/null`,
              ``,
              `# Add the source (adjust suite/component to your repo)`,
              `echo "deb [signed-by=/usr/share/keyrings/${ctx.registryName}.asc] ${reg} stable main" \\`,
              `  | sudo tee /etc/apt/sources.list.d/${ctx.registryName}.list`,
              ``,
              `sudo apt update`,
            ].join("\n");
          }
          // Proxy: the upstream repo's own (relayed) signature is what apt verifies,
          // so the client must trust the UPSTREAM's archive key. For official
          // Debian/Ubuntu mirrors that key is already installed.
          return [
            `# Proxy mode relays the upstream repo's Release/InRelease and its signature.`,
            `# Verify with the UPSTREAM's archive key. Official Debian/Ubuntu mirrors`,
            `# ship it already (packages: debian-archive-keyring / ubuntu-keyring):`,
            `KEYRING=/usr/share/keyrings/debian-archive-keyring.gpg   # ubuntu: ubuntu-archive-keyring.gpg`,
            `echo "deb [signed-by=$KEYRING] ${reg} stable main" \\`,
            `  | sudo tee /etc/apt/sources.list.d/${ctx.registryName}.list`,
            ``,
            `# For a third-party upstream, import ITS key instead:`,
            `#   curl -fsSL <upstream-key-url> | gpg --dearmor \\`,
            `#     | sudo tee /usr/share/keyrings/${ctx.registryName}.gpg >/dev/null`,
            ``,
            `sudo apt update`,
          ].join("\n");
        },
        note: (ctx) =>
          isPublishMode(ctx)
            ? `For an unsigned local repository (no <code>repo_signing</code> key), replace ` +
              `<code>[signed-by=…]</code> with <code>[trusted=yes]</code>.`
            : `Proxy registries relay the upstream's signature, so apt verifies against the <strong>upstream's</strong> key — ` +
              `<code>${ctx.registryUrl}/deb/key.gpg</code> is not served (it is a local/hybrid signing artifact). ` +
              `A <code>NO_PUBKEY</code> error means that key isn't in the keyring named by ` +
              `<code>signed-by</code> — install <code>debian-archive-keyring</code>/` +
              `<code>ubuntu-keyring</code> (or import the upstream key), or use <code>[trusted=yes]</code>.`,
      },
      {
        key: "apt-auth",
        label: "Private registry auth",
        lang: "bash",
        template: (ctx) => {
          const { registryUrl, netrcHost, netrcLogin, token, registryName: reg } = ctx;
          const login = ctx.isAuthenticated ? netrcLogin : "<your-username>";
          const password = ctx.isAuthenticated ? token : "<your-token>";
          const debUrl = `${registryUrl}/deb`;
          return [
            `# APT reads credentials from /etc/apt/auth.conf.d/ (Debian 9+ / Ubuntu 19.04+).`,
            `# The sources.list entry is unchanged — credentials are kept in a separate file.`,
            ``,
            `sudo tee /etc/apt/auth.conf.d/${reg}.conf > /dev/null <<'EOF'`,
            `machine ${netrcHost}`,
            `login ${login}`,
            `password ${password}`,
            `EOF`,
            `sudo chmod 0600 /etc/apt/auth.conf.d/${reg}.conf`,
            ``,
            `sudo apt update`,
            ``,
            `# Alternative: embed credentials directly in the source URL`,
            `# (less secure — credentials visible in sources.list)`,
            `# echo "deb [signed-by=...] ${embedCredentials(debUrl, login, password)} stable main" \\`,
            `#   | sudo tee /etc/apt/sources.list.d/${reg}.list`,
          ].join("\n");
        },
        note:
          `<code>/etc/apt/auth.conf.d/</code> is the recommended approach — credentials ` +
          `are stored separately from the source list and are never shown in ` +
          `<code>apt-cache policy</code> output. ` +
          `On older systems without <code>auth.conf.d</code> support ` +
          `(pre-Debian 9 / Ubuntu 18.10), use <code>/etc/apt/auth.conf</code> ` +
          `with the same <code>machine / login / password</code> stanza.`,
      },
      {
        key: "apt-publish",
        label: "Publish a .deb (local/hybrid)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `# Upload to pool/{distribution}/{component}`,
            `curl -X PUT \\`,
            `  -H "Authorization: Bearer ${authTokenOrPlaceholder(ctx)}" \\`,
            `  --data-binary @hello_1.0_amd64.deb \\`,
            `  ${ctx.registryUrl}/deb/pool/stable/main/upload`,
          ].join("\n"),
      },
    ],
  },

  // ── RPM / YUM (rpm) ──────────────────────────────────────────────────────────
  {
    id: "rpm",
    group: "system",
    label: "RPM (YUM/DNF)",
    fileHint: "/etc/yum.repos.d/",
    description:
      `Proxy and host RPM repositories for DNF/YUM. In local/hybrid mode, publish ` +
      `<code>.rpm</code> packages and BatleHub ` +
      `regenerates <code>repodata/</code> ` +
      `(Ed25519 OpenPGP-signed <code>repomd.xml.asc</code> ` +
      `when a key is configured).`,
    snippets: [
      {
        key: "dnf-repo",
        label: ".repo file",
        lang: "ini",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/rpm`;
          const { isAuthenticated, token, netrcLogin } = ctx;
          const login = isAuthenticated ? netrcLogin : "<your-username>";
          const password = isAuthenticated ? token : "<your-token>";
          const lines = [
            `[${ctx.registryName}]`,
            `name=${ctx.registryName}`,
            `baseurl=${reg}`,
            `enabled=1`,
          ];
          if (isAuthenticated) {
            lines.push(`username=${login}`, `password=${password}`);
          }
          if (isPublishMode(ctx)) {
            // Local/hybrid: repomd.xml.asc is signed by BatleHub's key (served at the URL below).
            lines.push(`repo_gpgcheck=1`, `gpgcheck=0`, `gpgkey=${reg}/repodata/repomd.xml.key`);
          } else {
            // Proxy: metadata (and any repomd.xml.asc) is relayed from upstream; there is
            // no BatleHub key. Verify against the upstream's key or disable the repo check.
            lines.push(`repo_gpgcheck=0`, `gpgcheck=0`, `# gpgkey=<upstream-project-gpg-key-url>`);
          }
          return lines.join("\n");
        },
        note: (ctx) =>
          isPublishMode(ctx)
            ? `Save to <code>/etc/yum.repos.d/${"{name}"}.repo</code>. ` +
              `For an unsigned local repo (no <code>repo_signing</code> key), set ` +
              `<code>repo_gpgcheck=0</code> and omit <code>gpgkey</code>.`
            : `Proxy registries have no BatleHub key — <code>repodata/repomd.xml.key</code> ` +
              `is only served for local/hybrid registries with a <code>repo_signing</code> key. ` +
              `To verify, point <code>gpgkey</code> at the upstream project's key and set ` +
              `<code>repo_gpgcheck=1</code>. ` +
              `Credentials in <code>.repo</code> files are read by DNF/YUM; ` +
              `alternatively, use a <code>~/.netrc</code> entry for the proxy host.`,
      },
      {
        key: "rpm-publish",
        label: "Publish a .rpm (local/hybrid)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `curl -X PUT \\`,
            `  -H "Authorization: Bearer ${authTokenOrPlaceholder(ctx)}" \\`,
            `  --data-binary @hello-1.0-1.x86_64.rpm \\`,
            `  ${ctx.registryUrl}/rpm/upload`,
          ].join("\n"),
      },
    ],
  },
  // ── Arch Linux (pacman) ──────────────────────────────────────────────────────
  {
    id: "pacman",
    group: "system",
    label: "Arch Linux (pacman)",
    fileHint: "/etc/pacman.conf",
    description:
      `Proxy and host Arch Linux pacman repositories. In local/hybrid mode, publish ` +
      `<code>.pkg.tar.zst</code> packages and BatleHub ` +
      `regenerates the repository database (<code>&lt;repo&gt;.db</code>), ` +
      `signing it and each package (Ed25519 OpenPGP) when a ` +
      `<code>repo_signing</code> key is configured.`,
    snippets: [
      {
        key: "pacman-conf",
        label: "pacman.conf repository",
        lang: "ini",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/pacman`;
          const lines = [
            `[${ctx.registryName}]`,
            // $arch is expanded by pacman (e.g. x86_64); $repo resolves to the section name.
            `Server = ${reg}/$arch`,
          ];
          if (isPublishMode(ctx)) {
            lines.push(
              `# Signed local repo: import the key (snippet below), then:`,
              `SigLevel = Required DatabaseOptional`,
              `# Unsigned local repo (no repo_signing key): use instead:`,
              `# SigLevel = Optional TrustAll`,
            );
          } else {
            lines.push(
              `SigLevel = Required DatabaseOptional  # verify with the upstream's keyring`,
            );
          }
          return lines.join("\n");
        },
        note: (ctx) =>
          `Add the block to <code>/etc/pacman.conf</code>. ` +
          `The DB is served as <code>$arch/${ctx.registryName}.db</code>, ` +
          `so the section name must match the registry name.`,
      },
      {
        key: "pacman-key",
        label: "Import the signing key (signed local/hybrid)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `# Import BatleHub's repo key and locally trust it`,
            `curl -fsSL ${ctx.registryUrl}/pacman/key.gpg \\`,
            `  | sudo pacman-key --add -`,
            `# Find the imported key id, then locally sign it:`,
            `sudo pacman-key --lsign-key <KEYID>`,
          ].join("\n"),
        note:
          `Only served for local/hybrid registries with a ` +
          `<code>repo_signing</code> key. ` +
          `<code>pacman-key --add</code> prints the key id to lsign.`,
      },
      {
        key: "pacman-publish",
        label: "Publish a package (local/hybrid)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `curl -X PUT \\`,
            `  -H "Authorization: Bearer ${authTokenOrPlaceholder(ctx)}" \\`,
            `  --data-binary @hello-1.0-1-x86_64.pkg.tar.zst \\`,
            `  ${ctx.registryUrl}/pacman/upload`,
          ].join("\n"),
        note:
          `The package name, version, and architecture are read from the archive's ` +
          `<code>.PKGINFO</code>; the stored filename is derived from them.`,
      },
    ],
  },
  // ── Alpine (apk) ────────────────────────────────────────────────────────────
  {
    id: "apk",
    group: "system",
    label: "Alpine (apk)",
    fileHint: "/etc/apk/repositories",
    description:
      `Proxy and host Alpine repositories. The upstream <code>APKINDEX.tar.gz</code> is ` +
      `relayed <strong>byte-exact</strong> — it is RSA-signed over its own bytes and every ` +
      `shipping apk refuses an unverifiable one — so a block is enforced at the ` +
      `<code>.apk</code>, whose file name carries a real name and version. In local/hybrid ` +
      `mode BatleHub regenerates and RSA-signs the index itself, and a blocked version is ` +
      `absent from it.`,
    snippets: [
      {
        key: "apk-repositories",
        label: "/etc/apk/repositories",
        lang: "bash",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/apk`;
          if (isPublishMode(ctx)) {
            return [
              `# A repository this instance hosts: one line, no branch`,
              `echo ${reg} >> /etc/apk/repositories`,
            ].join("\n");
          }
          return [
            `# apk appends {arch}/APKINDEX.tar.gz and {arch}/{file}.apk itself,`,
            `# so each line names a branch and a repository.`,
            `${reg}/v3.22/main`,
            `${reg}/v3.22/community`,
          ].join("\n");
        },
        note: (ctx) =>
          isPublishMode(ctx)
            ? `Install the signing key first (snippet below), or <code>apk update</code> ` +
              `refuses the repository.`
            : `Migrate a stock image in one line: ` +
              `<code>sed -i 's#https://dl-cdn.alpinelinux.org/alpine#${ctx.registryUrl}/apk#' ` +
              `/etc/apk/repositories</code>. Alpine's own keys are already in the image and ` +
              `the relayed index verifies against them.`,
      },
      {
        key: "apk-key",
        label: "Install the signing key (local/hybrid)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `# The file name must match apk_signing.key_name exactly: apk opens the`,
            `# key by the name the signature entry carries.`,
            `KEY=internal-apk@example.com-5f3a1c2e.rsa.pub`,
            `curl -fsSL -o /etc/apk/keys/$KEY \\`,
            `  ${ctx.registryUrl}/apk/keys/$KEY`,
            `apk update`,
          ].join("\n"),
        note:
          `Served live, before anything has been published, so a client can be set up ` +
          `first. A name mismatch is not an error message — it is an untrusted index.`,
      },
      {
        key: "apk-publish",
        label: "Publish a package (local/hybrid)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `curl -X PUT \\`,
            `  -H "Authorization: Bearer ${authTokenOrPlaceholder(ctx)}" \\`,
            `  --data-binary @hello-1.0-r0.apk \\`,
            `  ${ctx.registryUrl}/apk/upload`,
          ].join("\n"),
        note:
          `The name, version and architecture are read from the archive's ` +
          `<code>.PKGINFO</code>, never from the file name you send. The package does not ` +
          `need to be signed itself: an install checks the index's <code>C:</code> field. ` +
          `It does need to be a <strong>v2</strong> <code>.apk</code> — build it with ` +
          `<code>abuild</code>, not with <code>apk mkpkg</code>, which writes the v3 (ADB) ` +
          `container a v2 index cannot describe.`,
      },
    ],
  },
  // ── JetBrains IDE archives (proxy-only cache) ──────────────────────────────
  {
    id: "jetbrains",
    group: "ide",
    label: "JetBrains IDE",
    fileHint: "download.jetbrains.com",
    description:
      `Cache JetBrains IDE installer archives (proxy-only). The first download is ` +
      `streamed from <code>download.jetbrains.com</code> ` +
      `and cached; later downloads of the same file are served locally. ` +
      `IDE archives are large (~1–1.7 GB), so raise ` +
      `<code>[limits] max_artifact_size_bytes</code> ` +
      `(e.g. 2 GiB) or they will be rejected.`,
    snippets: [
      {
        key: "jetbrains-curl",
        label: "Download an IDE archive",
        lang: "bash",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/jetbrains`;
          const auth = ctx.isAuthenticated ? ` \\\n  -H "Authorization: Bearer ${ctx.token}"` : "";
          return [
            `# The path after /jetbrains/ maps to download.jetbrains.com/<path>`,
            `curl -fL -o idea.tar.gz${auth} \\`,
            `  ${reg}/idea/idea-2026.1.3.tar.gz`,
          ].join("\n");
        },
        note:
          `Use the same path as the upstream URL: ` +
          `<code>download.jetbrains.com/idea/idea-2026.1.3.tar.gz</code> → ` +
          `<code>/proxy/{name}/jetbrains/idea/idea-2026.1.3.tar.gz</code>. ` +
          `<code>download.jetbrains.com</code> redirects to a CDN ` +
          `(<code>download-cdn.jetbrains.com</code>) — the redirect is followed ` +
          `automatically, so always use the canonical path, not the CDN host. Use real archive names: ` +
          `<code>idea-…</code> (unified installer, 2025.3+); ` +
          `the legacy <code>ideaIU-…</code>/` +
          `<code>ideaIC-…</code> names only exist for releases ≤ 2025.2.`,
      },
      {
        key: "jetbrains-config",
        label: "Server config",
        lang: "toml",
        template: (ctx) =>
          [
            `[limits]`,
            `max_artifact_size_bytes = 2147483648  # 2 GiB — IDE archives are large`,
            ``,
            `[[registries]]`,
            `name = "${ctx.registryName}"`,
            `type = "jetbrains"`,
            `mode = "proxy"            # upstream defaults to https://download.jetbrains.com`,
            ``,
            `[registries.rbac]`,
            `anonymous = ["releases:read"]`,
          ].join("\n"),
        note:
          `Override <code>upstreams</code> to cache another host ` +
          `(e.g. <code>https://plugins.jetbrains.com</code>).`,
      },
    ],
  },
  // ── Generic file mirror (proxy-only, path-addressed) ───────────────────────
  {
    id: "generic",
    group: "forges",
    label: "Generic mirror",
    fileHint: "any HTTP file tree",
    description:
      `Mirror any plain HTTP file tree — for upstreams with no package protocol at all: ` +
      `toolchain tarballs (Node, rustup, the Go toolchain) and single-binary vendor CDNs ` +
      `(Helm, SonarScanner). Proxy-only: there is no publish or index model. ` +
      `Both <code>upstreams</code> and ` +
      `<code>path_allow</code> are required — ` +
      `without the allowlist a mirror of a shared host would relay every unrelated path on it.`,
    snippets: [
      {
        key: "generic-curl",
        label: "Download a file",
        lang: "bash",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/generic`;
          const auth = ctx.isAuthenticated ? ` \\\n  -H "Authorization: Bearer ${ctx.token}"` : "";
          return [
            `# The path after /generic/ maps 1:1 onto the configured upstream`,
            `curl -fL -o node.tar.gz${auth} \\`,
            `  ${reg}/v24.18.0/node-v24.18.0-linux-x64.tar.gz`,
          ].join("\n");
        },
        note:
          `A path outside the registry's ` +
          `<code>path_allow</code> allowlist returns ` +
          `<code>403</code>, not 404 — that is the allowlist ` +
          `rejecting it locally, before any upstream request is made.`,
      },
      {
        key: "generic-config",
        label: "Server config",
        lang: "toml",
        template: (ctx) =>
          [
            `[limits]`,
            `max_artifact_size_bytes = 2147483648  # 2 GiB — toolchain archives are large`,
            ``,
            `[[registries]]`,
            `name       = "${ctx.registryName}"`,
            `type       = "generic"`,
            `mode       = "proxy"`,
            `upstreams  = ["https://nodejs.org/dist"]   # required — no default exists`,
            `path_allow = ["v*/**"]                     # required — use ["**"] to allow all`,
            ``,
            `[registries.rbac]`,
            `anonymous = ["releases:read"]`,
            ``,
            `# Pre-warm specific paths on startup (path-addressed registries use`,
            `# warm_paths, not warm_packages).`,
            `[registries.cache]`,
            `warm_paths = ["v24.18.0/node-v24.18.0-linux-x64.tar.gz"]`,
          ].join("\n"),
        note:
          `Run <code>batlehub-cli registry suggest</code> in a project ` +
          `to generate these blocks from its <code>mise.toml</code> / ` +
          `<code>mise.lock</code> and manifests.`,
      },
      {
        key: "generic-presets",
        label: "Toolchain presets",
        lang: "toml",
        template: (ctx) =>
          [
            `# One [[registries]] entry per upstream host. Names below are examples —`,
            `# the client env vars in the next tab must match whatever you pick.`,
            ``,
            `[[registries]]`,
            `type       = "generic"`,
            `name       = "node-dist"`,
            `upstreams  = ["https://nodejs.org/dist"]`,
            `path_allow = ["v*/**"]                      # mise also fetches the source tarball`,
            ``,
            `[[registries]]`,
            `type       = "generic"`,
            `name       = "rust-dist"`,
            `upstreams  = ["https://static.rust-lang.org"]`,
            `path_allow = ["dist/**", "rustup/**"]`,
            ``,
            `[[registries]]`,
            `type       = "generic"`,
            `name       = "helm-bin"`,
            `upstreams  = ["https://get.helm.sh"]`,
            `path_allow = ["helm-v*-linux-amd64.tar.gz"]`,
            ``,
            `[[registries]]`,
            `type       = "generic"`,
            `name       = "sonar-binaries"`,
            `upstreams  = ["https://binaries.sonarsource.com"]`,
            `path_allow = ["Distribution/sonar-scanner-cli/**"]`,
            ``,
            `# Not listed here: anything mise fetches from GitHub releases (the aqua,`,
            `# ubi and python-build-standalone backends) — those go through a`,
            `# type = "github" registry, which also avoids GitHub's API rate limit.`,
          ].join("\n") + `\n\n# Proxy base: ${ctx.base}`,
      },
      {
        key: "generic-client-env",
        label: "Client env vars",
        lang: "bash",
        template: (ctx) => {
          const p = (name: string) => `${ctx.urlFor(name)}/generic`;
          return [
            `# Each toolchain has its own mirror variable. Substitute the registry`,
            `# names you configured — these match the "Toolchain presets" tab.`,
            ``,
            `# Node.js (also honoured by nvm, fnm, mise's core:node backend)`,
            `export NODEJS_ORG_MIRROR="${p("node-dist")}"`,
            ``,
            `# Rust toolchains via rustup`,
            `export RUSTUP_DIST_SERVER="${p("rust-dist")}"`,
            `export RUSTUP_UPDATE_ROOT="${p("rust-dist")}/rustup"`,
            ``,
            `# Everything else is a plain URL swap in your install script, e.g.`,
            `curl -fL "${p("helm-bin")}/helm-v4.2.3-linux-amd64.tar.gz" | tar xz`,
            ``,
            `# Current registry (${ctx.registryName}):`,
            `# ${ctx.registryUrl}/generic/<path>`,
          ].join("\n");
        },
        note:
          `Variables are read at download time, so export them before ` +
          `<code>mise install</code> / ` +
          `<code>rustup update</code> — a toolchain already ` +
          `on disk is not re-fetched.`,
      },
      {
        key: "generic-mise",
        label: "mise url_replacements",
        lang: "toml",
        template: (ctx) => {
          const mirrors = ["node-dist", "rust-dist", "helm-bin", "sonar-binaries"];
          const p = (name: string) => `${ctx.urlFor(name)}/generic`;
          const lines: string[] = [];
          if (ctx.isAuthenticated) {
            lines.push(
              `# Authentication: mise reads ~/.netrc for HTTP Basic Auth`,
              // Each mirror is its own registry, so each may sit on its own
              // subdomain — one stanza per host actually referenced below.
              ...netrcStanzas(
                mirrors.map((name) => hostOf(ctx.urlFor(name))),
                ctx,
              ),
              ``,
            );
          }
          lines.push(
            `# Routes mise's direct downloads through generic mirrors, without`,
            `# per-tool env vars. Complements the GitHub/npm/cargo rules on the`,
            `# "mise" tab — keep both in the same [settings.url_replacements].`,
            `[settings.url_replacements]`,
            ``,
            String.raw`"regex:^https://nodejs\\.org/dist/(.+)" = "${p("node-dist")}/$1"`,
            String.raw`"regex:^https://static\\.rust-lang\\.org/(.+)" = "${p("rust-dist")}/$1"`,
            String.raw`"regex:^https://get\\.helm\\.sh/(.+)" = "${p("helm-bin")}/$1"`,
            String.raw`"regex:^https://binaries\\.sonarsource\\.com/(.+)" = "${p("sonar-binaries")}/$1"`,
          );
          return lines.join("\n");
        },
        note:
          `Each rewritten URL must still pass its registry's ` +
          `<code>path_allow</code> allowlist — widen the globs ` +
          `if <code>mise install</code> reports a 403.`,
      },
    ],
  },
  {
    id: "devfile",
    group: "ide",
    label: "Devfile registry (Che, odo)",
    fileHint: "devfile.yaml",
    description:
      `A devfile registry (<code>registry.devfile.io</code> by default) — the stack ` +
      `catalogue Eclipse Che's <em>Get Started</em> page and <code>registry-library</code> ` +
      `(so <code>odo</code>) read. The indexes are filtered, and each stack version's ` +
      `devfile, OCI manifest and layers are served byte-exact and verified. ` +
      `<code>registry-library</code> asks for <code>/v2/…</code> at the <strong>host root</strong>, ` +
      `so give the registry a host of its own. In <code>local</code> or <code>hybrid</code> ` +
      `mode, <code>batlehub-cli publish</code> uploads a stack directory of your own; in ` +
      `<code>hybrid</code> a published stack replaces upstream's of the same name whole.`,
    snippets: [
      {
        key: "devfile-che",
        label: "Eclipse Che",
        lang: "yaml",
        template: (ctx) =>
          [
            `# CheCluster — the dashboard reads index/all and follows each tile to devfiles/…`,
            `spec:`,
            `  components:`,
            `    devfileRegistry:`,
            `      externalDevfileRegistries:`,
            `        - url: ${ctx.registryUrl}/`,
          ].join("\n"),
        note: () =>
          `Che's dashboard fetches the index through its own backend, with no credential and ` +
          `no redirect, and caches it for an hour per browser session — a version blocked ` +
          `after a user's last fetch still shows as a tile until then, and is refused when ` +
          `opened.`,
      },
      {
        key: "devfile-cli",
        label: "registry-library, odo",
        lang: "bash",
        template: (ctx) =>
          [
            `# The trailing slash matters under a path prefix: the index is resolved`,
            `# relative to the URL. The OCI requests always go to the host root.`,
            `registry-library pull ${ctx.registryUrl}/ nodejs:2.2.1 --new-index-schema`,
            `odo preference add registry batlehub ${ctx.registryUrl}/`,
          ].join("\n"),
        note: () =>
          `Neither client sends a credential — <code>registry-library</code> builds its OCI ` +
          `requests from the host alone and carries no <code>Authorization</code> on them — so ` +
          `the registry must grant anonymous reads.`,
      },
      {
        key: "devfile-publish",
        label: "Publish",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `# A stack directory: devfile.yaml, anything else (packed into archive.tar),`,
            `# and starter-projects/{name}.zip. Name and version come from the devfile.`,
            `batlehub-cli publish ./my-stack -r ${ctx.registryName}`,
            ``,
            `# Or a bundle built elsewhere:`,
            `curl --data-binary @acme-rust-1.2.0.devfile.tar -H 'Content-Type: application/x-tar' \\`,
            `  -H "Authorization: Bearer ${ctx.isAuthenticated ? ctx.token : "<token>"}" \\`,
            `  ${ctx.registryUrl}/api/stacks`,
          ].join("\n"),
        note: `A published version is never replaced: a second publish of it answers <code>409</code>. In <code>hybrid</code> mode the first publish of a name upstream also lists needs <code>devfile:stack:claim</code>, since it replaces upstream's stack for every user of this registry.`,
      },
    ],
  },
  {
    id: "mise-versions",
    group: "toolchains",
    label: "mise versions host",
    fileHint: "mise.toml",
    description:
      `mise's versions host (<code>mise-versions.jdx.dev</code>): the version lists mise ` +
      `reads for a registry tool <em>before</em> any backend's own. Served through the ` +
      `block list (and the age gate, if the registry has one), so <code>latest</code> ` +
      `never lands on a version this instance refuses; the install beacon is answered ` +
      `here and sent nowhere. The bytes still come from the tool's own registry. ` +
      `Proxy-only.`,
    snippets: [
      {
        key: "mise-versions-mise",
        label: "mise url_replacements",
        lang: "toml",
        template: (ctx) => {
          const lines: string[] = [];
          if (ctx.isAuthenticated) {
            lines.push(
              `# Authentication: mise reads ~/.netrc for HTTP Basic Auth`,
              ...netrcStanzas([hostOf(ctx.registryUrl)], ctx),
              ``,
            );
          }
          lines.push(
            `# First in [settings.url_replacements]: mise applies the first rule that`,
            `# matches. Keep the GitHub rules in the same table — with them, mise skips`,
            `# the versions host's GitHub mirror, which this instance refuses (503).`,
            `[settings.url_replacements]`,
            String.raw`"regex:^https://mise-versions\\.jdx\\.dev/(.+)" = "${ctx.registryUrl}/mise-versions/$1"`,
            ``,
            `# mise ls-remote jq   # reads data/jq.toml through the proxy, filtered`,
          );
          return lines.join("\n");
        },
        note:
          `mise asks this host only for a tool whose backend is the registry default ` +
          `(<code>jq</code>, <code>node</code>), never for <code>github:owner/repo</code>. ` +
          `<code>batlehub-cli setup apply --only mise</code> writes this rule for you.`,
      },
      {
        key: "mise-versions-config",
        label: "Server config",
        lang: "toml",
        template: (ctx) =>
          [
            `[[registries]]`,
            `name = "${ctx.registryName}"`,
            `type = "mise-versions"`,
            `mode = "proxy"                                  # the only mode: nobody publishes here`,
            `upstreams = ["https://mise-versions.jdx.dev"]   # the default`,
            ``,
            `[registries.rbac]`,
            `anonymous = ["releases:read", "releases:list"]`,
            ``,
            `# Optional: hide versions younger than a week from the list, so latest`,
            `# lands on one the backend registry's own gate lets through.`,
            `# [[registries.rules]]`,
            `# kind = "release_age_gate"`,
            `# min_age_secs = 604800`,
          ].join("\n"),
        note:
          `A block here hides a version from mise's list; block the same release on the ` +
          `tool's own registry too, which is the one that refuses the download.`,
      },
      {
        key: "mise-versions-auto-wire",
        label: "auto-wire (one rule for every host)",
        lang: "bash",
        template: () =>
          [
            `# Server side (RFC 0045): on this registry`,
            `#   [registries.auto_wire]`,
            `#   enabled = true      # every mirrored host through one mise rule`,
            `#   overlay = false     # true to serve your own tools by short name`,
            ``,
            `# Client side: the block, computed by the server for your account`,
            `batlehub-cli registry suggest --mise --auto-wire`,
            `# Air gap: every host to this instance, unmirrored ones recorded`,
            `batlehub-cli registry suggest --mise --auto-wire --mise-catch-all`,
          ].join("\n"),
        note:
          `Put the block in one mise config file: mise does not merge ` +
          `<code>url_replacements</code> across files, so a project file with the classic ` +
          `rules replaces it whole.`,
      },
    ],
  },
  GODIST,
  MISE_JAVA,
  {
    id: "nodedist",
    group: "toolchains",
    label: "Node (nvm, fnm, n, mise)",
    fileHint: ".nvmrc",
    description:
      `The <code>nodejs.org/dist</code> tree as a typed registry, so a Node release can be ` +
      `<em>blocked</em> rather than merely cached: <code>index.tab</code> and ` +
      `<code>index.json</code> are filtered listings, the tarballs and ` +
      `<code>SHASUMS256.txt</code> are served byte-exact. Read by nvm, fnm, ` +
      `<code>n</code> and mise. Proxy-only: there is no publish protocol.`,
    snippets: [
      {
        key: "nodedist-env",
        label: "Client setup",
        lang: "bash",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/nodedist`;
          return [
            `# Export before sourcing nvm.sh — in /etc/profile.d, a Containerfile,`,
            `# or a CI job's env: block. fnm and n read their own variable.`,
            `export NVM_NODEJS_ORG_MIRROR="${reg}"`,
            `export FNM_NODE_DIST_MIRROR="${reg}"`,
            `export N_NODE_MIRROR="${reg}"`,
            `export NODEJS_ORG_MIRROR="${reg}"   # mise`,
            ``,
            `nvm ls-remote        # reads index.tab through the proxy`,
            `nvm install 22.11.0  # SHASUMS256.txt and the tarball, cached`,
          ].join("\n");
        },
        note: (ctx) =>
          ctx.isAuthenticated
            ? `nvm downloads with <code>curl -q</code>, which disables <code>~/.curlrc</code>, ` +
              `and curl never reads <code>~/.netrc</code> unless asked with <code>-n</code> — ` +
              `so neither file reaches this client. Use nvm's own ` +
              `<code>NVM_AUTH_HEADER</code>, or embed the credential in the mirror URL.`
            : `A blocked release disappears from <code>nvm ls-remote</code> and ` +
              `<code>nvm install &lt;that version&gt;</code> stops on nvm's own ` +
              `<em>"Version … not found"</em> — no download is attempted.`,
      },
      {
        key: "nodedist-auth",
        label: "Authentication",
        lang: "bash",
        showWhen: (ctx) => ctx.isAuthenticated,
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/nodedist`;
          return [
            `# nvm: its own header variable. Measured, because the obvious answers do not`,
            `# work — nvm downloads with \`curl -q\`, which disables ~/.curlrc, and curl`,
            `# never reads ~/.netrc unless asked with -n.`,
            `export NVM_AUTH_HEADER="Bearer ${authTokenOrPlaceholder(ctx)}"`,
            ``,
            `# fnm, n and mise take the credential in the mirror URL instead.`,
            `export FNM_NODE_DIST_MIRROR="${embedCredentials(reg, ctx.netrcLogin, authTokenOrPlaceholder(ctx))}"`,
          ].join("\n");
        },
        note: `The token travels in the password field of HTTP Basic, which is what the server reads it out of.`,
      },
      {
        key: "nodedist-config",
        label: "Server config",
        lang: "toml",
        template: (ctx) =>
          [
            `[[registries]]`,
            `name      = "${ctx.registryName}"`,
            `type      = "nodedist"`,
            `mode      = "proxy"                       # the only mode: no publish protocol`,
            `upstreams = ["https://nodejs.org/dist"]  # the default; io.js takes its own block`,
            ``,
            `[registries.rbac]`,
            `# index.tab / index.json are listings; the files are reads. An install needs both.`,
            `anonymous = ["releases:read", "releases:list"]`,
            ``,
            `# An age gate here must say what it does with a release index.tab no`,
            `# longer lists (it reaches the gate with no date) — there is no default.`,
            `# [[registries.rules]]`,
            `# kind = "release_age_gate"`,
            `# min_age_secs = 86400`,
            `# deny_missing_timestamp = false`,
          ].join("\n"),
        note:
          `Run <code>batlehub-cli registry suggest</code> in a project with an ` +
          `<code>.nvmrc</code> to generate this block with the pinned release under ` +
          `<code>warm_packages</code>.`,
      },
    ],
  },
  {
    id: "rustup",
    group: "toolchains",
    label: "Rust toolchain (rustup)",
    fileHint: "rust-toolchain.toml",
    description:
      `The <code>static.rust-lang.org</code> distribution as a typed registry (RFC 0024), so a ` +
      `toolchain can be <em>blocked</em> rather than merely cached: the channel manifests ` +
      `(<code>channel-rust-stable.toml</code> and the dated ones) are the filtered listing and the ` +
      `enforcement point — a denied component disappears from the manifest, so ` +
      `<code>rustup toolchain install</code> fails the way it fails upstream — and the per-target ` +
      `component tarballs with their <code>.sha256</code> siblings are artifacts. The manifest's ` +
      `<code>.asc</code> is relayed byte-exact and never re-signed, so a filtered manifest no ` +
      `longer matches it; rustup's signature check is off by default and warns rather than fails. ` +
      `Proxy-only: there is no publish protocol.`,
    snippets: [
      {
        key: "rustup-env",
        label: "Client setup",
        lang: "bash",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/rustup`;
          return [
            `# The one client switch. Export it before rustup runs — in /etc/profile.d,`,
            `# a Containerfile, or a CI job's env: block.`,
            `export RUSTUP_DIST_SERVER="${reg}"`,
            `# Only needed if rustup should also update *itself* through the proxy.`,
            `export RUSTUP_UPDATE_ROOT="${reg}/rustup"`,
            ``,
            `rustup toolchain install stable --profile minimal`,
            `cargo --version`,
          ].join("\n");
        },
        note: (ctx) =>
          ctx.isAuthenticated
            ? `rustup has no token flag and no configuration file for credentials, but it does ` +
              `send HTTP Basic from userinfo in <code>RUSTUP_DIST_SERVER</code> — see the ` +
              `<em>Authentication</em> tab.`
            : `A blocked toolchain or component is absent from the channel manifest, so rustup ` +
              `stops with its own error before any download. <code>cargo</code> itself needs a ` +
              `separate <code>cargo</code> registry — this one serves the toolchain.`,
      },
      {
        key: "rustup-auth",
        label: "Authentication",
        lang: "bash",
        showWhen: (ctx) => ctx.isAuthenticated,
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/rustup`;
          const updateRoot = `${reg}/rustup`;
          const token = authTokenOrPlaceholder(ctx);
          return [
            `# rustup exposes no token flag, reads no ~/.netrc and has no credential file.`,
            `# What it does do — measured on the wire — is send HTTP Basic from the URL's`,
            `# userinfo, so the credential goes in the variable itself.`,
            `export RUSTUP_DIST_SERVER="${embedCredentials(reg, ctx.netrcLogin, token)}"`,
            `export RUSTUP_UPDATE_ROOT="${embedCredentials(updateRoot, ctx.netrcLogin, token)}"`,
          ].join("\n");
        },
        note: `The token travels in the password field, which is what the server reads it out of. A URL carrying a secret lands in shell history and in <code>ps</code>: prefer a CI secret or a profile file mode 0600.`,
      },
      {
        key: "rustup-config",
        label: "Server config",
        lang: "toml",
        template: (ctx) =>
          [
            `[[registries]]`,
            `name      = "${ctx.registryName}"`,
            `type      = "rustup"`,
            `mode      = "proxy"                              # the only mode: no publish protocol`,
            `upstreams = ["https://static.rust-lang.org"]     # the default`,
            ``,
            `[registries.rbac]`,
            `# The manifests are listings; the component tarballs are reads. An install needs both.`,
            `anonymous = ["releases:read", "releases:list"]`,
            `user      = ["releases:read", "releases:list"]`,
            `admin     = ["*"]`,
          ].join("\n"),
      },
    ],
  },
  {
    id: "galaxy",
    group: "infra",
    label: "Ansible Galaxy",
    fileHint: "requirements.yml",
    description:
      `Ansible's collections API v3 as a registry kind (RFC 0031): the per-collection ` +
      `<em>versions list</em> is the enforcement chokepoint every ` +
      `<code>ansible-galaxy collection install</code> resolves through, so a blocked version is ` +
      `neither resolvable from a range nor installable by an exact pin. The version document's ` +
      `<code>download_url</code> is rewritten to this instance, and the tarball is relayed ` +
      `byte-exact — the client hashes it against <code>artifact.sha256</code>. Every listing is ` +
      `served as <strong>one page</strong>, because the client's own URL joining loses a path ` +
      `prefix on any continuation link. <code>local</code> and <code>hybrid</code> accept ` +
      `<code>collection publish</code> and answer its import-task poll; roles (the v1 API) are ` +
      `read-only and configurable.`,
    snippets: [
      {
        key: "galaxy-cfg",
        label: "Client setup",
        lang: "ini",
        template: (ctx) => {
          const api = `${ctx.registryUrl}/galaxy/api/`;
          const lines = [
            `# ansible.cfg — the one switch. server_list names which servers are used,`,
            `# in order; listing only this one keeps every resolve on the proxy.`,
            `[galaxy]`,
            `server_list = batlehub`,
            ``,
            `[galaxy_server.batlehub]`,
            `url = ${api}`,
          ];
          if (ctx.isAuthenticated) {
            lines.push(`token = ${ctx.token}`);
          }
          return lines.join("\n");
        },
        note: (ctx) =>
          ctx.isAuthenticated
            ? `The token is sent as <code>Authorization: Token</code> — Django REST ` +
              `Framework's scheme, which is what <code>GalaxyToken</code> uses — on ` +
              `<em>every</em> call, reads included, so this registry can be closed to ` +
              `anonymous reads without breaking the client.`
            : `Reads with no <code>token</code> line are anonymous. Add one from the Tokens page ` +
              `if this registry does not grant <code>releases:read</code> to anonymous callers.`,
      },
      {
        key: "galaxy-install",
        label: "Install",
        lang: "bash",
        template: () =>
          [
            `ansible-galaxy collection install community.general`,
            `ansible-galaxy collection install -r requirements.yml`,
            ``,
            `# A blocked version is absent from the versions list, so a range resolves to the`,
            `# newest allowed release. An exact pin on a blocked version stops with ansible's`,
            `# own "Failed to resolve the requested dependencies map", downloading nothing.`,
          ].join("\n"),
      },
      {
        key: "galaxy-publish",
        label: "Publish",
        lang: "bash",
        showWhen: isPublishMode,
        template: () =>
          [
            `ansible-galaxy collection build`,
            `ansible-galaxy collection publish ./acme-util-1.0.0.tar.gz --server batlehub`,
            ``,
            `# The publish is synchronous: the task it returns is already "completed",`,
            `# so an install straight afterwards cannot race it.`,
          ].join("\n"),
        note: `The credential is the <code>token</code> line in <code>ansible.cfg</code>, not <code>--api-key</code>: with a server from <code>server_list</code>, <code>--api-key</code> attaches no credential at all. A duplicate version answers <code>409</code>. The <code>sha256</code> form field must equal the digest of the uploaded bytes, and <code>MANIFEST.json</code> must agree with the file name — otherwise the publish is a <code>400</code> before anything is stored.`,
      },
      {
        key: "galaxy-roles",
        label: "Roles",
        lang: "bash",
        template: () =>
          [
            `ansible-galaxy role install geerlingguy.docker`,
            ``,
            `# roles = "proxy" (the default) rewrites each version's download_url, so the`,
            `#   archive is fetched by this instance from github.com and cached here.`,
            `# roles = "index" serves the same listings with download_url relayed: role`,
            `#   metadata is proxied, role bytes are not.`,
            `# roles = "off"   removes v1 from the discovery document, so the client stops`,
            `#   on its own "requires API versions 'v1'".`,
          ].join("\n"),
        note: `Two cases the proxy cannot reach whatever <code>roles</code> says: a role with <strong>no</strong> published versions installs from its default branch straight from GitHub, and a <code>requirements.yml</code> entry with an explicit <code>src:</code> URL was never a registry request at all.`,
      },
      {
        key: "galaxy-config",
        label: "Server config",
        lang: "toml",
        template: (ctx) =>
          [
            `[[registries]]`,
            `name      = "${ctx.registryName}"`,
            `type      = "galaxy"`,
            `mode      = "proxy"                              # proxy · local · hybrid`,
            `upstreams = ["https://galaxy.ansible.com/api/"]   # the default`,
            `roles     = "proxy"                              # proxy · index · off`,
            ``,
            `[registries.rbac]`,
            `# The versions list is a listing; the version document and the tarball are reads.`,
            `anonymous = ["releases:read", "releases:list"]`,
            `user      = ["releases:read", "releases:list", "releases:publish"]`,
            `admin     = ["*"]`,
          ].join("\n"),
      },
    ],
  },
  {
    id: "helm",
    group: "infra",
    label: "Helm charts (classic repository)",
    fileHint: "Chart.yaml",
    description:
      `Helm chart repositories (RFC 0029): <code>index.yaml</code> is the enforcement chokepoint ` +
      `every <code>helm install</code>, <code>pull</code> and <code>dependency update</code> resolves ` +
      `through, so a blocked version is absent from it. Every chart URL in the index is rewritten to ` +
      `this instance, and the archive and its <code>.prov</code> are relayed byte-exact, so ` +
      `<code>helm pull --verify</code> still checks the signature. <code>local</code> and ` +
      `<code>hybrid</code> accept ChartMuseum's upload API — the call <code>helm cm-push</code> makes.`,
    snippets: [
      {
        key: "helm-repo",
        label: "Client setup",
        lang: "bash",
        template: (ctx) => {
          const repo = `${ctx.registryUrl}/helm`;
          return ctx.isAuthenticated
            ? [
                `helm repo add batlehub ${repo} \\`,
                `  --username ${ctx.netrcLogin} --password ${ctx.token}`,
                `helm repo update`,
              ].join("\n")
            : [`helm repo add batlehub ${repo}`, `helm repo update`].join("\n");
        },
        note: (ctx) =>
          ctx.isAuthenticated
            ? `helm sends the credential as HTTP Basic on the index <em>and</em> on every chart URL ` +
              `of the same host, so this registry can be closed to anonymous reads.`
            : `Reads with no <code>--username</code>/<code>--password</code> are anonymous. Add a token ` +
              `from the Tokens page if this registry does not grant <code>releases:read</code> to anonymous callers.`,
      },
      {
        key: "helm-install",
        label: "Install",
        lang: "bash",
        template: () =>
          [
            `helm install my-release batlehub/cert-manager --version v1.21.2`,
            ``,
            `# A blocked version is absent from index.yaml: after \`helm repo update\` an exact`,
            `# pin on it fails with helm's own "chart ... version ... not found".`,
          ].join("\n"),
      },
      {
        key: "helm-publish",
        label: "Publish",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `helm package ./mychart`,
            `curl --data-binary @mychart-0.1.0.tgz \\`,
            `  -H "Authorization: Bearer ${ctx.isAuthenticated ? ctx.token : "<token>"}" \\`,
            `  ${ctx.registryUrl}/helm/api/charts`,
            ``,
            `# Or with the cm-push plugin, which makes the same call:`,
            `# helm cm-push ./mychart batlehub`,
          ].join("\n"),
        note: `A duplicate version answers <code>409</code>, with or without <code>?force</code>: a published version is never replaced, so publish a new one. A <code>.prov</code> goes along as the <code>prov</code> field of a multipart upload beside <code>chart</code>.`,
      },
    ],
  },
  {
    id: "caffeine",
    group: "infra",
    label: "Caffeine packs",
    fileHint: "pack.yaml",
    description:
      `Caffeine pipeline packs (RFC 0055), hosted here and nowhere upstream: <code>local</code> ` +
      `mode only. A version is immutable, its <code>requires</code> name only packs held here, and ` +
      `every publish is validated server-side — archive entries, caps, <code>pack.yaml</code> ` +
      `against the coordinate. A yanked version keeps installing from a lock that pins it.`,
    snippets: [
      {
        key: "caffeine-config",
        label: "Client setup",
        lang: "yaml",
        template: (ctx) =>
          [`# caffeine's config.yaml`, `packs:`, `  hub: ${ctx.registryUrl}/caffeine`].join("\n"),
        note: (ctx) =>
          ctx.isAuthenticated
            ? `caffeine reads the token from <code>CAFFEINE_HUB_TOKEN</code>: ` +
              `<code>export CAFFEINE_HUB_TOKEN=${ctx.token}</code>.`
            : `Reads with no <code>CAFFEINE_HUB_TOKEN</code> are anonymous. Add a token from the ` +
              `Tokens page if this registry does not grant <code>releases:list</code> and ` +
              `<code>releases:read</code> to anonymous callers.`,
      },
      {
        key: "caffeine-install",
        label: "Install",
        lang: "bash",
        template: () => `caffeine pack add hub:notify@2.1.0`,
      },
      {
        key: "caffeine-publish",
        label: "Publish",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `export CAFFEINE_HUB_TOKEN=${authTokenOrPlaceholder(ctx)}`,
            `caffeine pack publish`,
          ].join("\n"),
        note: `Publishing the same bytes again answers <code>200</code>; other bytes under a held version answer <code>409</code>: publish a new version.`,
      },
    ],
  },
  {
    id: "nix",
    group: "system",
    label: "Nix binary cache",
    fileHint: "flake.nix",
    description:
      `The Nix <em>substituter</em> protocol as a registry kind (RFC 0028): ` +
      `<code>nix-cache-info</code>, one <code>{hash}.narinfo</code> per store path, and the ` +
      `NARs. A narinfo is relayed with <strong>one</strong> line rewritten — ` +
      `<code>URL:</code>, which the signature does not cover — so every ` +
      `<code>Sig:</code> still verifies on the client with the upstream's own key, and the ` +
      `NAR is fetched under a coordinate this instance can block, cache and count. The ` +
      `package is what Nix says it is: <code>hello-1.0.0.2-doc</code> is ` +
      `<code>hello</code> at <code>1.0.0.2-doc</code>, and the 32-character hash is the ` +
      `artifact. A blocked path answers <code>404</code> — the protocol's own ` +
      `"not in this cache".`,
    snippets: [
      {
        key: "nix-cfg",
        label: "Client setup",
        lang: "ini",
        template: (ctx) => {
          const sub = `${ctx.registryUrl}/nix`;
          const lines = [
            `# /etc/nix/nix.conf, or nixConfig in a flake for a trusted user.`,
            `# ?priority=30 sorts this cache before cache.nixos.org (priority 40;`,
            `# lower wins) when a machine lists both.`,
            `substituters        = ${sub}?priority=30`,
            `trusted-public-keys = cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=`,
          ];
          if (ctx.isAuthenticated) {
            lines.push(
              ``,
              `# Nix sends no credentials unless told where they are: the downloader is`,
              `# libcurl with CURLOPT_NETRC_FILE, and the default path is a dummy.`,
              `# There is no header setting for substituters, and the path must be absolute.`,
              `netrc-file = /etc/nix/netrc`,
            );
          }
          return lines.join("\n");
        },
        note: (ctx) =>
          ctx.isAuthenticated
            ? `Put the credential in <code>/etc/nix/netrc</code> as ` +
              `<code>machine ${ctx.netrcHost} login ${ctx.netrcLogin} password ${ctx.token}</code>. ` +
              `Nix reads no header setting for substituters, so this file is the only place ` +
              `it can come from — and <code>netrc-file</code> must be an absolute path.`
            : `Reads with no <code>netrc-file</code> are anonymous. Unprivileged users can only ` +
              `use substituters listed in <code>trusted-substituters</code> or the daemon's own ` +
              `list — which is the lever for making this instance the only cache a machine reads.`,
      },
      {
        key: "nix-use",
        label: "Build",
        lang: "bash",
        template: (ctx) =>
          [
            `nix build nixpkgs#hello`,
            `nix copy --from "${ctx.registryUrl}/nix" /nix/store/…-hello-2.12.2`,
            ``,
            `# A blocked store path answers 404 on its narinfo, which to Nix means`,
            `# "not in this cache": it consults the next substituter, or builds from`,
            `# source. Blocking a binary does not block the software — the lever for`,
            `# that is max-jobs = 0 on machines that must not build, and it is`,
            `# Nix configuration, not this proxy's.`,
          ].join("\n"),
      },
      {
        key: "nix-publish",
        label: "Publish",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `nix copy --to "${ctx.registryUrl}/nix" ./result`,
            ``,
            `# The NAR is sent before the narinfo — the bytes arrive naming no`,
            `# package — so they are held until the narinfo claims them. That is`,
            `# also when FileHash, FileSize, NarHash and NarSize are recomputed`,
            `# here, from the bytes this server holds, before anything is signed.`,
            ``,
            `# The key every client needs in trusted-public-keys:`,
            `curl -s ${ctx.registryUrl}/nix/public-key`,
          ].join("\n"),
        note: `Set <code>[registries.nix_signing]</code> or every stock client refuses what this registry serves — Nix's <code>require-sigs</code> is on by default. A publisher's own signatures are kept; one forging <em>this registry's</em> key name is dropped. <code>nix copy</code> compresses with <strong>xz</strong> by default: <code>xz</code>, <code>zstd</code> and <code>none</code> are verifiable here and Nix's other ten algorithms are refused, because a NAR this server cannot decompress is one whose <code>NarHash</code> it cannot check.`,
      },
      {
        key: "nix-config",
        label: "Server config",
        lang: "toml",
        template: (ctx) =>
          [
            `[[registries]]`,
            `name      = "${ctx.registryName}"`,
            `type      = "nix"`,
            `mode      = "proxy"`,
            `upstreams = ["https://cache.nixos.org"]   # the default`,
            ``,
            `# Refuse to relay a narinfo carrying no Sig: at all. Off by default —`,
            `# a content-addressed path legitimately has none, and the client's own`,
            `# require-sigs is the check that protects its store.`,
            `require_upstream_sigs = false`,
            ``,
            `# The key local publishes are signed with. Without it this registry`,
            `# serves unsigned paths, which every stock client refuses.`,
            `[registries.nix_signing]`,
            `seed_hex = "\${NIX_SIGNING_SEED}"   # openssl rand -hex 32`,
            ``,
            `[registries.rbac]`,
            `# narinfo and nix-cache-info are listings; NARs, .ls and realisations are reads.`,
            `anonymous = ["releases:read", "releases:list"]`,
            `user      = ["releases:read", "releases:list"]`,
            `admin     = ["*"]`,
          ].join("\n"),
        note: `An age gate on this kind must choose: the substituter protocol carries no dates anywhere, so every store path reaches the rule undated. <code>deny_missing_timestamp = true</code> refuses every substitution on the registry and <code>false</code> makes the gate inert — there is no default, and the field is the whole rule.`,
      },
    ],
  },
  {
    id: "sdkman",
    group: "toolchains",
    label: "SDKMAN",
    fileHint: ".sdkmanrc",
    description:
      `SDKMAN's candidates API and download broker as one registry: the JDK, Gradle, ` +
      `Maven, Kotlin and every other candidate. <code>sdk list</code> and ` +
      `<code>sdk install</code> resolve through filtered listings, a blocked version answers ` +
      `<code>invalid</code> at <code>candidates/validate</code>, and the broker's redirect to ` +
      `the vendor's CDN is followed server-side so the archive is cached here. Proxy-only.`,
    snippets: [
      {
        key: "sdkman-env",
        label: "Client setup",
        lang: "bash",
        template: (ctx) => {
          const reg = `${ctx.registryUrl}/sdkman`;
          return [
            `# Export before sourcing sdkman-init.sh — it sets each variable only`,
            `# when empty. /etc/profile.d, a Containerfile, or a CI job's env: block.`,
            `export SDKMAN_CANDIDATES_API="${reg}"`,
            `export SDKMAN_BROKER_API="${reg}/broker"`,
            ``,
            `sdk list java                # the rendered table, blocked versions removed`,
            `sdk install java 21.0.5-tem  # validate, download through the broker route, hook`,
          ].join("\n");
        },
        note: (ctx) =>
          ctx.isAuthenticated
            ? `<code>sdk</code> builds its own <code>curl</code> command and has nowhere to put ` +
              `a header. It does not pass <code>-q</code>, so a <code>~/.curlrc</code> ` +
              `containing <code>netrc</code> makes curl read the <em>~/.netrc</em> tab's file; ` +
              `simpler still, embed the credential in <code>SDKMAN_CANDIDATES_API</code> and ` +
              `<code>SDKMAN_BROKER_API</code>.`
            : `A blocked version answers <code>invalid</code> at ` +
              `<code>candidates/validate</code>, so <code>sdk install</code> stops on ` +
              `SDKMAN's own refusal before any download.`,
      },
      {
        key: "sdkman-netrc",
        label: "~/.netrc",
        lang: "text",
        showWhen: (ctx) => ctx.isAuthenticated,
        template: (ctx) =>
          [`machine ${ctx.netrcHost}`, `login ${ctx.netrcLogin}`, `password ${ctx.token}`].join(
            "\n",
          ),
        note: `<code>sdk</code> cannot send an <code>Authorization</code> header; it uses libcurl, which reads this file.`,
      },
      {
        key: "sdkman-config",
        label: "Server config",
        lang: "toml",
        template: (ctx) =>
          [
            `[[registries]]`,
            `name       = "${ctx.registryName}"`,
            `type       = "sdkman"`,
            `mode       = "proxy"                        # the only mode: no publish protocol`,
            `upstreams  = ["https://api.sdkman.io/2"]    # the candidates API (the /2 is part of it)`,
            `broker_url = "https://broker.sdkman.io"     # the download broker`,
            ``,
            `[registries.rbac]`,
            `# candidates, validate, hooks and healthcheck are listings; the download is a read.`,
            `anonymous = ["releases:read", "releases:list"]`,
            ``,
            `# SDKMAN publishes no dates, so an age gate here is decided entirely by`,
            `# deny_missing_timestamp: true refuses every download, false makes it inert.`,
            `# [[registries.rules]]`,
            `# kind = "release_age_gate"`,
            `# min_age_secs = 86400`,
            `# deny_missing_timestamp = false`,
          ].join("\n"),
        note:
          `Egress: <code>api.sdkman.io</code>, <code>broker.sdkman.io</code> and the CDNs the ` +
          `broker redirects to (<code>github.com</code>, <code>repo.maven.apache.org</code>, ` +
          `<code>services.gradle.org</code>, …). Run <code>batlehub-cli registry suggest</code> ` +
          `in a project with an <code>.sdkmanrc</code> to generate this block with its ` +
          `pinned versions under <code>warm_packages</code>.`,
      },
    ],
  },
  // ── Hugging Face Hub (proxy and local, RFC 0058) ──────────────────────────
  {
    id: "huggingface",
    group: "ai",
    label: "Hugging Face Hub",
    fileHint: "HF_ENDPOINT",
    description:
      `Models from <code>huggingface.co</code> for <code>hf</code>, <code>huggingface_hub</code> ` +
      `and <code>transformers</code>, through one variable: <code>HF_ENDPOINT</code>. A repository ` +
      `is a package and a commit is a version; a branch is resolved to its commit and warned ` +
      `(<code>MUTABLE_REF</code>). Gated and private repositories are refused by default, and ` +
      `pickle weights are refused or warned per the registry's <code>[registries.huggingface]</code>.`,
    snippets: [
      {
        key: "huggingface-env",
        label: "Client setup",
        lang: "bash",
        template: (ctx) =>
          [
            `export HF_ENDPOINT="${ctx.registryUrl}"`,
            `export HF_TOKEN="$(batlehub-cli auth token)"   # this instance's, never an hf_ token`,
            `# A first download is fetched upstream while the client waits for it.`,
            `export HF_HUB_DOWNLOAD_TIMEOUT=60`,
            ``,
            `hf download Qwen/Qwen3-8B --revision <commit>   # pin what you ship`,
          ].join("\n"),
        note:
          `Files above 50 GB come through <code>hf_xet</code>, which is installed by default; with ` +
          `<code>HF_HUB_DISABLE_XET=1</code> the client refuses them. A Hugging Face token ` +
          `(<code>hf_…</code>) is refused here with a 401: use this instance's.`,
      },
      {
        key: "huggingface-python",
        label: "Python (transformers)",
        lang: "python",
        template: (ctx) =>
          [
            `import os`,
            `# Before the first huggingface_hub import: it reads the endpoint once, at import.`,
            `os.environ["HF_ENDPOINT"] = "${ctx.registryUrl}"`,
            `os.environ["HF_HUB_DOWNLOAD_TIMEOUT"] = "60"`,
            ``,
            `from transformers import AutoModel`,
            ``,
            `model = AutoModel.from_pretrained("Qwen/Qwen3-8B", revision="<commit>")`,
          ].join("\n"),
        note: `<code>HF_TOKEN</code> is read from the environment, as in the shell tab.`,
      },
      {
        key: "huggingface-publish",
        label: "Publish a model (Local / Hybrid mode)",
        lang: "bash",
        showWhen: isPublishMode,
        template: (ctx) =>
          [
            `export HF_HUB_DISABLE_XET=1   # first: this instance takes no Xet upload`,
            `export HF_ENDPOINT="${ctx.registryUrl}"`,
            `export HF_TOKEN="$(batlehub-cli auth token)"`,
            ``,
            `hf upload <org>/<name> ./my-model        # creates the repository if needed`,
            `hf repos tag create <org>/<name> v1.0    # pin the tag, never the commit, across an air gap`,
          ].join("\n"),
        note:
          `A repository needs an organisation (<code>org/name</code>). Pickle weights are refused at ` +
          `preupload under <code>pickle = "deny"</code>, and a commit id is a git id authored by a ` +
          `pseudonym of the publisher. In <code>hybrid</code> mode, creating a name the Hub also has ` +
          `needs <code>huggingface:repo:claim</code>, since it replaces the Hub's repository for every ` +
          `user of this registry.`,
      },
      {
        key: "huggingface-config",
        label: "Server config",
        lang: "toml",
        template: (ctx) =>
          [
            `[server.signed_urls]                   # signs the Xet URLs of files above 50 GB`,
            `secret = "\${SIGNED_URLS_SECRET}"       # at least 32 bytes`,
            ``,
            `[[registries]]`,
            `name = "${ctx.registryName}"`,
            `type = "huggingface"`,
            `mode = "proxy"                         # upstream defaults to https://huggingface.co`,
            `max_artifact_size_bytes = 50000000000  # one file; the Hub's largest`,
            ``,
            `[registries.cache]`,
            `max_size_bytes = 2000000000000`,
            ``,
            `[registries.huggingface]`,
            `gated = "deny"                         # the default; "allow" serves gated repositories`,
            `pickle = "deny"                        # .bin, .pt, .ckpt…; prefer .safetensors`,
          ].join("\n"),
        note:
          `Run <code>batlehub-cli registry suggest</code> in a project that depends on ` +
          `<code>transformers</code> or <code>huggingface_hub</code> to generate this block.`,
      },
    ],
  },
];

/**
 * The one line that installs *this* version, per registry type.
 *
 * Data, not a `switch` in a page: the detail page's own `downloadUrl` was a
 * hand-written switch covering eight of the twenty-one protocols, and the other
 * thirteen rendered an em dash under a column headed "Download". Adding a
 * registry type should not mean editing a component — that is the defect
 * PRODUCT principle 5 names.
 *
 * **`null` is a real answer and the common one.** Maven declares a dependency in
 * a POM rather than installing it from a shell, Terraform pins a module in HCL,
 * a JetBrains plugin is installed from inside the IDE, and Pacman has no syntax
 * for pinning a version at all. A wrong-but-plausible command is worse than
 * none on a page whose whole discipline is not claiming what it cannot support —
 * so a type with no honest one-liner gets no line, and the page says which.
 *
 * Every command assumes the registry is already configured, which is the Setup
 * Guide's subject and not this one's; the caller says so beside the snippet.
 */
export type InstallCommand = { command: string; lang: string };

const INSTALL_COMMANDS: Record<string, (name: string, version: string) => InstallCommand> = {
  npm: (n, v) => ({ command: `npm install ${n}@${v}`, lang: "bash" }),
  cargo: (n, v) => ({ command: `cargo add ${n}@${v}`, lang: "bash" }),
  pypi: (n, v) => ({ command: `pip install ${n}==${v}`, lang: "bash" }),
  rubygems: (n, v) => ({ command: `gem install ${n} -v ${v}`, lang: "bash" }),
  nuget: (n, v) => ({ command: `dotnet add package ${n} --version ${v}`, lang: "bash" }),
  goproxy: (n, v) => ({ command: `go get ${n}@${v}`, lang: "bash" }),
  composer: (n, v) => ({ command: `composer require ${n}:${v}`, lang: "bash" }),
  conda: (n, v) => ({ command: `conda install ${n}=${v}`, lang: "bash" }),
  deb: (n, v) => ({ command: `apt install ${n}=${v}`, lang: "bash" }),
  rpm: (n, v) => ({ command: `dnf install ${n}-${v}`, lang: "bash" }),
  // `mvn dependency:get` takes the coordinate whole, and a Maven package's name
  // in this console *is* `group:artifact` — so the one shell command Maven has
  // for "fetch exactly this" composes without parsing the name apart.
  maven: (n, v) => ({ command: `mvn dependency:get -Dartifact=${n}:${v}`, lang: "bash" }),
  openvsx: (n, v) => ({ command: `code --install-extension ${n}@${v}`, lang: "bash" }),
  "vscode-marketplace": (n, v) => ({ command: `code --install-extension ${n}@${v}`, lang: "bash" }),
};

/** The install line for a coordinate, or `null` where the type has no honest one. */
export function installCommandFor(
  apiType: string | null | undefined,
  name: string,
  version: string,
): InstallCommand | null {
  if (!apiType) return null;
  return INSTALL_COMMANDS[apiType]?.(name, version) ?? null;
}
