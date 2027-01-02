//! Where a Nexus Repository URL lands in BatleHub (RFC 0059 §4.2).
//!
//! A client configured for Nexus sends `/repository/<name>/<rest>`; the
//! routing middleware rewrites it to `/proxy/<registry>/<native>`, and this
//! module is the one table that says what `<native>` is for each format.
//!
//! The rules are tried in order and the first match wins. A `<rest>` no rule
//! matches is not served: the middleware answers `404` rather than guessing.
//! The documents BatleHub generates for a client that came in this way
//! advertise `/repository/<name>/` followed by the *native* path (see
//! `registry_public_base`), so each layout also passes its native prefix
//! through unchanged.

use crate::entities::RegistryKind;

/// One rewrite rule of a layout.
#[derive(Debug, Clone, Copy)]
pub enum NexusRule {
    /// `<rest>` equal to `.0` becomes `.1`.
    Exact(&'static str, &'static str),
    /// `<rest>` starting with `.0` has that prefix replaced by `.1`.
    Prefix(&'static str, &'static str),
    /// A rule that has to read the path: `None` when it does not apply.
    Computed(fn(&str) -> Option<String>),
}

/// How a format's Nexus paths map onto its native ones.
#[derive(Debug, Clone, Copy)]
pub struct NexusLayout {
    /// The Nexus format name, as a Nexus repository lists it.
    pub format: &'static str,
    rules: &'static [NexusRule],
    /// What a `<rest>` no rule matches is told, when the format has a
    /// well-known path BatleHub does not serve.
    pub unmatched_hint: Option<&'static str>,
}

impl NexusLayout {
    /// The native path for `rest` (raw, still percent-encoded, no leading
    /// `/`), or `None` when this layout does not serve it.
    pub fn native_path(&self, rest: &str) -> Option<String> {
        self.rules.iter().find_map(|rule| match *rule {
            NexusRule::Exact(from, to) => (rest == from).then(|| to.to_owned()),
            NexusRule::Prefix(from, to) => {
                rest.strip_prefix(from).map(|tail| format!("{to}{tail}"))
            }
            NexusRule::Computed(rule) => rule(rest),
        })
    }
}

const MAVEN: NexusLayout = NexusLayout {
    format: "maven2",
    rules: &[NexusRule::Prefix("", "maven2/")],
    unmatched_hint: None,
};

const NPM: NexusLayout = NexusLayout {
    format: "npm",
    rules: &[NexusRule::Prefix("", "")],
    unmatched_hint: None,
};

/// pip reads `simple/`; twine uploads with a `POST` to the repository root.
/// Nexus keeps a PyPI file at `packages/<name>/<version>/<file>`; the file
/// name alone finds it here.
fn pypi_asset(rest: &str) -> Option<String> {
    let mut parts = rest.split('/');
    match (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        (Some("packages"), Some(n), Some(v), Some(file), None)
            if !n.is_empty() && !v.is_empty() && !file.is_empty() =>
        {
            Some(format!("packages/{file}"))
        }
        _ => None,
    }
}

const PYPI: NexusLayout = NexusLayout {
    format: "pypi",
    rules: &[
        NexusRule::Exact("", "legacy/"),
        NexusRule::Prefix("simple/", "simple/"),
        NexusRule::Exact("simple", "simple/"),
        NexusRule::Computed(pypi_asset),
        NexusRule::Prefix("packages/", "packages/"),
        NexusRule::Prefix("pypi/", "pypi/"),
        NexusRule::Prefix("legacy/", "legacy/"),
    ],
    unmatched_hint: None,
};

/// A Nexus NuGet v3 source is `…/index.json`, and `dotnet nuget push` to a
/// Nexus repository `PUT`s to its root. Everything else a client reads comes
/// from the service index BatleHub writes, under `nuget/`.
const NUGET: NexusLayout = NexusLayout {
    format: "nuget",
    rules: &[
        NexusRule::Exact("index.json", "nuget/v3/index.json"),
        NexusRule::Exact("", "nuget/api/v2/package/"),
        NexusRule::Prefix("nuget/", "nuget/"),
    ],
    unmatched_hint: Some(
        "NuGet v2 is not served; point the client at the v3 source, `…/index.json`",
    ),
};

