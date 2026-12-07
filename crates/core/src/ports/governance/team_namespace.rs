use async_trait::async_trait;

use crate::{
    entities::{
        ExploreViewer, NamespacePackage, OrgNamespace, OrgPackage, ReadableScope, TeamNamespace,
        Visibility,
    },
    error::CoreError,
};

/// Port for team namespace claims and per-package visibility.
///
/// A team namespace maps an auth-provider group to a package prefix within a
/// registry (e.g. group `"frontend"` owns prefix `"frontend"`, so only members
/// of that group may publish packages whose name starts with `"frontend/"`).
///
/// Package visibility is stored per package name (not per version). Changing
/// visibility affects all versions of a package simultaneously.
#[async_trait]
pub trait TeamNamespacePort: Send + Sync {
    /// Return the longest-prefix namespace claim that covers `package` in
    /// `registry`.
    ///
    /// Matching rule: a claim with `prefix = P` covers a package with name `N`
    /// when `N == P` **or** `N` starts with `P/`.
    /// When multiple claims match, the one with the longest prefix wins.
    async fn find_namespace(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Option<TeamNamespace>, CoreError>;

    /// Return all namespace claims for `registry`, ordered by prefix ascending.
    async fn list_namespaces(&self, registry: &str) -> Result<Vec<TeamNamespace>, CoreError>;

    /// Create a namespace claim.
    ///
    /// Returns `CoreError::Conflict` when a claim for the same
    /// `(registry, prefix)` pair already exists.
    async fn claim_namespace(&self, ns: TeamNamespace) -> Result<(), CoreError>;

    /// Delete a namespace claim.
    ///
    /// Succeeds silently when no matching claim exists.
    async fn release_namespace(&self, registry: &str, prefix: &str) -> Result<(), CoreError>;

    /// Set the visibility for all versions of `package` in `registry`.
    async fn set_visibility(
        &self,
        registry: &str,
        package: &str,
        vis: Visibility,
    ) -> Result<(), CoreError>;

    /// Return the current visibility of `package` in `registry`.
    ///
    /// Returns `Visibility::Public` when the package has no published rows yet.
    async fn get_visibility(&self, registry: &str, package: &str) -> Result<Visibility, CoreError>;

    /// Warm whatever cache backs [`Self::get_visibility`] for many packages at
    /// once. The default does nothing.
    async fn prefetch_visibility(&self, _packages: &[(String, String)]) {}

    /// Return all namespace claims across all registries where `group_id` is
    /// one of the supplied `groups`, ordered by registry then prefix.
    async fn list_namespaces_for_groups(
        &self,
        groups: &[String],
    ) -> Result<Vec<TeamNamespace>, CoreError>;

    /// Return all published package versions in `registry` whose name matches
    /// `prefix` (exact match or `prefix + '/'` prefix), ordered by name then
    /// version, with pagination.
    async fn list_packages_in_namespace(
        &self,
        registry: &str,
        prefix: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<NamespacePackage>, CoreError>;

    /// Count published package versions matching the same criteria as
    /// [`Self::list_packages_in_namespace`], without `limit`/`offset`. Used
    /// for accurate pagination totals.
    async fn count_packages_in_namespace(
        &self,
        registry: &str,
        prefix: &str,
    ) -> Result<u64, CoreError>;

    /// RFC 0015-bis §4.2/§7.5: one page (by slug) of the organisations `viewer`
    /// may see, and how many there are. Visible means a member (any role), an
    /// admin, or a reader of at least one package under one of its namespaces —
    /// by the explore listing's own visibility gate and `readable` scopes, so
    /// the two cannot disagree. `only` narrows to one slug: the page check.
    async fn visible_orgs(
        &self,
        viewer: &ExploreViewer,
        readable: &[ReadableScope],
        only: Option<&str>,
        limit: u64,
        offset: u64,
    ) -> Result<(Vec<String>, u64), CoreError>;

    /// One page (by registry, name) of the packages `slug`'s namespaces own
    /// (not under another organisation's longer prefix, which owns them) that
    /// pass the same gate, with the total. `limit = 0` counts only.
    async fn org_packages(
        &self,
        slug: &str,
        registry: Option<&str>,
        viewer: &ExploreViewer,
        readable: &[ReadableScope],
        limit: u64,
        offset: u64,
    ) -> Result<(Vec<OrgPackage>, u64), CoreError>;

    /// RFC 0015-bis §4.5: per slug of `slugs`, how many published packages lie
    /// under its namespaces, in one read; a slug with none is absent. Ungated:
    /// the count a member or an admin sees, which is every package of the
    /// organisation (§4.2); no caller of it is anyone else.
    async fn org_package_counts(&self, slugs: &[String]) -> Result<Vec<(String, u64)>, CoreError>;

    /// Every published package `ns` owns, one row each with its newest version,
    /// whether or not `ns` is attached yet: under its prefix and not under a
    /// longer prefix another organisation owns. Ungated and never paged: the
    /// attach and hand-over checks and the default-visibility apply decide on
    /// the whole set.
    async fn namespace_packages(&self, ns: &OrgNamespace) -> Result<Vec<OrgPackage>, CoreError>;
}
