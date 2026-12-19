use crate::entities::Action;
use serde::{Deserialize, Serialize};

/// Whether blocked versions are removed from one listing document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListingSupport {
    /// Blocked versions are absent from this document, and whatever it calls
    /// "newest" is repaired to name a version that is still allowed.
    Filtered,
    /// Filtered, with a caveat an operator has to know about. The string
    /// completes "yes — …".
    Qualified(&'static str),
    /// Not filtered, and why. The string completes "no — …".
    ///
    /// The reason travels with the code that decides it so the published
    /// coverage table cannot drift from the behaviour. Two reasons exist today:
    /// editing a signed repository index invalidates its signature and the
    /// client rejects the whole repository (a worse failure than the one
    /// filtering fixes), and RubyGems' Marshal indexes would need a Ruby
    /// Marshal encoder in Rust to hide a version its JSON APIs already hide for
    /// every client released this decade.
    Unsupported(&'static str),
}

/// One version-listing document a registry kind serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListingDocument {
    /// How the admin guide names it — "packument", "`maven-metadata.xml`".
    pub label: &'static str,
    pub support: ListingSupport,
    /// The `DocumentKind` discriminants this row covers — the same strings
    /// `DocumentKind::as_str()` returns and the metadata cache key uses.
    ///
    /// Strings rather than the enum because `entities` does not depend on
    /// `ports`, and this is the one fact it needs from there. They are checked
    /// against the real enum in `blocking`'s
    /// `every_advertised_filter_is_reachable_from_dispatch`, which resolves each
    /// one and fails on a name no `DocumentKind` answers to — so a typo here is
    /// a test failure, not a silently skipped document.
    ///
    /// One row may cover several: PyPI's HTML and PEP 691 JSON pages are one
    /// *document* to a reader of the admin guide and two `DocumentKind`s to the
    /// cache (RFC 0006 §13.4). Empty means the row describes something that
    /// never travels through `strip` at all — a signed index, or a kind that
    /// filters at a handler chokepoint.
    ///
    /// RFC 0009 §4.1: the reachability contract used to be exhaustive over
    /// *kinds* and blind to *documents*, so a kind already answering "filtered"
    /// for one document could grow a second, unfiltered one in silence. This
    /// field is what closes that.
    pub documents: &'static [&'static str],
}

impl ListingDocument {
    const fn filtered(label: &'static str, documents: &'static [&'static str]) -> Self {
        Self {
            label,
            support: ListingSupport::Filtered,
            documents,
        }
    }
    const fn qualified(
        label: &'static str,
        note: &'static str,
        documents: &'static [&'static str],
    ) -> Self {
        Self {
            label,
            support: ListingSupport::Qualified(note),
            documents,
        }
    }
    /// No `documents`: an unsupported row names something `strip` never sees.
    const fn unsupported(label: &'static str, reason: &'static str) -> Self {
        Self {
            label,
            support: ListingSupport::Unsupported(reason),
            documents: &[],
        }
    }
}

/// Where a registry kind's README comes from, if it has one at all.
///
/// A property of the *protocol*, not a preference: whether the text arrives in a
/// document the proxy already fetches to resolve a version, or only inside the
/// artifact, is decided by the ecosystem and decides in turn whether a version
/// this instance holds no bytes for can have one (RFC 0007 §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadmeSupport {
    /// The text is a field of a metadata document the proxy already parses.
    /// Available for every version upstream knows about.
    Metadata,
    /// The metadata carries a *URL*, not the text. Reading it is an outbound
    /// request in its own right, same-origin checked against the registry's own
    /// base URL (RFC 0007 §7.4).
    MetadataLinked,
    /// The text is a file inside the artifact. Available only for versions this
    /// instance has cached or hosts — the same honest limit `license` has.
    Archive,
    /// Metadata when the document carries it, the artifact when it does not.
    /// npm is the only one: the packument's `readme` is often empty for versions
    /// published by tooling that only writes the tarball.
    MetadataThenArchive,
    /// This kind has no README to give, and why.
    ///
    /// The reason travels with the code that decides it so the published support
    /// table cannot drift from the behaviour, exactly as [`ListingSupport`] does.
    /// The string completes "no — …".
    None(&'static str),
}

impl ReadmeSupport {
    /// Whether any README can ever be stored for this kind.
    pub fn is_supported(&self) -> bool {
        !matches!(self, Self::None(_))
    }

    /// Whether the artifact has to be opened for this kind's README, i.e.
    /// whether `from_archive` means anything on a registry of this kind.
    pub fn reads_the_archive(&self) -> bool {
        matches!(self, Self::Archive | Self::MetadataThenArchive)
    }

    /// Whether a version this instance holds no bytes for can have a README —
    /// the *unheld* column of the support table.
    pub fn answers_for_unheld_versions(&self) -> bool {
        matches!(
            self,
            Self::Metadata | Self::MetadataLinked | Self::MetadataThenArchive
        )
    }
}

/// How this kind answers "what versions exist upstream" for the console's
/// discovery read (RFC 0007 §4.3, §5.5).
///
/// The *unheld* column of the support table. Which arm a kind takes decides how
/// much the package page can say about a package this instance holds nothing of:
/// a listing document carries publish times and, for npm, the README; a bare
/// version list carries neither, which is honest and still the difference
/// between a versions table and an empty state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamDetailSupport {
    /// Read this kind's listing document, and name *which* one: the kinds with
    /// more than one would otherwise have the choice made twice, once here and
    /// once at the fetch.
    ///
    /// The string is the same discriminant `DocumentKind::as_str` returns, for
    /// the reason [`ListingDocument::documents`] carries strings: `entities`
    /// does not depend on `ports`, and this is the one fact it needs from there.
    /// Checked against the real enum by the drift test in
    /// `services::upstream_detail`, so a typo is a test failure rather than a
    /// silently skipped kind.
    Document(&'static str),
    /// This kind has no listing document the proxy can read, but it can
    /// enumerate versions. Produces rows with no publish times — honest, and
    /// enough for a table.
    ListVersions,
    /// There is nothing to ask, and why. The string completes "no — …".
    None(&'static str),
}

impl UpstreamDetailSupport {
    pub fn is_supported(&self) -> bool {
        !matches!(self, Self::None(_))
    }
}

/// The protocol a registry adapter speaks — e.g. `"cargo"`, `"npm"`, `"maven"`.
///
/// Distinct from a registry's user-configured *instance* name (e.g. `"my-maven"`
/// in `RegistryConfig.name`, or `RegistryMap`'s keys): many instances of the same
/// type can be configured, each proxying a different upstream.
///
/// Serializes/deserializes as the same kebab-case strings the TOML config and
/// wire format already use, so this is a drop-in replacement for the bare
/// `String` — the one place those strings must stay in sync (this enum) is now
/// compiler-enforced instead of hand-synced across `crates/config`'s validator
/// and `server/src/builders.rs`'s client-construction match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum RegistryKind {
    Github,
    Forgejo,
    Gitlab,
    Cargo,
    Npm,
    Openvsx,
    Goproxy,
    Pypi,
    Conda,
    Composer,
    VscodeMarketplace,
    Maven,
    Terraform,
    Rubygems,
    Nuget,
    Deb,
    Rpm,
    Pacman,
    /// Alpine's package tree as a *path-addressed* registry with a coordinate:
    /// `{branch}/{repo}/{arch}/APKINDEX.tar.gz` plus the `.apk` files beside
    /// it. The index is relayed byte-exact — it is RSA-signed over its own
    /// bytes and every shipping apk refuses an unverifiable one — so the block
    /// is enforced at the package, whose file name carries a real `name` and
    /// `version`. That makes `apk` the only member of the OS family with a
    /// coordinate (RFC 0026).
    Apk,
    Jetbrains,
    JetbrainsMarketplace,
    Generic,
    /// The `nodejs.org/dist` file tree as a *typed* registry — one package
    /// (`node`), one version per release, one file per platform — so a Node
    /// release can be blocked rather than merely cached (RFC 0010).
    Nodedist,
    /// Go's toolchain distribution (`dl.google.com/go`) as a *typed* registry:
    /// one package (`go`), one version per release (`1.25.4`), one archive per
    /// platform plus its `.sha256` — so a Go release can be blocked, and every
    /// archive is verified against `go.dev`'s release document (RFC 0048 §6.7).
    Godist,
    /// The JVM builds mise's `core:java` installs: `mise-java.jdx.dev`'s
    /// metadata documents, filtered, and each row's archive fetched from its
    /// vendor host — so a JDK can be blocked, age-gated and air-gapped
    /// (RFC 0048 §6.3). One package, `java`; the version is mise's own key
    /// for the row (`temurin-21.0.5+11.0.LTS`).
    MiseJava,
    /// SDKMAN's candidates API and download broker as one registry: the JDK,
    /// Gradle, Maven-the-distribution, Kotlin — addressed by
    /// `{candidate}/{version}/{platform}`, the broker's `302` to a third-party
    /// CDN followed server-side through the SSRF guard (RFC 0010).
    Sdkman,
    /// The Rust toolchain tree (`static.rust-lang.org`) as a *typed* registry:
    /// one package `rust`, whose versions are rustup's own toolchain names
    /// (`1.98.1`, `nightly-2026-09-05`), plus `rustup` for the installer's
    /// self-update tree. The channel manifests are the enforcement chokepoint
    /// — rustup resolves every install through one — so a release can be
    /// blocked rather than merely cached (RFC 0024).
    Rustup,
    /// Ansible's collections API v3 (`galaxy.ansible.com`) as a registry kind:
    /// `{namespace}.{name}` is the package, the per-collection versions list is
    /// the enforcement chokepoint every `ansible-galaxy collection install`
    /// resolves through, and the `{ns}-{name}-{v}.tar.gz` tarball is the
    /// artifact. Roles — the v1 API — are served read-only behind
    /// `roles = proxy | index | off` (RFC 0031).
    Galaxy,
    /// A Nix *binary cache* — the substituter protocol. Three kinds of file
    /// behind one URL: `nix-cache-info`, one `{hash}.narinfo` per store path
    /// and the NARs under `nar/`. There is no index and no search: a client
    /// asks for exactly the store path it has already computed, and the cache
    /// either has it or answers `404`, which is the protocol's own "not here".
    ///
    /// The package model is Nix's own — `DrvName` splits a store name at the
    /// first dash not followed by a letter, so `hello-1.0.0.2-doc` is `hello`
    /// at `1.0.0.2-doc` — and the 32-character store hash is the *artifact*
    /// within that version, because two builds of one version differ in the
    /// hash and in nothing a policy reads (RFC 0028).
    Nix,
    /// A devfile registry (`registry.devfile.io`) — the stack catalogue Eclipse
    /// Che's *Get Started* page and `registry-library` (so `odo`) read. The
    /// package is a stack (`nodejs`), the version a stack version (`2.2.1`),
    /// and every file of a version is an artifact of it: the OCI manifest, each
    /// layer by its title (`layer/devfile.yaml`, `layer/archive.tar`) and each
    /// starter-project zip. The six index documents describe the whole
    /// registry, so they filter through `dispatch_multi` as conda's
    /// `repodata.json` does (RFC 0035).
    Devfile,
    /// A classic Helm chart repository — one `index.yaml` and a `.tgz` per
    /// chart version (RFC 0029). The package is a chart, the version an index
    /// entry. The index is the enforcement chokepoint: `helm` resolves every
    /// `repo/chart` reference through its cached copy, so a version absent from
    /// it fails on helm's own *"no chart version found"*. Every `urls` entry in
    /// the served index is rewritten to this instance, which also puts the chart
    /// on the host `helm` sends the repository's credentials to.
    Helm,
    /// mise's versions host (`mise-versions.jdx.dev`) — the version lists mise
    /// asks for before any backend's own. A listing-only kind: the package is a
    /// mise tool name (`jq`), the version mise's own spelling (`1.8.2`), and
    /// there is no artifact — the bytes come from the backend's registry. The
    /// install beacon is answered on site and never forwarded (RFC 0043).
    MiseVersions,
    /// Caffeine's pipeline packs, hosted here and nowhere upstream: one
    /// `{name}-{version}.tar.zst` per semver version, published or imported
    /// from a declared forge registry. Local mode only — there is no public
    /// hub to mirror (RFC 0055).
    Caffeine,
    /// The Hugging Face Hub (`huggingface.co`): a model or dataset repository
    /// is the package (`org/repo`, `datasets/org/repo`), a commit the version
    /// and a file path in it the artifact. Refs resolve to commits as on a
    /// forge (RFC 0058).
    Huggingface,
}

