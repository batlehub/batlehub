//! A package's *group*, as Nexus Repository names it (RFC 0059 §4.5): Maven's
//! `groupId`, an npm scope without its `@`, a Composer vendor. Every other
//! format has none.
//!
//! The group is read out of the package name, where each of these formats
//! already keeps it (`org.acme:lib`, `@acme/lib`, `acme/lib`), so a search by
//! group is a search by name prefix. The prefix is per format, which is why a
//! group filter is a list of `registry/prefix` entries and never one prefix for
//! every registry: `acme/` is a Composer vendor and also the start of a Hugging
//! Face repository name, which has no group.

use crate::entities::RegistryKind;

/// Where a format keeps its group in a package name: what comes before it and
/// the separator after it.
fn layout(kind: RegistryKind) -> Option<(&'static str, char)> {
    match kind {
        RegistryKind::Maven => Some(("", ':')),
        RegistryKind::Npm => Some(("@", '/')),
        RegistryKind::Composer => Some(("", '/')),
        RegistryKind::Github
        | RegistryKind::Forgejo
        | RegistryKind::Gitlab
        | RegistryKind::Cargo
        | RegistryKind::Openvsx
        | RegistryKind::Goproxy
        | RegistryKind::Pypi
        | RegistryKind::Conda
        | RegistryKind::VscodeMarketplace
        | RegistryKind::Terraform
        | RegistryKind::Rubygems
        | RegistryKind::Nuget
        | RegistryKind::Deb
        | RegistryKind::Rpm
        | RegistryKind::Pacman
        | RegistryKind::Apk
        | RegistryKind::Jetbrains
        | RegistryKind::JetbrainsMarketplace
        | RegistryKind::Generic
        | RegistryKind::Nodedist
        | RegistryKind::Godist
        | RegistryKind::MiseJava
        | RegistryKind::Sdkman
        | RegistryKind::Rustup
        | RegistryKind::Galaxy
        | RegistryKind::Nix
        | RegistryKind::Devfile
        | RegistryKind::Helm
        | RegistryKind::MiseVersions
        | RegistryKind::Caffeine
        | RegistryKind::Huggingface => None,
    }
}

/// The group of `name` in a `kind` registry, or `None` when the format has no
/// groups or this name carries none (an unscoped npm package).
pub fn group_of(kind: RegistryKind, name: &str) -> Option<&str> {
    let (lead, sep) = layout(kind)?;
    let (group, rest) = name.strip_prefix(lead)?.split_once(sep)?;
    (!group.is_empty() && !rest.is_empty()).then_some(group)
}

/// The name prefix every package of `group` starts with in a `kind` registry,
/// or `None` when the format has no groups or `group` cannot be one (empty, or
/// holding the separator), in which case nothing there matches.
pub fn name_prefix(kind: RegistryKind, group: &str) -> Option<String> {
    let (lead, sep) = layout(kind)?;
    if group.is_empty() || group.contains(sep) || (!lead.is_empty() && group.starts_with(lead)) {
        return None;
    }
    Some(format!("{lead}{group}{sep}"))
}

#[cfg(test)]
mod tests {
    use super::{group_of, name_prefix};
    use crate::entities::RegistryKind;

    #[test]
    fn each_format_reads_its_group_out_of_the_name() {
        assert_eq!(
            group_of(RegistryKind::Maven, "org.acme:lib"),
            Some("org.acme")
        );
        assert_eq!(group_of(RegistryKind::Npm, "@acme/lib"), Some("acme"));
        assert_eq!(group_of(RegistryKind::Npm, "lodash"), None);
        assert_eq!(group_of(RegistryKind::Composer, "acme/lib"), Some("acme"));
        assert_eq!(group_of(RegistryKind::Huggingface, "acme/model"), None);
        assert_eq!(group_of(RegistryKind::Pypi, "acme-lib"), None);
        assert_eq!(group_of(RegistryKind::Maven, ":lib"), None);
    }

    #[test]
    fn the_prefix_is_what_group_of_reads_back() {
        for (kind, group, name) in [
            (RegistryKind::Maven, "org.acme", "org.acme:lib"),
            (RegistryKind::Npm, "acme", "@acme/lib"),
            (RegistryKind::Composer, "acme", "acme/lib"),
        ] {
            let prefix = name_prefix(kind, group).unwrap();
            assert!(name.starts_with(&prefix), "{kind:?} {prefix}");
            assert_eq!(group_of(kind, name), Some(group));
        }
    }

    /// A group that is a prefix of another is not that other: `org.acme` must
    /// not match `org.acmecorp:lib`, which is why the separator is part of it.
    #[test]
    fn a_group_does_not_match_a_longer_one() {
        let prefix = name_prefix(RegistryKind::Maven, "org.acme").unwrap();
        assert!(!"org.acmecorp:lib".starts_with(&prefix));
    }

    #[test]
    fn an_impossible_group_matches_nothing() {
        assert_eq!(name_prefix(RegistryKind::Maven, ""), None);
        assert_eq!(name_prefix(RegistryKind::Maven, "a:b"), None);
        assert_eq!(name_prefix(RegistryKind::Npm, "a/b"), None);
        assert_eq!(name_prefix(RegistryKind::Npm, "@acme"), None);
        assert_eq!(name_prefix(RegistryKind::Pypi, "acme"), None);
    }
}
