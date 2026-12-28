//! RFC 0015-bis: organisations — the service behind `/api/v1/orgs`, and the
//! free functions the local-registry write gate and the `team` visibility check
//! call.
//!
//! Every rule of §4.2 and §4.3 lives here and not in a handler, so the console,
//! the CLI and the old-route adapters cannot disagree about them.

use std::sync::Arc;
use std::time::Duration;

use crate::entities::organisation::{
    validate_text, MEMBERS_MAX, NAMESPACES_MAX, ORGS_PER_CREATOR_MAX,
};
use crate::entities::{
    group_member_subject, group_name_key, member_subject_candidates, member_subject_key,
    parse_member_subject, roles_of, slug_with_suffix, slugify, validate_slug, AccessAction,
    AccessEvent, AccessResult, Action, CallerNet, ExploreViewer, Identity, OrgMember, OrgNamespace,
    OrgPackage, OrgRole, Organisation, PackageId, RegistryKind, Visibility,
};
use crate::error::CoreError;
use crate::ports::{
    ClusterStatePort, OrgDump, OrganisationPort, OwnershipPort, PackageRepository,
    TeamNamespacePort, UserTokenRepository,
};
use crate::services::hot_config::HotConfigLock;
use crate::services::org_grants::OrgSnapshot;

/// The most a membership or ownership lookup on a write path may take (§6.1).
const STORE_TIMEOUT: Duration = Duration::from_secs(2);
/// Cluster-sync topic the snapshot rebuild rides (§5.2).
pub const ORGS_TOPIC: &str = "orgs";
/// How many `<base>--<n>` slugs a claim-born organisation tries before giving up.
const SLUG_ATTEMPTS: usize = 100;

async fn timed<T>(
    f: impl std::future::Future<Output = Result<T, CoreError>>,
) -> Result<T, CoreError> {
    match tokio::time::timeout(STORE_TIMEOUT, f).await {
        Ok(r) => r,
        Err(_) => Err(CoreError::Database(
            "organisation store did not answer in time".into(),
        )),
    }
}

// ── The write gate, `team` visibility ────────────────────────────────────────

pub async fn org_store(hot: &HotConfigLock) -> Option<Arc<dyn OrganisationPort>> {
    hot.read().await.org_store.clone()
}

/// The namespace an organisation owns that covers `package`, if any.
pub async fn attached_namespace(
    hot: &HotConfigLock,
    registry: &str,
    package: &str,
) -> Result<Option<OrgNamespace>, CoreError> {
    let Some(store) = org_store(hot).await else {
        return Ok(None);
    };
    timed(store.find_namespace(registry, package)).await
}

/// RFC 0015-bis §4.2 *Writes are exclusive to the organisation*: the successor of
/// `check_namespace_membership`. Runs after the resolver passed `action` and only
/// ever refuses. `Ok(Some(ns))` is the attached namespace the package lies under.
///
/// A store error or a slow store is a `Database` error (`503`): never a pass.
pub async fn org_write_gate(
    hot: &HotConfigLock,
    ownership: Option<&dyn OwnershipPort>,
    package_id: &PackageId,
    identity: &Identity,
    action: Action,
) -> Result<Option<OrgNamespace>, CoreError> {
    let (registry, package) = (package_id.registry.as_str(), package_id.name.as_str());
    let Some(store) = org_store(hot).await else {
        return Ok(None);
    };
    let Some(ns) = timed(store.find_namespace(registry, package)).await? else {
        return Ok(None);
    };
    if identity.is_admin() {
        return Ok(Some(ns));
    }
    let members = timed(store.members(&ns.slug)).await?;
    let role = roles_of(&members, identity);
    if role.is_some_and(OrgRole::is_writing) {
        return Ok(Some(ns));
    }
    // The release bot the estate wrote down explicitly, for this verb: a TOML
    // grant on the namespace node itself, or a package or version grant.
    let owners: Vec<crate::entities::SubjectMatcher> = match ownership {
        Some(o) => timed(o.list_owners(registry, package))
            .await?
            .iter()
            .filter_map(|e| {
                crate::services::ownership_grants::subject_for_owner(
                    &e.principal_type,
                    &e.principal_id,
                )
            })
            .collect(),
        None => Vec::new(),
    };
    let path = crate::services::authz::explicit_write_path(hot, &ns, package_id, &owners).await?;
    let subject = crate::entities::Subject::Identity(identity.clone());
    if crate::entities::resolve(&path, &subject).holds(action) {
        return Ok(Some(ns));
    }
    metrics::counter!(
        "batlehub_org_write_refusals_total",
        "reason" => if role.is_some() { "role" } else { "not_member" }
    )
    .increment(1);
    tracing::info!(
        org = %ns.slug, registry, "organisation write refused: caller is not a writing member"
    );
    Err(CoreError::access_denied(format!(
        "'{}' belongs to an organisation you cannot publish to; ask one of its owners",
        ns.prefix
    )))
}

/// `team` visibility under organisations: readable by a member of the
/// organisation owning the covering namespace, in any role. Outside any attached
/// namespace it is admins only (the caller has already returned for admins).
pub async fn check_team_visibility_orgs(
    store: &dyn OrganisationPort,
    registry: &str,
    package: &str,
    identity: &Identity,
) -> Result<(), CoreError> {
    match timed(store.find_namespace(registry, package)).await? {
        Some(ns) => {
            let members = timed(store.members(&ns.slug)).await?;
            if roles_of(&members, identity).is_some() {
                Ok(())
            } else {
                Err(CoreError::credential_denied(
                    "package visibility is 'organisation'; you must be a member of the owning organisation",
                ))
            }
        }
        None => Err(CoreError::AccessDenied(
            "package visibility is 'team' but it lies outside any organisation's namespace; access denied"
                .into(),
        )),
    }
}

/// A member subject as a person reads it: `user:oidc:alice` is `alice`; a group
/// keeps its provider.
fn display_subject(subject: &str) -> &str {
    match subject.strip_prefix("user:") {
        Some(p) => p.split_once(':').map_or(p, |(_, id)| id),
        // `group::platform` (no provider) reads `platform`, not `:platform`.
        None => subject
            .strip_prefix("group:")
            .map_or(subject, |g| g.strip_prefix(':').unwrap_or(g)),
    }
}

/// The wider-than check of §4.2: `a` is wider than `b`.
pub fn wider_than(a: Visibility, b: Visibility) -> bool {
    a < b
}

// ── The service ──────────────────────────────────────────────────────────────

/// What the handler knows about a registry and the core does not.
#[derive(Debug, Clone, Copy)]
pub struct RegistryFacts {
    pub kind: RegistryKind,
    /// `local` or `hybrid`.
    pub local_mode: bool,
}

#[derive(Debug, Clone)]
pub struct OrgSummary {
    pub org: Organisation,
    pub owners: usize,
    pub namespaces: Vec<NamespaceView>,
    /// The caller's strongest role, when it has one.
    pub role: Option<OrgRole>,
    /// Every package under its namespaces: `/me/orgs` and the admin list.
    pub packages: Option<u64>,
    /// Packages whose owner rows survive under it (§13): the admin list.
    pub owner_rows_left: Option<u64>,
}

/// What the operator's TOML says at an attached namespace (§4.3 warnings, §4.5
/// *Set in config*). Read from the hot config, never from the database.
#[derive(Debug, Clone, PartialEq)]
pub struct OperatorFacts {
    /// The narrowest default an owner may pick here: the TOML tiers' visibility.
    pub visibility_floor: Visibility,
    /// `grants = {}` at this prefix: the org's roles grant nothing here. A seal
    /// above it does not cut them (RFC 0015 §4.3: a seal cuts what is above it).
    pub sealed: bool,
    /// `org_grants = false` on this prefix's block.
    pub org_grants_off: bool,
    /// The gate overrides of the namespace blocks covering it, `gate key=value`.
    pub rules: Vec<String>,
}

/// An attached namespace, with the operator's facts for a member or an admin.
#[derive(Debug, Clone)]
pub struct NamespaceView {
    pub ns: OrgNamespace,
    /// `None` for a caller who is neither (a reader of a package).
    pub operator: Option<OperatorFacts>,
}

/// A member row, with what the server can tell about it (§4.4, §4.5).
#[derive(Debug, Clone)]
pub struct MemberView {
    pub member: OrgMember,
    /// A `group:` member: whether a personal access token has ever carried it,
    /// the only place groups are recorded. `None` for a user, or when unknown.
    pub seen: Option<bool>,
    /// A `user:` member, for an owner or admin: the org's group members a live
    /// token of that user carries, which keep it in after a removal. `None`
    /// when not asked or unknown; a membership only a sign-in carries is not
    /// recorded anywhere, so an empty list is "none known", not "none".
    pub via_groups: Option<Vec<String>>,
}

/// §4.2 rule 6: a seal (`grants = {}`) at `ns`'s prefix or above it.
fn sealed_at(g: &crate::entities::RegistryGrants, ns: &OrgNamespace) -> bool {
    g.namespaces.iter().any(|(p, n)| {
        n.grants
            .as_ref()
            .is_some_and(crate::entities::GrantMap::is_sealed)
            && ns.overlaps(p)
            && crate::entities::namespace_matches(g.kind, p, &ns.prefix)
    })
}

