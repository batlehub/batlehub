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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NexusRule {
    /// `<rest>` equal to `.0` becomes `.1`.
    Exact(&'static str, &'static str),
    /// `<rest>` starting with `.0` has that prefix replaced by `.1`.
    Prefix(&'static str, &'static str),
}

/// How a format's Nexus paths map onto its native ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
const PYPI: NexusLayout = NexusLayout {
    format: "pypi",
    rules: &[
        NexusRule::Exact("", "legacy/"),
        NexusRule::Prefix("simple/", "simple/"),
        NexusRule::Exact("simple", "simple/"),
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
        // shortcut: RFC 0059 phase 2 adds rubygems, goproxy, deb, rpm, conda,
        // cargo, composer and generic, each proven with its client first.
        K::Rubygems
        | K::Goproxy
        | K::Deb
        | K::Rpm
        | K::Conda
        | K::Cargo
        | K::Composer
        | K::Generic => None,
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
        assert!(nexus_layout(RegistryKind::Rubygems).is_none());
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