impl RegistryKind {
    /// All known registry kinds, in the same order the config validator and
    /// `server/src/builders.rs` have historically listed them.
    pub const ALL: &[RegistryKind] = &[
        Self::Github,
        Self::Forgejo,
        Self::Gitlab,
        Self::Cargo,
        Self::Npm,
        Self::Openvsx,
        Self::Goproxy,
        Self::Pypi,
        Self::Conda,
        Self::Composer,
        Self::VscodeMarketplace,
        Self::Maven,
        Self::Terraform,
        Self::Rubygems,
        Self::Nuget,
        Self::Deb,
        Self::Rpm,
        Self::Pacman,
        Self::Apk,
        Self::Jetbrains,
        Self::JetbrainsMarketplace,
        Self::Generic,
        Self::Nodedist,
        Self::Godist,
        Self::MiseJava,
        Self::Sdkman,
        Self::Rustup,
        Self::Galaxy,
        Self::Nix,
        Self::Devfile,
        Self::Helm,
        Self::MiseVersions,
        Self::Caffeine,
        Self::Huggingface,
    ];

    /// The kebab-case wire string for this kind (matches TOML `type = "..."`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Forgejo => "forgejo",
            Self::Gitlab => "gitlab",
            Self::Cargo => "cargo",
            Self::Npm => "npm",
            Self::Openvsx => "openvsx",
            Self::Goproxy => "goproxy",
            Self::Pypi => "pypi",
            Self::Conda => "conda",
            Self::Composer => "composer",
            Self::VscodeMarketplace => "vscode-marketplace",
            Self::Maven => "maven",
            Self::Terraform => "terraform",
            Self::Rubygems => "rubygems",
            Self::Nuget => "nuget",
            Self::Deb => "deb",
            Self::Rpm => "rpm",
            Self::Pacman => "pacman",
            Self::Apk => "apk",
            Self::Jetbrains => "jetbrains",
            Self::JetbrainsMarketplace => "jetbrains-marketplace",
            Self::Generic => "generic",
            Self::Nodedist => "nodedist",
            Self::Godist => "godist",
            Self::MiseJava => "mise-java",
            Self::Sdkman => "sdkman",
            Self::Rustup => "rustup",
            Self::Galaxy => "galaxy",
            Self::Nix => "nix",
            Self::Devfile => "devfile",
            Self::Helm => "helm",
            Self::MiseVersions => "mise-versions",
            Self::Caffeine => "caffeine",
            Self::Huggingface => "huggingface",
        }
    }

    /// The name a blocked-version lookup should use for `package`.
    ///
    /// Defaults to the name itself. `sdkman` addresses its listing documents
    /// by `{candidate}/{platform}` because `fetch_version_document` has
    /// nowhere else to put the platform, but a block is a statement about the
    /// candidate: an admin blocking a JDK means all eight platforms, not the
    /// one whose listing they happened to be looking at (RFC 0010 §6.2,
    /// decision 8). Every other kind returns `package` unchanged, so the
    /// call sites in `ProxyService::version_document` are inert for them.
    pub fn blocking_package_name<'a>(&self, package: &'a str) -> &'a str {
        match self {
            Self::Sdkman => crate::services::protocols::sdkman::candidate_of(package),
            // `rust/stable` and `rust/2026-09-05/nightly` are one manifest
            // each, so the channel travels in the listing package string to
            // keep them separate cache entries — and a block is still a
            // statement about the *release*, held on `rust` (RFC 0024 §6.2).
            // `rustup`, the installer's own tree, blocks independently.
            Self::Rustup => crate::services::protocols::rustup::package_of(package),
            // A collection's version document is addressed
            // `community.general@13.4.0` and a role listing
            // `roles/geerlingguy.docker@4567`, because both need a coordinate
            // the `(package, document)` cache key has nowhere else to put. A
            // block is a statement about the collection or the role, so the
            // address is stripped before the lookup (RFC 0031 §6.2).
            Self::Galaxy => crate::services::protocols::galaxy::package_of(package),
            // A metadata document is addressed `java/{type}/{os}/{arch}`; a
            // block is a statement about `java` (RFC 0048 §6.3).
            Self::MiseJava => crate::services::protocols::mise_java::package_of(package),
            _ => package,
        }
    }

    /// Local/hybrid mode is only meaningful for registries this proxy can host
    /// package versions for itself — the read-only source-hosting types
    /// (github/forgejo/gitlab/jetbrains) have no local publish model. `generic`
    /// is proxy-only for now; hosting arbitrary files is a separate roadmap item.
    /// `nodedist`, `sdkman` and `rustup` have no publish protocol either: Node
    /// releases are built by the Node project, SDKMAN's candidates by their
    /// vendors and Rust's by the release team, and hosting a private toolchain
    /// is a separate feature (RFC 0010 §3, RFC 0024 §3).
    pub fn supports_local_mode(&self) -> bool {
        !matches!(
            self,
            Self::Github
                | Self::Forgejo
                | Self::Gitlab
                | Self::Jetbrains
                | Self::Generic
                | Self::Nodedist
                | Self::Godist
                | Self::MiseJava
                | Self::Sdkman
                | Self::Rustup
                | Self::MiseVersions
        )
    }

    /// Proxy (and so hybrid) mode needs an upstream speaking the kind's
    /// protocol. `caffeine` has none: packs live on forges, and a hub is what
    /// this instance is (RFC 0055 §4.4), so config validation refuses any mode
    /// but `local` for it.
    pub fn supports_proxy_mode(&self) -> bool {
        !matches!(self, Self::Caffeine)
    }

    /// `deb`/`rpm` have no universal default upstream (unlike e.g. `npm`'s
    /// registry.npmjs.org), so proxy mode requires an explicit upstream —
    /// otherwise every fetch would silently hit an unreachable placeholder.
    /// `generic` mirrors an arbitrary file tree, so it has no default at all.
    pub fn requires_explicit_upstream_in_proxy_mode(&self) -> bool {
        // `apk` joins deb and rpm for their reason: Alpine's CDN is one mirror
        // of many, and a default would put a hostname nobody chose in front of
        // every `apk update` in the estate (RFC 0026 §4.1).
        //
        // `helm` for `generic`'s reason: there is no default chart repository,
        // only the one an operator chose (RFC 0029 §4.1).
        matches!(
            self,
            Self::Deb | Self::Rpm | Self::Apk | Self::Generic | Self::Helm
        )
    }

    /// Whether this kind is a git forge — GitHub, GitLab, Forgejo — and so
    /// speaks in refs rather than versions (RFC 0019). The kinds
    /// `[registries.refs]` means something on.
    pub fn is_forge(&self) -> bool {
        matches!(self, Self::Github | Self::Gitlab | Self::Forgejo)
    }

    /// Whether a version of this kind is reached through a git ref — a branch
    /// or a tag resolved to a commit: the forges and `huggingface`
    /// (RFC 0058 §14 q23). The kinds `[registries.refs]`, the ref rules and
    /// the Explorer's refs view mean something on. The forge-only surfaces
    /// (raw files, git mirroring, release documents) stay on [`Self::is_forge`].
    pub fn speaks_refs(&self) -> bool {
        self.is_forge() || matches!(self, Self::Huggingface)
    }

    /// Whether `path_allow` is meaningful for this kind: the path-addressed
    /// kinds, and `huggingface`, whose files are paths in a commit
    /// (RFC 0058 §4.1). Separate from [`Self::is_path_addressed`] so that
    /// predicate's other readers (upstream audit, `mise_wire`, the
    /// missing-timestamp hold) do not change meaning.
    pub fn admits_path_allow(&self) -> bool {
        self.is_path_addressed() || matches!(self, Self::Huggingface)
    }

    /// The package a coordinate names, for a kind whose listing coordinates
    /// compose more than the package name (RFC 0051 §17).
    ///
    /// SDKMAN keys a listing by `candidate/platform` (and the relayed query),
    /// rustup a channel manifest by `rust/<channel>`, galaxy a version document
    /// by `namespace.name@version`. None of those characters can occur in the
    /// kind's package names, so the prefix before them is the package. Every
    /// other kind's name is the package as it stands.
    pub fn package_of_coordinate<'a>(&self, name: &'a str) -> &'a str {
        let cut = match self {
            Self::Sdkman | Self::Rustup => name.find(['/', '?']),
            Self::Galaxy => name.find('@'),
            _ => None,
        };
        cut.map_or(name, |i| &name[..i])
    }

    /// Whether a request on this kind names a package, so that a
    /// `package_allowlist` can judge it (RFC 0051 §4.3).
    ///
    /// `false` where the coordinate is a constant or a content address
    /// instead: the path-addressed kinds build `PackageId::new(registry,
    /// "repo", "_")`, nix addresses store hashes, godist serves only `go` and
    /// mise-java only `java`. Config validation refuses the rule there.
    /// Exhaustive with no wildcard arm, so a new kind has to answer.
    pub fn has_package_names(&self) -> bool {
        match self {
            Self::Deb
            | Self::Rpm
            | Self::Pacman
            | Self::Apk
            | Self::Jetbrains
            | Self::Generic
            | Self::Nix
            | Self::Godist
            | Self::MiseJava => false,
            Self::Github
            | Self::Forgejo
            | Self::Gitlab
            | Self::Cargo
            | Self::Npm
            | Self::Openvsx
            | Self::Goproxy
            | Self::Pypi
            | Self::Conda
            | Self::Composer
            | Self::VscodeMarketplace
            | Self::Maven
            | Self::Terraform
            | Self::Rubygems
            | Self::Nuget
            | Self::JetbrainsMarketplace
            | Self::Nodedist
            | Self::Sdkman
            | Self::Rustup
            | Self::Galaxy
            | Self::Devfile
            | Self::Helm
            | Self::MiseVersions
            | Self::Caffeine
            // `org/repo`, `datasets/org/repo` (RFC 0058 §4.2).
            | Self::Huggingface => true,
        }
    }

    /// Whether this kind is addressed purely by upstream file path, with the
    /// whole path carried in `PackageId::artifact` and no per-package metadata
    /// API — the kinds served by `PathProxyRegistryClient`. These are the kinds
    /// for which `path_allow` and `cache.warm_paths` are meaningful.
    pub fn is_path_addressed(&self) -> bool {
        matches!(
            self,
            Self::Deb | Self::Rpm | Self::Pacman | Self::Apk | Self::Jetbrains | Self::Generic
        )
    }

    /// The version-listing documents this kind serves, and whether blocked
    /// versions are hidden from each.
    ///
    /// The single source of truth for "which registries filter their listings".
    /// The coverage table in `docs/guide/admin-policies.md` is *generated* from
    /// this rather than maintained beside it, because the previous arrangement —
    /// a warning box in the admin guide naming npm as the only filtered
    /// ecosystem — was a fact about the code that nothing kept true.
    ///
    /// Exhaustive with no wildcard arm, so adding a registry kind does not
    /// compile until it answers the question, in the same way
    /// `server/src/builders.rs`'s match already forces a decision about client
    /// construction. An empty slice is a legitimate answer and means the
    /// protocol has no version listing at all.
    ///
    /// `blocking::strip` is checked against this in
    /// `every_advertised_filter_is_reachable_from_dispatch`: a document
    /// advertised here as filtered must reach a real filter.
    pub fn listing_filter(&self) -> &'static [ListingDocument] {
        // Named consts rather than inline slice literals: a `&[...]` holding
        // const-fn calls is not promoted to `'static`, so each arm needs a
        // const item to borrow from.
        const NPM: &[ListingDocument] = &[ListingDocument::filtered("packument", &["versions"])];
        const NUGET: &[ListingDocument] = &[
            ListingDocument::filtered("flat index", &["versions"]),
            ListingDocument::qualified(
                "registration pages",
                "inline pages only; paged registrations pass through, and are logged",
                &["registration"],
            ),
        ];
        const MAVEN: &[ListingDocument] = &[ListingDocument::filtered(
            "`maven-metadata.xml`",
            &["versions"],
        )];
        const PYPI: &[ListingDocument] = &[ListingDocument::filtered(
            "simple index (HTML and PEP 691 JSON)",
            &["versions", "simple-json"],
        )];
        const CARGO: &[ListingDocument] = &[ListingDocument::qualified(
            "sparse index",
            "blocked versions are marked `yanked` rather than removed, which is cargo's own \
             mechanism for \"exists, do not select\" and keeps lockfile diagnostics honest",
            &["versions"],
        )];
        const GOPROXY: &[ListingDocument] = &[ListingDocument::filtered(
            "`@v/list` and `@latest`",
            &["versions", "latest"],
        )];
        const RUBYGEMS: &[ListingDocument] = &[
            // `/versions` is whole-registry and filters through `dispatch_multi`,
            // so it carries the same up-to-30-second snapshot lag conda does.
            ListingDocument::qualified(
                "compact index (`/versions`, `/info/{gem}`)",
                "`/versions` describes the whole registry, so a new block reaches it within \
                 the blocked-set snapshot's 30-second TTL rather than instantly; `/info` is \
                 per-gem and immediate",
                &["compact-versions", "compact-info"],
            ),
            ListingDocument::filtered("versions and gem JSON APIs", &["versions", "gem"]),
            ListingDocument::unsupported(
                "`specs.4.8.gz`, `quick/Marshal.4.8`",
                "hiding a version from a Ruby Marshal index would need a Marshal encoder in \
                 Rust, and nothing reads it: Bundler resolves from the compact index above, \
                 and the JSON APIs answer every other client released this decade",
            ),
        ];
        const COMPOSER: &[ListingDocument] = &[ListingDocument::filtered(
            "p2 metadata",
            &["versions", "p2-dev"],
        )];
        const TERRAFORM: &[ListingDocument] = &[ListingDocument::filtered(
            "module and provider versions",
            &["versions"],
        )];
        // Filtered through `dispatch_multi` (a whole-channel blocked set), so
        // the documents are listed for the admin table but `strip` never sees
        // them — the exemption is `FILTERED_ELSEWHERE`.
        const CONDA: &[ListingDocument] = &[
            ListingDocument::filtered(
                "`repodata.json`, `current_repodata.json` (and their `.zst`/`.bz2` encodings)",
                &["versions", "current-repodata"],
            ),
            ListingDocument::qualified(
                "`channeldata.json`",
                "a blocked newest release drops the package from the channel summary rather \
                 than moving it to an older one: channeldata names one version and carries no \
                 list to pick a replacement from, so `conda search` stops showing it while \
                 `conda install` still resolves it from `repodata.json`",
                &["channeldata"],
            ),
        ];
        // Filtered at a handler chokepoint, not through `strip` — three
        // rendered documents from one intermediate version list.
        const JETBRAINS_MARKETPLACE: &[ListingDocument] = &[ListingDocument::filtered(
            "`updatePlugins.xml`, `/plugins/list` and the plugin-updates API",
            &[],
        )];
        const FORGE: &[ListingDocument] =
            &[ListingDocument::filtered("release listings", &["versions"])];
        const SIGNED: &[ListingDocument] = &[ListingDocument::unsupported(
            "signed repository indexes",
            "editing one invalidates its signature and the client rejects the whole \
             repository, which is a worse failure than the one filtering fixes",
        )];
        // Filtered on the entries in `vsx/source.rs`: the gallery response is
        // selected by a POST body rather than a URL, so `strip`'s
        // `(kind, document, package)` signature cannot address it, and the same
        // entries render into two protocols (RFC 0006 §13.1-bis).
        const EXTENSION_GALLERY: &[ListingDocument] = &[ListingDocument::filtered(
            "extension gallery (`extensionquery`) and the OpenVSX API",
            &[],
        )];
        // Two encodings of one document. nvm resolves *every* install through
        // `index.tab`; fnm and mise read `index.json`. Filtering one and not
        // the other would leave a second, unfiltered answer to the same
        // question (RFC 0010 §4.4). `SHASUMS256.txt` is deliberately not a
        // listing: it is signed by a sibling `.asc`/`.sig` and never rewritten.
        // Go's release document, every release and every file's `sha256`.
        // The `.sha256` beside each archive is an artifact, not a listing.
        const GODIST: &[ListingDocument] = &[ListingDocument::filtered(
            "the release document (`index.json`)",
            &["versions"],
        )];
        // One metadata document per release type, OS and architecture; the
        // archives are artifacts.
        const MISE_JAVA: &[ListingDocument] = &[ListingDocument::filtered(
            "`jvm/{type}/{os}/{arch}.json`",
            &["versions"],
        )];
        const NODEDIST: &[ListingDocument] = &[
            ListingDocument::filtered("`index.tab`", &["versions"]),
            ListingDocument::filtered("`index.json`", &["index-json"]),
        ];
        // Three text documents (RFC 0010 §4.4). `versions/all` and
        // `candidates/default` are what `sdk install` resolves through; the
        // rendered `versions/list` is what `sdk list` prints, filtered in both
        // of its fixed-width layouts so the console never advertises a JDK the
        // install then refuses (decision 5). The chokepoint itself,
        // `candidates/validate`, is not a listing: it answers `invalid` for a
        // blocked version in the handler.
        const SDKMAN: &[ListingDocument] = &[
            ListingDocument::filtered("`versions/all`", &["versions"]),
            ListingDocument::filtered("`candidates/default`", &["sdkman-default"]),
            ListingDocument::filtered(
                "the rendered `versions/list` table (`sdk list`)",
                &["versions-list"],
            ),
        ];

        // Two rows, and the second one is why the slice is empty: a channel
        // manifest describes *one* release, so the question is not "which
        // versions does this document list" but "is this document's own
        // release blocked" — a `404` for an exact name, a repaired manifest
        // for an alias — and `deny_components` is configuration the strip
        // dispatch does not carry. Both are decided at the handler, which is
        // also where `.sha256` is computed from the rendered body and where
        // `channel-rust-stable-date.txt` is read off it (RFC 0024 §6.2, §6.5).
        // The tool's version list, filtered by the block list and — the one
        // listing in the tree that does this — by the registry's own
        // `release_age_gate`, since this kind has no artifact for the gate to
        // fire on. The python-build-standalone index is filtered the same way
        // at its handler, which gunzips it (RFC 0043 decision 3).
        const MISE_VERSIONS: &[ListingDocument] = &[
            ListingDocument::filtered("`data/<tool>.toml`", &["versions"]),
            ListingDocument::filtered("`python-precompiled-<triple>.gz`", &[]),
        ];

        const RUSTUP: &[ListingDocument] = &[
            ListingDocument::filtered("`manifests.txt`", &["versions"]),
            ListingDocument::filtered(
                "channel manifests, their `.sha256` and `channel-rust-stable-date.txt`",
                &[],
            ),
        ];

        // Three filtered documents (RFC 0031 §4.4). The versions list is the
        // chokepoint the resolver reads; the collection document names one
        // version (`highest_version`) and is repaired from the survivors the
        // way npm's `dist-tags.latest` is; the v1 role versions document is a
        // second listing for a second namespace. The per-version document is
        // not here: it describes one version, so the question is whether *its*
        // coordinate is blocked — a `404` decided at the handler, the way
        // rustup's channel manifest is.
        const GALAXY: &[ListingDocument] = &[
            ListingDocument::filtered("collection versions", &["versions"]),
            ListingDocument::filtered("the collection document", &["collection"]),
            ListingDocument::filtered("role versions", &["role-versions"]),
        ];

        // One row, and its `documents` slice is empty for rustup's reason one
        // const up: a narinfo describes *one* store path, so the question is
        // not "which versions does this document list" but "is this document's
        // own coordinate blocked" — and the answer is the whole document
        // answering `404`, which is the substituter protocol's own "not in this
        // cache". Nothing is ever stripped from a narinfo body, so it never
        // travels through `strip`; the handler decides, and `blocking`'s
        // `FILTERED_ELSEWHERE` records that (RFC 0028 §4.4, §6.2).
        const NIX: &[ListingDocument] = &[ListingDocument::filtered("narinfo", &[])];

        // Both index shapes describe the whole registry, so they filter through
        // `dispatch_multi` against the registry-wide blocked set and carry its
        // 30-second snapshot lag, as conda's `repodata.json` does. The legacy
        // entry names one version, so a blocked one removes the stack rather
        // than moving it (RFC 0035 §11 decision 2).
        const DEVFILE: &[ListingDocument] = &[
            ListingDocument::qualified(
                "stack index (`/v2index`, with `/sample` and `/all`)",
                "the index describes the whole registry, so a new block reaches it within the \
                 blocked-set snapshot's 30-second TTL rather than instantly; a blocked default \
                 version moves `default` to the highest version left",
                &["versions"],
            ),
            ListingDocument::qualified(
                "legacy stack index (`/index`, with `/sample` and `/all`)",
                "a legacy entry names one version, the default, so blocking it removes the \
                 stack from this index rather than substituting another version",
                &["legacy-index"],
            ),
        ];

        // `index.yaml` describes the whole repository, so it filters through
        // `dispatch_multi` against the registry-wide blocked set, with the
        // snapshot's lag, as conda's `repodata.json` does. The ChartMuseum JSON
        // listings are composed from local rows that already exclude blocked
        // versions, so they never travel through `strip` (RFC 0029 §6.2).
        const HELM: &[ListingDocument] = &[
            ListingDocument::qualified(
                "`index.yaml`",
                "the index describes the whole repository, so a new block reaches it within the \
                 blocked-set snapshot's 30-second TTL; and `helm` reads its own cached copy until \
                 the next `helm repo update`, so until then the archive download is what refuses",
                &["versions"],
            ),
            ListingDocument::filtered("ChartMuseum `api/charts` listings", &[]),
        ];

        // Composed from local rows through the visibility check, so a blocked,
        // unlisted or held version is never in them and nothing travels
        // through `strip` (RFC 0055 §4.3); `FILTERED_ELSEWHERE` records that.
        const CAFFEINE: &[ListingDocument] = &[
            ListingDocument::filtered("pack versions (`-/packs/{name}`)", &[]),
            ListingDocument::filtered("search (`-/search`)", &[]),
        ];

        // A path the policy refuses (`path_allow`, `pickle`, `remote_code`) is
        // absent from every listing of a commit (RFC 0058 §4.2, §5.5); a
        // blocked commit leaves `refs`.
        const HUGGINGFACE: &[ListingDocument] = &[
            ListingDocument::filtered("`revision` (`siblings`)", &["hf-revision"]),
            ListingDocument::filtered("`tree`", &["hf-tree"]),
            ListingDocument::filtered("`paths-info`", &["hf-paths-info"]),
            ListingDocument::filtered("`refs`", &["hf-refs"]),
        ];

        match self {
            Self::Npm => NPM,
            Self::Nuget => NUGET,
            Self::Maven => MAVEN,
            Self::Pypi => PYPI,
            Self::Cargo => CARGO,
            Self::Goproxy => GOPROXY,
            Self::Rubygems => RUBYGEMS,
            Self::Composer => COMPOSER,
            Self::Terraform => TERRAFORM,
            Self::Conda => CONDA,
            Self::JetbrainsMarketplace => JETBRAINS_MARKETPLACE,
            Self::Github | Self::Gitlab | Self::Forgejo => FORGE,
            Self::Deb | Self::Rpm | Self::Pacman | Self::Apk => SIGNED,
            Self::Openvsx | Self::VscodeMarketplace => EXTENSION_GALLERY,
            Self::Nodedist => NODEDIST,
            Self::Godist => GODIST,
            Self::MiseJava => MISE_JAVA,
            Self::Sdkman => SDKMAN,
            Self::Rustup => RUSTUP,
            Self::Galaxy => GALAXY,
            Self::Nix => NIX,
            Self::Devfile => DEVFILE,
            Self::Helm => HELM,
            Self::MiseVersions => MISE_VERSIONS,
            Self::Caffeine => CAFFEINE,
            Self::Huggingface => HUGGINGFACE,
            // `generic` and `jetbrains` mirror an arbitrary file tree by path —
            // there is no listing document in the protocol at all, so there is
            // nothing to say beyond that. (JetBrains *plugins* are the separate
            // `jetbrains-marketplace` kind above, and are filtered; VS Code
            // extensions are `openvsx`/`vscode-marketplace` above.)
            Self::Generic | Self::Jetbrains => &[],
        }
    }

    /// Where this kind's README comes from, or why it has none.
    ///
    /// The single source of truth for the per-type support table in
    /// `docs/registries/`, which is *generated* from this rather than maintained
    /// beside it — the same arrangement [`Self::listing_filter`] has, and for the
    /// same reason: a published table claiming coverage the code does not deliver
    /// is a statement about the product that is not true.
    ///
    /// Exhaustive with no wildcard arm, so a new registry kind does not compile
    /// until it answers the question.
    pub fn readme_support(&self) -> ReadmeSupport {
        match self {
            // The packument carries `readme` per version and at the document
            // root; when a publisher's tooling wrote neither, the tarball still
            // has one.
            Self::Npm => ReadmeSupport::MetadataThenArchive,
            // `info.description` with `info.description_content_type` naming
            // its markup. Per version by construction, and the archive says the
            // same thing from the other side: the JSON API's `description` *is*
            // the wheel's `METADATA` body, so a version resolved through the
            // simple index rather than the JSON API still gets one.
            Self::Pypi => ReadmeSupport::MetadataThenArchive,
            // The plugin `<description>`, already HTML.
            Self::JetbrainsMarketplace => ReadmeSupport::Metadata,
            // `files.readme` and the `Content.Details` asset are URLs.
            Self::Openvsx | Self::VscodeMarketplace => ReadmeSupport::MetadataLinked,
            // The sparse index has no README field; the `.crate` does, named by
            // `Cargo.toml [package] readme`. On publish the metadata carries the
            // full text, which is why cargo has a `LocalPublish` source too.
            Self::Cargo => ReadmeSupport::Archive,
            // The `.nuspec` `<readme>` element names a file inside the `.nupkg`.
            Self::Nuget => ReadmeSupport::Archive,
            // `README*` at the module root of the `.zip`.
            Self::Goproxy => ReadmeSupport::Archive,
            // `README*` at the root of a module tarball. Providers have none,
            // which the extractor answers for by finding no file.
            Self::Terraform => ReadmeSupport::Archive,
            // `README*` at the root of the dist zip.
            Self::Composer => ReadmeSupport::Archive,
            // `info/about.json` → `description`, as plain text.
            Self::Conda => ReadmeSupport::Archive,
            // `README*` in `data.tar.gz`. There is no declared field in a
            // gemspec, so this is a filename convention rather than a protocol
            // guarantee (RFC 0007 open question 3).
            Self::Rubygems => ReadmeSupport::Archive,
            Self::Maven => ReadmeSupport::None(
                "the POM carries `<description>`, which is a sentence rather than a document; \
                 putting one where a reader expects the other makes every package look thinly \
                 documented",
            ),
            Self::Deb | Self::Rpm | Self::Pacman | Self::Jetbrains | Self::Generic => {
                ReadmeSupport::None(
                    "path-addressed: there is no package identity to hang a README on",
                )
            }
            // `apk` *has* an identity — it is the one path kind that does —
            // but the identity comes from a file name, and a file name carries
            // no prose. `.PKGINFO`'s `pkgdesc` is a sentence, which is the
            // reason Maven's `<description>` is refused one line up.
            Self::Apk => ReadmeSupport::None(
                "an `.apk` carries `pkgdesc`, one sentence in `.PKGINFO`; putting a sentence \
                 where a reader expects a document makes every package look thinly documented",
            ),
            Self::Github | Self::Gitlab | Self::Forgejo => ReadmeSupport::None(
                "the README is one of the repository files this proxy already serves by path, \
                 under `raw/{ref}/`, so a second URL for it would be a second answer to a \
                 solved question",
            ),
            Self::Nodedist => ReadmeSupport::None(
                "a Node release is a set of tarballs and a checksum file; the dist tree carries \
                 no prose",
            ),
            Self::Godist => ReadmeSupport::None(
                "a Go release is a set of archives and their checksums; the release document \
                 carries no prose",
            ),
            Self::MiseJava => ReadmeSupport::None(
                "a JVM build is an archive named by a metadata row; neither carries prose",
            ),
            Self::Sdkman => ReadmeSupport::None(
                "SDKMAN describes a distribution, not a package: no document in the protocol \
                 carries prose about a candidate",
            ),
            Self::MiseVersions => ReadmeSupport::None(
                "a version list carries no prose about a tool, and the tool's own documents are \
                 served by the registry that serves its bytes",
            ),
            Self::Rustup => ReadmeSupport::None(
                "a toolchain release is a manifest and a set of tarballs; the dist tree carries \
                 no prose",
            ),
            // `MANIFEST.json`'s `collection_info.readme` names a file inside
            // the tarball, conventionally `README.md`. The listing documents
            // carry no prose, so a version this instance holds no bytes for has
            // none — the honest limit every `Archive` kind has (RFC 0031 §6.1).
            Self::Galaxy => ReadmeSupport::Archive,
            Self::Devfile => ReadmeSupport::None(
                "a devfile has no readme; its description is a field of the stack index",
            ),
            // `README.md` at the chart root — the file `helm show readme` prints.
            // The index carries a one-line `description`, not prose.
            Self::Helm => ReadmeSupport::Archive,
            // `README.md` at the pack root, as caffeine shows it (RFC 0055 §6.1).
            Self::Caffeine => ReadmeSupport::Archive,
            // The model card is the repository's own `README.md` at the commit,
            // a file fetched through the kind's `resolve` route (RFC 0058 §6.1).
            Self::Huggingface => ReadmeSupport::MetadataLinked,
            Self::Nix => ReadmeSupport::None(
                "a store path is a NAR and its narinfo; the protocol carries no prose, and the \
                 NAR is a filesystem image rather than a package with a manifest",
            ),
        }
    }

    /// How this kind answers the console's discovery read.
    ///
    /// The other half of the per-type support table, and generated into it for
    /// the same reason [`Self::readme_support`] is. Exhaustive with no wildcard
    /// arm, so a new registry kind does not compile until it answers.
    pub fn upstream_detail(&self) -> UpstreamDetailSupport {
        match self {
            // The packument: versions, `time`, `dist-tags`, and the README.
            // One cached fetch answers both halves of what the page is missing.
            Self::Npm => UpstreamDetailSupport::Document("versions"),
            // The PEP 691 JSON simple page, not the HTML one: same document,
            // and a parser rather than an HTML scrape.
            Self::Pypi => UpstreamDetailSupport::Document("simple-json"),
            // The sparse index, one JSON object per line, carrying `yanked`.
            Self::Cargo => UpstreamDetailSupport::Document("versions"),
            // The flat index — the document that resolves a version.
            Self::Nuget => UpstreamDetailSupport::Document("versions"),
            // `@v/list`, one version per line.
            Self::Goproxy => UpstreamDetailSupport::Document("versions"),
            // `maven-metadata.xml`.
            Self::Maven => UpstreamDetailSupport::Document("versions"),
            // p2 metadata.
            Self::Composer => UpstreamDetailSupport::Document("versions"),
            // The versions API.
            Self::Rubygems => UpstreamDetailSupport::Document("versions"),
            // Module and provider versions. The explore name carries the
            // `modules/`/`providers/` prefix the protocol addresses by.
            Self::Terraform => UpstreamDetailSupport::Document("versions"),
            // `repodata.json` describes a whole channel, not a package: reading
            // one package's versions out of it would fetch and parse every
            // package's on every page view. `list_versions` asks the same
            // question at the size of the answer.
            Self::Conda => UpstreamDetailSupport::ListVersions,
            // The extension galleries answer by query rather than by document —
            // `allVersions` and `extensionquery` — which is what
            // `list_versions` already wraps.
            Self::Openvsx | Self::VscodeMarketplace | Self::JetbrainsMarketplace => {
                UpstreamDetailSupport::ListVersions
            }
            Self::Github | Self::Gitlab | Self::Forgejo => UpstreamDetailSupport::None(
                "a release listing is this instance's own view of a repository it proxies by \
                 path, and the console's package page is not where a repository is browsed",
            ),
            Self::Deb | Self::Rpm | Self::Pacman | Self::Jetbrains | Self::Generic => {
                UpstreamDetailSupport::None(
                    "path-addressed: there is no package identity to ask about",
                )
            }
            // The per-package build date *does* reach the age gate, through
            // `resolve_metadata` reading the cached `APKINDEX`'s `t:` field —
            // but that is a metadata lookup, not a document the console can
            // render, and there is no per-package endpoint to point one at
            // (RFC 0026 §6.1, §6.2).
            Self::Apk => UpstreamDetailSupport::None(
                "the index is the only document in the protocol, and it describes a whole \
                 repository rather than one package",
            ),
            // `index.tab`: one row per release, with its date and LTS codename.
            Self::Nodedist => UpstreamDetailSupport::Document("versions"),
            // `go.dev`'s release document: every release, no dates.
            Self::Godist => UpstreamDetailSupport::Document("versions"),
            // The metadata document of the default platform: every row, dated.
            Self::MiseJava => UpstreamDetailSupport::Document("versions"),
            // `versions/all` for the candidate on the default platform — the
            // identifiers and nothing else; SDKMAN publishes no dates.
            Self::Sdkman => UpstreamDetailSupport::Document("versions"),
            // `manifests.txt`: every manifest the release tooling ever
            // published, one path per line, with the release date in the
            // dated ones and the version in the rest (RFC 0024 §6.1).
            Self::Rustup => UpstreamDetailSupport::Document("versions"),
            // The collection's own versions list: every entry carries
            // `created_at`, `version` and `requires_ansible` (RFC 0031 §6.1).
            Self::Galaxy => UpstreamDetailSupport::Document("versions"),
            // A binary cache has no index: it answers a store path or it does
            // not, and the path has to be computed by an evaluation this
            // instance cannot perform. So explore shows what this instance has
            // served or holds, and never a remote list (RFC 0028 §6.1).
            // The v2 index entry of the stack: every version with its
            // description, schemaVersion and tags (RFC 0035 §6.1).
            Self::Devfile => UpstreamDetailSupport::Document("versions"),
            // The chart's entries of `index.yaml`, each with `created`,
            // `appVersion`, `description` and `deprecated` (RFC 0029 §6.1).
            Self::Helm => UpstreamDetailSupport::Document("versions"),
            // `data/<tool>.toml`: every version with its `created_at`
            // (RFC 0043 §6.1).
            Self::MiseVersions => UpstreamDetailSupport::Document("versions"),
            Self::Caffeine => UpstreamDetailSupport::None(
                "a caffeine registry is local only: there is no upstream to ask",
            ),
            // The repository's refs, each resolved to its commit, through the
            // client's `list_versions`: a README is linked per commit, so the
            // `MetadataLinked` promise needs a way to name the commits (RFC 0058).
            Self::Huggingface => UpstreamDetailSupport::ListVersions,
            Self::Nix => UpstreamDetailSupport::None(
                "a binary cache has no index: it answers one store path at a time, and the path \
                 is computed by the client rather than listed by the cache",
            ),
        }
    }

    /// The lifecycle verbs this kind's owner may run through the generic
    /// lifecycle endpoint (RFC 0040 §6.4, decision 34): exactly what the
    /// kind's native owner route grants, plus the undo of each. `delete` and
    /// `pin` are never here — they stay `releases:delete` / instance-tier for
    /// everyone. Exhaustive, so a new kind does not inherit verbs by default.
    pub fn owner_verbs(&self) -> &'static [LifecycleVerb] {
        use LifecycleVerb::{Unyank, Yank};
        match self {
            // The native routes that call `LocalRegistryService::yank/unyank`
            // under the ownership check: cargo, composer, rubygems, terraform,
            // and NuGet's unlist, which is a yank.
            Self::Cargo | Self::Composer | Self::Rubygems | Self::Terraform | Self::Nuget => {
                &[Yank, Unyank]
            }
            Self::Github
            | Self::Forgejo
            | Self::Gitlab
            | Self::Npm
            | Self::Openvsx
            | Self::Goproxy
            | Self::Pypi
            | Self::Conda
            | Self::VscodeMarketplace
            | Self::Maven
            | Self::Deb
            | Self::Rpm
            | Self::Pacman
            | Self::Apk
            | Self::Jetbrains
            | Self::JetbrainsMarketplace
            | Self::Generic
            | Self::Nodedist
            | Self::Godist
            | Self::MiseJava
            | Self::Sdkman
            | Self::Rustup
            | Self::Galaxy
            | Self::Nix
            | Self::Devfile
            | Self::Helm
            | Self::MiseVersions
            | Self::Huggingface
            // No native owner route: yank and the rest are the admin routes
            // (RFC 0055 §4.2).
            | Self::Caffeine => &[],
        }
    }

    /// Whether "fetch this version" has a single meaning for this kind
    /// (RFC 0007-bis §4.4).
    ///
    /// The button on an upstream-only row runs the ordinary download path for
    /// one coordinate. That needs the coordinate to *name* one thing: Maven's
    /// artifact is a set of files, and a Terraform provider needs an OS and an
    /// architecture, so for those the console renders the reason rather than a
    /// disabled button with no explanation.
    ///
    /// Exhaustive with no wildcard arm, for the same reason
    /// [`Self::readme_support`] and [`Self::upstream_detail`] are: a new kind
    /// does not compile until somebody decides.
    pub fn fetchable_by_version(&self) -> FetchSupport {
        match self {
            // Every one of these addresses its artifact with a sub-coordinate on
            // the *download* path, and the coordinate alone is not the key.
            // This table used to say `ByVersion` with no sub-coordinate for all
            // of them, which made the button write `artifact:{reg}/lodash/4.17.21`
            // while `npm install` reads `artifact:{reg}/lodash/4.17.21/tarball`:
            // the fetch reported success, filled a slot nothing reads, and the
            // next real install still went upstream. The same mismatch made the
            // `409 already-held` check unable to match a genuinely cached
            // version. Exactly the bug [`Self::warm_artifact`] documents for
            // vsix, one table over.
            //
            // Worse than a dead key for two of them: with no sub-coordinate the
            // goproxy client serves `@v/{version}.info` (a JSON stamp, not the
            // module) and the RubyGems client serves `api/v1/gems/{name}.json`
            // (the metadata document, not the gem), so the button downloaded the
            // wrong thing and cached it under the name of the right one.
            Self::Npm => FetchSupport::ByVersion(FetchArtifact::Fixed("tarball")),
            // A collection version is exactly one file (RFC 0031 §4.3), which
            // is also what makes the kind scannable with no new machinery.
            Self::Galaxy => FetchSupport::ByVersion(FetchArtifact::Fixed("tarball")),
            Self::Cargo => FetchSupport::ByVersion(FetchArtifact::Fixed("dl")),
            Self::Composer => FetchSupport::ByVersion(FetchArtifact::Fixed("dist")),
            Self::Rubygems => FetchSupport::ByVersion(FetchArtifact::Fixed("gem")),
            // `.zip` — the module source. `.mod` is the other half of what `go
            // mod download` reads, but it is a few hundred bytes next to the
            // archive, and "fetch this version" means the bytes.
            Self::Goproxy => FetchSupport::ByVersion(FetchArtifact::Fixed("zip")),
            // Addressed by filename, but the filename is derivable — see
            // [`FetchArtifact::NugetFlat`].
            Self::Nuget => FetchSupport::ByVersion(FetchArtifact::NugetFlat),
            // The extension and plugin galleries address their artifact with a
            // sub-coordinate too; these two are the ones that always said so.
            Self::Openvsx | Self::VscodeMarketplace => {
                FetchSupport::ByVersion(FetchArtifact::Fixed("vsix"))
            }
            Self::JetbrainsMarketplace => FetchSupport::ByVersion(FetchArtifact::Fixed("plugin")),
            // A PyPI version is a set of distribution files — an sdist and one
            // wheel per interpreter/platform tag — and the proxy addresses each
            // by its full filename, which is not derivable from the coordinate
            // (the tags are not in it). The same reasoning as Maven below, and
            // the same answer. Said plainly rather than left as a button that
            // could not work: with no filename the PyPI client looks for a file
            // named `""` in the version's `urls` and returns `NotFound`, so this
            // row's button was a `404` generator.
            Self::Pypi => FetchSupport::None(
                "a PyPI version is a set of distribution files — an sdist and one wheel per \
                 interpreter and platform — each addressed by its own filename, so \"fetch this \
                 version\" has no single meaning",
            ),
            // Conda is refused for a second, sharper reason: this proxy carries
            // the *platform* in `PackageId::version` (see the conda client's
            // `resolve_metadata`), and the artifact filename additionally
            // carries the build string. A fetch of `numpy 1.24.0` would issue
            // `GET {base}/1.24.0/repodata.json` — a path that cannot exist.
            Self::Conda => FetchSupport::None(
                "a conda artifact is addressed by channel platform and build string as well as \
                 version, so \"fetch this version\" has no single meaning",
            ),
            Self::Maven => FetchSupport::None(
                "a Maven version is a set of files — a jar, a pom, sources, javadoc — so \
                 \"fetch this version\" has no single meaning",
            ),
            Self::Terraform => FetchSupport::None(
                "a Terraform provider binary is addressed by OS and architecture as well as \
                 version, and a module is fetched by the client from a URL this instance \
                 rewrites rather than as one artifact",
            ),
            Self::Deb | Self::Rpm | Self::Pacman | Self::Jetbrains | Self::Generic => {
                FetchSupport::None("path-addressed: there is no version to fetch by")
            }
            Self::Apk => FetchSupport::None(
                "a version needs a branch, a repo and an architecture as well, so \
                 \"fetch this version\" has no single meaning",
            ),
            Self::Github | Self::Gitlab | Self::Forgejo => FetchSupport::None(
                "a release asset is addressed by its filename, which the page does not know",
            ),
            // Maven's reasoning, one tree over: the file name is not a
            // constant, so warming cannot name it either (RFC 0010 §6.1).
            Self::MiseVersions => FetchSupport::None(
                "this kind lists versions; the bytes come from the backend's own registry",
            ),
            Self::Godist => FetchSupport::None(
                "a Go release is one archive per platform plus a checksum each, so \
                 \"fetch this version\" has no single meaning",
            ),
            Self::MiseJava => FetchSupport::None(
                "a JVM build is one archive per platform, addressed by its vendor URL, so \
                 \"fetch this version\" has no single meaning",
            ),
            Self::Nodedist => FetchSupport::None(
                "a Node release is a set of files — one per platform, plus headers, source and \
                 checksums — so \"fetch this version\" has no single meaning",
            ),
            // Terraform's reasoning: the artifact needs a platform as well as
            // a version, and the platform is not a constant (RFC 0010 §6.1).
            Self::Sdkman => FetchSupport::None(
                "an SDKMAN artifact is addressed by platform as well as version — one archive \
                 per platform — so \"fetch this version\" has no single meaning",
            ),
            // Maven's reasoning, one ecosystem over, with a second axis: the
            // profile. Warming names the files anyway, because it reads them
            // out of the release's own manifest (RFC 0024 §6.9).
            Self::Rustup => FetchSupport::None(
                "a Rust release is a manifest plus one tarball per component per target, so \
                 \"fetch this version\" needs a target and a profile",
            ),
            // The artifact is the *store hash*, and one version holds as many
            // of them as it has been built times — each a different NAR of the
            // same software. Neither the console nor warming can name one, so
            // both say why instead of writing to a slot nothing reads; an
            // operator who does know the path uses `cache.warm_paths`
            // (RFC 0028 §6.1).
            // One devfile per version, the OCI layer titled `devfile.yaml` —
            // the file every client reads first, and the one Che links to.
            Self::Devfile => FetchSupport::ByVersion(FetchArtifact::Fixed("layer/devfile.yaml")),
            // One archive per version, `charts/{name}-{version}.tgz`.
            Self::Helm => FetchSupport::ByVersion(FetchArtifact::Fixed("chart")),
            Self::Caffeine => FetchSupport::None(
                "a caffeine registry is local only: there is no upstream to fetch a version from",
            ),
            // A commit is the version and a file path in it the artifact; the
            // path is not a constant, so a version names no single file.
            Self::Huggingface => FetchSupport::None(
                "a commit is a tree of files, each addressed by its own path, so \
                 \"fetch this version\" has no single meaning",
            ),
            Self::Nix => FetchSupport::None(
                "a version is one or more store paths, each a separate build with its own \
                 32-character hash, and the hash is not derivable from the version",
            ),
        }
    }

    /// The `PackageId::artifact` sub-coordinate this kind's primary downloadable
    /// artifact is cached under, when it uses one.
    ///
    /// Proxy cache keys are `artifact:` + [`crate::entities::PackageId::cache_key`], i.e.
    /// `artifact:{registry}/{name}/{version}[/{artifact}]`. Warming reads this
    /// so a pre-fetched artifact lands in the exact slot the proxy read path
    /// looks in, instead of a slot nothing ever reads.
    ///
    /// **Derived from [`Self::fetchable_by_version`], not restated.** Warming
    /// and the console's fetch button ask the same question — *where does this
    /// kind's one downloadable artifact live?* — and answering it twice is how
    /// this went wrong before: the fetch table said "by version, no
    /// sub-coordinate" for eight kinds whose download path uses one. A kind
    /// that cannot name a single artifact for a version (PyPI, conda, Maven,
    /// Terraform, the path-addressed kinds) answers `None` here, because
    /// warming cannot name the file either.
    pub fn warm_artifact(&self) -> Option<FetchArtifact> {
        match self.fetchable_by_version() {
            FetchSupport::ByVersion(artifact) => Some(artifact),
            FetchSupport::None(_) => None,
        }
    }

    /// Every verb a package manager needs to resolve **and** download from a
    /// registry of this kind — what `GET /api/v1/registries` calls
    /// `installable` (RFC 0038 §4.4).
    ///
    /// Read off the handlers, not the RFC, because the handlers are what
    /// refuse:
    ///
    /// - `releases:list` for every kind with a version listing: any document
    ///   naming many versions goes through
    ///   `ProxyService::authorize_listing_audited` / `LocalRegistryService`'s
    ///   listing funnel, which ask for it whatever the handler's own action is.
    ///   The path-addressed kinds ([`Self::is_path_addressed`]) have none: every
    ///   file, an `APKINDEX` or a `Packages` included, is fetched by path under
    ///   `releases:read` alone, so asking them for `releases:list` would answer
    ///   `false` to a caller every download serves.
    /// - `source:read` where the artifact is the package's source archive:
    ///   npm's `tarball`, cargo's `download`, goproxy's `.zip`, and the two VSX
    ///   kinds' `.vsix` (whose metadata routes ask for `source:read` too, and
    ///   never `releases:read`).
    /// - `releases:read` everywhere else, for metadata and the artifact alike.
    ///   The forges' `tarball`/`zipball`/`archive` routes want `source:read`,
    ///   but a forge *install* (mise's `github:`/`gitlab:` backends) downloads
    ///   release assets, which are `releases:read`.
    pub fn install_actions(&self) -> &'static [Action] {
        use Action::{ReleasesList, ReleasesRead, SourceRead};
        match self {
            Self::Npm | Self::Cargo | Self::Goproxy => &[ReleasesList, ReleasesRead, SourceRead],
            Self::Openvsx | Self::VscodeMarketplace => &[ReleasesList, SourceRead],
            // The listing, and `python-precompiled`'s index read as bytes
            // (RFC 0043 §6.1).
            Self::MiseVersions => &[ReleasesList, ReleasesRead],
            Self::Github
            | Self::Forgejo
            | Self::Gitlab
            | Self::Pypi
            | Self::Conda
            | Self::Composer
            | Self::Maven
            | Self::Terraform
            | Self::Rubygems
            | Self::Nuget
            | Self::JetbrainsMarketplace
            | Self::Nodedist
            | Self::Godist
            | Self::MiseJava
            | Self::Sdkman
            | Self::Rustup
            | Self::Galaxy
            | Self::Nix
            | Self::Devfile
            | Self::Helm
            // `-/packs/…` is `releases:list`, the archive `releases:read`.
            | Self::Caffeine
            // The API documents are `releases:list`, `resolve` `releases:read`
            // (RFC 0058 §4.1).
            | Self::Huggingface => &[ReleasesList, ReleasesRead],
            Self::Deb | Self::Rpm | Self::Pacman | Self::Apk | Self::Jetbrains | Self::Generic => {
                &[ReleasesRead]
            }
        }
    }

    /// The artifact sub-coordinates one version of this kind has, one per
    /// platform — for the two kinds whose "one artifact per version" is
    /// really one per platform (RFC 0010 §6.9).
    ///
    /// `sdkman` and `nodedist` answer [`Self::fetchable_by_version`] with
    /// `None` because the platform is not a constant, so the console's fetch
    /// button cannot name the file. Warming can, once it is *told* the
    /// platforms: `[registries.cache] warm_platforms`, defaulting to the
    /// platform this server runs on ([`Self::host_platform`]). Guessing all
    /// eight SDKMAN platforms would fetch 1.6 GB of JDK to satisfy a one-line
    /// `.sdkmanrc`.
    ///
    /// `None` for every other kind, which keeps [`Self::warm_artifact`] the
    /// single answer for them.
    pub fn platform_artifacts(
        &self,
        name: &str,
        version: &str,
        platforms: &[String],
    ) -> Option<Vec<String>> {
        let host;
        let platforms: &[String] = if platforms.is_empty() {
            host = [self.host_platform()?.to_owned()];
            &host
        } else {
            platforms
        };
        match self {
            // The platform *is* the artifact: `{c}/{v}/{platform}`.
            Self::Sdkman => Some(platforms.to_vec()),
            // The tree's own file names: `node-v22.11.0-linux-x64.tar.xz`,
            // `.zip` on Windows, `iojs-…` on an io.js tree.
            Self::Nodedist => Some(
                platforms
                    .iter()
                    .map(|p| {
                        let ext = if p.starts_with("win") {
                            "zip"
                        } else {
                            "tar.xz"
                        };
                        format!("{name}-{version}-{p}.{ext}")
                    })
                    .collect(),
            ),
            _ => None,
        }
    }

    /// The platform this server runs on, spelled the way this kind spells
    /// platforms — the default for `warm_platforms`.
    ///
    /// `None` for the kinds that have no platform axis.
    pub fn host_platform(&self) -> Option<&'static str> {
        use std::env::consts::{ARCH, OS};
        match self {
            Self::Sdkman => Some(match (OS, ARCH) {
                ("linux", "x86_64") => "linuxx64",
                ("linux", "x86") => "linuxx32",
                ("linux", "aarch64") => "linuxarm64",
                ("linux", "arm") => "linuxarm32hf",
                ("macos", "x86_64") => "darwinx64",
                ("macos", "aarch64") => "darwinarm64",
                ("windows", "x86_64") => "windowsx64",
                _ => "exotic",
            }),
            Self::Nodedist => Some(match (OS, ARCH) {
                ("linux", "x86_64") => "linux-x64",
                ("linux", "aarch64") => "linux-arm64",
                ("linux", "arm") => "linux-armv7l",
                ("macos", "x86_64") => "darwin-x64",
                ("macos", "aarch64") => "darwin-arm64",
                ("windows", "x86_64") => "win-x64",
                ("windows", "aarch64") => "win-arm64",
                _ => "linux-x64",
            }),
            _ => None,
        }
    }

    /// The exact `PackageId` a "fetch this version" runs — the same one the
    /// package manager's own download builds, sub-coordinate and normalisation
    /// included.
    ///
    /// `None` when this kind cannot name one artifact for a version; the caller
    /// shows [`FetchSupport::reason`] instead.
    pub fn fetch_coordinate(
        &self,
        registry: &str,
        name: &str,
        version: &str,
    ) -> Option<crate::entities::PackageId> {
        self.warm_artifact()
            .map(|artifact| artifact.coordinate(registry, name, version))
    }

    /// The spelling this instance stores and reads `name` under.
    ///
    /// Four kinds answer to more than one spelling of the same package and
    /// their read paths pick one: Hugging Face lower-cases the repository id,
    /// NuGet lower-cases the id (the flat and
    /// registration handlers, the client, and [`FetchArtifact::NugetFlat`] all
    /// do), PyPI applies PEP 503, and a Go module path reaches the proxy from
    /// the `go` client with every upper-case letter escaped as `!` followed by
    /// its lower-case form. Every other kind is stored as it was given.
    ///
    /// An upstream *search* answers in the display spelling instead — NuGet's
    /// returns `Newtonsoft.Json`, pkg.go.dev's returns
    /// `github.com/BurntSushi/toml` — so anything comparing a search hit
    /// against what the instance holds has to bring both sides here first, or
    /// it reports a held package as missing and offers to fetch it again
    /// (RFC 0007-bis §14.11).
    ///
    /// Idempotent on every arm: a canonical name is its own canonical form,
    /// which is what lets a caller apply this to a stored name whose
    /// provenance it does not know.
    pub fn canonical_package_name<'a>(&self, name: &'a str) -> std::borrow::Cow<'a, str> {
        let canonical = match self {
            Self::Nuget => name.to_lowercase(),
            // The Hub resolves a repository id whatever its case (RFC 0058 §16).
            Self::Huggingface => name.to_ascii_lowercase(),
            Self::Pypi => pep503_name(name),
            Self::Goproxy => go_module_escape(name),
            _ => return std::borrow::Cow::Borrowed(name),
        };
        if canonical == name {
            std::borrow::Cow::Borrowed(name)
        } else {
            std::borrow::Cow::Owned(canonical)
        }
    }
}