/// Whether a seal cuts the organisation's role grants at `ns` itself, as the
/// resolver places them (`path_with_orgs`): the org node sits before the first
/// TOML namespace at least as deep (`org_slot`), so only a seal at the prefix
/// cuts it. A seal above it is cut off by the node, not the other way round;
/// one deeper cuts only its own subtree.
fn seal_cuts_roles(g: &crate::entities::RegistryGrants, ns: &OrgNamespace) -> bool {
    let on_path: Vec<&(String, crate::entities::Node)> = g
        .namespaces
        .iter()
        .filter(|(p, _)| crate::entities::namespace_matches(g.kind, p, &ns.prefix))
        .collect();
    let slot =
        crate::services::org_grants::org_slot(on_path.iter().map(|(p, _)| p.as_str()), &ns.prefix);
    on_path[slot..].iter().any(|(_, n)| {
        n.grants
            .as_ref()
            .is_some_and(crate::entities::GrantMap::is_sealed)
    })
}

/// A gate override as the Settings tab prints it: `release_age min_age_secs=0`.
fn rule_line(r: &crate::entities::RuleOverride) -> String {
    let mut out = r.gate.clone();
    if let Some(obj) = r.settings.as_object() {
        for (k, v) in obj.iter().filter(|(k, _)| k.as_str() != "kind") {
            let v = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
            out.push_str(&format!(" {k}={v}"));
        }
    }
    out
}

pub struct OrgService {
    pub store: Arc<dyn OrganisationPort>,
    hot: HotConfigLock,
    ownership: Option<Arc<dyn OwnershipPort>>,
    packages: Option<Arc<dyn TeamNamespacePort>>,
    audit: Option<Arc<dyn PackageRepository>>,
    cluster: Option<Arc<dyn ClusterStatePort>>,
    tokens: Option<Arc<dyn UserTokenRepository>>,
    /// The explore listing's cache, whose `team` rows are cut per membership.
    explore: Option<Arc<crate::services::ExploreCache>>,
    /// One writer at a time rebuilds the snapshot, so two concurrent writes both
    /// end with the same, current one.
    rebuild: tokio::sync::Mutex<()>,
}

impl OrgService {
    pub fn new(store: Arc<dyn OrganisationPort>, hot: HotConfigLock) -> Self {
        Self {
            store,
            hot,
            ownership: None,
            packages: None,
            audit: None,
            cluster: None,
            tokens: None,
            explore: None,
            rebuild: tokio::sync::Mutex::new(()),
        }
    }

    pub fn with_ownership(mut self, o: Arc<dyn OwnershipPort>) -> Self {
        self.ownership = Some(o);
        self
    }
    pub fn with_packages(mut self, p: Arc<dyn TeamNamespacePort>) -> Self {
        self.packages = Some(p);
        self
    }
    pub fn with_audit(mut self, a: Arc<dyn PackageRepository>) -> Self {
        self.audit = Some(a);
        self
    }
    pub fn with_cluster(mut self, c: Arc<dyn ClusterStatePort>) -> Self {
        self.cluster = Some(c);
        self
    }
    /// The personal access tokens' recorded groups (§4.4 "not seen yet").
    pub fn with_tokens(mut self, t: Arc<dyn UserTokenRepository>) -> Self {
        self.tokens = Some(t);
        self
    }
    /// The explore cache [`Self::rebuild`] flushes.
    pub fn with_explore_cache(mut self, c: Arc<crate::services::ExploreCache>) -> Self {
        self.explore = Some(c);
        self
    }

    // ── snapshot ────────────────────────────────────────────────────────────

    /// Rebuild the snapshot from a full read of the tables and swap it in.
    pub async fn rebuild(&self) -> Result<(), CoreError> {
        let _one_at_a_time = self.rebuild.lock().await;
        let dump = self.store.dump().await?;
        let orgs_gauge = dump.orgs.len() as f64;
        let members_gauge = dump.members.len() as f64;
        let (grants, documents) = {
            let hot = self.hot.read().await;
            (hot.org_grants.clone(), hot.document_cache.clone())
        };
        let new = OrgSnapshot::build(&dump);
        // `team` documents are cut per membership: any org change can move one.
        let mut touched: Vec<String> = grants.snapshot().registries().cloned().collect();
        touched.extend(new.registries().cloned());
        grants.replace(new);
        if let Some(cache) = documents {
            touched.sort();
            touched.dedup();
            for registry in &touched {
                cache.invalidate_registry(registry).await;
            }
        }
        // So are explore's `team` rows, keyed on the viewer and not on the
        // membership. Here and not in `changed`, so every replica's rebuild on
        // the `orgs` bump flushes its own: no further announcement needed.
        if let Some(explore) = &self.explore {
            explore.invalidate_local(None).await;
        }
        metrics::gauge!("batlehub_orgs").set(orgs_gauge);
        metrics::gauge!("batlehub_org_members").set(members_gauge);
        Ok(())
    }

    /// Bring every attached prefix to its registry's canonical spelling, as
    /// [`Self::attach`] stores it. Migration 076 copied the claims as typed and
    /// cannot do this itself: the registry kind lives in the TOML, not the
    /// database. Run at startup, before the first [`Self::rebuild`]. A prefix
    /// whose canonical twin is already attached is put back as it was.
    pub async fn canonicalise_prefixes(&self) -> Result<(), CoreError> {
        let kinds: std::collections::HashMap<String, RegistryKind> = self
            .hot
            .read()
            .await
            .grants
            .iter()
            .map(|(r, g)| (r.clone(), g.kind))
            .collect();
        for ns in self.store.dump().await?.namespaces {
            let Some(kind) = kinds.get(&ns.registry) else {
                continue;
            };
            let canonical = kind.canonical_package_name(&ns.prefix).into_owned();
            if canonical == ns.prefix {
                continue;
            }
            // `false`: another replica starting at the same time moved it first.
            if !self
                .store
                .detach_namespace(&ns.registry, &ns.prefix)
                .await?
            {
                continue;
            }
            let renamed = OrgNamespace {
                prefix: canonical,
                ..ns.clone()
            };
            if let Err(e) = self.store.attach_namespace(renamed).await {
                tracing::error!(
                    error = %e, org = %ns.slug, registry = %ns.registry, prefix = %ns.prefix,
                    "a migrated namespace could not take its canonical spelling; it covers nothing until detached and attached again"
                );
                self.store.attach_namespace(ns).await?;
            }
        }
        Ok(())
    }

    /// After every org write: rebuild here, tell the other replicas.
    async fn changed(&self) {
        if let Err(e) = self.rebuild().await {
            tracing::warn!(error = %e, "organisation snapshot rebuild failed");
        }
        if let Some(c) = &self.cluster {
            if let Err(e) = c.bump(ORGS_TOPIC).await {
                tracing::warn!(error = %e, "organisation cluster bump failed");
            }
        }
    }

    async fn audit(
        &self,
        caller: &Identity,
        net: &CallerNet,
        action: AccessAction,
        package_id: Option<PackageId>,
        detail: String,
    ) {
        let Some(repo) = &self.audit else { return };
        let event = AccessEvent {
            action_raw: None,
            reason_code: None,
            id: uuid::Uuid::new_v4(),
            user_id: caller.user_id.clone(),
            user_role: caller.role.clone(),
            package_id,
            action,
            result: AccessResult::Allowed,
            timestamp: chrono::Utc::now(),
            ip_address: net.ip.clone(),
            user_agent: net.user_agent.clone(),
            throttled_count: None,
            detail: Some(detail),
        };
        if let Err(e) = repo.record_access(event).await {
            tracing::warn!(error = %e, "failed to record organisation audit event");
        }
    }

    // ── reads ───────────────────────────────────────────────────────────────

    async fn role_in(&self, slug: &str, caller: &Identity) -> Result<Option<OrgRole>, CoreError> {
        let members = self.store.members(slug).await?;
        Ok(roles_of(&members, caller))
    }

    fn package_port(&self) -> Result<&Arc<dyn TeamNamespacePort>, CoreError> {
        self.packages.as_ref().ok_or_else(|| {
            CoreError::Config("organisation listings need the local package store".into())
        })
    }

    /// The grant tier's per-package gate, as the scopes the listing queries
    /// apply (TD-0007 M1), for every registry with a configured hierarchy: a
    /// registry without one reads everything, as `readable_packages_in` says.
    /// A set that cannot be built admits nothing there, as on the explore path.
    async fn readable_scopes(
        &self,
        caller: &Identity,
        registries: Option<Vec<String>>,
    ) -> Vec<crate::entities::ReadableScope> {
        let registries = match registries {
            Some(r) => r,
            None => self.hot.read().await.grants.keys().cloned().collect(),
        };
        let mut scopes = Vec::new();
        for registry in registries {
            match crate::services::local_registry::readable_packages_in(
                &self.hot,
                &registry,
                caller,
                Action::ReleasesRead,
            )
            .await
            {
                Ok((set, _)) => scopes.extend(set.scope(&registry)),
                Err(_) => scopes.push(crate::entities::ReadableScope::nothing(&registry)),
            }
        }
        scopes
    }

