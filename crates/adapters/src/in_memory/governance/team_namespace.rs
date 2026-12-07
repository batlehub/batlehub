use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::RwLock;

use batlehub_core::{
    entities::{
        member_subject_key, readable_in, ExploreViewer, NamespacePackage, OrgNamespace, OrgPackage,
        ReadableScope, TeamNamespace, Visibility,
    },
    error::CoreError,
    ports::{LocalRegistryBackend, TeamNamespacePort},
};

/// In-memory [`TeamNamespacePort`].
///
/// Stores namespace claims and per-package visibility overrides in separate maps.
///
/// `list_packages_in_namespace`/`count_packages_in_namespace` query `backend`
/// (when set via [`Self::with_backend`]) for published packages matching a
/// namespace prefix; without a backend they return empty, matching the
/// PostgreSQL implementation's behaviour when no local-registry store is wired.
#[derive(Default)]
pub struct InMemoryTeamNamespaceStore {
    /// (registry, prefix) → TeamNamespace
    namespaces: Arc<RwLock<HashMap<(String, String), TeamNamespace>>>,
    /// (registry, package_name) → Visibility
    visibility: Arc<RwLock<HashMap<(String, String), Visibility>>>,
    backend: Option<Arc<dyn LocalRegistryBackend>>,
    /// RFC 0015-bis: organisations own the namespaces now; the separator of a
    /// prefix is read from the organisation that owns it.
    orgs: Option<Arc<dyn batlehub_core::ports::OrganisationPort>>,
}

impl std::fmt::Debug for InMemoryTeamNamespaceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryTeamNamespaceStore")
            .field("has_backend", &self.backend.is_some())
            .finish_non_exhaustive()
    }
}

impl InMemoryTeamNamespaceStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The claim for `(registry, prefix)`, or a `/`-separated stand-in.
    ///
    /// The two "packages in this namespace" queries are handed a prefix rather
    /// than a claim, and the separator lives on the claim — so they have to look
    /// it up. The fallback is `/`, which is what every one of these matched
    /// before migration 045 and so is the answer that changes nothing for a
    /// prefix nobody has claimed.
    async fn claim_for(&self, registry: &str, prefix: &str) -> TeamNamespace {
        if let Some(orgs) = &self.orgs {
            if let Ok(all) = orgs.all_namespaces(registry).await {
                if let Some(ns) = all.into_iter().find(|n| n.prefix == prefix) {
                    return TeamNamespace {
                        registry: registry.to_owned(),
                        prefix: prefix.to_owned(),
                        group_id: String::new(),
                        claimed_by: None,
                        separator: ns.separator,
                    };
                }
            }
        }
        self.namespaces
            .read()
            .await
            .get(&(registry.to_owned(), prefix.to_owned()))
            .cloned()
            .unwrap_or_else(|| TeamNamespace {
                registry: registry.to_owned(),
                prefix: prefix.to_owned(),
                group_id: String::new(),
                claimed_by: None,
                separator: '/',
            })
    }

    /// Wire a [`LocalRegistryBackend`] so `list_packages_in_namespace` and
    /// `count_packages_in_namespace` can query real published packages instead
    /// of always returning empty.
    pub fn with_backend(backend: Arc<dyn LocalRegistryBackend>) -> Arc<Self> {
        Arc::new(Self {
            backend: Some(backend),
            ..Self::default()
        })
    }

    /// [`Self::with_backend`], with the organisation store that owns the prefixes.
    pub fn with_backend_and_orgs(
        backend: Arc<dyn LocalRegistryBackend>,
        orgs: Arc<dyn batlehub_core::ports::OrganisationPort>,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend: Some(backend),
            orgs: Some(orgs),
            ..Self::default()
        })
    }
}

impl InMemoryTeamNamespaceStore {
    fn org_store(&self) -> Result<&Arc<dyn batlehub_core::ports::OrganisationPort>, CoreError> {
        self.orgs.as_ref().ok_or_else(|| {
            CoreError::Config("organisation listings need an organisation store".into())
        })
    }

    /// The Rust twin of the explore listing's SQL gate for one package —
    /// `local_visibility_predicate_at` AND `readable_predicate` — which
    /// `pg_organisations` checks against the Postgres store row for row.
    async fn package_visible(
        &self,
        viewer: &ExploreViewer,
        readable: &[ReadableScope],
        registry: &str,
        name: &str,
    ) -> Result<bool, CoreError> {
        let gate = viewer.is_admin
            || match self.get_visibility(registry, name).await? {
                Visibility::Public => true,
                Visibility::Internal => viewer.is_authenticated,
                // Grants-only, and this gate reads no grant: never (RFC 0015 §4.5).
                Visibility::Private => false,
                Visibility::Team => {
                    let orgs = self.org_store()?;
                    match orgs.find_namespace(registry, name).await? {
                        Some(ns) => {
                            let subjects = viewer.member_subjects();
                            orgs.members(&ns.slug)
                                .await?
                                .iter()
                                .any(|m| subjects.contains(&member_subject_key(&m.subject)))
                        }
                        None => false,
                    }
                }
            };
        Ok(gate && readable_in(readable, registry, name))
    }
}