/// PEP 503 name normalisation: lower-case, and runs of `-`, `_` and `.`
/// collapsed to a single `-`.
///
/// The definition the PyPI adapter's `normalize_name` delegates to, so the
/// simple-index read path and anything comparing against what it stored cannot
/// drift apart.
fn pep503_name(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut prev_dash = false;
    for ch in lower.chars() {
        if ch == '-' || ch == '_' || ch == '.' {
            if !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(ch);
            prev_dash = false;
        }
    }
    out
}

/// The GOPROXY protocol's case encoding: an upper-case letter travels as `!`
/// followed by its lower-case form, because the protocol's paths land on
/// case-insensitive filesystems.
///
/// Idempotent because an already-encoded path has no upper-case letter left to
/// encode.
fn go_module_escape(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_uppercase() {
            out.push('!');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Whether a version can be fetched by coordinate alone
/// ([`RegistryKind::fetchable_by_version`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchSupport {
    /// The coordinate names one artifact, and this is where the download path
    /// caches it.
    ///
    /// There is no payload-less variant on purpose. Every kind that answers
    /// this way addresses its artifact with a sub-coordinate — the bare
    /// `{registry}/{name}/{version}` key is not a slot any read path looks in —
    /// and a variant that let a kind stay silent about which one is what made
    /// the button write dead keys for eight kinds.
    ByVersion(FetchArtifact),
    /// It does not, and this is why. Quoted verbatim by the endpoint and by the
    /// console, so the published support table, the refusal and the button's
    /// tooltip cannot disagree.
    None(&'static str),
}

impl FetchSupport {
    pub fn is_supported(&self) -> bool {
        !matches!(self, Self::None(_))
    }

    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::None(reason) => Some(reason),
            Self::ByVersion(_) => None,
        }
    }
}