    /// The scopes for one organisation's registries only.
    async fn org_scopes(
        &self,
        caller: &Identity,
        slug: &str,
    ) -> Result<Vec<crate::entities::ReadableScope>, CoreError> {
        let mut registries: Vec<String> = self
            .store
            .namespaces(slug)
            .await?
            .into_iter()
            .map(|ns| ns.registry)
            .collect();
        registries.sort();
        registries.dedup();
        Ok(self.readable_scopes(caller, Some(registries)).await)
    }

    /// Every package the organisation owns, one row each: all of them, never a
    /// page, since the default-visibility apply reports what it did to the set.
    async fn scan_packages(&self, slug: &str) -> Result<Vec<OrgPackage>, CoreError> {
        let Some(port) = &self.packages else {
            return Ok(Vec::new());
        };
        let mut by_key: std::collections::BTreeMap<(String, String), OrgPackage> =
            Default::default();
        for ns in self.store.namespaces(slug).await? {
            for row in port.namespace_packages(&ns).await? {
                let key = (row.registry.clone(), row.name.clone());
                match by_key.get(&key) {
                    Some(old) if old.updated >= row.updated => {}
                    _ => {
                        by_key.insert(key, row);
                    }
                }
            }
        }
        Ok(by_key.into_values().collect())
    }

    /// The organisation and the caller's role in it, or `None` when the page is
    /// not visible to the caller (member, admin, or a reader of a package).
    pub async fn page(
        &self,
        caller: &Identity,
        slug: &str,
    ) -> Result<Option<(Organisation, Option<OrgRole>)>, CoreError> {
        if validate_slug(slug).is_err() {
            return Ok(None);
        }
        let Some(org) = self.store.get_org(slug).await? else {
            return Ok(None);
        };
        let role = self.role_in(slug, caller).await?;
        if role.is_some() || caller.is_admin() {
            return Ok(Some((org, role)));
        }
        // The listing's own query, narrowed to this slug: one rule for both.
        let readable = self.org_scopes(caller, slug).await?;
        let (hit, _) = self
            .package_port()?
            .visible_orgs(
                &ExploreViewer::for_identity(caller),
                &readable,
                Some(slug),
                1,
                0,
            )
            .await?;
        Ok((!hit.is_empty()).then_some((org, role)))
    }

    fn not_found(slug: &str) -> CoreError {
        let _ = slug;
        // One body for an unknown and a hidden slug: the page is not an oracle.
        CoreError::NotFound("organisation not found".into())
    }

    pub async fn visible(
        &self,
        caller: &Identity,
        slug: &str,
    ) -> Result<(Organisation, Option<OrgRole>), CoreError> {
        self.page(caller, slug)
            .await?
            .ok_or_else(|| Self::not_found(slug))
    }

    /// `slugs` as listing rows, with the caller's role in each: two reads in all.
    async fn summaries(
        &self,
        caller: &Identity,
        slugs: &[String],
    ) -> Result<Vec<OrgSummary>, CoreError> {
        if slugs.is_empty() {
            return Ok(Vec::new());
        }
        let subjects =
            member_subject_candidates(caller.user_principal().as_deref(), &caller.groups);
        let mut roles: std::collections::BTreeMap<String, OrgRole> = Default::default();
        for (slug, m) in self.store.orgs_for_subjects(&subjects).await? {
            let e = roles.entry(slug).or_insert(m.role);
            *e = (*e).max(m.role);
        }
        let rows = self.store.org_rows(slugs).await?;
        let hot = self.hot.read().await;
        Ok(rows
            .into_iter()
            .map(|r| {
                let role = roles.get(&r.org.slug).copied();
                let insider = role.is_some() || caller.is_admin();
                OrgSummary {
                    namespaces: Self::views(&hot, r.namespaces, insider),
                    role,
                    owners: r.owners,
                    org: r.org,
                    packages: None,
                    owner_rows_left: None,
                }
            })
            .collect())
    }

    /// The operator's facts at `ns`, from the hot config already read.
    fn facts(hot: &crate::services::hot_config::HotConfig, ns: &OrgNamespace) -> OperatorFacts {
        let grants = hot.grants.get(&ns.registry);
        let tiers = hot.policy_tiers.get(&ns.registry);
        let mut rules: std::collections::BTreeMap<String, String> = Default::default();
        for (p, node) in tiers.map_or(&[][..], |t| &t.namespaces[..]) {
            if tiers.is_some_and(|t| crate::entities::namespace_matches(t.kind, p, &ns.prefix)) {
                // Config order, the deepest-wins order: a later block replaces a gate.
                for r in &node.rules {
                    rules.insert(r.gate.clone(), rule_line(r));
                }
            }
        }
        OperatorFacts {
            visibility_floor: tiers.map_or(Visibility::Public, |t| {
                t.path_for(&ns.prefix).resolve().visibility
            }),
            sealed: grants.is_some_and(|g| seal_cuts_roles(g, ns)),
            org_grants_off: grants.is_some_and(|g| {
                g.namespaces
                    .iter()
                    .any(|(p, n)| n.org_grants_off && *p == ns.prefix)
            }),
            rules: rules.into_values().collect(),
        }
    }

    fn views(
        hot: &crate::services::hot_config::HotConfig,
        namespaces: Vec<OrgNamespace>,
        insider: bool,
    ) -> Vec<NamespaceView> {
        namespaces
            .into_iter()
            .map(|ns| NamespaceView {
                operator: insider.then(|| Self::facts(hot, &ns)),
                ns,
            })
            .collect()
    }

    /// The operator's facts at `ns` (the attach answer: its caller is an owner).
    pub async fn operator_facts(&self, ns: &OrgNamespace) -> OperatorFacts {
        Self::facts(&*self.hot.read().await, ns)
    }

    /// Per slug, the packages under its namespaces and, with `owner_rows`, the
    /// ones whose owner rows survive: one read each, whatever the row count.
    async fn add_counts(&self, out: &mut [OrgSummary], owner_rows: bool) -> Result<(), CoreError> {
        let slugs: Vec<String> = out.iter().map(|s| s.org.slug.clone()).collect();
        let packages: std::collections::HashMap<String, u64> = match &self.packages {
            Some(p) => p.org_package_counts(&slugs).await?.into_iter().collect(),
            None => Default::default(),
        };
        let left = match (&self.ownership, owner_rows) {
            (Some(o), true) => {
                let asked: Vec<OrgNamespace> = out
                    .iter()
                    .flat_map(|s| s.namespaces.iter().map(|v| v.ns.clone()))
                    .collect();
                self.owned_under(o, &asked).await?
            }
            _ => None,
        };
        for s in out {
            s.packages = Some(packages.get(&s.org.slug).copied().unwrap_or(0));
            if let Some(left) = &left {
                s.owner_rows_left = Some(left.get(&s.org.slug).copied().unwrap_or(0));
            }
        }
        Ok(())
    }

    /// Packages under `namespaces` whose owner rows survive, for the page of
    /// an owner or admin (§13's hand-over). `None` when the store cannot count.
    pub async fn owner_rows_left(
        &self,
        namespaces: &[OrgNamespace],
    ) -> Result<Option<u64>, CoreError> {
        let Some(o) = &self.ownership else {
            return Ok(None);
        };
        Ok(self
            .owned_under(o, namespaces)
            .await?
            .map(|v| v.values().sum()))
    }

    /// [`OwnershipPort::owned_under`] for the organisations of `asked`, given
    /// every namespace of their registries: the longest prefix owns a package,
    /// so a nested organisation's packages are not counted under the outer one.
    async fn owned_under(
        &self,
        o: &Arc<dyn OwnershipPort>,
        asked: &[OrgNamespace],
    ) -> Result<Option<std::collections::HashMap<String, u64>>, CoreError> {
        let mut registries: Vec<&str> = asked.iter().map(|n| n.registry.as_str()).collect();
        registries.sort_unstable();
        registries.dedup();
        let mut all = Vec::new();
        for registry in registries {
            all.extend(self.store.all_namespaces(registry).await?);
        }
        Ok(o.owned_under(&all).await?.map(|v| {
            v.into_iter()
                .filter(|(slug, _)| asked.iter().any(|n| n.slug == *slug))
                .collect()
        }))
    }

    /// RFC 0015-bis §4.5 *Package page header*: the organisation owning
    /// `package`, only when the caller may see its page — the rule of
    /// `GET /api/v1/orgs/{slug}`, so the header is never an oracle (T8). The
    /// namespace comes from the snapshot: a link may lag a rebuild, a gate may not.
    pub async fn owning_org(
        &self,
        caller: &Identity,
        registry: &str,
        package: &str,
    ) -> Result<Option<Organisation>, CoreError> {
        let snapshot = self.hot.read().await.org_grants.snapshot();
        let Some(slug) = snapshot
            .find_namespace(registry, package)
            .map(|ns| ns.slug.clone())
        else {
            return Ok(None);
        };
        Ok(self.page(caller, &slug).await?.map(|(org, _)| org))
    }