#[async_trait]
impl TeamNamespacePort for InMemoryTeamNamespaceStore {
    async fn find_namespace(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Option<TeamNamespace>, CoreError> {
        let map = self.namespaces.read().await;
        let best = map
            .iter()
            .filter(|((reg, _prefix), ns)| {
                // `TeamNamespace::covers`, not a fourth spelling of it. The
                // key carries the prefix and the value carries the separator, so
                // the match has to come from the value.
                reg == registry && ns.covers(package)
            })
            .max_by_key(|((_, prefix), _)| prefix.len());
        Ok(best.map(|(_, ns)| ns.clone()))
    }

    async fn list_namespaces(&self, registry: &str) -> Result<Vec<TeamNamespace>, CoreError> {
        let map = self.namespaces.read().await;
        let mut result: Vec<TeamNamespace> = map
            .iter()
            .filter(|((reg, _), _)| reg == registry)
            .map(|(_, ns)| ns.clone())
            .collect();
        result.sort_by(|a, b| a.prefix.cmp(&b.prefix));
        Ok(result)
    }

    async fn claim_namespace(&self, ns: TeamNamespace) -> Result<(), CoreError> {
        let mut map = self.namespaces.write().await;
        let key = (ns.registry.clone(), ns.prefix.clone());
        if map.contains_key(&key) {
            return Err(CoreError::Conflict(format!(
                "namespace '{}' in registry '{}' is already claimed",
                ns.prefix, ns.registry
            )));
        }
        map.insert(key, ns);
        Ok(())
    }

    async fn release_namespace(&self, registry: &str, prefix: &str) -> Result<(), CoreError> {
        let mut map = self.namespaces.write().await;
        map.remove(&(registry.to_owned(), prefix.to_owned()));
        Ok(())
    }

    async fn set_visibility(
        &self,
        registry: &str,
        package: &str,
        vis: Visibility,
    ) -> Result<(), CoreError> {
        let mut map = self.visibility.write().await;
        map.insert((registry.to_owned(), package.to_owned()), vis);
        Ok(())
    }

    async fn get_visibility(&self, registry: &str, package: &str) -> Result<Visibility, CoreError> {
        let map = self.visibility.read().await;
        Ok(map
            .get(&(registry.to_owned(), package.to_owned()))
            .cloned()
            .unwrap_or(Visibility::Public))
    }

    async fn list_namespaces_for_groups(
        &self,
        groups: &[String],
    ) -> Result<Vec<TeamNamespace>, CoreError> {
        let map = self.namespaces.read().await;
        let mut result: Vec<TeamNamespace> = map
            .values()
            .filter(|ns| groups.contains(&ns.group_id))
            .cloned()
            .collect();
        result.sort_by(|a, b| a.registry.cmp(&b.registry).then(a.prefix.cmp(&b.prefix)));
        Ok(result)
    }

    /// Queries `backend` for published packages whose name matches `prefix`
    /// exactly or as a `prefix/...` path segment. Returns an empty list when
    /// no backend was wired via [`Self::with_backend`].
    async fn list_packages_in_namespace(
        &self,
        registry: &str,
        prefix: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<NamespacePackage>, CoreError> {
        let Some(backend) = &self.backend else {
            return Ok(vec![]);
        };
        let claim = self.claim_for(registry, prefix).await;
        let all_names = backend.list_package_names(registry).await?;
        let mut matching: Vec<NamespacePackage> = vec![];
        for name in all_names {
            if !namespace_matches(&name, &claim) {
                continue;
            }
            let versions = backend.get_versions(registry, &name).await?;
            let vis = self.get_visibility(registry, &name).await?;
            for pkg in versions {
                matching.push(NamespacePackage {
                    name: pkg.name,
                    version: pkg.version,
                    visibility: vis,
                    published_by: pkg.published_by.unwrap_or_default(),
                    published_at: pkg.published_at,
                    yanked: pkg.yanked,
                });
            }
        }
        matching.sort_by(|a, b| a.name.cmp(&b.name).then(a.version.cmp(&b.version)));
        let start = offset as usize;
        let end = (offset + limit) as usize;
        Ok(matching
            .into_iter()
            .skip(start)
            .take(end.saturating_sub(start))
            .collect())
    }

    /// Counts published versions across packages matching `prefix`, via the
    /// same backend query as [`Self::list_packages_in_namespace`].
    async fn count_packages_in_namespace(
        &self,
        registry: &str,
        prefix: &str,
    ) -> Result<u64, CoreError> {
        let Some(backend) = &self.backend else {
            return Ok(0);
        };
        let claim = self.claim_for(registry, prefix).await;
        let all_names = backend.list_package_names(registry).await?;
        let mut total = 0u64;
        for name in all_names {
            if !namespace_matches(&name, &claim) {
                continue;
            }
            total += backend.get_versions(registry, &name).await?.len() as u64;
        }
        Ok(total)
    }

    async fn visible_orgs(
        &self,
        viewer: &ExploreViewer,
        readable: &[ReadableScope],
        only: Option<&str>,
        limit: u64,
        offset: u64,
    ) -> Result<(Vec<String>, u64), CoreError> {
        let orgs = self.org_store()?;
        let subjects = viewer.member_subjects();
        let mut visible = Vec::new();
        for org in orgs.list_orgs().await? {
            if only.is_some_and(|o| o != org.slug) {
                continue;
            }
            let member = orgs
                .members(&org.slug)
                .await?
                .iter()
                .any(|m| subjects.contains(&member_subject_key(&m.subject)));
            if viewer.is_admin
                || member
                || self
                    .org_packages(&org.slug, None, viewer, readable, 0, 0)
                    .await?
                    .1
                    > 0
            {
                visible.push(org.slug);
            }
        }
        visible.sort();
        let total = visible.len() as u64;
        Ok((
            visible
                .into_iter()
                .skip(offset as usize)
                .take(limit as usize)
                .collect(),
            total,
        ))
    }

    async fn org_packages(
        &self,
        slug: &str,
        registry: Option<&str>,
        viewer: &ExploreViewer,
        readable: &[ReadableScope],
        limit: u64,
        offset: u64,
    ) -> Result<(Vec<OrgPackage>, u64), CoreError> {
        let orgs = self.org_store()?;
        let Some(backend) = &self.backend else {
            return Ok((Vec::new(), 0));
        };
        let mut rows: std::collections::BTreeMap<(String, String), OrgPackage> = Default::default();
        for ns in orgs.namespaces(slug).await? {
            if registry.is_some_and(|r| r != ns.registry) {
                continue;
            }
            let all = orgs.all_namespaces(&ns.registry).await?;
            for name in backend.list_package_names(&ns.registry).await? {
                if !ns.owns(&name, &all)
                    || !self
                        .package_visible(viewer, readable, &ns.registry, &name)
                        .await?
                {
                    continue;
                }
                let newest = backend
                    .get_versions(&ns.registry, &name)
                    .await?
                    .into_iter()
                    .max_by_key(|p| p.published_at);
                if let Some(p) = newest {
                    rows.insert(
                        (ns.registry.clone(), name.clone()),
                        OrgPackage {
                            registry: ns.registry.clone(),
                            name,
                            latest: p.version,
                            visibility: self.get_visibility(&ns.registry, &p.name).await?,
                            updated: p.published_at,
                        },
                    );
                }
            }
        }
        let total = rows.len() as u64;
        Ok((
            rows.into_values()
                .skip(offset as usize)
                .take(limit as usize)
                .collect(),
            total,
        ))
    }

    async fn org_package_counts(&self, slugs: &[String]) -> Result<Vec<(String, u64)>, CoreError> {
        let everyone = ExploreViewer {
            is_admin: true,
            ..Default::default()
        };
        let mut out = Vec::new();
        for slug in slugs {
            let (_, n) = self.org_packages(slug, None, &everyone, &[], 0, 0).await?;
            if n > 0 {
                out.push((slug.clone(), n));
            }
        }
        Ok(out)
    }

    async fn namespace_packages(&self, ns: &OrgNamespace) -> Result<Vec<OrgPackage>, CoreError> {
        let Some(backend) = &self.backend else {
            return Ok(Vec::new());
        };
        // No organisation store: nothing nests, as `claim_for` reads it.
        let all = match &self.orgs {
            Some(orgs) => orgs.all_namespaces(&ns.registry).await?,
            None => Vec::new(),
        };
        let mut out = Vec::new();
        for name in backend.list_package_names(&ns.registry).await? {
            if !ns.owns(&name, &all) {
                continue;
            }
            let newest = backend
                .get_versions(&ns.registry, &name)
                .await?
                .into_iter()
                .max_by_key(|p| p.published_at);
            if let Some(p) = newest {
                out.push(OrgPackage {
                    registry: ns.registry.clone(),
                    visibility: self.get_visibility(&ns.registry, &name).await?,
                    name,
                    latest: p.version,
                    updated: p.published_at,
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}

/// A package `name` belongs to `ns`.
///
/// Delegates to [`TeamNamespace::covers`] rather than reimplementing it: this was
/// a fourth copy of the rule, hardcoded to `/`, and §6.3 requires every copy to
/// agree character for character.
fn namespace_matches(name: &str, ns: &TeamNamespace) -> bool {
    ns.covers(name)
}

#[cfg(test)]
mod tests {
    use batlehub_core::{
        entities::{TeamNamespace, Visibility},
        ports::TeamNamespacePort,
    };

    use super::InMemoryTeamNamespaceStore;

    fn ns(registry: &str, prefix: &str, group: &str) -> TeamNamespace {
        TeamNamespace {
            registry: registry.to_owned(),
            prefix: prefix.to_owned(),
            group_id: group.to_owned(),
            claimed_by: None,
            separator: '/',
        }
    }

    #[tokio::test]
    async fn claim_and_find_namespace() {
        let store = InMemoryTeamNamespaceStore::new();
        store
            .claim_namespace(ns("reg", "frontend", "fe-team"))
            .await
            .unwrap();

        let found = store
            .find_namespace("reg", "frontend/my-lib")
            .await
            .unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().prefix, "frontend");
    }

    #[tokio::test]
    async fn find_namespace_exact_match() {
        let store = InMemoryTeamNamespaceStore::new();
        store
            .claim_namespace(ns("reg", "tools", "tools-team"))
            .await
            .unwrap();
        let found = store.find_namespace("reg", "tools").await.unwrap();
        assert!(found.is_some());
    }

    #[tokio::test]
    async fn find_namespace_no_match() {
        let store = InMemoryTeamNamespaceStore::new();
        store
            .claim_namespace(ns("reg", "frontend", "fe-team"))
            .await
            .unwrap();
        let found = store
            .find_namespace("reg", "backend/service")
            .await
            .unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn find_namespace_longest_prefix_wins() {
        let store = InMemoryTeamNamespaceStore::new();
        store
            .claim_namespace(ns("reg", "a", "team-a"))
            .await
            .unwrap();
        store
            .claim_namespace(ns("reg", "a/b", "team-b"))
            .await
            .unwrap();
        let found = store.find_namespace("reg", "a/b/c").await.unwrap().unwrap();
        assert_eq!(found.prefix, "a/b");
    }

    #[tokio::test]
    async fn claim_conflict() {
        let store = InMemoryTeamNamespaceStore::new();
        store
            .claim_namespace(ns("reg", "frontend", "fe-team"))
            .await
            .unwrap();
        let result = store.claim_namespace(ns("reg", "frontend", "other")).await;
        assert!(matches!(
            result,
            Err(batlehub_core::error::CoreError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn release_namespace_silent_on_missing() {
        let store = InMemoryTeamNamespaceStore::new();
        store.release_namespace("reg", "nope").await.unwrap();
    }

    #[tokio::test]
    async fn release_then_not_found() {
        let store = InMemoryTeamNamespaceStore::new();
        store
            .claim_namespace(ns("reg", "frontend", "fe-team"))
            .await
            .unwrap();
        store.release_namespace("reg", "frontend").await.unwrap();
        assert!(store
            .find_namespace("reg", "frontend/x")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn set_and_get_visibility() {
        let store = InMemoryTeamNamespaceStore::new();
        assert_eq!(
            store.get_visibility("reg", "pkg").await.unwrap(),
            Visibility::Public
        );
        store
            .set_visibility("reg", "pkg", Visibility::Internal)
            .await
            .unwrap();
        assert_eq!(
            store.get_visibility("reg", "pkg").await.unwrap(),
            Visibility::Internal
        );
    }

    #[tokio::test]
    async fn list_namespaces_sorted_by_prefix() {
        let store = InMemoryTeamNamespaceStore::new();
        store
            .claim_namespace(ns("reg", "z-pkg", "t1"))
            .await
            .unwrap();
        store
            .claim_namespace(ns("reg", "a-pkg", "t2"))
            .await
            .unwrap();
        let list = store.list_namespaces("reg").await.unwrap();
        assert_eq!(list[0].prefix, "a-pkg");
        assert_eq!(list[1].prefix, "z-pkg");
    }

    #[tokio::test]
    async fn list_namespaces_for_groups() {
        let store = InMemoryTeamNamespaceStore::new();
        store
            .claim_namespace(ns("reg", "frontend", "fe-team"))
            .await
            .unwrap();
        store
            .claim_namespace(ns("reg", "backend", "be-team"))
            .await
            .unwrap();
        store
            .claim_namespace(ns("reg2", "infra", "fe-team"))
            .await
            .unwrap();

        let result = store
            .list_namespaces_for_groups(&["fe-team".to_owned()])
            .await
            .unwrap();
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|ns| ns.group_id == "fe-team"));
    }
}