/// How a kind addresses the one artifact a version resolves to.
///
/// Turned into a `PackageId` by [`Self::coordinate`], which is the only place
/// that answer is built: the console's fetch and the warmer both go through it,
/// so neither can write a key the proxy read path does not read back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchArtifact {
    /// A fixed sub-coordinate, the same for every package of this kind —
    /// npm's `tarball`, cargo's `dl`, RubyGems' `gem`, Composer's `dist`,
    /// goproxy's `zip`, `vsix`, `plugin`.
    Fixed(&'static str),
    /// NuGet's flat container addresses the package by filename:
    /// `{LOWER_ID}/{LOWER_VERSION}/{LOWER_ID}.{LOWER_VERSION}.nupkg` (NuGet V3
    /// "package content" resource). Derivable from the coordinate, unlike
    /// PyPI's wheel tags and conda's build strings — which is why NuGet keeps
    /// its button and those two do not.
    ///
    /// The lower-casing is not cosmetic: `nuget restore` requests the
    /// lower-cased URL, so the flat-index handler keys the artifact under the
    /// lower-cased id and version. A fetch that kept `Newtonsoft.Json` as typed
    /// in the console would write a neighbouring key no restore ever reads.
    NugetFlat,
}

impl FetchArtifact {
    /// The `PackageId` — including any normalisation the read path applies —
    /// this artifact is fetched and cached as.
    pub fn coordinate(
        &self,
        registry: &str,
        name: &str,
        version: &str,
    ) -> crate::entities::PackageId {
        use crate::entities::PackageId;
        match self {
            Self::Fixed(artifact) => {
                PackageId::new(registry, name, version).with_artifact(*artifact)
            }
            Self::NugetFlat => {
                let id = name.to_lowercase();
                let version = version.to_lowercase();
                let filename = format!("{id}.{version}.nupkg");
                PackageId::new(registry, id, version).with_artifact(filename)
            }
        }
    }
}