    pub async fn summary(
        &self,
        caller: &Identity,
        org: Organisation,
        role: Option<OrgRole>,
    ) -> Result<OrgSummary, CoreError> {
        let members = self.store.members(&org.slug).await?;
        let namespaces = self.store.namespaces(&org.slug).await?;
        let insider = role.is_some() || caller.is_admin();
        Ok(OrgSummary {
            owners: members.iter().filter(|m| m.role == OrgRole::Owner).count(),
            namespaces: Self::views(&*self.hot.read().await, namespaces, insider),
            org,
            role,
            packages: None,
            owner_rows_left: None,
        })
    }

    /// One page of the organisations whose page the caller may see, and how
    /// many there are: visibility is decided by the store's query (§7.5).
    pub async fn list(
        &self,
        caller: &Identity,
        offset: u64,
        limit: u64,
    ) -> Result<(Vec<OrgSummary>, u64), CoreError> {
        let readable = if caller.is_admin() {
            Vec::new()
        } else {
            self.readable_scopes(caller, None).await
        };
        let (slugs, total) = self
            .package_port()?
            .visible_orgs(
                &ExploreViewer::for_identity(caller),
                &readable,
                None,
                limit,
                offset,
            )
            .await?;
        Ok((self.summaries(caller, &slugs).await?, total))
    }

    /// Every organisation, for the admin page; `owners == 0` is the worklist.
    pub async fn list_all(&self, caller: &Identity) -> Result<Vec<OrgSummary>, CoreError> {
        if !caller.is_admin() {
            return Err(CoreError::credential_denied("administrators only"));
        }
        let slugs: Vec<String> = self
            .store
            .list_orgs()
            .await?
            .into_iter()
            .map(|o| o.slug)
            .collect();
        let mut out = self.summaries(caller, &slugs).await?;
        // The admin page shows the worklist, not the admin's own memberships.
        for s in &mut out {
            s.role = None;
        }
        self.add_counts(&mut out, true).await?;
        Ok(out)
    }

    /// `/me/orgs`: where the caller is a member, with its role.
    pub async fn mine(&self, caller: &Identity) -> Result<Vec<OrgSummary>, CoreError> {
        let subjects =
            member_subject_candidates(caller.user_principal().as_deref(), &caller.groups);
        let mut slugs: Vec<String> = self
            .store
            .orgs_for_subjects(&subjects)
            .await?
            .into_iter()
            .map(|(slug, _)| slug)
            .collect();
        slugs.sort();
        slugs.dedup();
        let mut out = self.summaries(caller, &slugs).await?;
        // A member sees every package of its organisation (§4.2), so the total
        // is the caller's count.
        self.add_counts(&mut out, false).await?;
        Ok(out)
    }

    pub async fn members(
        &self,
        caller: &Identity,
        slug: &str,
    ) -> Result<Vec<MemberView>, CoreError> {
        let (_, role) = self.visible(caller, slug).await?;
        if role.is_none() && !caller.is_admin() {
            // A reader of a package may see the page, not the people.
            return Err(CoreError::credential_denied(
                "only members and administrators may list members",
            ));
        }
        let members = self.store.members(slug).await?;
        let manager = caller.is_admin() || role == Some(OrgRole::Owner);
        let (seen, via) = self.token_facts(&members, manager).await;
        Ok(members
            .into_iter()
            .map(|m| MemberView {
                seen: m
                    .is_group()
                    .then(|| {
                        seen.as_ref()
                            .map(|s| s.contains(&member_subject_key(&m.subject)))
                    })
                    .flatten(),
                via_groups: (!m.is_group())
                    .then(|| {
                        via.as_ref()
                            .map(|v| v.get(&m.subject).cloned().unwrap_or_default())
                    })
                    .flatten(),
                member: m,
            })
            .collect())
    }

    /// The two token reads behind [`MemberView`], two statements for the whole
    /// list: the group members' keys some token has carried, and (for a manager)
    /// per `user:` member the org's group members its live tokens carry. A
    /// failed read is "unknown", never "not seen": these are hints, and the
    /// member list must not go down with the token table.
    async fn token_facts(
        &self,
        members: &[OrgMember],
        manager: bool,
    ) -> (
        Option<std::collections::HashSet<String>>,
        Option<std::collections::HashMap<String, Vec<String>>>,
    ) {
        let Some(tokens) = &self.tokens else {
            return (None, None);
        };
        let groups: Vec<&OrgMember> = members.iter().filter(|m| m.is_group()).collect();
        let mut names: Vec<String> = groups.iter().map(|m| group_name_key(&m.subject)).collect();
        names.sort();
        names.dedup();
        let seen = match tokens.groups_on_tokens(&names).await {
            Ok(found) => found.map(|recorded| {
                recorded
                    .iter()
                    .flat_map(|g| member_subject_candidates(None, std::slice::from_ref(g)))
                    .collect()
            }),
            Err(e) => {
                tracing::warn!(error = %e, "could not read the groups recorded on tokens");
                None
            }
        };
        if !manager {
            return (seen, None);
        }
        let principals: Vec<String> = members
            .iter()
            .filter_map(|m| m.subject.strip_prefix("user:").map(str::to_owned))
            .collect();
        let via = match tokens.live_token_groups(&principals).await {
            Ok(found) => found.map(|pairs| {
                let mut out: std::collections::HashMap<String, Vec<String>> = Default::default();
                for (principal, group) in pairs {
                    let keys = member_subject_candidates(None, std::slice::from_ref(&group));
                    let entry = out.entry(format!("user:{principal}")).or_default();
                    for g in &groups {
                        if keys.contains(&member_subject_key(&g.subject))
                            && !entry.contains(&g.subject)
                        {
                            entry.push(g.subject.clone());
                        }
                    }
                }
                out
            }),
            Err(e) => {
                tracing::warn!(error = %e, "could not read the groups of live tokens");
                None
            }
        };
        (seen, via)
    }

    pub async fn namespaces(
        &self,
        caller: &Identity,
        slug: &str,
    ) -> Result<Vec<NamespaceView>, CoreError> {
        let (_, role) = self.visible(caller, slug).await?;
        let namespaces = self.store.namespaces(slug).await?;
        let insider = role.is_some() || caller.is_admin();
        Ok(Self::views(&*self.hot.read().await, namespaces, insider))
    }

    /// One page of the packages the caller may see, across registries, paged
    /// and filtered by the store's query. Members and admins see every package
    /// of the organisation, `private` ones included (§4.2).
    pub async fn packages(
        &self,
        caller: &Identity,
        slug: &str,
        registry: Option<&str>,
        offset: u64,
        limit: u64,
    ) -> Result<(Vec<OrgPackage>, u64), CoreError> {
        let (_, role) = self.visible(caller, slug).await?;
        let mut viewer = ExploreViewer::for_identity(caller);
        let readable = if role.is_some() || caller.is_admin() {
            viewer.is_admin = true;
            Vec::new()
        } else {
            self.org_scopes(caller, slug).await?
        };
        self.package_port()?
            .org_packages(slug, registry, &viewer, &readable, limit, offset)
            .await
    }

    // ── authorisation helpers ───────────────────────────────────────────────

    /// The caller's role, requiring `owner` (or admin). Hidden orgs are `404`.
    async fn require_owner(
        &self,
        caller: &Identity,
        slug: &str,
    ) -> Result<Organisation, CoreError> {
        let (org, role) = self.visible(caller, slug).await?;
        if caller.is_admin() || role == Some(OrgRole::Owner) {
            Ok(org)
        } else {
            Err(CoreError::credential_denied(
                "only an owner of this organisation may do that",
            ))
        }
    }

    fn caller_subject(caller: &Identity) -> Option<String> {
        caller.user_principal().map(|p| format!("user:{p}"))
    }

    // ── organisations ───────────────────────────────────────────────────────

    pub async fn create(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
        name: Option<&str>,
        description: &str,
    ) -> Result<Organisation, CoreError> {
        crate::services::authz::authorize_control(&self.hot, None, caller, Action::OrgsCreate)
            .await
            .map_err(|_| {
                CoreError::credential_denied("this endpoint requires the 'orgs:create' permission")
            })?;
        self.create_unchecked(caller, net, slug, name, description, None)
            .await
    }

    /// Create with the verb already checked (OpenVSX `namespace/create` stands in
    /// for it). `extra_maintainer_group` becomes a `maintainer` member.
    pub async fn create_unchecked(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
        name: Option<&str>,
        description: &str,
        extra_maintainer_group: Option<&str>,
    ) -> Result<Organisation, CoreError> {
        validate_slug(slug).map_err(CoreError::Unprocessable)?;
        let name = name.unwrap_or(slug);
        validate_text(name, description).map_err(CoreError::Unprocessable)?;
        let creator = caller.user_principal();
        if let Some(c) = &creator {
            if self.store.count_created_by(c).await? >= ORGS_PER_CREATOR_MAX as u64 {
                return Err(CoreError::Unprocessable(format!(
                    "you have created {ORGS_PER_CREATOR_MAX} organisations already"
                )));
            }
        }
        let org = Organisation {
            slug: slug.to_owned(),
            name: name.to_owned(),
            description: description.to_owned(),
            default_visibility: None,
            created_by: creator,
            created_at: chrono::Utc::now(),
            migrated: false,
        };
        let owner = Self::caller_subject(caller).map(|subject| OrgMember {
            subject,
            role: OrgRole::Owner,
            verbs_pending: false,
        });
        self.store
            .create_org(org.clone(), owner)
            .await
            .map_err(|e| match e {
                CoreError::Conflict(_) => CoreError::Conflict(format!(
                    "organisation slug '{slug}' is taken or was used before"
                )),
                e => e,
            })?;
        if let Some(group) = extra_maintainer_group.filter(|g| !g.is_empty()) {
            let subject = group_member_subject(group);
            self.store
                .set_member(
                    slug,
                    OrgMember {
                        subject,
                        role: OrgRole::Maintainer,
                        verbs_pending: false,
                    },
                )
                .await?;
        }
        self.audit(
            caller,
            net,
            AccessAction::OrgCreated,
            None,
            format!("org={slug}"),
        )
        .await;
        self.changed().await;
        Ok(org)
    }