/// Every root path is the registry's own: the format's URLs already match.
const fn identity(format: &'static str) -> NexusLayout {
    NexusLayout {
        format,
        rules: &[NexusRule::Prefix("", "")],
        unmatched_hint: None,
    }
}

const RUBYGEMS: NexusLayout = identity("rubygems");
const GO: NexusLayout = identity("go");
const COMPOSER: NexusLayout = identity("composer");

/// apt reads `dists/` and `pool/` under the configured base.
const APT: NexusLayout = NexusLayout {
    format: "apt",
    rules: &[
        NexusRule::Prefix("dists/", "deb/dists/"),
        NexusRule::Prefix("pool/", "deb/pool/"),
    ],
    unmatched_hint: None,
};

/// dnf reads `repodata/` and the package paths it lists, under the base.
const YUM: NexusLayout = NexusLayout {
    format: "yum",
    rules: &[NexusRule::Prefix("", "rpm/")],
    unmatched_hint: None,
};

const RAW: NexusLayout = NexusLayout {
    format: "raw",
    rules: &[NexusRule::Prefix("", "generic/")],
    unmatched_hint: None,
};

/// A conda platform directory: `noarch` or `<os>-<arch>`.
fn is_conda_subdir(segment: &str) -> bool {
    const OSES: &[&str] = &[
        "linux",
        "osx",
        "win",
        "emscripten",
        "wasi",
        "zos",
        "freebsd",
    ];
    segment == "noarch"
        || segment.split_once('-').is_some_and(|(os, arch)| {
            OSES.contains(&os)
                && !arch.is_empty()
                && arch.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// A Nexus conda URL names a channel (`…/conda-proxy/main/linux-64/…`); a
/// BatleHub conda registry is one channel, so that segment is dropped. A
/// path that already starts at the platform directory is kept.
fn conda_path(rest: &str) -> Option<String> {
    let (first, tail) = rest.split_once('/').unwrap_or((rest, ""));
    if first == "channeldata.json" || is_conda_subdir(first) {
        return Some(rest.to_owned());
    }
    let (next, _) = tail.split_once('/').unwrap_or((tail, ""));
    (next == "channeldata.json" || is_conda_subdir(next)).then(|| tail.to_owned())
}

const CONDA: NexusLayout = NexusLayout {
    format: "conda",
    rules: &[NexusRule::Computed(conda_path)],
    unmatched_hint: None,
};

/// `<crate>/<version>/download`, the `dl` template BatleHub's `config.json`
/// advertises. A version always has a `.`, a sparse-index prefix segment
/// (`se`, `3`) never does, so the two cannot be mistaken for each other.
fn cargo_download(rest: &str) -> Option<String> {
    let mut parts = rest.split('/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(name), Some(version), Some("download"), None)
            if !name.is_empty() && version.contains('.') =>
        {
            Some(rest.to_owned())
        }
        _ => None,
    }
}

/// cargo's sparse index URL is the repository root: `config.json` and the
/// index files are there, and `config.json` sends downloads and the web API
/// back under the same root.
const CARGO: NexusLayout = NexusLayout {
    format: "cargo",
    rules: &[
        NexusRule::Exact("config.json", "registry/config.json"),
        NexusRule::Prefix("api/", "api/"),
        NexusRule::Computed(cargo_download),
        NexusRule::Prefix("", "registry/"),
    ],
    unmatched_hint: None,
};

/// The Nexus layout of `kind`, or `None` when BatleHub does not serve that
/// format under Nexus URLs.
///
/// Exhaustive on purpose: a new kind does not compile until it says whether
/// it has one.
pub fn nexus_layout(kind: RegistryKind) -> Option<&'static NexusLayout> {
    use RegistryKind as K;
    match kind {
        K::Maven => Some(&MAVEN),
        K::Npm => Some(&NPM),
        K::Pypi => Some(&PYPI),
        K::Nuget => Some(&NUGET),
        K::Rubygems => Some(&RUBYGEMS),
        K::Goproxy => Some(&GO),
        K::Deb => Some(&APT),
        K::Rpm => Some(&YUM),
        K::Conda => Some(&CONDA),
        K::Cargo => Some(&CARGO),
        K::Composer => Some(&COMPOSER),
        K::Generic => Some(&RAW),
        K::Github
        | K::Forgejo
        | K::Gitlab
        | K::Openvsx
        | K::VscodeMarketplace
        | K::Terraform
        | K::Pacman
        | K::Apk
        | K::Jetbrains
        | K::JetbrainsMarketplace
        | K::Nodedist
        | K::Godist
        | K::MiseJava
        | K::Sdkman
        | K::Rustup
        | K::Galaxy
        | K::Nix
        | K::Devfile
        | K::Helm
        | K::MiseVersions
        | K::Caffeine
        | K::Huggingface => None,
    }
}

/// Whether `name` may be declared as a Nexus repository name: what Nexus
/// itself accepts (letters, digits, `.`, `_`, `-`), never empty, `.` or `..`.
pub fn is_valid_nexus_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native(kind: RegistryKind, rest: &str) -> Option<String> {
        nexus_layout(kind).and_then(|l| l.native_path(rest))
    }

    #[test]
    fn maven_paths_go_under_maven2() {
        assert_eq!(
            native(RegistryKind::Maven, "org/acme/x/1.0/x-1.0.jar").as_deref(),
            Some("maven2/org/acme/x/1.0/x-1.0.jar")
        );
    }

    #[test]
    fn npm_paths_are_unchanged_and_stay_encoded() {
        assert_eq!(
            native(RegistryKind::Npm, "@scope%2fpkg").as_deref(),
            Some("@scope%2fpkg")
        );
        assert_eq!(
            native(RegistryKind::Npm, "pkg/-/pkg-1.0.0.tgz").as_deref(),
            Some("pkg/-/pkg-1.0.0.tgz")
        );
    }

    #[test]
    fn pypi_reads_simple_and_uploads_at_the_root() {
        assert_eq!(native(RegistryKind::Pypi, "").as_deref(), Some("legacy/"));
        assert_eq!(
            native(RegistryKind::Pypi, "simple").as_deref(),
            Some("simple/")
        );
        assert_eq!(
            native(RegistryKind::Pypi, "simple/requests/").as_deref(),
            Some("simple/requests/")
        );
        assert_eq!(
            native(RegistryKind::Pypi, "packages/a.whl").as_deref(),
            Some("packages/a.whl")
        );
        assert_eq!(native(RegistryKind::Pypi, "admin"), None);
    }

    #[test]
    fn nuget_serves_v3_and_refuses_v2() {
        assert_eq!(
            native(RegistryKind::Nuget, "index.json").as_deref(),
            Some("nuget/v3/index.json")
        );
        assert_eq!(
            native(RegistryKind::Nuget, "").as_deref(),
            Some("nuget/api/v2/package/")
        );
        assert_eq!(
            native(RegistryKind::Nuget, "nuget/v3/flat/x/index.json").as_deref(),
            Some("nuget/v3/flat/x/index.json")
        );
        assert_eq!(native(RegistryKind::Nuget, "FindPackagesById()"), None);
        assert!(nexus_layout(RegistryKind::Nuget)
            .and_then(|l| l.unmatched_hint)
            .is_some());
    }

    #[test]
    fn a_kind_without_a_layout_has_none() {
        assert!(nexus_layout(RegistryKind::Helm).is_none());
        assert!(nexus_layout(RegistryKind::Openvsx).is_none());
    }

    #[test]
    fn rubygems_go_and_composer_keep_their_paths() {
        for (kind, rest) in [
            (RegistryKind::Rubygems, "info/rails"),
            (RegistryKind::Rubygems, "api/v1/gems"),
            (RegistryKind::Goproxy, "golang.org/x/text/@v/list"),
            (RegistryKind::Composer, "p2/acme/lib.json"),
        ] {
            assert_eq!(native(kind, rest).as_deref(), Some(rest));
        }
    }

    #[test]
    fn apt_yum_and_raw_go_under_their_native_prefix() {
        assert_eq!(
            native(RegistryKind::Deb, "dists/bookworm/InRelease").as_deref(),
            Some("deb/dists/bookworm/InRelease")
        );
        assert_eq!(
            native(RegistryKind::Deb, "pool/main/a/a.deb").as_deref(),
            Some("deb/pool/main/a/a.deb")
        );
        assert_eq!(native(RegistryKind::Deb, "other"), None);
        assert_eq!(
            native(RegistryKind::Rpm, "el9/repodata/repomd.xml").as_deref(),
            Some("rpm/el9/repodata/repomd.xml")
        );
        assert_eq!(
            native(RegistryKind::Generic, "v1/x.tgz").as_deref(),
            Some("generic/v1/x.tgz")
        );
    }

    #[test]
    fn a_nexus_pypi_asset_path_finds_the_file() {
        assert_eq!(
            native(RegistryKind::Pypi, "packages/acme/1.0/acme-1.0.tar.gz").as_deref(),
            Some("packages/acme-1.0.tar.gz")
        );
        assert_eq!(
            native(RegistryKind::Pypi, "packages/acme-1.0.tar.gz").as_deref(),
            Some("packages/acme-1.0.tar.gz")
        );
    }

    #[test]
    fn conda_drops_the_channel_segment() {
        assert_eq!(
            native(RegistryKind::Conda, "main/linux-64/repodata.json").as_deref(),
            Some("linux-64/repodata.json")
        );
        assert_eq!(
            native(RegistryKind::Conda, "conda-forge/noarch/x.conda").as_deref(),
            Some("noarch/x.conda")
        );
        assert_eq!(
            native(RegistryKind::Conda, "main/channeldata.json").as_deref(),
            Some("channeldata.json")
        );
        assert_eq!(
            native(RegistryKind::Conda, "osx-arm64/repodata.json").as_deref(),
            Some("osx-arm64/repodata.json")
        );
        assert_eq!(
            native(RegistryKind::Conda, "main/linux-64/").as_deref(),
            Some("linux-64/")
        );
        assert_eq!(native(RegistryKind::Conda, "main/notaplatform/x"), None);
    }

    #[test]
    fn cargo_tells_downloads_from_index_files() {
        assert_eq!(
            native(RegistryKind::Cargo, "config.json").as_deref(),
            Some("registry/config.json")
        );
        assert_eq!(
            native(RegistryKind::Cargo, "se/rd/serde").as_deref(),
            Some("registry/se/rd/serde")
        );
        assert_eq!(
            native(RegistryKind::Cargo, "3/s/syn").as_deref(),
            Some("registry/3/s/syn")
        );
        // A crate named `download` is an index file, not a download.
        assert_eq!(
            native(RegistryKind::Cargo, "do/wn/download").as_deref(),
            Some("registry/do/wn/download")
        );
        assert_eq!(
            native(RegistryKind::Cargo, "serde/1.0.0/download").as_deref(),
            Some("serde/1.0.0/download")
        );
        assert_eq!(
            native(RegistryKind::Cargo, "api/v1/crates/new").as_deref(),
            Some("api/v1/crates/new")
        );
    }

    #[test]
    fn nexus_names_are_what_nexus_accepts() {
        for good in ["npm-group", "maven_public", "pypi.hosted", "a"] {
            assert!(is_valid_nexus_name(good), "{good}");
        }
        for bad in ["", ".", "..", "a/b", "a b", "a%2f", "a?x", "é"] {
            assert!(!is_valid_nexus_name(bad), "{bad:?}");
        }
    }
}
