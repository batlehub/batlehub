//! Where a mirror lives in storage (RFC 0056 §5.4):
//!
//! ```text
//! git/{registry}/{repo}/-/packs/pack-{checksum}.pack
//! git/{registry}/{repo}/-/packs/pack-{checksum}.idx
//! git/{registry}/{repo}/-/refs/{generation}.json
//! ```
//!
//! The `-` segment, which no repository segment can be (§7.3), ends the
//! repository path: without it GitLab's `a/b/packs` would sit inside `a/b`'s
//! prefix, and a sweep or a delete by prefix of one would reach the other.
//! Every key goes through [`ensure_safe_key`].

use batlehub_core::entities::{GitOid, GitRepo};
use batlehub_core::error::CoreError;
use batlehub_core::ports::GIT_LEASE_PREFIX;

use crate::storage::ensure_safe_key;

/// The prefix of every git mirror key; routed to the registry's backend
/// beside `artifact:` (§14 q13).
pub const GIT_KEY_PREFIX: &str = "git/";

/// The registry a mirror key belongs to, for storage routing.
pub fn registry_of_key(key: &str) -> Option<&str> {
    key.strip_prefix(GIT_KEY_PREFIX)?
        .split('/')
        .next()
        .filter(|r| !r.is_empty())
}

/// `git/{registry}/{repo}/-/`: everything one mirror holds, and nothing else.
pub fn repo_prefix(repo: &GitRepo) -> Result<String, CoreError> {
    let registry = repo.registry();
    if registry.is_empty() || registry.contains('/') {
        return Err(CoreError::InvalidInput(
            "a git mirror's registry name is empty or holds a '/'".into(),
        ));
    }
    let prefix = format!("{GIT_KEY_PREFIX}{registry}/{}/-/", repo.path());
    ensure_safe_key(&prefix)?;
    Ok(prefix)
}

fn under(repo: &GitRepo, rest: &str) -> Result<String, CoreError> {
    let key = repo_prefix(repo)? + rest;
    ensure_safe_key(&key)?;
    Ok(key)
}

/// A pack as fetched, immutable.
pub fn pack_key(repo: &GitRepo, checksum: &GitOid) -> Result<String, CoreError> {
    under(repo, &format!("packs/pack-{checksum}.pack"))
}

/// A pack's index.
pub fn index_key(repo: &GitRepo, checksum: &GitOid) -> Result<String, CoreError> {
    under(repo, &format!("packs/pack-{checksum}.idx"))
}

/// One generation's snapshot, written once with `store_new`.
pub fn snapshot_key(repo: &GitRepo, generation: u64) -> Result<String, CoreError> {
    under(repo, &format!("refs/{generation}.json"))
}

/// The `fill_leases` key a refresh, a consolidation or an import holds
/// (§4.2 Freshness). Not a storage key.
pub fn lease_key(repo: &GitRepo) -> String {
    format!("{GIT_LEASE_PREFIX}{}/{}", repo.registry(), repo.path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use batlehub_core::entities::RegistryKind;

    fn repo(kind: RegistryKind, path: &str) -> GitRepo {
        GitRepo::parse(kind, "gh", path).unwrap()
    }

    #[test]
    fn keys_follow_the_layout_lowercased() {
        let r = repo(RegistryKind::Github, "RBenv/Ruby-Build");
        let sum = GitOid::parse(&"a".repeat(40)).unwrap();
        let hex = "a".repeat(40);
        assert_eq!(repo_prefix(&r).unwrap(), "git/gh/rbenv/ruby-build/-/");
        assert_eq!(
            pack_key(&r, &sum).unwrap(),
            format!("git/gh/rbenv/ruby-build/-/packs/pack-{hex}.pack")
        );
        assert_eq!(
            index_key(&r, &sum).unwrap(),
            format!("git/gh/rbenv/ruby-build/-/packs/pack-{hex}.idx")
        );
        assert_eq!(
            snapshot_key(&r, 42).unwrap(),
            "git/gh/rbenv/ruby-build/-/refs/42.json"
        );
        assert_eq!(lease_key(&r), "git:gh/rbenv/ruby-build");
    }

    #[test]
    fn a_nested_repository_is_not_inside_its_parents_prefix() {
        let parent = repo_prefix(&repo(RegistryKind::Gitlab, "a/b")).unwrap();
        let child = repo_prefix(&repo(RegistryKind::Gitlab, "a/b/packs")).unwrap();
        assert!(!child.starts_with(&parent), "{child} under {parent}");
    }

    #[test]
    fn an_unsafe_registry_name_is_refused_by_the_key_guard() {
        for registry in ["", "a/b", "..", "a\\b", "x\0"] {
            let r = GitRepo::parse(RegistryKind::Github, registry, "o/r").unwrap();
            assert!(repo_prefix(&r).is_err(), "{registry:?}");
            assert!(snapshot_key(&r, 1).is_err(), "{registry:?}");
        }
    }

    #[test]
    fn the_registry_of_a_key() {
        assert_eq!(registry_of_key("git/gh/o/r/-/refs/1.json"), Some("gh"));
        assert_eq!(registry_of_key("git//o"), None);
        assert_eq!(registry_of_key("artifact:gh/o/r/v1"), None);
    }
}