    /// The narrowest visibility the operator allows at any of the org's namespaces:
    /// the TOML tiers' answer, deepest wins.
    pub async fn visibility_floor(&self, slug: &str) -> Result<Visibility, CoreError> {
        let namespaces = self.store.namespaces(slug).await?;
        let hot = self.hot.read().await;
        let mut floor = Visibility::Public;
        for ns in namespaces {
            if let Some(tiers) = hot.policy_tiers.get(&ns.registry) {
                let v = tiers.path_for(&ns.prefix).resolve().visibility;
                // Wider is a smaller value; the floor is the narrowest operator value.
                floor = floor.max(v);
            }
        }
        Ok(floor)
    }

    /// Every check `edit` makes, writing nothing: the PATCH handler runs it
    /// before a rename, so a 422 leaves the slug where it was.
    pub async fn check_edit(
        &self,
        caller: &Identity,
        slug: &str,
        name: Option<&str>,
        description: Option<&str>,
        default_visibility: Option<Option<Visibility>>,
    ) -> Result<(), CoreError> {
        self.prepare_edit(caller, slug, name, description, default_visibility)
            .await
            .map(|_| ())
    }

    /// The edited organisation, and whether its default visibility changed.
    async fn prepare_edit(
        &self,
        caller: &Identity,
        slug: &str,
        name: Option<&str>,
        description: Option<&str>,
        default_visibility: Option<Option<Visibility>>,
    ) -> Result<(Organisation, bool), CoreError> {
        let mut org = self.require_owner(caller, slug).await?;
        let mut visibility_changed = false;
        if let Some(n) = name {
            org.name = n.to_owned();
        }
        if let Some(d) = description {
            org.description = d.to_owned();
        }
        validate_text(&org.name, &org.description).map_err(CoreError::Unprocessable)?;
        if let Some(v) = default_visibility.filter(|v| *v != org.default_visibility) {
            // Only a change meets the floor: an attach under a narrower operator
            // value must not make every later name or description edit a 422.
            if let Some(v) = v {
                let floor = self.visibility_floor(slug).await?;
                if wider_than(v, floor) {
                    return Err(CoreError::Unprocessable(format!(
                        "\"{v}\" is wider than the operator allows here ({floor})"
                    )));
                }
            }
            visibility_changed = true;
            org.default_visibility = v;
        }
        Ok((org, visibility_changed))
    }

    pub async fn edit(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
        name: Option<&str>,
        description: Option<&str>,
        default_visibility: Option<Option<Visibility>>,
    ) -> Result<Organisation, CoreError> {
        let (org, visibility_changed) = self
            .prepare_edit(caller, slug, name, description, default_visibility)
            .await?;
        self.store.update_org(&org).await?;
        self.audit(
            caller,
            net,
            AccessAction::OrgEdited,
            None,
            format!("org={slug}"),
        )
        .await;
        if visibility_changed {
            self.audit(
                caller,
                net,
                AccessAction::OrgVisibilityDefaultSet,
                None,
                format!(
                    "org={slug} default={}",
                    org.default_visibility
                        .map_or("none".into(), |v| v.to_string())
                ),
            )
            .await;
        }
        Ok(org)
    }

    /// An admin renames a migrated organisation that has no owner, once.
    pub async fn rename(
        &self,
        caller: &Identity,
        net: &CallerNet,
        old: &str,
        new: &str,
    ) -> Result<(), CoreError> {
        if !caller.is_admin() {
            return Err(CoreError::credential_denied("administrators only"));
        }
        validate_slug(new).map_err(CoreError::Unprocessable)?;
        let org = self
            .store
            .get_org(old)
            .await?
            .ok_or_else(|| Self::not_found(old))?;
        let owners = self
            .store
            .members(old)
            .await?
            .iter()
            .filter(|m| m.role == OrgRole::Owner)
            .count();
        if !org.migrated || owners > 0 {
            return Err(CoreError::Conflict(
                "only a migrated organisation with no owner can be renamed, once".into(),
            ));
        }
        self.store.rename_org(old, new).await?;
        self.audit(
            caller,
            net,
            AccessAction::OrgEdited,
            None,
            format!("org={old} slug={new}"),
        )
        .await;
        self.changed().await;
        Ok(())
    }

    /// Rewrite the visibility of the packages under the org's prefixes to its default.
    pub async fn apply_default_visibility(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
    ) -> Result<usize, CoreError> {
        let org = self.require_owner(caller, slug).await?;
        let Some(default) = org.default_visibility else {
            return Err(CoreError::Unprocessable(
                "the organisation has no default visibility to apply".into(),
            ));
        };
        let Some(port) = &self.packages else {
            return Ok(0);
        };
        let mut changed = 0;
        let mut failed = None;
        for p in self.scan_packages(slug).await? {
            // Never widen what is already narrower.
            if p.visibility >= default {
                continue;
            }
            if let Err(e) = port.set_visibility(&p.registry, &p.name, default).await {
                failed = Some(e);
                break;
            }
            changed += 1;
        }
        if changed > 0 {
            // The cached listings and documents still show the old visibility,
            // on every replica: a partial apply too.
            self.changed().await;
        }
        // A partial apply is audited too: `changed` packages did move.
        let failed_marker = if failed.is_some() { " failed=true" } else { "" };
        self.audit(
            caller,
            net,
            AccessAction::OrgVisibilityDefaultSet,
            None,
            format!("org={slug} applied={default} packages={changed}{failed_marker}"),
        )
        .await;
        match failed {
            Some(e) => Err(e),
            None => Ok(changed),
        }
    }

    pub async fn delete(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
    ) -> Result<(), CoreError> {
        self.require_owner(caller, slug).await?;
        if !self.store.namespaces(slug).await?.is_empty() {
            return Err(CoreError::Conflict(
                "detach every namespace first".to_owned(),
            ));
        }
        self.store.delete_org(slug).await?;
        self.audit(
            caller,
            net,
            AccessAction::OrgDeleted,
            None,
            format!("org={slug}"),
        )
        .await;
        self.changed().await;
        Ok(())
    }

    // ── members ─────────────────────────────────────────────────────────────

    /// Whether this instance knows `principal` (`<provider>:<id>`), in this order:
    /// a static token of the loaded config declares it; it owns a personal access
    /// token (any state); the access log has seen it (or its bare id, as events
    /// written before provider scoping store it). One exact lookup per source. A
    /// store error is an error, never "no such user".
    async fn user_seen(&self, principal: &str) -> Result<bool, CoreError> {
        if self
            .hot
            .read()
            .await
            .static_token_principals
            .binary_search_by(|p| p.as_str().cmp(principal))
            .is_ok()
        {
            return Ok(true);
        }
        if let (Some(tokens), Some((provider, id))) = (&self.tokens, principal.split_once(':')) {
            let owner = crate::ports::TokenOwner::new(provider, id);
            if timed(tokens.token_owner_seen(&owner)).await? {
                return Ok(true);
            }
        }
        let Some(audit) = &self.audit else {
            return Ok(true);
        };
        if timed(audit.event_subject_seen(principal)).await? {
            return Ok(true);
        }
        match principal.split_once(':') {
            Some((_, bare)) => timed(audit.event_subject_seen(bare)).await,
            None => Ok(false),
        }
    }