impl std::str::FromStr for RegistryKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .find(|k| k.as_str() == s)
            .copied()
            .ok_or_else(|| format!("unknown registry type: '{s}'"))
    }
}

impl std::fmt::Display for RegistryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A verb an owner may be granted on the generic lifecycle endpoint
/// (RFC 0040 §6.4). Only the ones some kind grants exist; `delete` and `pin`
/// never will.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleVerb {
    Yank,
    Unyank,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_str_round_trips_every_variant() {
        for kind in RegistryKind::ALL {
            let s = kind.as_str();
            assert_eq!(s.parse::<RegistryKind>().unwrap(), *kind);
        }
    }

    /// Every kind downloads bytes, and every kind but the path-addressed ones
    /// resolves through a listing — those fetch even their indexes by path.
    #[test]
    fn install_actions_cover_a_listing_and_a_download() {
        for kind in RegistryKind::ALL {
            let a = kind.install_actions();
            assert_eq!(
                a.contains(&Action::ReleasesList),
                !kind.is_path_addressed(),
                "{kind:?}"
            );
            assert!(
                a.contains(&Action::ReleasesRead) || a.contains(&Action::SourceRead),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn from_str_rejects_unknown() {
        assert!("not-a-real-type".parse::<RegistryKind>().is_err());
    }

    #[test]
    fn serde_round_trips_kebab_case() {
        for kind in RegistryKind::ALL {
            let json = serde_json::to_string(kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
            let back: RegistryKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, *kind);
        }
    }

    #[test]
    fn local_mode_support_matches_source_hosting_exclusion() {
        assert!(!RegistryKind::Github.supports_local_mode());
        assert!(!RegistryKind::Forgejo.supports_local_mode());
        assert!(!RegistryKind::Gitlab.supports_local_mode());
        assert!(!RegistryKind::Jetbrains.supports_local_mode());
        assert!(!RegistryKind::Generic.supports_local_mode());
        assert!(!RegistryKind::Nodedist.supports_local_mode());
        assert!(!RegistryKind::Sdkman.supports_local_mode());
        // No publish protocol upstream, so this instance defines one: a
        // bundle the CLI packs (RFC 0039 §4.3).
        assert!(RegistryKind::Devfile.supports_local_mode());
        assert!(RegistryKind::Cargo.supports_local_mode());
        assert!(RegistryKind::Deb.supports_local_mode());
        assert!(RegistryKind::JetbrainsMarketplace.supports_local_mode());
        // Local only: a hub is what this instance is (RFC 0055 §4.4).
        assert!(RegistryKind::Caffeine.supports_local_mode());
        assert!(!RegistryKind::Caffeine.supports_proxy_mode());
        let no_proxy: Vec<_> = RegistryKind::ALL
            .iter()
            .filter(|k| !k.supports_proxy_mode())
            .collect();
        assert_eq!(no_proxy, [&RegistryKind::Caffeine]);
    }

    #[test]
    fn only_deb_rpm_and_generic_require_explicit_upstream_in_proxy_mode() {
        assert!(RegistryKind::Deb.requires_explicit_upstream_in_proxy_mode());
        assert!(RegistryKind::Rpm.requires_explicit_upstream_in_proxy_mode());
        assert!(RegistryKind::Generic.requires_explicit_upstream_in_proxy_mode());
        assert!(!RegistryKind::Pacman.requires_explicit_upstream_in_proxy_mode());
        assert!(!RegistryKind::Npm.requires_explicit_upstream_in_proxy_mode());
        // `https://nodejs.org/dist` is the default the client itself uses.
        assert!(!RegistryKind::Nodedist.requires_explicit_upstream_in_proxy_mode());
        // `https://api.sdkman.io/2` is the default `sdkman-init.sh` sets.
        assert!(!RegistryKind::Sdkman.requires_explicit_upstream_in_proxy_mode());
        assert!(!RegistryKind::JetbrainsMarketplace.requires_explicit_upstream_in_proxy_mode());
    }

    #[test]
    fn every_kind_answers_the_listing_filter_question() {
        for kind in RegistryKind::ALL {
            let docs = kind.listing_filter();
            if matches!(kind, RegistryKind::Generic | RegistryKind::Jetbrains) {
                assert!(
                    docs.is_empty(),
                    "{kind} is path-addressed and has no listing document"
                );
                continue;
            }
            assert!(
                !docs.is_empty(),
                "{kind} names no listing document; if it genuinely has none, say so here"
            );
            for d in docs {
                assert!(!d.label.is_empty(), "{kind}: a document needs a name");
                if let ListingSupport::Unsupported(reason) | ListingSupport::Qualified(reason) =
                    d.support
                {
                    assert!(
                        !reason.is_empty(),
                        "{kind}/{}: the published table prints this reason verbatim",
                        d.label
                    );
                }
            }
        }
    }

    /// Every "no" row of the coverage table, and only those. Each one is a
    /// deliberate decision with a reason an operator can read, not an omission.
    #[test]
    fn the_unfiltered_documents_are_the_ones_we_decided_not_to_filter() {
        let unfiltered: Vec<&str> = RegistryKind::ALL
            .iter()
            .filter(|k| {
                k.listing_filter()
                    .iter()
                    .any(|d| matches!(d.support, ListingSupport::Unsupported(_)))
            })
            .map(|k| k.as_str())
            .collect();
        assert_eq!(
            unfiltered,
            [
                // Marshal indexes only; the JSON APIs are filtered.
                "rubygems", // Signed repository indexes.
                "deb", "rpm", "pacman",
                // `apk`'s index is signed over its own bytes too, and every
                // shipping apk verifies it before reading one — so the block
                // is enforced at the `.apk`, whose file name carries a real
                // coordinate (RFC 0026 §4.4).
                "apk",
            ]
        );
    }

    /// Every kind answers, and a "no" answers with a reason an operator can
    /// read — the published support table prints it verbatim.
    #[test]
    fn every_kind_answers_the_readme_question_with_a_reason() {
        for kind in RegistryKind::ALL {
            if let ReadmeSupport::None(reason) = kind.readme_support() {
                assert!(
                    !reason.is_empty(),
                    "{kind} says it has no README; say why, the docs table quotes it"
                );
            }
        }
    }

    /// The three "no" groups of RFC 0007 §4.3, and only those. Each is a
    /// decision in §3's non-goals, not a gap to be closed later.
    #[test]
    fn the_kinds_without_a_readme_are_the_ones_we_decided_against() {
        let unsupported: Vec<&str> = RegistryKind::ALL
            .iter()
            .filter(|k| !k.readme_support().is_supported())
            .map(|k| k.as_str())
            .collect();
        assert_eq!(
            unsupported,
            [
                // The README is a file already served by path.
                "github",
                "forgejo",
                "gitlab",
                // A sentence, not a document.
                "maven",
                // Path-addressed: no package identity.
                "deb",
                "rpm",
                "pacman",
                // `apk` is the one path kind with an identity, and still has no
                // README: `pkgdesc` is one sentence in `.PKGINFO`, which the
                // explore row already carries (RFC 0026 §6.1).
                "apk",
                "jetbrains",
                "generic",
                // Tarballs and a checksum file: no prose anywhere in the tree.
                "nodedist",
                // Archives and their `.sha256`: no prose in the release document.
                "godist",
                // An archive per row; the metadata document carries no prose.
                "mise-java",
                // A distribution, not a package: no document carries prose.
                "sdkman",
                // A manifest and a set of tarballs; the dist tree carries no
                // prose either.
                "rustup",
                // A store path is a NAR — a filesystem image — and its narinfo,
                // which carries hashes, a closure and a deriver. There is no
                // manifest in the protocol at all, so there is nowhere prose
                // could live (RFC 0028 §6.1).
                "nix",
                // A devfile is YAML a workspace runs, not prose; the stack's
                // description is one index field (RFC 0035 §6.1).
                "devfile",
                // A version list; the tool's documents are served by the
                // registry that serves its bytes (RFC 0043 §6.1).
                "mise-versions",
            ]
        );
    }

    /// A kind that answers for unheld versions must not be one whose README
    /// only exists inside bytes we do not have — that combination would put
    /// "available" on a row we can never serve.
    #[test]
    fn only_metadata_borne_kinds_answer_for_unheld_versions() {
        assert!(RegistryKind::Npm
            .readme_support()
            .answers_for_unheld_versions());
        assert!(RegistryKind::Pypi
            .readme_support()
            .answers_for_unheld_versions());
        assert!(RegistryKind::Openvsx
            .readme_support()
            .answers_for_unheld_versions());
        assert!(!RegistryKind::Cargo
            .readme_support()
            .answers_for_unheld_versions());
        assert!(!RegistryKind::Maven
            .readme_support()
            .answers_for_unheld_versions());
        // npm is both: the packument answers when it carries the text, the
        // tarball when it does not.
        assert!(RegistryKind::Npm.readme_support().reads_the_archive());
        // A kind whose README arrives in a *link* has nothing in the archive to
        // fall back to, and must not claim otherwise.
        assert!(!RegistryKind::Openvsx.readme_support().reads_the_archive());
    }

    /// Every kind answers, and a "no" answers with a reason the published
    /// table prints verbatim.
    #[test]
    fn every_kind_answers_the_upstream_detail_question_with_a_reason() {
        for kind in RegistryKind::ALL {
            if let UpstreamDetailSupport::None(reason) = kind.upstream_detail() {
                assert!(
                    !reason.is_empty(),
                    "{kind} says it cannot be asked about upstream; say why"
                );
            }
        }
    }

    /// A kind whose README arrives in a metadata document must be one the
    /// discovery read can actually reach, or the support table promises a
    /// README for an unheld version that nothing can fetch.
    #[test]
    fn every_kind_that_answers_for_unheld_versions_can_be_asked_upstream() {
        for kind in RegistryKind::ALL {
            if kind.readme_support().answers_for_unheld_versions() {
                assert!(
                    kind.upstream_detail().is_supported(),
                    "{kind} promises a README for unheld versions but cannot be asked upstream"
                );
            }
        }
    }

    #[test]
    fn path_addressed_kinds_are_the_path_proxy_ones() {
        for kind in [
            RegistryKind::Deb,
            RegistryKind::Rpm,
            RegistryKind::Pacman,
            RegistryKind::Jetbrains,
            RegistryKind::Generic,
        ] {
            assert!(kind.is_path_addressed(), "{kind} should be path-addressed");
        }
        for kind in [
            RegistryKind::Npm,
            RegistryKind::Cargo,
            RegistryKind::Github,
            RegistryKind::Goproxy,
            RegistryKind::JetbrainsMarketplace,
            // Typed, not path-addressed, and that is the whole point of the
            // kind: `generic` mirrors the same tree and can block nothing on it.
            RegistryKind::Nodedist,
            RegistryKind::Sdkman,
        ] {
            assert!(
                !kind.is_path_addressed(),
                "{kind} should not be path-addressed"
            );
        }
    }

    /// The cache key a console fetch writes, spelled out per kind.
    ///
    /// This is the regression: the table used to answer "by version, no
    /// sub-coordinate" for eight kinds, so the fetch wrote
    /// `npm1/lodash/4.17.21` while `npm install` reads
    /// `npm1/lodash/4.17.21/tarball` — a success that filled a slot nothing
    /// reads. Each expectation below is the key the *download handler* for that
    /// kind builds (`handlers/proxy/<kind>`, via `artifact_suffix`), so a change
    /// to either side has to change this list too.
    #[test]
    fn a_fetch_writes_the_key_the_download_path_reads() {
        let cases = [
            (RegistryKind::Npm, "r/lodash/4.17.21/tarball"),
            (RegistryKind::Cargo, "r/lodash/4.17.21/dl"),
            (RegistryKind::Composer, "r/lodash/4.17.21/dist"),
            (RegistryKind::Rubygems, "r/lodash/4.17.21/gem"),
            (RegistryKind::Goproxy, "r/lodash/4.17.21/zip"),
            (RegistryKind::Openvsx, "r/lodash/4.17.21/vsix"),
            (RegistryKind::VscodeMarketplace, "r/lodash/4.17.21/vsix"),
            (
                RegistryKind::JetbrainsMarketplace,
                "r/lodash/4.17.21/plugin",
            ),
        ];
        for (kind, expected) in cases {
            let pkg = kind
                .fetch_coordinate("r", "lodash", "4.17.21")
                .unwrap_or_else(|| panic!("{kind} should be fetchable by version"));
            assert_eq!(pkg.cache_key(), expected, "{kind}");
        }
    }

    /// The three kinds whose read path stores a package under a name their own
    /// upstream search does not return.
    ///
    /// The catalogue compares a search hit against what the instance holds, and
    /// an exact comparison is wrong for exactly these: the row says "not held"
    /// for a package `dotnet restore`, `pip` or `go` would find (RFC 0007-bis
    /// §14.11).
    #[test]
    fn a_kind_canonicalises_a_name_the_way_its_read_path_stores_it() {
        for (kind, display, stored) in [
            (RegistryKind::Nuget, "Newtonsoft.Json", "newtonsoft.json"),
            (RegistryKind::Pypi, "Pillow", "pillow"),
            (
                RegistryKind::Huggingface,
                "Qwen/Qwen2.5-0.5B",
                "qwen/qwen2.5-0.5b",
            ),
            (RegistryKind::Pypi, "My_Package.Name", "my-package-name"),
            (
                RegistryKind::Goproxy,
                "github.com/BurntSushi/toml",
                "github.com/!burnt!sushi/toml",
            ),
        ] {
            assert_eq!(kind.canonical_package_name(display), stored, "{kind}");
        }
    }

    /// Applied to a name of unknown provenance — a stored one, say — the answer
    /// has to be the name itself, or asking in both spellings would ask twice
    /// for two different wrong things.
    #[test]
    fn canonicalising_a_canonical_name_changes_nothing() {
        for kind in RegistryKind::ALL {
            for name in [
                "newtonsoft.json",
                "pillow",
                "github.com/!burnt!sushi/toml",
                "lodash",
                "@stdlib/string-left-pad",
            ] {
                let once = kind.canonical_package_name(name).into_owned();
                assert_eq!(
                    kind.canonical_package_name(&once),
                    once,
                    "{kind} is not idempotent on {name}"
                );
            }
        }
    }

    /// Every other kind stores the name it was given, and a canonicaliser that
    /// invented a rule for one would report a package it holds as missing.
    #[test]
    fn a_kind_with_no_rule_leaves_the_name_alone() {
        for kind in RegistryKind::ALL {
            if matches!(
                kind,
                RegistryKind::Nuget
                    | RegistryKind::Pypi
                    | RegistryKind::Goproxy
                    | RegistryKind::Huggingface
            ) {
                continue;
            }
            for name in ["Lodash", "org.slf4j:slf4j-api", "@scope/Thing"] {
                assert_eq!(kind.canonical_package_name(name), name, "{kind}");
            }
        }
    }

    /// NuGet's flat container is addressed by a lower-cased filename, and
    /// `nuget restore` requests the lower-cased URL — so a fetch of the
    /// mixed-case id the console displays has to normalise, or it writes a
    /// neighbouring key no restore reads.
    #[test]
    fn a_nuget_fetch_normalises_the_way_the_flat_index_does() {
        let pkg = RegistryKind::Nuget
            .fetch_coordinate("r", "Newtonsoft.Json", "13.0.3-Beta")
            .unwrap();
        assert_eq!(
            pkg.cache_key(),
            "r/newtonsoft.json/13.0.3-beta/newtonsoft.json.13.0.3-beta.nupkg"
        );
    }

    /// PyPI and conda name a *set* of files per version, so the button is
    /// refused with a reason rather than offered and quietly wrong. Left
    /// offered, PyPI looked for a file named `""` and 404'd, and conda —
    /// which carries the channel platform in the version slot — asked for
    /// `{base}/{version}/repodata.json`, a path that cannot exist.
    #[test]
    fn kinds_that_cannot_name_one_artifact_refuse_with_a_reason() {
        for kind in [
            RegistryKind::Pypi,
            RegistryKind::Conda,
            RegistryKind::Maven,
            RegistryKind::Terraform,
            RegistryKind::Nodedist,
            RegistryKind::Sdkman,
        ] {
            assert!(
                kind.fetchable_by_version().reason().is_some(),
                "{kind} should refuse with a reason"
            );
            assert!(
                kind.fetch_coordinate("r", "numpy", "1.24.0").is_none(),
                "{kind} should not produce a fetch coordinate"
            );
        }
    }

    /// A block on a JDK means all eight platforms (RFC 0010 decision 8): the
    /// listing coordinate carries the platform, the blocked-set lookup must
    /// not. Inert for every other kind.
    #[test]
    fn the_blocking_name_drops_sdkmans_platform_and_nothing_else() {
        assert_eq!(
            RegistryKind::Sdkman.blocking_package_name("java/linuxx64"),
            "java"
        );
        assert_eq!(
            RegistryKind::Sdkman.blocking_package_name("java/linuxx64?current=&installed="),
            "java"
        );
        assert_eq!(RegistryKind::Sdkman.blocking_package_name("java"), "java");
        // rustup's listing package string carries the channel for the same
        // reason — one manifest per cache entry — and a block is still held on
        // the release (RFC 0024 §6.2). `rustup`, the installer's own tree, is
        // its own package and is unaffected.
        assert_eq!(
            RegistryKind::Rustup.blocking_package_name("rust/stable"),
            "rust"
        );
        assert_eq!(
            RegistryKind::Rustup.blocking_package_name("rust/2026-09-05/nightly"),
            "rust"
        );
        assert_eq!(RegistryKind::Rustup.blocking_package_name("rust"), "rust");
        // A mise-java document is addressed by platform; the block is on `java`.
        assert_eq!(
            RegistryKind::MiseJava.blocking_package_name("java/ga/linux/x86_64"),
            "java"
        );
        assert_eq!(
            RegistryKind::Rustup.blocking_package_name("rustup"),
            "rustup"
        );
        for kind in RegistryKind::ALL.iter().filter(|k| {
            !matches!(
                k,
                RegistryKind::Sdkman | RegistryKind::Rustup | RegistryKind::MiseJava
            )
        }) {
            assert_eq!(kind.blocking_package_name("a/b?c"), "a/b?c", "{kind}");
        }
    }

    /// The two platform-addressed kinds warm one file per platform, spelled
    /// as the tree and the broker spell them; everything else has no
    /// platform axis and answers `None` here as it does for `warm_artifact`.
    #[test]
    fn platform_artifacts_name_one_file_per_platform_for_the_toolchain_kinds() {
        let platforms = ["linux-x64".to_owned(), "win-x64".to_owned()];
        assert_eq!(
            RegistryKind::Nodedist.platform_artifacts("node", "v22.11.0", &platforms),
            Some(vec![
                "node-v22.11.0-linux-x64.tar.xz".to_owned(),
                "node-v22.11.0-win-x64.zip".to_owned(),
            ])
        );
        let platforms = ["linuxx64".to_owned(), "darwinarm64".to_owned()];
        assert_eq!(
            RegistryKind::Sdkman.platform_artifacts("java", "21.0.5-tem", &platforms),
            Some(vec!["linuxx64".to_owned(), "darwinarm64".to_owned()])
        );
        // No platforms given: the host's own, which is never empty.
        let host = RegistryKind::Sdkman
            .platform_artifacts("java", "21.0.5-tem", &[])
            .unwrap();
        assert_eq!(host.len(), 1);
        assert!(crate::services::protocols::sdkman::parse_platform(&host[0]).is_some());
        for kind in RegistryKind::ALL
            .iter()
            .filter(|k| !matches!(k, RegistryKind::Sdkman | RegistryKind::Nodedist))
        {
            assert_eq!(
                kind.platform_artifacts("x", "1.0.0", &platforms),
                None,
                "{kind}"
            );
            assert_eq!(kind.host_platform(), None, "{kind}");
        }
    }

    /// Warming and the console fetch must not be two lists of the same fact.
    #[test]
    fn warming_and_fetching_agree_on_every_kind() {
        for kind in RegistryKind::ALL {
            match kind.fetchable_by_version() {
                FetchSupport::ByVersion(artifact) => {
                    assert_eq!(kind.warm_artifact(), Some(artifact), "{kind}")
                }
                FetchSupport::None(_) => assert_eq!(kind.warm_artifact(), None, "{kind}"),
            }
        }
    }
}