    pub async fn set_member(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
        subject: &str,
        role: OrgRole,
    ) -> Result<(), CoreError> {
        self.require_owner(caller, slug).await?;
        let matcher = parse_member_subject(subject).map_err(CoreError::Unprocessable)?;
        let members = self.store.members(slug).await?;
        let existing = members.iter().find(|m| m.subject == subject);
        if existing.is_none() && members.len() >= MEMBERS_MAX {
            return Err(CoreError::Unprocessable(format!(
                "an organisation has at most {MEMBERS_MAX} members"
            )));
        }
        if let crate::entities::SubjectMatcher::User(p) = &matcher {
            if existing.is_none() && !self.user_seen(p).await? {
                return Err(CoreError::Unprocessable(
                    "no user by that name is known here".into(),
                ));
            }
        }
        // Demoting the last owner is a decision for an administrator.
        if let Some(prev) = existing {
            if prev.role == OrgRole::Owner
                && role != OrgRole::Owner
                && !caller.is_admin()
                && members.iter().filter(|m| m.role == OrgRole::Owner).count() == 1
            {
                return Err(CoreError::Conflict(format!(
                    "{} is the last owner of {slug}; add another owner first",
                    display_subject(subject)
                )));
            }
        }
        let before = existing.map_or("none".to_owned(), |m| m.role.to_string());
        // Setting a migrated row's role, even to the same one, is the owner's
        // confirmation: from here on it grants its verbs.
        let confirmed = if existing.is_some_and(|m| m.verbs_pending) {
            " verbs=confirmed"
        } else {
            ""
        };
        if caller.is_admin() {
            self.store
                .set_member(
                    slug,
                    OrgMember {
                        subject: subject.to_owned(),
                        role,
                        verbs_pending: false,
                    },
                )
                .await?;
        } else {
            // The check above reads; this one decides, atomically with the write.
            self.store
                .change_member_keeping_owner(slug, subject, Some(role))
                .await
                .map_err(|e| Self::last_owner(e, slug, subject))?;
        }
        self.audit(
            caller,
            net,
            AccessAction::OrgMemberSet,
            None,
            format!("subject={subject} org={slug} before={before} after={role}{confirmed}"),
        )
        .await;
        self.changed().await;
        Ok(())
    }

    pub async fn remove_member(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
        subject: &str,
    ) -> Result<(), CoreError> {
        let (_, role) = self.visible(caller, slug).await?;
        let is_self = Self::caller_subject(caller).as_deref() == Some(subject);
        if !(caller.is_admin() || role == Some(OrgRole::Owner) || is_self) {
            return Err(CoreError::credential_denied(
                "only an owner may remove a member",
            ));
        }
        let members = self.store.members(slug).await?;
        let Some(target) = members.iter().find(|m| m.subject == subject) else {
            return Err(CoreError::NotFound("no such member".into()));
        };
        if target.role == OrgRole::Owner
            && !caller.is_admin()
            && members.iter().filter(|m| m.role == OrgRole::Owner).count() == 1
        {
            return Err(CoreError::Conflict(format!(
                "{} is the last owner of {slug}; add another owner first",
                display_subject(subject)
            )));
        }
        if caller.is_admin() {
            self.store.remove_member(slug, subject).await?;
        } else {
            // The check above reads; this one decides, atomically with the delete.
            self.store
                .change_member_keeping_owner(slug, subject, None)
                .await
                .map_err(|e| Self::last_owner(e, slug, subject))?;
        }
        self.audit(
            caller,
            net,
            AccessAction::OrgMemberRemoved,
            None,
            format!("subject={subject} org={slug} before={}", target.role),
        )
        .await;
        self.changed().await;
        Ok(())
    }

    /// The store's `Conflict` for a change that would take the last owner away,
    /// in the words of the check that reads first.
    fn last_owner(e: CoreError, slug: &str, subject: &str) -> CoreError {
        match e {
            CoreError::Conflict(_) => CoreError::Conflict(format!(
                "{} is the last owner of {slug}; add another owner first",
                display_subject(subject)
            )),
            e => e,
        }
    }

    /// The console's autocomplete: prefix matches of three characters or more, at most ten.
    pub async fn lookup_subjects(
        &self,
        caller: &Identity,
        slug: &str,
        q: &str,
    ) -> Result<Vec<String>, CoreError> {
        self.require_owner(caller, slug).await?;
        if q.chars().count() < 3 {
            return Err(CoreError::Unprocessable(
                "q must be at least 3 characters".into(),
            ));
        }
        let needle = q.to_lowercase();
        let mut found: Vec<String> = self.hot.read().await.static_token_principals.clone();
        if let Some(tokens) = &self.tokens {
            found.extend(timed(tokens.token_owners_matching(q, 50)).await?);
        }
        if let Some(audit) = &self.audit {
            found.extend(timed(audit.distinct_event_subjects(Some(q), 50)).await?);
        }
        let mut out: Vec<String> = Vec::new();
        for s in found {
            let bare = s.split_once(':').map_or(s.as_str(), |(_, id)| id);
            let hit =
                s.to_lowercase().starts_with(&needle) || bare.to_lowercase().starts_with(&needle);
            let subject = format!("user:{s}");
            if hit && !out.contains(&subject) {
                out.push(subject);
            }
            if out.len() == 10 {
                break;
            }
        }
        Ok(out)
    }

    // ── namespaces ──────────────────────────────────────────────────────────

    /// Whether `owner` (a `package_owners` row) is a member of the organisation.
    fn owner_is_member(entry: &crate::ports::OwnerEntry, members: &[OrgMember]) -> bool {
        let candidates = match entry.principal_type.as_str() {
            "user" => vec![format!("user:{}", entry.principal_id)],
            "group" => member_subject_candidates(None, std::slice::from_ref(&entry.principal_id)),
            _ => return false,
        };
        members
            .iter()
            .any(|m| candidates.contains(&member_subject_key(&m.subject)))
    }

    /// `(packages with a foreign owner row, packages with any owner row)` among
    /// every package `ns` owns (under its prefix, not under another
    /// organisation's longer one).
    async fn foreign_owned(
        &self,
        ns: &OrgNamespace,
        members: &[OrgMember],
    ) -> Result<(Vec<(String, Vec<crate::ports::OwnerEntry>)>, Vec<String>), CoreError> {
        let (Some(port), Some(owners)) = (&self.packages, &self.ownership) else {
            return Ok((Vec::new(), Vec::new()));
        };
        // Every package `ns` owns, never a page: a package past a cap would
        // pass rule 5 and keep its foreign owner row.
        let names: Vec<String> = port
            .namespace_packages(ns)
            .await?
            .into_iter()
            .map(|p| p.name)
            .collect();
        let mut foreign = Vec::new();
        let mut with_rows = Vec::new();
        for n in names {
            let rows = owners.list_owners(&ns.registry, &n).await?;
            if rows.is_empty() {
                continue;
            }
            with_rows.push(n.clone());
            if rows.iter().any(|o| !Self::owner_is_member(o, members)) {
                foreign.push((n, rows));
            }
        }
        Ok((foreign, with_rows))
    }

    async fn drop_owner_rows(
        &self,
        caller: &Identity,
        net: &CallerNet,
        registry: &str,
        packages: &[String],
        why: &str,
    ) -> Result<(), CoreError> {
        let Some(owners) = &self.ownership else {
            return Ok(());
        };
        for name in packages {
            for row in owners.list_owners(registry, name).await? {
                owners
                    .remove_owner(registry, name, &row.principal_type, &row.principal_id)
                    .await?;
                self.audit(
                    caller,
                    net,
                    AccessAction::RemoveOwner,
                    Some(PackageId::new(registry, name, "")),
                    format!(
                        "subject={}:{} reason={why}",
                        row.principal_type, row.principal_id
                    ),
                )
                .await;
            }
        }
        Ok(())
    }

    fn validate_prefix(prefix: &str) -> Result<(), CoreError> {
        if prefix.is_empty() || prefix.chars().count() > 200 {
            return Err(CoreError::Unprocessable(
                "prefix must be 1 to 200 characters".into(),
            ));
        }
        crate::services::local_registry::validate_coordinate(prefix, "0", None)
            .map_err(|e| CoreError::Unprocessable(e.to_string()))
    }

    pub async fn attach(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
        registry: &str,
        prefix: &str,
        facts: RegistryFacts,
    ) -> Result<OrgNamespace, CoreError> {
        // 1. owner of the organisation (or admin).
        self.require_owner(caller, slug).await?;
        // 2. the registry-tier verb.
        crate::services::authz::authorize_control(
            &self.hot,
            Some(registry),
            caller,
            Action::NamespacesClaim,
        )
        .await
        .map_err(|_| {
            CoreError::credential_denied("this endpoint requires the 'namespaces:claim' permission")
        })?;
        self.attach_checked(caller, net, slug, registry, prefix, facts)
            .await
    }

    /// §4.2 rules 3–6 and the attach itself. Rules 1–2 are the caller's: the API
    /// checks them in [`Self::attach`], the deprecated claim routes stand in for
    /// them with their own verb (§6.4, §15 decision 18).
    async fn attach_checked(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
        registry: &str,
        prefix: &str,
        facts: RegistryFacts,
    ) -> Result<OrgNamespace, CoreError> {
        // 3. local or hybrid.
        if !facts.local_mode {
            return Err(CoreError::Unprocessable(format!(
                "registry '{registry}' is a proxy registry; an organisation owns what is published here"
            )));
        }
        Self::validate_prefix(prefix)?;
        // The spelling the read paths compare against, as the TOML side's
        // `canonical_prefix`: `Contoso` on NuGet would otherwise cover nothing.
        let canonical = facts.kind.canonical_package_name(prefix);
        let prefix = canonical.as_ref();
        let ns = OrgNamespace {
            slug: slug.to_owned(),
            registry: registry.to_owned(),
            prefix: prefix.to_owned(),
            separator: crate::entities::namespace_separator(facts.kind),
        };
        if self.store.namespaces(slug).await?.len() >= NAMESPACES_MAX {
            return Err(CoreError::Unprocessable(format!(
                "an organisation has at most {NAMESPACES_MAX} namespaces"
            )));
        }
        // 6. sealed by the operator, at this prefix or above it.
        let sealed = self
            .hot
            .read()
            .await
            .grants
            .get(registry)
            .is_some_and(|g| sealed_at(g, &ns));
        if sealed {
            return Err(CoreError::Conflict(format!(
                "{prefix} is sealed by the operator; it cannot be attached"
            )));
        }
        // 5. nobody outside the organisation owns a package under the prefix.
        let members = self.store.members(slug).await?;
        let (foreign, _) = self.foreign_owned(&ns, &members).await?;
        if !foreign.is_empty() && !caller.is_admin() {
            return Err(Self::foreign_conflict(&foreign, prefix));
        }
        // 4. overlap, atomically (the store's per-registry lock).
        if let Err(e) = self.store.attach_namespace(ns.clone()).await {
            return Err(match e {
                CoreError::Conflict(m) => match m.strip_prefix("overlaps:") {
                    Some(other) => {
                        let named = self.page(caller, other).await.ok().flatten().is_some();
                        CoreError::Conflict(if named {
                            format!("{prefix} overlaps a namespace organisation '{other}' owns")
                        } else {
                            format!("{prefix} overlaps a namespace another organisation owns")
                        })
                    }
                    None => CoreError::Conflict(m),
                },
                e => e,
            });
        }
        // 5 again, now that the namespace is visible. A publish registers its
        // owner row, then looks for an attached namespace and takes the row back
        // if it finds one (`LocalRegistryService::undo_owner_row_under_org`); the
        // attach commits, then looks for owner rows. Each writes before it reads,
        // so at least one sees the other. When both back out, the publish may
        // have taken its row back after this read: `restore_owner_rows` puts
        // back what this read saw, so the package is never left unowned.
        let (foreign, with_rows) = match self.foreign_owned(&ns, &members).await {
            Ok(r) => r,
            Err(e) => {
                self.undo_attach(&ns).await;
                return Err(e);
            }
        };
        if !foreign.is_empty() && !caller.is_admin() {
            self.undo_attach(&ns).await;
            self.restore_owner_rows(&ns.registry, &foreign).await;
            return Err(Self::foreign_conflict(&foreign, prefix));
        }
        // The attach stands even if a removal fails: a row left behind is exactly
        // a migrated claim's (`can_publish` still applies to it, nothing widens),
        // and the hand-over removes it. Failing the call here would report an
        // attach that happened as one that did not.
        let left = match self
            .drop_owner_rows(caller, net, registry, &with_rows, "namespace attached")
            .await
        {
            Ok(()) => 0,
            Err(e) => {
                metrics::counter!("batlehub_org_owner_rows_left_total").increment(1);
                tracing::warn!(
                    error = %e, org = %slug, registry, prefix,
                    "namespace attached, but its package owner rows could not all be removed; run the hand-over"
                );
                with_rows.len()
            }
        };
        self.audit(
            caller,
            net,
            AccessAction::OrgNamespaceAttached,
            None,
            format!("org={slug} registry={registry} prefix={prefix} owner_rows_left={left}"),
        )
        .await;
        self.changed().await;
        Ok(ns)
    }

    fn foreign_conflict(
        foreign: &[(String, Vec<crate::ports::OwnerEntry>)],
        prefix: &str,
    ) -> CoreError {
        let names: Vec<&str> = foreign.iter().map(|(n, _)| n.as_str()).collect();
        CoreError::Conflict(format!(
            "{} is owned by someone outside this organisation; only an administrator can attach {prefix}",
            names.join(", ")
        ))
    }

    /// Take back an attach whose post-commit check failed. Nothing else was written.
    /// After a refused attach, puts back the owner rows of a package that has
    /// lost all of them since `foreign_owned` read them: a publish that saw the
    /// namespace in between took its row back.
    async fn restore_owner_rows(
        &self,
        registry: &str,
        foreign: &[(String, Vec<crate::ports::OwnerEntry>)],
    ) {
        let Some(owners) = &self.ownership else {
            return;
        };
        for (name, rows) in foreign {
            match owners.list_owners(registry, name).await {
                Ok(now) if now.is_empty() => {}
                Ok(_) => continue,
                Err(e) => {
                    tracing::error!(error = %e, registry, package = %name,
                        "could not re-read owners after a refused attach");
                    continue;
                }
            }
            for row in rows {
                if let Err(e) = owners.add_owner(registry, name, row.clone()).await {
                    tracing::error!(error = %e, registry, package = %name,
                        "could not restore an owner row after a refused attach");
                }
            }
        }
    }

    async fn undo_attach(&self, ns: &OrgNamespace) {
        if let Err(e) = self.store.detach_namespace(&ns.registry, &ns.prefix).await {
            tracing::error!(
                error = %e, org = %ns.slug, registry = %ns.registry, prefix = %ns.prefix,
                "could not take back a refused attach; detach it by hand"
            );
        }
    }

    pub async fn detach(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
        registry: &str,
        prefix: &str,
    ) -> Result<(), CoreError> {
        self.require_owner(caller, slug).await?;
        let ns = self
            .store
            .namespaces(slug)
            .await?
            .into_iter()
            .find(|n| n.registry == registry && n.prefix == prefix)
            .ok_or_else(|| CoreError::NotFound("no such namespace on this organisation".into()))?;
        self.detach_checked(caller, net, &ns).await
    }

    /// Detach, admin-only once a package lies under the prefix (§4.2, T6).
    async fn detach_checked(
        &self,
        caller: &Identity,
        net: &CallerNet,
        ns: &OrgNamespace,
    ) -> Result<(), CoreError> {
        let (slug, registry, prefix) = (&ns.slug, &ns.registry, &ns.prefix);
        if !caller.is_admin() {
            if let Some(port) = &self.packages {
                let n = port.count_packages_in_namespace(registry, prefix).await?;
                if n > 0 {
                    return Err(CoreError::Conflict(format!(
                        "{n} packages exist under {prefix}; only an administrator can detach it"
                    )));
                }
            }
        }
        self.store.detach_namespace(registry, prefix).await?;
        self.audit(
            caller,
            net,
            AccessAction::OrgNamespaceDetached,
            None,
            format!("org={slug} registry={registry} prefix={prefix}"),
        )
        .await;
        self.changed().await;
        Ok(())
    }

    // ── the deprecated claim surfaces (§4.4, §13), adapters for one minor ───

    /// `POST /api/v1/admin/registries/{r}/namespaces`: the handler checked the
    /// route's own gate (`owners:write` at registry tier), which stands in for
    /// rules 1–2. The claim's group becomes a `maintainer` of the organisation it
    /// already maintains, or of a new ownerless one, exactly the shape migration
    /// 076 gives every claim (§15 decision 15); then rules 3–6 apply.
    pub async fn claim_for_group(
        &self,
        caller: &Identity,
        net: &CallerNet,
        registry: &str,
        prefix: &str,
        group: &str,
        facts: RegistryFacts,
    ) -> Result<OrgNamespace, CoreError> {
        let subject = group_member_subject(group);
        parse_member_subject(&subject).map_err(CoreError::Unprocessable)?;
        // Compared without spaces on both sides, as the stores key a group
        // (§6.3): `Platform Team` finds the organisation `PlatformTeam` got.
        let key = member_subject_key(&subject);
        let mut candidates: Vec<String> = self
            .store
            .orgs_for_subjects(std::slice::from_ref(&key))
            .await?
            .into_iter()
            .filter(|(_, m)| member_subject_key(&m.subject) == key && m.role.is_writing())
            .map(|(slug, _)| slug)
            .collect();
        candidates.sort();
        // Only a claim-born organisation: one with an owner would hand that
        // owner rights on the prefix nobody gave them (rule 1 is not checked here).
        let mut existing = None;
        for slug in candidates {
            if self.is_claim_born(&slug).await? {
                existing = Some(slug);
                break;
            }
        }
        let Some(slug) = existing else {
            let slug = self.create_for_group(caller, net, group, subject).await?;
            let attached = self
                .attach_checked(caller, net, &slug, registry, prefix, facts)
                .await;
            if attached.is_err() {
                self.drop_unused_claim_org(caller, net, &slug).await;
            }
            return attached;
        };
        self.attach_checked(caller, net, &slug, registry, prefix, facts)
            .await
    }

    /// Born from a claim (`migrated`) and still without an owner: what the
    /// deprecated claim routes may act on in place of an owner.
    async fn is_claim_born(&self, slug: &str) -> Result<bool, CoreError> {
        let migrated = self.store.get_org(slug).await?.is_some_and(|o| o.migrated);
        Ok(migrated
            && !self
                .store
                .members(slug)
                .await?
                .iter()
                .any(|m| m.role == OrgRole::Owner))
    }

    /// Remove the organisation a refused claim just created. Its tombstone
    /// counts against the caller's cap, as every deleted organisation does.
    async fn drop_unused_claim_org(&self, caller: &Identity, net: &CallerNet, slug: &str) {
        match self.store.delete_org(slug).await {
            Ok(()) => {
                self.audit(
                    caller,
                    net,
                    AccessAction::OrgDeleted,
                    None,
                    format!("org={slug} reason=claim refused"),
                )
                .await
            }
            Err(e) => tracing::error!(
                error = %e, org = %slug,
                "a refused claim left its new organisation behind; delete it by hand"
            ),
        }
    }

    /// An ownerless organisation with `subject` as maintainer, slug derived from
    /// the group as migration 076 derives it. `migrated`, so an admin may rename
    /// it once while it has no owner, like every claim-born organisation.
    async fn create_for_group(
        &self,
        caller: &Identity,
        net: &CallerNet,
        group: &str,
        subject: String,
    ) -> Result<String, CoreError> {
        if let Some(c) = caller.user_principal() {
            if self.store.count_created_by(&c).await? >= ORGS_PER_CREATOR_MAX as u64 {
                return Err(CoreError::Unprocessable(format!(
                    "you have created {ORGS_PER_CREATOR_MAX} organisations already"
                )));
            }
        }
        let key = group.replace(' ', "");
        let base = slugify(&key, 1);
        for n in 1..=SLUG_ATTEMPTS {
            let slug = if n == 1 {
                base.clone()
            } else {
                slug_with_suffix(&base, n)
            };
            let org = Organisation {
                slug: slug.clone(),
                name: key
                    .chars()
                    .take(crate::entities::organisation::NAME_MAX)
                    .collect(),
                description: String::new(),
                default_visibility: None,
                created_by: caller.user_principal(),
                created_at: chrono::Utc::now(),
                migrated: true,
            };
            match self.store.create_org(org, None).await {
                Ok(()) => {}
                Err(CoreError::Conflict(_)) => continue,
                Err(e) => return Err(e),
            }
            self.store
                .set_member(
                    &slug,
                    OrgMember {
                        subject,
                        role: OrgRole::Maintainer,
                        // As 076 moves a claim: no verb until an owner confirms (§15 d. 21).
                        verbs_pending: true,
                    },
                )
                .await?;
            self.audit(
                caller,
                net,
                AccessAction::OrgCreated,
                None,
                format!("org={slug}"),
            )
            .await;
            return Ok(slug);
        }
        Err(CoreError::Conflict(format!(
            "no free organisation slug for group '{group}'"
        )))
    }

    /// `DELETE /api/v1/admin/registries/{r}/namespaces/{prefix}`: detach the
    /// claim-born organisation holding exactly that prefix, under the detach rule
    /// (T6). `Ok` when none does, as the old route answered for an unknown claim.
    /// Any other organisation's namespace is its owners' to detach: `409`.
    pub async fn release_for_registry(
        &self,
        caller: &Identity,
        net: &CallerNet,
        registry: &str,
        prefix: &str,
    ) -> Result<(), CoreError> {
        let Some(ns) = self
            .store
            .all_namespaces(registry)
            .await?
            .into_iter()
            .find(|n| n.prefix == prefix)
        else {
            return Ok(());
        };
        if !self.is_claim_born(&ns.slug).await? {
            return Err(CoreError::Conflict(format!(
                "{prefix} belongs to organisation '{slug}'; its owners detach it with DELETE /api/v1/orgs/{slug}/namespaces/{registry}/{prefix}",
                slug = ns.slug
            )));
        }
        self.detach_checked(caller, net, &ns).await
    }

    /// The attached namespaces as the old claim shape, for the deprecated list
    /// routes: `group_id` is the organisation's first group member (its migrated
    /// claim group), else its slug. `member_of` keeps only the caller's.
    pub async fn as_claims(
        &self,
        registry: Option<&str>,
        member_of: Option<&Identity>,
    ) -> Result<Vec<crate::entities::TeamNamespace>, CoreError> {
        let dump = self.store.dump().await?;
        let mut out = Vec::new();
        for ns in dump.namespaces {
            if registry.is_some_and(|r| r != ns.registry) {
                continue;
            }
            let members: Vec<OrgMember> = dump
                .members
                .iter()
                .filter(|(s, _)| *s == ns.slug)
                .map(|(_, m)| m.clone())
                .collect();
            if member_of.is_some_and(|who| roles_of(&members, who).is_none()) {
                continue;
            }
            let group_id = members
                .iter()
                .find_map(|m| m.subject.strip_prefix("group:"))
                .map(|g| g.strip_prefix(':').unwrap_or(g).to_owned())
                .unwrap_or_else(|| ns.slug.clone());
            let claimed_by = dump
                .orgs
                .iter()
                .find(|o| o.slug == ns.slug)
                .and_then(|o| o.created_by.clone());
            out.push(crate::entities::TeamNamespace {
                registry: ns.registry,
                prefix: ns.prefix,
                group_id,
                claimed_by,
                separator: ns.separator,
            });
        }
        Ok(out)
    }

    /// OpenVSX `namespace/create` (§6.4, §15 decision 18): the caller already
    /// holds `openvsx:namespace:claim` at the namespace coordinate, which stands
    /// in for both `orgs:create` and `namespaces:claim`. An organisation of the
    /// mapped slug that the caller does not own answers the same `404` as an
    /// unknown one; otherwise it is created (caller `owner`) or reused, the call's
    /// group becomes `maintainer`, and the namespace is attached under rules 3–6.
    pub async fn openvsx_create(
        &self,
        caller: &Identity,
        net: &CallerNet,
        registry: &str,
        name: &str,
        group: &str,
        facts: RegistryFacts,
    ) -> Result<OrgNamespace, CoreError> {
        let slug = Self::slug_for_openvsx(name)?;
        if self.store.get_org(&slug).await?.is_some() {
            let role = self.role_in(&slug, caller).await?;
            if !(caller.is_admin() || role == Some(OrgRole::Owner)) {
                return Err(Self::not_found(&slug));
            }
            let subject = group_member_subject(group);
            parse_member_subject(&subject).map_err(CoreError::Unprocessable)?;
            if !self
                .store
                .members(&slug)
                .await?
                .iter()
                .any(|m| m.subject == subject)
            {
                self.store
                    .set_member(
                        &slug,
                        OrgMember {
                            subject: subject.clone(),
                            role: OrgRole::Maintainer,
                            verbs_pending: false,
                        },
                    )
                    .await?;
                self.audit(
                    caller,
                    net,
                    AccessAction::OrgMemberSet,
                    None,
                    format!("subject={subject} org={slug} before=none after=maintainer"),
                )
                .await;
                // The member stands even if the attach below is refused.
                self.changed().await;
            }
        } else {
            self.create_unchecked(caller, net, &slug, Some(name), "", Some(group))
                .await?;
        }
        self.attach_checked(caller, net, &slug, registry, name, facts)
            .await
    }

    /// Remove the owner rows left under the org's prefixes (migrated claims).
    /// An admin may always; an owner only when every such owner is a member.
    pub async fn handover(
        &self,
        caller: &Identity,
        net: &CallerNet,
        slug: &str,
    ) -> Result<usize, CoreError> {
        self.require_owner(caller, slug).await?;
        let members = self.store.members(slug).await?;
        // Every namespace is checked before any row goes: a refusal on the
        // second must not leave the first one half handed over.
        let mut plan = Vec::new();
        for ns in self.store.namespaces(slug).await? {
            let (foreign, with_rows) = self.foreign_owned(&ns, &members).await?;
            if !foreign.is_empty() && !caller.is_admin() {
                let names: Vec<&str> = foreign.iter().map(|(n, _)| n.as_str()).collect();
                return Err(CoreError::Conflict(format!(
                    "{} is owned by someone outside this organisation; only an administrator can hand it over",
                    names.join(", ")
                )));
            }
            plan.push((ns, with_rows));
        }
        let mut removed = 0;
        for (ns, with_rows) in plan {
            self.drop_owner_rows(
                caller,
                net,
                &ns.registry,
                &with_rows,
                "handed to organisation",
            )
            .await?;
            removed += with_rows.len();
        }
        Ok(removed)
    }

    /// The OpenVSX name → slug mapping of §6.4.
    pub fn slug_for_openvsx(name: &str) -> Result<String, CoreError> {
        let slug = name.to_lowercase().replace('_', "-");
        validate_slug(&slug).map_err(CoreError::Unprocessable)?;
        Ok(slug)
    }

    /// For the old-route adapters and tests: a plain dump.
    pub async fn dump(&self) -> Result<OrgDump, CoreError> {
        self.store.dump().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrower_visibility_is_the_larger_value() {
        assert!(wider_than(Visibility::Public, Visibility::Internal));
        assert!(!wider_than(Visibility::Team, Visibility::Internal));
        assert!(!wider_than(Visibility::Internal, Visibility::Internal));
    }

    #[test]
    fn a_group_without_a_provider_displays_bare() {
        assert_eq!(display_subject("group::platform"), "platform");
        assert_eq!(display_subject("group:oidc:platform"), "oidc:platform");
        assert_eq!(display_subject("user:static-token:alice"), "alice");
    }

    #[test]
    fn openvsx_names_map_to_slugs() {
        assert_eq!(
            OrgService::slug_for_openvsx("My_Publisher").unwrap(),
            "my-publisher"
        );
        assert!(OrgService::slug_for_openvsx("bad name").is_err());
    }
}
