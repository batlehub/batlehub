use crate::common;
#[allow(unused_imports)]
use common::*;

use std::sync::Arc;

use actix_web::test::{call_service, read_body_json, TestRequest};
use async_trait::async_trait;

use batlehub_adapters::auth::StaticTokenAuthProvider;
use batlehub_adapters::in_memory::{
    InMemoryGrantRepository, InMemoryOrganisationStore, InMemoryOwnershipStore,
    InMemoryTeamNamespaceStore,
};
use batlehub_config::schema::RegistryMode;
use batlehub_core::entities::{
    AccessAction, AccessEvent, AccessResult, Action, CallerNet, EventFilter, GrantMap, Identity,
    Node, OrgMember, OrgNamespace, OrgRole, RegistryGrants, RegistryKind, Role, SubjectMatcher,
    Tier, Visibility,
};
use batlehub_core::error::CoreError;
use batlehub_core::ports::{
    AuthProvider, GrantRepository, OrganisationPort, OwnerEntry, OwnershipPort, PackageRepository,
    TeamNamespacePort,
};
use batlehub_core::services::hot_config::HotConfigLock;
use batlehub_core::services::organisation::{OrgService, RegistryFacts};
use batlehub_core::services::LocalRegistryService;

const REG: &str = "local-cargo";
const VSX: &str = "local-vsx";

const ALICE: &str = "org-alice-token";
const BOB: &str = "org-bob-token";
const CAROL: &str = "org-carol-token";
const ERIN: &str = "org-erin-token";
const MALLORY: &str = "org-mallory-token";

fn who(user: &str, groups: &[&str]) -> Identity {
    Identity {
        user_id: Some(user.to_owned()),
        role: Role::User,
        auth_provider: Some("static-token".to_owned()),
        groups: groups.iter().map(|g| (*g).to_owned()).collect(),
    }
}
fn admin() -> Identity {
    Identity {
        role: Role::Admin,
        ..who("admin", &[])
    }
}
fn alice() -> Identity {
    who("alice", &[])
}
fn bob() -> Identity {
    who("bob", &["acme-dev"])
}
fn carol() -> Identity {
    who("carol", &[])
}
fn mallory() -> Identity {
    who("mallory", &[])
}
fn net() -> CallerNet {
    CallerNet::default()
}
fn cargo() -> RegistryFacts {
    RegistryFacts {
        kind: RegistryKind::Cargo,
        local_mode: true,
    }
}

fn org_auth_providers() -> Vec<Arc<dyn AuthProvider>> {
    let user = |t: &str, u: &str, g: &[&str]| {
        (
            t.to_owned(),
            Some(u.to_owned()),
            Role::User,
            g.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        )
    };
    vec![Arc::new(
        StaticTokenAuthProvider::new([(
            ADMIN_TOKEN.to_owned(),
            Some("admin".to_owned()),
            Role::Admin,
        )])
        .with_group_entries([
            user(ALICE, "alice", &[]),
            user(BOB, "bob", &["acme-dev"]),
            user(CAROL, "carol", &[]),
            user(ERIN, "erin", &["acme-dev"]),
            user(MALLORY, "mallory", &[]),
        ]),
    )]
}

fn registry_grants(name: &str, kind: RegistryKind, publish: bool) -> RegistryGrants {
    let mut user = vec![
        Action::ReleasesRead,
        Action::ReleasesList,
        Action::SourceRead,
        Action::CatalogueBrowse,
    ];
    if kind == RegistryKind::Openvsx {
        user.push(Action::OpenvsxNamespaceClaim);
    }
    if publish {
        user.extend([
            Action::ReleasesPublish,
            Action::ReleasesYank,
            Action::ReleasesDelete,
        ]);
    }
    let map = GrantMap::new()
        .grant(
            SubjectMatcher::Anyone,
            [Action::ReleasesRead, Action::ReleasesList],
        )
        .grant(SubjectMatcher::Role(Role::User), user)
        .grant(SubjectMatcher::Role(Role::Admin), Action::ALL.to_vec())
        .grant(
            SubjectMatcher::User("static-token:alice".into()),
            [Action::NamespacesClaim],
        )
        .grant(
            SubjectMatcher::User("static-token:mallory".into()),
            [Action::NamespacesClaim],
        );
    RegistryGrants {
        kind,
        registry: Node::new(Tier::Registry, format!("registry:{name}"), Some(map)),
        namespaces: Vec::new(),
    }
}

#[derive(Default)]
struct TokenGroups(std::sync::Mutex<Vec<(String, String, bool)>>);

impl TokenGroups {
    fn record(&self, principal: &str, group: &str, live: bool) {
        self.0
            .lock()
            .unwrap()
            .push((principal.to_owned(), group.to_owned(), live));
    }
}

#[async_trait]
impl batlehub_core::ports::UserTokenRepository for TokenGroups {
    async fn create_token(
        &self,
        _: batlehub_core::ports::NewUserToken<'_>,
    ) -> Result<batlehub_core::ports::UserToken, CoreError> {
        Err(CoreError::Database("not in this suite".into()))
    }
    async fn find_by_hash(
        &self,
        _: &str,
    ) -> Result<Option<batlehub_core::ports::UserToken>, CoreError> {
        Ok(None)
    }
    async fn list_for_user(
        &self,
        _: &batlehub_core::ports::TokenOwner,
    ) -> Result<Vec<batlehub_core::ports::UserToken>, CoreError> {
        Ok(vec![])
    }
    async fn touch_last_used(
        &self,
        _: uuid::Uuid,
        _: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        Ok(None)
    }
    async fn revoke(
        &self,
        _: uuid::Uuid,
        _: &batlehub_core::ports::TokenOwner,
    ) -> Result<bool, CoreError> {
        Ok(false)
    }
    async fn groups_on_tokens(&self, names: &[String]) -> Result<Option<Vec<String>>, CoreError> {
        let rows = self.0.lock().unwrap();
        Ok(Some(
            rows.iter()
                .filter(|(_, g, _)| names.contains(&batlehub_core::entities::group_name_key(g)))
                .map(|(_, g, _)| g.clone())
                .collect(),
        ))
    }
    async fn live_token_groups(
        &self,
        principals: &[String],
    ) -> Result<Option<Vec<(String, String)>>, CoreError> {
        let rows = self.0.lock().unwrap();
        Ok(Some(
            rows.iter()
                .filter(|(p, _, live)| *live && principals.contains(p))
                .map(|(p, g, _)| (p.clone(), g.clone()))
                .collect(),
        ))
    }
    async fn token_owner_seen(
        &self,
        owner: &batlehub_core::ports::TokenOwner,
    ) -> Result<bool, CoreError> {
        let principal = format!("{}:{}", owner.provider, owner.user_id);
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|(p, _, _)| *p == principal))
    }
    async fn token_owners_matching(
        &self,
        prefix: &str,
        limit: u64,
    ) -> Result<Vec<String>, CoreError> {
        let mut out: Vec<String> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _, _)| p.clone())
            .filter(|p| {
                p.split_once(':')
                    .is_some_and(|(_, id)| id.starts_with(prefix))
            })
            .collect();
        out.dedup();
        out.truncate(limit as usize);
        Ok(out)
    }
}

struct Fx {
    tokens: Arc<TokenGroups>,
    org: Arc<OrgService>,
    store: Arc<InMemoryOrganisationStore>,
    ownership: Arc<InMemoryOwnershipStore>,
    grant_repo: Arc<InMemoryGrantRepository>,
    ns: Arc<InMemoryTeamNamespaceStore>,
    local: Arc<LocalRegistryService>,
    repo: Arc<dyn PackageRepository>,
    hot: HotConfigLock,
    access: batlehub_web::AccessConfigLock,
}

type Wrap = Box<
    dyn FnOnce(Arc<dyn OwnershipPort>, Arc<InMemoryOrganisationStore>) -> Arc<dyn OwnershipPort>,
>;

async fn fixture_on(
    name: &str,
    kind: &str,
    grants: RegistryGrants,
    wrap: Option<Wrap>,
    audit: Option<Arc<dyn PackageRepository>>,
) -> (impl TestService, Fx) {
    let parts = local_registry_app_parts(name, kind, RegistryMode::Local, None);
    let hot = parts.local_svc.hot.clone();
    let store = InMemoryOrganisationStore::new();
    let ns_store = InMemoryTeamNamespaceStore::with_backend_and_orgs(
        parts.local_svc.backend.clone(),
        store.clone() as Arc<dyn OrganisationPort>,
    );
    let ownership = InMemoryOwnershipStore::new();
    let grant_repo = InMemoryGrantRepository::new();
    let mut owner_port = batlehub_core::services::ownership_grants::OwnershipGrants::wrap(
        ownership.clone() as Arc<dyn OwnershipPort>,
        grant_repo.clone() as Arc<dyn batlehub_core::ports::GrantRepository>,
    );
    if let Some(w) = wrap {
        owner_port = w(owner_port, store.clone());
    }
    {
        let mut h = hot.write().await;
        h.grants.insert(name.to_owned(), Arc::new(grants));
        h.org_store = Some(store.clone() as Arc<dyn OrganisationPort>);
        h.grant_repo = Some(grant_repo.clone() as Arc<dyn batlehub_core::ports::GrantRepository>);
    }
    let cur = parts.local_svc.clone();
    let local = Arc::new(LocalRegistryService {
        backend: cur.backend.clone(),
        storage: cur.storage.clone(),
        hot: hot.clone(),
        quota: None,
        ownership: Some(owner_port),
        team_namespace: Some(ns_store.clone() as Arc<dyn TeamNamespacePort>),
        sbom: None,
        explore_cache: cur.explore_cache.clone(),
        package_repo: cur.package_repo.clone(),
        readme: cur.readme.clone(),
    });
    let repo = Arc::clone(&parts.admin_svc.repo);
    let access = Arc::clone(&parts.access_config);
    let tokens = Arc::new(TokenGroups::default());
    let token_repo = Arc::clone(&tokens) as Arc<dyn batlehub_core::ports::UserTokenRepository>;
    let org = match audit {
        Some(a) => {
            let svc = OrgService::new(store.clone() as Arc<dyn OrganisationPort>, hot.clone())
                .with_audit(a)
                .with_packages(ns_store.clone() as Arc<dyn TeamNamespacePort>);
            Arc::new(match &local.ownership {
                Some(o) => svc.with_ownership(Arc::clone(o)),
                None => svc,
            })
        }
        None => org_service_for(&local, &parts.admin_svc, &token_repo)
            .await
            .expect("the hot config carries an organisation store"),
    };
    let app = finish_test_app_with_extra(
        parts.proxy_svc,
        parts.admin_svc,
        token_repo,
        parts.access_config,
        parts.registry_map,
        Arc::clone(&local),
        parts.mode_map,
        batlehub_web::CargoIndexMap::default(),
        ConfigureAppDefaults::default(),
        Arc::clone(&ns_store) as Arc<dyn TeamNamespacePort>,
        org_auth_providers(),
    )
    .await;
    (
        app,
        Fx {
            tokens,
            org,
            store,
            ownership,
            grant_repo,
            ns: ns_store,
            local,
            repo,
            hot,
            access,
        },
    )
}

async fn fixture(publish: bool) -> (impl TestService, Fx) {
    fixture_on(
        REG,
        "cargo",
        registry_grants(REG, RegistryKind::Cargo, publish),
        None,
        None,
    )
    .await
}

async fn seen(repo: &Arc<dyn PackageRepository>, users: &[&str]) {
    for u in users {
        repo.record_access(event(&format!("static-token:{u}"), chrono::Utc::now()))
            .await
            .expect("record");
    }
}

fn event(user: &str, at: chrono::DateTime<chrono::Utc>) -> AccessEvent {
    AccessEvent {
        action_raw: None,
        reason_code: None,
        id: uuid::Uuid::new_v4(),
        user_id: Some(user.to_owned()),
        user_role: Role::User,
        package_id: None,
        action: AccessAction::ViewMetadata,
        result: AccessResult::Allowed,
        timestamp: at,
        ip_address: None,
        user_agent: None,
        throttled_count: None,
        detail: None,
    }
}

async fn acme(fx: &Fx) {
    seen(&fx.repo, &["alice", "carol"]).await;
    fx.org
        .create(&admin(), &net(), "acme", Some("Acme"), "")
        .await
        .expect("admin creates");
    let set = |s: &'static str, r| async move {
        fx.org
            .set_member(&admin(), &net(), "acme", s, r)
            .await
            .expect(s)
    };
    set("user:static-token:alice", OrgRole::Owner).await;
    set("group::acme-dev", OrgRole::Maintainer).await;
    set("user:static-token:carol", OrgRole::Member).await;
    fx.org
        .remove_member(&admin(), &net(), "acme", "user:static-token:admin")
        .await
        .expect("the admin steps out");
    fx.org
        .attach(&alice(), &net(), "acme", REG, "acme", cargo())
        .await
        .expect("alice attaches acme");
}

async fn publish<S: TestService>(app: &S, token: &str, name: &str, version: &str) -> u16 {
    let req = TestRequest::put()
        .uri(&format!("/proxy/{REG}/api/v1/crates/new"))
        .insert_header(("Authorization", bearer(token)))
        .set_payload(make_publish_payload(name, version))
        .to_request();
    call_service(app, req).await.status().as_u16()
}

fn denied(r: Result<impl std::fmt::Debug, CoreError>) -> String {
    match r {
        Err(e @ CoreError::AccessDenied(_)) => e.to_string(),
        other => panic!("expected an access denial, got {other:?}"),
    }
}
fn conflict(r: Result<impl std::fmt::Debug, CoreError>) -> String {
    match r {
        Err(CoreError::Conflict(m)) => m,
        other => panic!("expected a conflict, got {other:?}"),
    }
}
fn unprocessable(r: Result<impl std::fmt::Debug, CoreError>) -> String {
    match r {
        Err(CoreError::Unprocessable(m)) => m,
        other => panic!("expected a 422, got {other:?}"),
    }
}

async fn owner_rows(fx: &Fx, name: &str) -> Vec<OwnerEntry> {
    fx.ownership.list_owners(REG, name).await.expect("owners")
}

#[actix_web::test]
async fn non_member_with_registry_publish_refused_under_org() {
    let (app, fx) = fixture(true).await;
    acme(&fx).await;
    assert_eq!(publish(&app, MALLORY, "acme/ui", "1.0.0").await, 403);
    assert_eq!(
        publish(&app, CAROL, "acme/ui", "1.0.0").await,
        403,
        "member is a read role"
    );
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    assert_eq!(
        publish(&app, MALLORY, "elsewhere", "1.0.0").await,
        200,
        "outside the prefix the union still applies"
    );
}

#[actix_web::test]
async fn toml_grant_on_the_node_lets_a_non_member_publish() {
    let mut grants = registry_grants(REG, RegistryKind::Cargo, false);
    grants.namespaces.push((
        "acme".into(),
        Node::new(
            Tier::Namespace,
            "namespace:acme",
            Some(GrantMap::new().grant(
                SubjectMatcher::User("static-token:mallory".into()),
                [Action::ReleasesPublish],
            )),
        ),
    ));
    let (app, fx) = fixture_on(REG, "cargo", grants, None, None).await;
    acme(&fx).await;
    assert_eq!(publish(&app, MALLORY, "acme/bot", "1.0.0").await, 200);
    assert_eq!(publish(&app, CAROL, "acme/bot", "1.0.1").await, 403);
}

#[actix_web::test]
async fn legacy_owner_row_does_not_pass_the_org_gate() {
    let (app, fx) = fixture(true).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let owners = fx.local.ownership.as_ref().expect("ownership port");
    for principal in ["static-token:mallory", "static-token:carol"] {
        owners
            .add_owner(
                REG,
                "acme/ui",
                OwnerEntry {
                    principal_type: "user".into(),
                    principal_id: principal.into(),
                    role: "maintainer".into(),
                    granted_by: None,
                },
            )
            .await
            .expect("legacy owner row");
    }
    let projected = fx
        .grant_repo
        .grants_on_node(REG, batlehub_core::ports::NodeKind::Package, "acme/ui")
        .await
        .expect("grants");
    assert!(
        projected.iter().any(
            |g| g.subject == SubjectMatcher::User("static-token:mallory".into())
                && g.actions.contains(&Action::ReleasesPublish)
        ),
        "{projected:?}"
    );
    assert_eq!(publish(&app, MALLORY, "acme/ui", "1.0.1").await, 403);
    assert_eq!(publish(&app, CAROL, "acme/ui", "1.0.2").await, 403);
}

#[actix_web::test]
async fn ancestor_toml_grant_does_not_open_an_attached_namespace() {
    let mut grants = registry_grants(REG, RegistryKind::Cargo, false);
    grants.namespaces.push((
        "corp".into(),
        Node::new(
            Tier::Namespace,
            "namespace:corp",
            Some(
                GrantMap::new().grant(SubjectMatcher::Role(Role::User), [Action::ReleasesPublish]),
            ),
        ),
    ));
    let (app, fx) = fixture_on(REG, "cargo", grants, None, None).await;
    seen(&fx.repo, &["alice"]).await;
    fx.org
        .create(&admin(), &net(), "corp", Some("Corp"), "")
        .await
        .expect("admin creates");
    fx.org
        .set_member(
            &admin(),
            &net(),
            "corp",
            "user:static-token:alice",
            OrgRole::Owner,
        )
        .await
        .expect("alice owns");
    fx.org
        .attach(&alice(), &net(), "corp", REG, "corp/pay", cargo())
        .await
        .expect("alice attaches corp/pay");
    assert_eq!(publish(&app, MALLORY, "corp/pay", "1.0.0").await, 403);
    assert_eq!(publish(&app, MALLORY, "corp/other", "1.0.0").await, 200);
}

#[actix_web::test]
async fn toml_grant_of_one_verb_does_not_open_another() {
    let mut grants = registry_grants(REG, RegistryKind::Cargo, true);
    grants.namespaces.push((
        "acme".into(),
        Node::new(
            Tier::Namespace,
            "namespace:acme",
            Some(GrantMap::new().grant(
                SubjectMatcher::User("static-token:mallory".into()),
                [Action::ReleasesYank],
            )),
        ),
    ));
    let (app, fx) = fixture_on(REG, "cargo", grants, None, None).await;
    acme(&fx).await;
    assert_eq!(publish(&app, MALLORY, "acme/bot", "1.0.0").await, 403);
    assert_eq!(publish(&app, BOB, "acme/bot", "1.0.0").await, 200);
    fx.local
        .yank(REG, "acme/bot", "1.0.0", &mallory(), None)
        .await
        .expect("the granted verb still passes the org gate");
}

#[actix_web::test]
async fn team_document_is_not_replayed_to_a_non_member() {
    const GEMS: &str = "local-gems";
    let (_app, fx) = fixture_on(
        GEMS,
        "rubygems",
        registry_grants(GEMS, RegistryKind::Rubygems, false),
        None,
        None,
    )
    .await;
    let documents = batlehub_core::services::document_cache::DocumentCache::new();
    fx.hot.write().await.document_cache = Some(Arc::clone(&documents));
    seen(&fx.repo, &["alice", "carol"]).await;
    fx.org
        .create(&admin(), &net(), "acme", Some("Acme"), "")
        .await
        .expect("admin creates");
    for (subject, role) in [
        ("user:static-token:alice", OrgRole::Owner),
        ("user:static-token:carol", OrgRole::Member),
    ] {
        fx.org
            .set_member(&admin(), &net(), "acme", subject, role)
            .await
            .expect(subject);
    }
    let gems = RegistryFacts {
        kind: RegistryKind::Rubygems,
        local_mode: true,
    };
    fx.org
        .attach(&alice(), &net(), "acme", GEMS, "acme", gems)
        .await
        .expect("alice attaches acme");
    let artifact = bytes::Bytes::from_static(b"gem-bytes");
    fx.local
        .publish(batlehub_core::services::local_registry::PublishRequest {
            validator: None,
            registry: GEMS.to_owned(),
            name: "acme".to_owned(),
            version: "1.0.0".to_owned(),
            checksum: hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&artifact)),
            artifact,
            index_metadata: serde_json::json!({ "name": "acme", "version": "1.0.0" }),
            unlisted: false,
            publisher: admin(),
            signature_bytes: None,
            signature_type: None,
        })
        .await
        .expect("publish");
    fx.ns
        .set_visibility(GEMS, "acme", Visibility::Team)
        .await
        .unwrap();
    let lists_acme = |id: Identity| {
        let local = Arc::clone(&fx.local);
        async move {
            local
                .get_rubygems_compact_versions(GEMS, &id)
                .await
                .expect("versions")
                .lines()
                .any(|l| l.starts_with("acme "))
        }
    };
    assert!(lists_acme(carol()).await, "a member sees it");
    assert!(!lists_acme(mallory()).await, "replayed to a non-member");
    let before = documents.generation(GEMS).await;
    fx.org
        .remove_member(&admin(), &net(), "acme", "user:static-token:carol")
        .await
        .expect("carol removed");
    assert!(documents.generation(GEMS).await > before);
}

#[actix_web::test]
async fn admin_publishes_under_any_org() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, ADMIN_TOKEN, "acme/admin", "1.0.0").await, 200);
}

#[actix_web::test]
async fn second_maintainer_publishes_after_first() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    assert_eq!(publish(&app, ERIN, "acme/ui", "1.0.1").await, 200);
    assert!(
        owner_rows(&fx, "acme/ui").await.is_empty(),
        "the organisation is the owner"
    );
}

#[actix_web::test]
async fn non_member_lifecycle_verbs_refused_under_org() {
    let (app, fx) = fixture(true).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let m = mallory();
    let gate = |e: String| {
        assert!(
            e.contains("belongs to an organisation"),
            "not the org gate: {e}"
        );
    };
    gate(denied(
        fx.local.yank(REG, "acme/ui", "1.0.0", &m, None).await,
    ));
    gate(denied(
        fx.local.delete_version(REG, "acme/ui", "1.0.0", &m).await,
    ));
    gate(denied(
        fx.local.yank(REG, "acme/ui", "1.0.0", &carol(), None).await,
    ));
    fx.local
        .yank(REG, "acme/ui", "1.0.0", &bob(), None)
        .await
        .expect("a maintainer yanks");
}

#[actix_web::test]
async fn non_member_retention_pin_refused() {
    let (app, fx) = fixture(true).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let e = denied(
        fx.local
            .set_retention_pin(REG, "acme/ui", "1.0.0", true, &mallory())
            .await,
    );
    assert!(e.contains("belongs to an organisation"), "{e}");
}

#[actix_web::test]
async fn non_member_channel_assign_refused() {
    const JB: &str = "local-jetbrains";
    let mut grants = registry_grants(JB, RegistryKind::Jetbrains, true);
    grants.registry = Node::new(
        Tier::Registry,
        format!("registry:{JB}"),
        Some(grants.registry.grants.clone().unwrap_or_default().grant(
            SubjectMatcher::Role(Role::User),
            [Action::JetbrainsChannelAssign],
        )),
    );
    let (_app, fx) = fixture_on(JB, "jetbrains", grants, None, None).await;
    seen(&fx.repo, &["alice"]).await;
    org_owned_by(&fx, "acme", "user:static-token:alice").await;
    let jb = RegistryFacts {
        kind: RegistryKind::Jetbrains,
        local_mode: true,
    };
    fx.org
        .attach(&alice(), &net(), "acme", JB, "acme", jb)
        .await
        .expect("alice attaches acme");
    let e = denied(
        fx.local
            .assign_channel(JB, "acme/ui", "1.0.0", "beta", &mallory())
            .await,
    );
    assert!(e.contains("belongs to an organisation"), "{e}");
}

fn roles_only_grants() -> RegistryGrants {
    let map = GrantMap::new()
        .grant(SubjectMatcher::Role(Role::Admin), Action::ALL.to_vec())
        .grant(
            SubjectMatcher::User("static-token:alice".into()),
            [Action::NamespacesClaim],
        );
    RegistryGrants {
        kind: RegistryKind::Cargo,
        registry: Node::new(Tier::Registry, format!("registry:{REG}"), Some(map)),
        namespaces: Vec::new(),
    }
}

#[actix_web::test]
async fn namespaces_claim_alone_lists_the_registry_for_the_attach_dialog() {
    let (app, fx) = fixture_on(REG, "cargo", roles_only_grants(), None, None).await;
    fx.access.write().await.user.clear();
    for (token, want) in [(ALICE, true), (MALLORY, false)] {
        let (s, body, _) = http(&app, Method::GET, "/api/v1/registries", Some(token), None).await;
        assert_eq!(s, 200);
        let listed = body
            .as_array()
            .expect("an array")
            .iter()
            .any(|r| r["name"] == REG);
        assert_eq!(listed, want, "{token}: only alice holds namespaces:claim");
    }
}

#[actix_web::test]
async fn org_grants_off_suppresses_role_grants() {
    let (app, fx) = fixture_on(REG, "cargo", roles_only_grants(), None, None).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    fx.ns
        .set_visibility(REG, "acme/ui", Visibility::Team)
        .await
        .unwrap();
    let read = |id: Identity| {
        let local = Arc::clone(&fx.local);
        async move {
            local
                .get_artifact(REG, "acme/ui", "1.0.0", Action::ReleasesRead, &id, &net())
                .await
                .map(|_| ())
        }
    };
    read(carol())
        .await
        .expect("a member reads through her role");
    let mut off = roles_only_grants();
    off.namespaces.push((
        "acme".into(),
        Node::new(Tier::Namespace, "namespace:acme", None).with_org_grants_off(true),
    ));
    fx.hot
        .write()
        .await
        .grants
        .insert(REG.into(), Arc::new(off));
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.1").await, 403);
    let refused = read(carol()).await;
    assert!(
        matches!(refused, Err(CoreError::AccessDenied(_))),
        "{refused:?}"
    );
}

#[actix_web::test]
async fn bulk_yank_instance_grant_refused_under_org() {
    let (app, fx) = fixture(true).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    assert_eq!(publish(&app, MALLORY, "outside", "1.0.0").await, 200);
    fx.hot.write().await.instance = Some(Arc::new(
        batlehub_core::services::authz::translate::instance_node(Some(&GrantMap::new().grant(
            SubjectMatcher::User("static-token:mallory".into()),
            [Action::ReleasesYank],
        ))),
    ));
    let req = TestRequest::post()
        .uri(&format!("/api/v1/admin/registries/{REG}/bulk-yank"))
        .insert_header(("Authorization", bearer(MALLORY)))
        .set_json(serde_json::json!({ "packages": [
            { "name": "acme/ui", "version": "1.0.0" },
            { "name": "outside", "version": "1.0.0" },
        ] }))
        .to_request();
    let resp = call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = read_body_json(resp).await;
    assert_eq!(body["failed"].as_array().map(Vec::len), Some(1), "{body}");
    let v = fx
        .local
        .backend
        .get_versions(REG, "acme/ui")
        .await
        .expect("versions");
    assert!(
        !v[0].yanked,
        "the bulk arm must not yank under an organisation"
    );
    let v = fx.local.backend.get_versions(REG, "outside").await.unwrap();
    assert!(
        v[0].yanked,
        "positive control: the same grant yanks outside it"
    );
}

#[actix_web::test]
async fn maintainer_cannot_add_member() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    seen(&fx.repo, &["mallory"]).await;
    denied(
        fx.org
            .set_member(
                &bob(),
                &net(),
                "acme",
                "user:static-token:mallory",
                OrgRole::Owner,
            )
            .await,
    );
    denied(
        fx.org
            .set_member(
                &carol(),
                &net(),
                "acme",
                "user:static-token:carol",
                OrgRole::Owner,
            )
            .await,
    );
}

#[actix_web::test]
async fn owner_adds_and_removes_members_and_a_member_may_leave() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    seen(&fx.repo, &["mallory"]).await;
    fx.org
        .set_member(
            &alice(),
            &net(),
            "acme",
            "user:static-token:mallory",
            OrgRole::Member,
        )
        .await
        .expect("owner adds");
    fx.org
        .remove_member(&alice(), &net(), "acme", "user:static-token:mallory")
        .await
        .expect("owner removes");
    fx.org
        .remove_member(&carol(), &net(), "acme", "user:static-token:carol")
        .await
        .expect("a member leaves");
    let left: Vec<String> = fx
        .store
        .members("acme")
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.subject)
        .collect();
    assert_eq!(left, ["user:static-token:alice", "group::acme-dev"]);
    denied(
        fx.org
            .remove_member(&bob(), &net(), "acme", "group::acme-dev")
            .await,
    );
}

#[actix_web::test]
async fn member_subjects_are_people_and_known_users() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    for bad in ["*", "role:user", "token:ci", "user:nobody-without-provider"] {
        unprocessable(
            fx.org
                .set_member(&alice(), &net(), "acme", bad, OrgRole::Member)
                .await,
        );
    }
    let m = unprocessable(
        fx.org
            .set_member(
                &alice(),
                &net(),
                "acme",
                "user:static-token:ghost",
                OrgRole::Member,
            )
            .await,
    );
    assert!(m.contains("no user by that name"), "{m}");
    fx.org
        .set_member(
            &alice(),
            &net(),
            "acme",
            "group:oidc:never-seen",
            OrgRole::Member,
        )
        .await
        .expect("a group is accepted as written");
}

#[actix_web::test]
async fn last_owner_cannot_leave_or_be_demoted() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    conflict(
        fx.org
            .set_member(
                &alice(),
                &net(),
                "acme",
                "user:static-token:alice",
                OrgRole::Member,
            )
            .await,
    );
    conflict(
        fx.org
            .remove_member(&alice(), &net(), "acme", "user:static-token:alice")
            .await,
    );
}

#[actix_web::test]
async fn admin_bypasses_last_owner_rule() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    fx.org
        .remove_member(&admin(), &net(), "acme", "user:static-token:alice")
        .await
        .expect("an admin may leave an org ownerless");
}

#[actix_web::test]
async fn attach_rule_1_non_owner_refused() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    denied(
        fx.org
            .attach(&bob(), &net(), "acme", REG, "acme-two", cargo())
            .await,
    );
    assert!(matches!(
        fx.org
            .attach(&mallory(), &net(), "acme", REG, "acme-two", cargo())
            .await,
        Err(CoreError::NotFound(_))
    ));
}

#[actix_web::test]
async fn attach_rule_2_requires_namespaces_claim() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    fx.org
        .set_member(
            &alice(),
            &net(),
            "acme",
            "user:static-token:carol",
            OrgRole::Owner,
        )
        .await
        .unwrap();
    let e = denied(
        fx.org
            .attach(&carol(), &net(), "acme", REG, "acme-two", cargo())
            .await,
    );
    assert!(e.contains("namespaces:claim"), "{e}");
}

#[actix_web::test]
async fn attach_rule_3_proxy_registry_refused() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    let proxy = RegistryFacts {
        local_mode: false,
        ..cargo()
    };
    unprocessable(
        fx.org
            .attach(&alice(), &net(), "acme", REG, "acme-two", proxy)
            .await,
    );
}

#[actix_web::test]
async fn overlap_409_omits_hidden_name() {
    let (_app, fx) = fixture(false).await;
    seen(&fx.repo, &["alice", "mallory"]).await;
    fx.org
        .create(&admin(), &net(), "acme-corp", None, "")
        .await
        .unwrap();
    fx.org
        .set_member(
            &admin(),
            &net(),
            "acme-corp",
            "user:static-token:alice",
            OrgRole::Owner,
        )
        .await
        .unwrap();
    fx.org
        .attach(&alice(), &net(), "acme-corp", REG, "acme", cargo())
        .await
        .unwrap();
    fx.org
        .create(&admin(), &net(), "beta", None, "")
        .await
        .unwrap();
    fx.org
        .set_member(
            &admin(),
            &net(),
            "beta",
            "user:static-token:mallory",
            OrgRole::Owner,
        )
        .await
        .unwrap();
    for prefix in ["acme/tools", "acme"] {
        let m = conflict(
            fx.org
                .attach(&mallory(), &net(), "beta", REG, prefix, cargo())
                .await,
        );
        assert!(!m.contains("acme-corp"), "hidden org named: {m}");
    }
    assert!(
        fx.org
            .attach(&mallory(), &net(), "beta", REG, "acmex", cargo())
            .await
            .is_ok(),
        "overlap is on segment boundaries"
    );
    let m = conflict(
        fx.org
            .attach(&admin(), &net(), "beta", REG, "acme/x", cargo())
            .await,
    );
    assert!(m.contains("acme-corp"), "{m}");
}

#[actix_web::test]
async fn attach_over_foreign_owned_package_refused() {
    let (app, fx) = fixture(true).await;
    seen(&fx.repo, &["alice"]).await;
    assert_eq!(publish(&app, MALLORY, "acme/x", "1.0.0").await, 200);
    assert_eq!(owner_rows(&fx, "acme/x").await.len(), 1);
    fx.org
        .create(&admin(), &net(), "acme", None, "")
        .await
        .unwrap();
    fx.org
        .set_member(
            &admin(),
            &net(),
            "acme",
            "user:static-token:alice",
            OrgRole::Owner,
        )
        .await
        .unwrap();
    let m = conflict(
        fx.org
            .attach(&alice(), &net(), "acme", REG, "acme", cargo())
            .await,
    );
    assert!(m.contains("acme/x"), "names the packages: {m}");
    assert!(fx.store.all_namespaces(REG).await.unwrap().is_empty());
    fx.org
        .attach(&admin(), &net(), "acme", REG, "acme", cargo())
        .await
        .expect("an admin decides the takeover");
    assert!(owner_rows(&fx, "acme/x").await.is_empty());
}

#[actix_web::test]
async fn attach_sealed_refused() {
    let mut grants = registry_grants(REG, RegistryKind::Cargo, false);
    grants.namespaces.push((
        "acme".into(),
        Node::new(Tier::Namespace, "namespace:acme", Some(GrantMap::sealed())),
    ));
    let (_app, fx) = fixture_on(REG, "cargo", grants, None, None).await;
    seen(&fx.repo, &["alice"]).await;
    fx.org
        .create(&admin(), &net(), "acme", None, "")
        .await
        .unwrap();
    fx.org
        .set_member(
            &admin(),
            &net(),
            "acme",
            "user:static-token:alice",
            OrgRole::Owner,
        )
        .await
        .unwrap();
    let m = conflict(
        fx.org
            .attach(&alice(), &net(), "acme", REG, "acme/sub", cargo())
            .await,
    );
    assert!(m.contains("sealed"), "{m}");
}

#[actix_web::test]
async fn seal_suppresses_role_grants() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let mut sealed = registry_grants(REG, RegistryKind::Cargo, false);
    sealed.namespaces.push((
        "acme".into(),
        Node::new(Tier::Namespace, "namespace:acme", Some(GrantMap::sealed())),
    ));
    fx.hot
        .write()
        .await
        .grants
        .insert(REG.into(), Arc::new(sealed));
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.1").await, 403);
}

#[actix_web::test]
async fn owner_cannot_detach_with_packages() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let m = conflict(fx.org.detach(&alice(), &net(), "acme", REG, "acme").await);
    assert!(m.contains("only an administrator"), "{m}");
    fx.org
        .detach(&admin(), &net(), "acme", REG, "acme")
        .await
        .expect("an admin decides");
    assert!(fx.store.all_namespaces(REG).await.unwrap().is_empty());
}

#[actix_web::test]
async fn attach_removes_owner_rows_and_grants() {
    let (app, fx) = fixture(true).await;
    seen(&fx.repo, &["alice"]).await;
    assert_eq!(publish(&app, ALICE, "acme/old", "1.0.0").await, 200);
    assert_eq!(owner_rows(&fx, "acme/old").await.len(), 1);
    use batlehub_core::ports::GrantRepository as _;
    assert!(!fx
        .grant_repo
        .grants_for(REG, "acme/old", None)
        .await
        .unwrap()
        .is_empty());
    fx.org
        .create(&admin(), &net(), "acme", None, "")
        .await
        .unwrap();
    fx.org
        .set_member(
            &admin(),
            &net(),
            "acme",
            "user:static-token:alice",
            OrgRole::Owner,
        )
        .await
        .unwrap();
    fx.org
        .attach(&alice(), &net(), "acme", REG, "acme", cargo())
        .await
        .expect("every owner is a member");
    assert!(owner_rows(&fx, "acme/old").await.is_empty());
    assert!(fx
        .grant_repo
        .grants_for(REG, "acme/old", None)
        .await
        .unwrap()
        .is_empty());
}

async fn seed(fx: &Fx, name: &str, version: &str, at: i64) {
    let pkg = batlehub_core::entities::PublishedPackage {
        yank_reason: None,
        registry: REG.to_owned(),
        name: name.to_owned(),
        version: version.to_owned(),
        checksum: format!("{:064x}", 0u64),
        yanked: false,
        deprecated: false,
        deprecation_message: None,
        unlisted: false,
        index_metadata: serde_json::json!({}),
        published_at: chrono::DateTime::UNIX_EPOCH + chrono::Duration::seconds(at),
        published_by: None,
        signature_bytes: None,
        signature_type: None,
        visibility: Visibility::Public,
        retention_keep: false,
    };
    fx.local.backend.publish(pkg).await.expect("publish");
    fx.local
        .backend
        .commit_publish(REG, name, version)
        .await
        .expect("commit");
}

fn owner(user: &str) -> OwnerEntry {
    OwnerEntry {
        principal_type: "user".into(),
        principal_id: format!("static-token:{user}"),
        role: "admin".into(),
        granted_by: None,
    }
}

async fn org_owned_by(fx: &Fx, slug: &str, owner: &str) {
    fx.org
        .create(&admin(), &net(), slug, None, "")
        .await
        .expect("admin creates");
    fx.org
        .set_member(&admin(), &net(), slug, owner, OrgRole::Owner)
        .await
        .expect("owner");
    fx.org
        .remove_member(&admin(), &net(), slug, "user:static-token:admin")
        .await
        .expect("the admin steps out");
}

#[actix_web::test]
async fn org_scans_see_every_package_past_a_thousand_versions() {
    let (_app, fx) = fixture(false).await;
    seen(&fx.repo, &["alice"]).await;
    for p in 0..40 {
        for v in 0..30 {
            seed(
                &fx,
                &format!("acme/p{p:02}"),
                &format!("1.0.{v}"),
                p * 100 + v,
            )
            .await;
        }
    }
    fx.ownership
        .add_owner(REG, "acme/p39", owner("mallory"))
        .await
        .unwrap();
    org_owned_by(&fx, "acme", "user:static-token:alice").await;
    let m = conflict(
        fx.org
            .attach(&alice(), &net(), "acme", REG, "acme", cargo())
            .await,
    );
    assert!(m.contains("acme/p39"), "rule 5 saw the last package: {m}");
    fx.org
        .attach(&admin(), &net(), "acme", REG, "acme", cargo())
        .await
        .expect("an admin decides the takeover");
    assert!(owner_rows(&fx, "acme/p39").await.is_empty());
    fx.org
        .edit(
            &alice(),
            &net(),
            "acme",
            None,
            None,
            Some(Some(Visibility::Private)),
        )
        .await
        .unwrap();
    let n = fx
        .org
        .apply_default_visibility(&alice(), &net(), "acme")
        .await
        .unwrap();
    assert_eq!(n, 40);
    assert_eq!(
        fx.ns.get_visibility(REG, "acme/p39").await.unwrap(),
        Visibility::Private
    );
}

struct VisibilityFailsAfter {
    inner: Arc<InMemoryTeamNamespaceStore>,
    writes_left: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl TeamNamespacePort for VisibilityFailsAfter {
    async fn find_namespace(
        &self,
        r: &str,
        p: &str,
    ) -> Result<Option<batlehub_core::entities::TeamNamespace>, CoreError> {
        self.inner.find_namespace(r, p).await
    }
    async fn list_namespaces(
        &self,
        r: &str,
    ) -> Result<Vec<batlehub_core::entities::TeamNamespace>, CoreError> {
        self.inner.list_namespaces(r).await
    }
    async fn claim_namespace(
        &self,
        ns: batlehub_core::entities::TeamNamespace,
    ) -> Result<(), CoreError> {
        self.inner.claim_namespace(ns).await
    }
    async fn release_namespace(&self, r: &str, p: &str) -> Result<(), CoreError> {
        self.inner.release_namespace(r, p).await
    }
    async fn set_visibility(&self, r: &str, p: &str, v: Visibility) -> Result<(), CoreError> {
        let left = self.writes_left.load(std::sync::atomic::Ordering::SeqCst);
        if left == 0 {
            return Err(CoreError::Database("visibility store down".into()));
        }
        self.writes_left
            .store(left - 1, std::sync::atomic::Ordering::SeqCst);
        self.inner.set_visibility(r, p, v).await
    }
    async fn get_visibility(&self, r: &str, p: &str) -> Result<Visibility, CoreError> {
        self.inner.get_visibility(r, p).await
    }
    async fn list_namespaces_for_groups(
        &self,
        g: &[String],
    ) -> Result<Vec<batlehub_core::entities::TeamNamespace>, CoreError> {
        self.inner.list_namespaces_for_groups(g).await
    }
    async fn list_packages_in_namespace(
        &self,
        r: &str,
        p: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<batlehub_core::entities::NamespacePackage>, CoreError> {
        self.inner
            .list_packages_in_namespace(r, p, limit, offset)
            .await
    }
    async fn count_packages_in_namespace(&self, r: &str, p: &str) -> Result<u64, CoreError> {
        self.inner.count_packages_in_namespace(r, p).await
    }
    async fn visible_orgs(
        &self,
        viewer: &batlehub_core::entities::ExploreViewer,
        readable: &[batlehub_core::entities::ReadableScope],
        only: Option<&str>,
        limit: u64,
        offset: u64,
    ) -> Result<(Vec<String>, u64), CoreError> {
        self.inner
            .visible_orgs(viewer, readable, only, limit, offset)
            .await
    }
    async fn org_packages(
        &self,
        slug: &str,
        registry: Option<&str>,
        viewer: &batlehub_core::entities::ExploreViewer,
        readable: &[batlehub_core::entities::ReadableScope],
        limit: u64,
        offset: u64,
    ) -> Result<(Vec<batlehub_core::entities::OrgPackage>, u64), CoreError> {
        self.inner
            .org_packages(slug, registry, viewer, readable, limit, offset)
            .await
    }
    async fn org_package_counts(&self, slugs: &[String]) -> Result<Vec<(String, u64)>, CoreError> {
        self.inner.org_package_counts(slugs).await
    }
    async fn namespace_packages(
        &self,
        ns: &OrgNamespace,
    ) -> Result<Vec<batlehub_core::entities::OrgPackage>, CoreError> {
        self.inner.namespace_packages(ns).await
    }
}

async fn audit_details(fx: &Fx, action: AccessAction) -> Vec<String> {
    fx.repo
        .list_events(EventFilter {
            actions: vec![action],
            limit: 100,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| e.detail)
        .collect()
}

#[actix_web::test]
async fn partial_default_visibility_apply_is_audited() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    for p in ["acme/a", "acme/b", "acme/c"] {
        seed(&fx, p, "1.0.0", 1).await;
    }
    fx.org
        .edit(
            &alice(),
            &net(),
            "acme",
            None,
            None,
            Some(Some(Visibility::Private)),
        )
        .await
        .unwrap();
    let failing = OrgService::new(
        fx.store.clone() as Arc<dyn OrganisationPort>,
        fx.hot.clone(),
    )
    .with_audit(Arc::clone(&fx.repo))
    .with_packages(Arc::new(VisibilityFailsAfter {
        inner: fx.ns.clone(),
        writes_left: 1.into(),
    }) as Arc<dyn TeamNamespacePort>);
    let r = failing
        .apply_default_visibility(&alice(), &net(), "acme")
        .await;
    assert!(matches!(r, Err(CoreError::Database(_))), "{r:?}");
    let details = audit_details(&fx, AccessAction::OrgVisibilityDefaultSet).await;
    assert!(
        details
            .iter()
            .any(|d| d.contains("packages=1") && d.contains("failed=true")),
        "{details:?}"
    );
}

#[actix_web::test]
async fn handover_refusal_leaves_every_namespace_untouched() {
    let (_app, fx) = fixture(false).await;
    seen(&fx.repo, &["alice"]).await;
    seed(&fx, "acme/x", "1.0.0", 1).await;
    seed(&fx, "zeta/y", "1.0.0", 1).await;
    org_owned_by(&fx, "acme", "user:static-token:alice").await;
    for prefix in ["acme", "zeta"] {
        fx.org
            .attach(&admin(), &net(), "acme", REG, prefix, cargo())
            .await
            .expect("an admin attaches");
    }
    fx.ownership
        .add_owner(REG, "acme/x", owner("alice"))
        .await
        .unwrap();
    fx.ownership
        .add_owner(REG, "zeta/y", owner("mallory"))
        .await
        .unwrap();
    let m = conflict(fx.org.handover(&alice(), &net(), "acme").await);
    assert!(m.contains("zeta/y"), "{m}");
    assert_eq!(
        owner_rows(&fx, "acme/x").await.len(),
        1,
        "the first namespace is not half handed over"
    );
}

#[actix_web::test]
async fn parent_org_leaves_a_nested_org_packages_alone() {
    let (_app, fx) = fixture(false).await;
    seen(&fx.repo, &["alice", "carol"]).await;
    org_owned_by(&fx, "platform", "user:static-token:alice").await;
    org_owned_by(&fx, "security", "user:static-token:carol").await;
    fx.org
        .attach(&alice(), &net(), "platform", REG, "acme", cargo())
        .await
        .expect("attach");
    fx.store
        .insert_migrated_namespace(OrgNamespace {
            slug: "security".into(),
            registry: REG.into(),
            prefix: "acme/secret".into(),
            separator: '/',
        })
        .await;
    seed(&fx, "acme/ui", "1.0.0", 1).await;
    seed(&fx, "acme/secret/x", "1.0.0", 2).await;
    fx.ownership
        .add_owner(REG, "acme/secret/x", owner("mallory"))
        .await
        .unwrap();

    let names = |rows: Vec<batlehub_core::entities::OrgPackage>| {
        rows.into_iter().map(|p| p.name).collect::<Vec<_>>()
    };
    let (rows, total) = fx
        .org
        .packages(&alice(), "platform", None, 0, 100)
        .await
        .unwrap();
    assert_eq!((names(rows), total), (vec!["acme/ui".to_owned()], 1));
    let (rows, _) = fx
        .org
        .packages(&carol(), "security", None, 0, 100)
        .await
        .unwrap();
    assert_eq!(names(rows), ["acme/secret/x"]);

    fx.org
        .edit(
            &alice(),
            &net(),
            "platform",
            None,
            None,
            Some(Some(Visibility::Private)),
        )
        .await
        .unwrap();
    let n = fx
        .org
        .apply_default_visibility(&alice(), &net(), "platform")
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        fx.ns.get_visibility(REG, "acme/secret/x").await.unwrap(),
        Visibility::Public,
        "the child's package keeps its visibility"
    );

    let removed = fx
        .org
        .handover(&alice(), &net(), "platform")
        .await
        .expect("the child's foreign owner is not the parent's");
    assert_eq!(removed, 0);
    assert_eq!(owner_rows(&fx, "acme/secret/x").await.len(), 1);
}

#[actix_web::test]
async fn org_changes_flush_the_explore_cache() {
    use batlehub_core::services::ExploreCache;
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    let explore = Arc::new(ExploreCache::new());
    let here = OrgService::new(
        fx.store.clone() as Arc<dyn OrganisationPort>,
        fx.hot.clone(),
    )
    .with_audit(Arc::clone(&fx.repo))
    .with_packages(fx.ns.clone() as Arc<dyn TeamNamespacePort>)
    .with_explore_cache(Arc::clone(&explore));
    let cached = || async {
        explore
            .set_packages("k", Vec::new(), 1, vec![REG.to_owned()])
            .await;
    };
    let flushed = || async { explore.get_packages("k").await.is_none() };

    cached().await;
    here.remove_member(&admin(), &net(), "acme", "user:static-token:carol")
        .await
        .expect("carol removed");
    assert!(flushed().await, "member removal");

    cached().await;
    here.edit(
        &alice(),
        &net(),
        "acme",
        None,
        None,
        Some(Some(Visibility::Private)),
    )
    .await
    .unwrap();
    seed(&fx, "acme/ui", "1.0.0", 1).await;
    here.apply_default_visibility(&alice(), &net(), "acme")
        .await
        .unwrap();
    assert!(flushed().await, "default visibility applied");

    cached().await;
    fx.org
        .detach(&admin(), &net(), "acme", REG, "acme")
        .await
        .unwrap();
    assert!(!flushed().await, "another service's write");
    here.rebuild().await.unwrap();
    assert!(flushed().await, "the cluster-sync rebuild");
}

#[actix_web::test]
async fn org_roles_count_anywhere_in_the_registry() {
    use batlehub_core::services::authz::holds_anywhere_in_registry;
    let closed = GrantMap::new()
        .grant(SubjectMatcher::Role(Role::Admin), Action::ALL.to_vec())
        .grant(
            SubjectMatcher::User("static-token:alice".into()),
            [Action::NamespacesClaim],
        );
    let grants = RegistryGrants {
        kind: RegistryKind::Cargo,
        registry: Node::new(Tier::Registry, format!("registry:{REG}"), Some(closed)),
        namespaces: Vec::new(),
    };
    let (app, fx) = fixture_on(REG, "cargo", grants, None, None).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let holds = |id: Identity, a: Action| {
        let hot = fx.hot.clone();
        async move { holds_anywhere_in_registry(&hot, REG, &id, a).await }
    };
    assert!(holds(bob(), Action::ReleasesPublish).await, "a maintainer");
    assert!(holds(carol(), Action::ReleasesRead).await, "a member");
    assert!(
        !holds(carol(), Action::ReleasesPublish).await,
        "not a member's"
    );
    assert!(!holds(mallory(), Action::ReleasesRead).await, "an outsider");
}

#[actix_web::test]
async fn sealed_flag_follows_what_the_resolver_cuts() {
    let (app, fx) = fixture(false).await;
    seen(&fx.repo, &["alice"]).await;
    org_owned_by(&fx, "acme-ui", "user:static-token:alice").await;
    fx.org
        .set_member(
            &admin(),
            &net(),
            "acme-ui",
            "group::acme-dev",
            OrgRole::Maintainer,
        )
        .await
        .unwrap();
    let ns = fx
        .org
        .attach(&alice(), &net(), "acme-ui", REG, "acme/ui", cargo())
        .await
        .expect("attach");
    let seal_at = |prefix: &'static str| {
        let hot = fx.hot.clone();
        async move {
            let mut g = registry_grants(REG, RegistryKind::Cargo, false);
            g.namespaces.push((
                prefix.into(),
                Node::new(
                    Tier::Namespace,
                    format!("namespace:{prefix}"),
                    Some(GrantMap::sealed()),
                ),
            ));
            hot.write().await.grants.insert(REG.into(), Arc::new(g));
        }
    };
    seal_at("acme").await;
    assert!(!fx.org.operator_facts(&ns).await.sealed, "an ancestor seal");
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    seal_at("acme/ui").await;
    assert!(
        fx.org.operator_facts(&ns).await.sealed,
        "a seal at the prefix"
    );
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.1").await, 403);
}

#[actix_web::test]
async fn org_default_visibility_applies_at_first_publish() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    fx.org
        .edit(
            &alice(),
            &net(),
            "acme",
            None,
            None,
            Some(Some(Visibility::Team)),
        )
        .await
        .expect("narrower than public");
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let v = fx.local.backend.get_versions(REG, "acme/ui").await.unwrap();
    assert_eq!(v[0].visibility, Visibility::Team);
    assert_eq!(publish(&app, ADMIN_TOKEN, "outside", "1.0.0").await, 200);
    let v = fx.local.backend.get_versions(REG, "outside").await.unwrap();
    assert_eq!(
        v[0].visibility,
        Visibility::Public,
        "outside the org: unchanged"
    );
}

#[actix_web::test]
async fn owner_cannot_widen_past_floor() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    let mut tiers = batlehub_core::entities::RegistryPolicyTiers::open(RegistryKind::Cargo, REG);
    tiers.registry.visibility = Some(Visibility::Internal);
    fx.hot.write().await.policy_tiers = [(REG.to_owned(), Arc::new(tiers))].into();
    let m = unprocessable(
        fx.org
            .edit(
                &alice(),
                &net(),
                "acme",
                None,
                None,
                Some(Some(Visibility::Public)),
            )
            .await,
    );
    assert!(m.contains("internal"), "names the floor: {m}");
    fx.org
        .edit(
            &alice(),
            &net(),
            "acme",
            None,
            None,
            Some(Some(Visibility::Team)),
        )
        .await
        .expect("narrower is fine");
}

#[actix_web::test]
async fn team_visible_package_hidden_from_non_member() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    fx.ns
        .set_visibility(REG, "acme/ui", Visibility::Team)
        .await
        .unwrap();
    let read = |id: Identity| {
        let local = Arc::clone(&fx.local);
        async move {
            local
                .get_artifact(REG, "acme/ui", "1.0.0", Action::ReleasesRead, &id, &net())
                .await
                .map(|_| ())
        }
    };
    read(carol()).await.expect("a member reads");
    assert!(read(mallory()).await.is_err(), "a non-member does not");
}

#[actix_web::test]
async fn hidden_org_404_parity() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    let hidden = fx.org.visible(&mallory(), "acme").await.unwrap_err();
    let unknown = fx.org.visible(&mallory(), "no-such-org").await.unwrap_err();
    assert!(matches!(hidden, CoreError::NotFound(_)));
    assert_eq!(hidden.to_string(), unknown.to_string());
    assert!(
        fx.org.visible(&carol(), "acme").await.is_ok(),
        "a member sees it"
    );
}

#[actix_web::test]
async fn members_list_member_only() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    assert!(
        fx.org.visible(&mallory(), "acme").await.is_ok(),
        "reads a public package"
    );
    denied(fx.org.members(&mallory(), "acme").await);
    assert_eq!(fx.org.members(&carol(), "acme").await.unwrap().len(), 3);
}

#[actix_web::test]
async fn empty_org_opens_for_its_owner() {
    let (_app, fx) = fixture(false).await;
    seen(&fx.repo, &["alice"]).await;
    fx.org
        .create(&admin(), &net(), "fresh", None, "")
        .await
        .unwrap();
    fx.org
        .set_member(
            &admin(),
            &net(),
            "fresh",
            "user:static-token:alice",
            OrgRole::Owner,
        )
        .await
        .unwrap();
    assert!(fx.org.visible(&alice(), "fresh").await.is_ok());
    assert!(fx.org.visible(&mallory(), "fresh").await.is_err());
}

#[actix_web::test]
async fn orgs_create_closed_by_default() {
    let (_app, fx) = fixture(false).await;
    let e = denied(fx.org.create(&mallory(), &net(), "mine", None, "").await);
    assert!(e.contains("orgs:create"), "{e}");
    unprocessable(fx.org.create(&admin(), &net(), "Bad_Slug", None, "").await);
}

#[actix_web::test]
async fn org_create_cap_per_user() {
    let (_app, fx) = fixture(false).await;
    fx.hot.write().await.instance = Some(Arc::new(
        batlehub_core::services::authz::translate::instance_node(Some(&GrantMap::new().grant(
            SubjectMatcher::User("static-token:mallory".into()),
            [Action::OrgsCreate],
        ))),
    ));
    for i in 0..20 {
        fx.org
            .create(&mallory(), &net(), &format!("m{i}"), None, "")
            .await
            .expect("under the cap, opened by a grant");
    }
    unprocessable(fx.org.create(&mallory(), &net(), "m20", None, "").await);
}

#[actix_web::test]
async fn deleted_slug_is_never_reused() {
    let (_app, fx) = fixture(false).await;
    fx.org
        .create(&admin(), &net(), "gone", None, "")
        .await
        .unwrap();
    fx.org.delete(&admin(), &net(), "gone").await.unwrap();
    conflict(fx.org.create(&admin(), &net(), "gone", None, "").await);
}

#[actix_web::test]
async fn every_org_write_audited() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    fx.org
        .edit(&alice(), &net(), "acme", Some("Acme Inc"), None, None)
        .await
        .unwrap();
    fx.org
        .edit(
            &alice(),
            &net(),
            "acme",
            None,
            None,
            Some(Some(Visibility::Private)),
        )
        .await
        .unwrap();
    fx.store
        .set_member(
            "acme",
            OrgMember {
                subject: "group::ops".into(),
                role: OrgRole::Maintainer,
                verbs_pending: true,
            },
        )
        .await
        .unwrap();
    fx.org
        .set_member(&alice(), &net(), "acme", "group::ops", OrgRole::Maintainer)
        .await
        .unwrap();
    seed(&fx, "acme/x", "1.0.0", 1).await;
    fx.ownership
        .add_owner(REG, "acme/x", owner("alice"))
        .await
        .unwrap();
    assert_eq!(fx.org.handover(&alice(), &net(), "acme").await.unwrap(), 1);
    fx.org
        .detach(&admin(), &net(), "acme", REG, "acme")
        .await
        .unwrap();
    fx.org.delete(&alice(), &net(), "acme").await.unwrap();
    let member_sets = audit_details(&fx, AccessAction::OrgMemberSet).await;
    assert!(
        member_sets.iter().any(|d| d.contains("verbs=confirmed")),
        "{member_sets:?}"
    );
    let removals = audit_details(&fx, AccessAction::RemoveOwner).await;
    assert!(
        removals
            .iter()
            .any(|d| d.contains("reason=handed to organisation")),
        "{removals:?}"
    );
    let actions: std::collections::BTreeSet<&str> = fx
        .repo
        .list_events(EventFilter {
            limit: 1000,
            ..Default::default()
        })
        .await
        .unwrap()
        .iter()
        .map(|e| e.action.as_str())
        .collect();
    for a in [
        AccessAction::OrgCreated,
        AccessAction::OrgMemberSet,
        AccessAction::OrgMemberRemoved,
        AccessAction::OrgNamespaceAttached,
        AccessAction::OrgEdited,
        AccessAction::OrgNamespaceDetached,
        AccessAction::OrgDeleted,
        AccessAction::OrgVisibilityDefaultSet,
        AccessAction::RemoveOwner,
    ] {
        assert!(actions.contains(a.as_str()), "{} not audited", a.as_str());
    }
}

#[actix_web::test]
async fn claim_route_under_orgs_writes_an_org_and_gates_publish() {
    let (app, fx) = fixture(true).await;
    let req = TestRequest::post()
        .uri(&format!("/api/v1/admin/registries/{REG}/namespaces"))
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({ "prefix": "acme", "group_id": "acme-dev" }))
        .to_request();
    assert_eq!(call_service(&app, req).await.status(), 204);

    let dump = fx.store.dump().await.unwrap();
    assert_eq!(dump.namespaces.len(), 1);
    let slug = &dump.namespaces[0].slug;
    assert_eq!(slug, "acme-dev");
    assert_eq!(
        dump.members,
        vec![(
            slug.clone(),
            OrgMember {
                subject: "group::acme-dev".into(),
                role: OrgRole::Maintainer,
                verbs_pending: true,
            }
        )],
        "ownerless, the group a pending maintainer: migration 076's shape"
    );
    assert_eq!(publish(&app, MALLORY, "acme/x", "1.0.0").await, 403);
    assert_eq!(publish(&app, BOB, "acme/x", "1.0.0").await, 200);

    let req = TestRequest::get()
        .uri(&format!("/api/v1/admin/registries/{REG}/namespaces"))
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .to_request();
    let body: serde_json::Value = read_body_json(call_service(&app, req).await).await;
    assert_eq!(body[0]["prefix"], "acme");
    assert_eq!(body[0]["group_id"], "acme-dev");

    let req = TestRequest::post()
        .uri(&format!("/api/v1/admin/registries/{REG}/namespaces"))
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({ "prefix": "acme2", "group_id": "acme-dev" }))
        .to_request();
    assert_eq!(call_service(&app, req).await.status(), 204);
    assert_eq!(fx.store.list_orgs().await.unwrap().len(), 1);

    let req = TestRequest::post()
        .uri(&format!("/api/v1/admin/registries/{REG}/namespaces"))
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({ "prefix": "acme/sub", "group_id": "other" }))
        .to_request();
    assert_eq!(call_service(&app, req).await.status(), 409);
    assert_eq!(
        fx.store.list_orgs().await.unwrap().len(),
        1,
        "the refused claim's new organisation is gone"
    );
}

#[actix_web::test]
async fn claim_route_does_not_reuse_an_org_with_an_owner() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    let ns = fx
        .org
        .claim_for_group(&admin(), &net(), REG, "billing", "acme-dev", cargo())
        .await
        .expect("claim");
    assert_ne!(ns.slug, "acme", "alice gains nothing on billing");
    assert_eq!(fx.store.namespaces("acme").await.unwrap().len(), 1);
    let again = fx
        .org
        .claim_for_group(&admin(), &net(), REG, "billing2", "acme-dev", cargo())
        .await
        .expect("claim");
    assert_eq!(again.slug, ns.slug, "a claim-born org is reused");
}

#[actix_web::test]
async fn claim_route_respects_the_creator_cap() {
    let (_app, fx) = fixture(false).await;
    for i in 0..20 {
        let slug = format!("loop{i}");
        fx.org
            .create(&admin(), &net(), &slug, None, "")
            .await
            .expect("under the cap");
        fx.org
            .delete(&admin(), &net(), &slug)
            .await
            .expect("delete");
    }
    let m = unprocessable(
        fx.org
            .claim_for_group(&admin(), &net(), REG, "acme", "acme-dev", cargo())
            .await,
    );
    assert!(m.contains("20 organisations"), "{m}");
}

async fn acme_as_migration_076_leaves_a_claim(fx: &Fx) {
    seen(&fx.repo, &["alice"]).await;
    fx.org
        .create(&admin(), &net(), "acme", Some("Acme"), "")
        .await
        .expect("admin creates");
    fx.org
        .remove_member(&admin(), &net(), "acme", "user:static-token:admin")
        .await
        .expect("ownerless, as migrated");
    fx.store
        .set_member(
            "acme",
            OrgMember {
                subject: "group::acme-dev".into(),
                role: OrgRole::Maintainer,
                verbs_pending: true,
            },
        )
        .await
        .expect("seed the migrated row");
    fx.org
        .attach(&admin(), &net(), "acme", REG, "acme", cargo())
        .await
        .expect("attach");
}

async fn acme_member_list<S: TestService>(app: &S, token: &str) -> serde_json::Value {
    let req = TestRequest::get()
        .uri("/api/v1/orgs/acme/members")
        .insert_header(("Authorization", bearer(token)))
        .to_request();
    read_body_json(call_service(app, req).await).await
}

#[actix_web::test]
async fn migrated_maintainer_gains_role_verbs_only_once_confirmed() {
    let (app, fx) = fixture(true).await;
    acme_as_migration_076_leaves_a_claim(&fx).await;
    assert_eq!(
        publish(&app, BOB, "acme/ui", "1.0.0").await,
        200,
        "a registry grant still lets the claim group through the org gate"
    );
    assert_eq!(publish(&app, MALLORY, "acme/ui", "1.0.1").await, 403);

    let (app, fx) = fixture(false).await;
    acme_as_migration_076_leaves_a_claim(&fx).await;
    let rows = acme_member_list(&app, BOB).await;
    assert_eq!(rows[0]["role"], "maintainer");
    assert_eq!(rows[0]["verbs_pending"], true);
    assert_eq!(
        publish(&app, BOB, "acme/ui", "1.0.0").await,
        403,
        "a pending maintainer row grants no publish"
    );

    let req = TestRequest::put()
        .uri("/api/v1/orgs/acme/members/group::acme-dev")
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({ "role": "maintainer" }))
        .to_request();
    assert_eq!(
        call_service(&app, req).await.status(),
        204,
        "an admin setting the same role confirms it"
    );
    let rows = acme_member_list(&app, BOB).await;
    assert_eq!(rows[0]["verbs_pending"], false);
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
}

#[actix_web::test]
async fn claims_for_a_spaced_group_share_one_org() {
    let (_app, fx) = fixture(false).await;
    for (prefix, group) in [
        ("pt", "Platform Team"),
        ("pt2", "Platform Team"),
        ("pt3", "PlatformTeam"),
    ] {
        let ns = fx
            .org
            .claim_for_group(&admin(), &net(), REG, prefix, group, cargo())
            .await
            .expect(prefix);
        assert_eq!(ns.slug, "platformteam", "{group}");
    }
    assert_eq!(fx.store.list_orgs().await.unwrap().len(), 1);
}

#[actix_web::test]
async fn the_store_keeps_the_last_owner() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    let alice = "user:static-token:alice";
    for role in [None, Some(OrgRole::Member)] {
        assert!(matches!(
            fx.store
                .change_member_keeping_owner("acme", alice, role)
                .await,
            Err(CoreError::Conflict(_))
        ));
    }
    assert!(fx
        .store
        .change_member_keeping_owner("acme", "user:static-token:carol", Some(OrgRole::Owner))
        .await
        .unwrap());
    assert!(fx
        .store
        .change_member_keeping_owner("acme", alice, None)
        .await
        .unwrap());
}

#[actix_web::test]
async fn deleted_orgs_count_against_the_creator_cap() {
    let (_app, fx) = fixture(false).await;
    let (who, from) = (admin(), net());
    for i in 0..20 {
        let slug = format!("loop{i}");
        fx.org
            .create(&who, &from, &slug, None, "")
            .await
            .expect("under the cap");
        fx.org.delete(&who, &from, &slug).await.expect("delete");
    }
    assert!(matches!(
        fx.org.create(&who, &from, "loop20", None, "").await,
        Err(CoreError::Unprocessable(m)) if m.contains("20 organisations")
    ));
}

#[actix_web::test]
async fn release_route_under_orgs_detaches_only_a_claim_born_org() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    let release = |prefix: &str| {
        TestRequest::delete()
            .uri(&format!(
                "/api/v1/admin/registries/{REG}/namespaces/{prefix}"
            ))
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .to_request()
    };
    let resp = call_service(&app, release("acme")).await;
    assert_eq!(resp.status(), 409);
    let body = String::from_utf8_lossy(&actix_web::test::read_body(resp).await).into_owned();
    assert!(
        body.contains("'acme'") && body.contains("/api/v1/orgs/acme/namespaces"),
        "{body}"
    );
    assert_eq!(fx.store.all_namespaces(REG).await.unwrap().len(), 1);

    fx.org
        .claim_for_group(&admin(), &net(), REG, "billing", "billing-team", cargo())
        .await
        .expect("claim");
    assert_eq!(call_service(&app, release("billing")).await.status(), 204);
    let left = fx.store.all_namespaces(REG).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].prefix, "acme");
}

const NUGET: &str = "local-nuget";

fn nuget() -> RegistryFacts {
    RegistryFacts {
        kind: RegistryKind::Nuget,
        local_mode: true,
    }
}

async fn nuget_fixture() -> (impl TestService, Fx) {
    fixture_on(
        NUGET,
        "nuget",
        registry_grants(NUGET, RegistryKind::Nuget, true),
        None,
        None,
    )
    .await
}

async fn nuget_push<S: TestService>(app: &S, token: &str, id: &str) -> u16 {
    let (body, ct) = make_nuget_publish_body(&make_sample_nupkg(id, "1.0.0", "org fixture"));
    let req = TestRequest::put()
        .uri(&format!("/proxy/{NUGET}/nuget/api/v2/package"))
        .insert_header(("Authorization", bearer(token)))
        .insert_header(("Content-Type", ct))
        .set_payload(body)
        .to_request();
    call_service(app, req).await.status().as_u16()
}

async fn contoso_with_acme_dev(fx: &Fx) {
    seen(&fx.repo, &["alice"]).await;
    org_owned_by(fx, "contoso", "user:static-token:alice").await;
    fx.org
        .set_member(
            &admin(),
            &net(),
            "contoso",
            "group::acme-dev",
            OrgRole::Maintainer,
        )
        .await
        .expect("maintainer");
}

#[actix_web::test]
async fn mixed_case_nuget_prefix_detaches_by_its_typed_spelling() {
    let (app, fx) = nuget_fixture().await;
    contoso_with_acme_dev(&fx).await;
    fx.org
        .attach(&alice(), &net(), "contoso", NUGET, "Contoso", nuget())
        .await
        .expect("attach");
    let resp = call_service(
        &app,
        TestRequest::delete()
            .uri(&format!("/api/v1/orgs/contoso/namespaces/{NUGET}/Contoso"))
            .insert_header(("Authorization", bearer(ALICE)))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 204);
    assert!(fx.store.all_namespaces(NUGET).await.unwrap().is_empty());
}

#[actix_web::test]
async fn mixed_case_nuget_prefix_is_stored_canonical_and_gates_publish() {
    let (app, fx) = nuget_fixture().await;
    contoso_with_acme_dev(&fx).await;
    let ns = fx
        .org
        .attach(&alice(), &net(), "contoso", NUGET, "Contoso", nuget())
        .await
        .expect("attach");
    assert_eq!(ns.prefix, "contoso");
    assert_eq!(nuget_push(&app, MALLORY, "Contoso.Lib").await, 403);
    assert_eq!(nuget_push(&app, BOB, "Contoso.Lib").await, 201);
}

#[actix_web::test]
async fn migrated_mixed_case_prefix_is_canonicalised_at_startup() {
    let (app, fx) = nuget_fixture().await;
    contoso_with_acme_dev(&fx).await;
    org_owned_by(&fx, "twin", "user:static-token:alice").await;
    for (slug, prefix) in [
        ("contoso", "Contoso"),
        ("twin", "Fabrikam"),
        ("twin", "fabrikam"),
    ] {
        fx.store
            .insert_migrated_namespace(OrgNamespace {
                slug: slug.into(),
                registry: NUGET.into(),
                prefix: prefix.into(),
                separator: '.',
            })
            .await;
    }
    fx.org.canonicalise_prefixes().await.expect("canonicalise");
    fx.org.rebuild().await.expect("rebuild");
    let mut prefixes: Vec<String> = fx
        .store
        .all_namespaces(NUGET)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.prefix)
        .collect();
    prefixes.sort();
    assert_eq!(prefixes, ["Fabrikam", "contoso", "fabrikam"]);
    assert_eq!(nuget_push(&app, MALLORY, "Contoso.Lib").await, 403);
    assert_eq!(nuget_push(&app, BOB, "Contoso.Lib").await, 201);
}

async fn vsx_fixture() -> (impl TestService, Fx) {
    fixture_on(
        VSX,
        "openvsx",
        registry_grants(VSX, RegistryKind::Openvsx, false),
        None,
        None,
    )
    .await
}

async fn ovsx_create<S: TestService>(app: &S, token: &str, name: &str, group: &str) -> u16 {
    let req = TestRequest::post()
        .uri(&format!("/proxy/{VSX}/api/-/namespace/create?name={name}"))
        .insert_header(("Authorization", bearer(token)))
        .set_json(serde_json::json!({ "group_id": group }))
        .to_request();
    call_service(app, req).await.status().as_u16()
}

#[actix_web::test]
async fn ovsx_create_namespace_writes_an_org() {
    let (app, fx) = vsx_fixture().await;
    assert_eq!(
        ovsx_create(&app, MALLORY, "My_Pub", "oidc:pub-team").await,
        200
    );
    let ns = fx.store.find_namespace(VSX, "My_Pub.ext").await.unwrap();
    let ns = ns.expect("attached, and covering its extensions");
    assert_eq!((ns.slug.as_str(), ns.separator), ("my-pub", '.'));
    let members = fx.store.members("my-pub").await.unwrap();
    assert!(members.contains(&OrgMember {
        subject: "user:static-token:mallory".into(),
        role: OrgRole::Owner,
        verbs_pending: false,
    }));
    assert!(members.contains(&OrgMember {
        subject: "group:oidc:pub-team".into(),
        role: OrgRole::Maintainer,
        verbs_pending: false,
    }));
}

#[actix_web::test]
async fn ovsx_create_namespace_on_foreign_org_404() {
    let (app, fx) = vsx_fixture().await;
    seen(&fx.repo, &["alice"]).await;
    fx.org
        .create(&admin(), &net(), "digital", None, "")
        .await
        .unwrap();
    fx.org
        .set_member(
            &admin(),
            &net(),
            "digital",
            "user:static-token:alice",
            OrgRole::Owner,
        )
        .await
        .unwrap();
    assert_eq!(ovsx_create(&app, MALLORY, "digital", "x").await, 404);
    assert!(fx.store.all_namespaces(VSX).await.unwrap().is_empty());
    assert_eq!(
        ovsx_create(&app, ALICE, "digital", "eng").await,
        200,
        "its owner may"
    );
    assert_eq!(fx.store.all_namespaces(VSX).await.unwrap().len(), 1);
}

#[actix_web::test]
async fn ovsx_create_refused_attach_still_publishes_the_new_maintainer() {
    use batlehub_core::services::ExploreCache;
    let (app, fx) = vsx_fixture().await;
    assert_eq!(ovsx_create(&app, ALICE, "digital", "x").await, 200);
    let explore = Arc::new(ExploreCache::new());
    let here = OrgService::new(
        fx.store.clone() as Arc<dyn OrganisationPort>,
        fx.hot.clone(),
    )
    .with_audit(Arc::clone(&fx.repo))
    .with_packages(fx.ns.clone() as Arc<dyn TeamNamespacePort>)
    .with_explore_cache(Arc::clone(&explore));
    explore
        .set_packages("k", Vec::new(), 1, vec![VSX.to_owned()])
        .await;
    let facts = RegistryFacts {
        kind: RegistryKind::Openvsx,
        local_mode: true,
    };
    let m = conflict(
        here.openvsx_create(&alice(), &net(), VSX, "digital", "eng", facts)
            .await,
    );
    assert!(m.contains("digital"), "{m}");
    assert!(fx
        .store
        .members("digital")
        .await
        .unwrap()
        .iter()
        .any(|m| m.subject == "group::eng" && m.role == OrgRole::Maintainer));
    assert!(
        explore.get_packages("k").await.is_none(),
        "the member write rebuilt the snapshot"
    );
}

struct Hooked {
    inner: Arc<dyn OwnershipPort>,
    orgs: Arc<InMemoryOrganisationStore>,
    hook: Hook,
    fired: std::sync::atomic::AtomicBool,
    reads: std::sync::atomic::AtomicUsize,
}

#[derive(Clone, Copy)]
enum Hook {
    PublishAfterPreCheck,
    AttachBeforeOwnerWrite,
    AttachUndoneAfterOwnerRemoval,
    RemovalFails,
    OrgLookupDownAfterOwnerWrite,
    RowTakenBackAfterAttachRead,
}

#[async_trait]
impl OwnershipPort for Hooked {
    async fn initialize_owner(&self, r: &str, p: &str, u: &str) -> Result<(), CoreError> {
        if matches!(
            self.hook,
            Hook::AttachBeforeOwnerWrite | Hook::AttachUndoneAfterOwnerRemoval
        ) && !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            self.orgs
                .attach_namespace(OrgNamespace {
                    slug: "acme".into(),
                    registry: REG.into(),
                    prefix: "acme".into(),
                    separator: '/',
                })
                .await?;
        }
        self.inner.initialize_owner(r, p, u).await?;
        if matches!(self.hook, Hook::OrgLookupDownAfterOwnerWrite) {
            self.orgs.set_find_namespace_down(true);
        }
        Ok(())
    }
    async fn can_publish(&self, r: &str, p: &str, i: &Identity) -> Result<bool, CoreError> {
        self.inner.can_publish(r, p, i).await
    }
    async fn add_owner(&self, r: &str, p: &str, e: OwnerEntry) -> Result<(), CoreError> {
        self.inner.add_owner(r, p, e).await
    }
    async fn remove_owner(&self, r: &str, p: &str, t: &str, id: &str) -> Result<(), CoreError> {
        if matches!(self.hook, Hook::RemovalFails) {
            return Err(CoreError::Database("ownership store down".into()));
        }
        self.inner.remove_owner(r, p, t, id).await?;
        if matches!(self.hook, Hook::AttachUndoneAfterOwnerRemoval) {
            self.orgs.detach_namespace(REG, "acme").await?;
        }
        Ok(())
    }
    async fn list_owners(&self, r: &str, p: &str) -> Result<Vec<OwnerEntry>, CoreError> {
        let before = self.inner.list_owners(r, p).await?;
        if matches!(self.hook, Hook::RowTakenBackAfterAttachRead) && p == "acme/w" {
            match self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => return Ok(Vec::new()),
                1 => {
                    for o in &before {
                        self.inner
                            .remove_owner(r, p, &o.principal_type, &o.principal_id)
                            .await?;
                    }
                }
                _ => {}
            }
        }
        if matches!(self.hook, Hook::PublishAfterPreCheck)
            && p == "acme/x"
            && !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            self.inner
                .initialize_owner(r, p, "static-token:mallory")
                .await?;
        }
        Ok(before)
    }
}

async fn hooked_fixture(hook: Hook) -> (impl TestService, Fx) {
    let wrap: Wrap = Box::new(move |inner, orgs| {
        Arc::new(Hooked {
            inner,
            orgs,
            hook,
            fired: false.into(),
            reads: 0.into(),
        }) as Arc<dyn OwnershipPort>
    });
    fixture_on(
        REG,
        "cargo",
        registry_grants(REG, RegistryKind::Cargo, true),
        Some(wrap),
        None,
    )
    .await
}

async fn acme_unattached(fx: &Fx) {
    seen(&fx.repo, &["alice"]).await;
    fx.org
        .create(&admin(), &net(), "acme", None, "")
        .await
        .unwrap();
    fx.org
        .set_member(
            &admin(),
            &net(),
            "acme",
            "user:static-token:alice",
            OrgRole::Owner,
        )
        .await
        .unwrap();
}

#[actix_web::test]
async fn attach_refuses_an_owner_row_written_mid_attach() {
    let (app, fx) = hooked_fixture(Hook::PublishAfterPreCheck).await;
    assert_eq!(publish(&app, ALICE, "acme/x", "1.0.0").await, 200);
    fx.ownership
        .remove_owner(REG, "acme/x", "user", "static-token:alice")
        .await
        .unwrap();
    acme_unattached(&fx).await;
    let m = conflict(
        fx.org
            .attach(&alice(), &net(), "acme", REG, "acme", cargo())
            .await,
    );
    assert!(m.contains("acme/x"), "{m}");
    assert!(
        fx.store.all_namespaces(REG).await.unwrap().is_empty(),
        "the attach is taken back"
    );
    assert_eq!(
        owner_rows(&fx, "acme/x").await.len(),
        1,
        "and the owner keeps the package"
    );
}

#[actix_web::test]
async fn owner_row_taken_back_when_an_attach_lands_mid_publish() {
    let (app, fx) = hooked_fixture(Hook::AttachBeforeOwnerWrite).await;
    acme_unattached(&fx).await;
    assert_eq!(publish(&app, MALLORY, "acme/y", "1.0.0").await, 200);
    assert!(fx
        .store
        .find_namespace(REG, "acme/y")
        .await
        .unwrap()
        .is_some());
    assert!(
        owner_rows(&fx, "acme/y").await.is_empty(),
        "no owner row survives under the organisation"
    );
}

#[actix_web::test]
async fn owner_row_restored_when_the_racing_attach_backs_out() {
    let (app, fx) = hooked_fixture(Hook::AttachUndoneAfterOwnerRemoval).await;
    acme_unattached(&fx).await;
    assert_eq!(publish(&app, MALLORY, "acme/y", "1.0.0").await, 200);
    assert!(fx.store.all_namespaces(REG).await.unwrap().is_empty());
    assert_eq!(
        owner_rows(&fx, "acme/y").await.len(),
        1,
        "neither an organisation nor an owner would leave the package to the next publisher"
    );
    assert_eq!(publish(&app, ALICE, "acme/y", "1.0.1").await, 403);
}

#[actix_web::test]
async fn refused_attach_restores_the_row_a_racing_publish_took_back() {
    let (app, fx) = hooked_fixture(Hook::RowTakenBackAfterAttachRead).await;
    assert_eq!(publish(&app, MALLORY, "acme/w", "1.0.0").await, 200);
    acme_unattached(&fx).await;
    let m = conflict(
        fx.org
            .attach(&alice(), &net(), "acme", REG, "acme", cargo())
            .await,
    );
    assert!(m.contains("acme/w"), "{m}");
    assert!(fx.store.all_namespaces(REG).await.unwrap().is_empty());
    assert_eq!(
        owner_rows(&fx, "acme/w").await.len(),
        1,
        "the attach backed out, so the row the publish took back is restored"
    );
}

#[actix_web::test]
async fn owner_row_kept_when_the_org_lookup_fails_after_the_write() {
    let (app, fx) = hooked_fixture(Hook::OrgLookupDownAfterOwnerWrite).await;
    assert_eq!(publish(&app, ALICE, "lone/x", "1.0.0").await, 200);
    fx.store.set_find_namespace_down(false);
    assert_eq!(
        owner_rows(&fx, "lone/x").await.len(),
        1,
        "the first publisher still owns the package"
    );
    assert_eq!(
        publish(&app, MALLORY, "lone/x", "1.0.1").await,
        403,
        "a second publisher does not take it over"
    );
    assert_eq!(owner_rows(&fx, "lone/x").await.len(), 1);
}

#[actix_web::test]
async fn owner_row_written_when_the_org_lookup_fails_before_the_write() {
    for n in 0..20 {
        let (app, fx) = fixture(true).await;
        fx.store.set_find_namespace_down_after(n);
        let status = publish(&app, ALICE, "lone/y", "1.0.0").await;
        fx.store.set_find_namespace_down(false);
        if status != 200 {
            assert_eq!(status, 503, "a lookup error before the write is retryable");
            continue;
        }
        assert_eq!(
            owner_rows(&fx, "lone/y").await.len(),
            1,
            "n={n}: the first publisher owns the package"
        );
        assert_eq!(
            publish(&app, MALLORY, "lone/y", "1.0.1").await,
            403,
            "a second publisher does not take it over"
        );
        return;
    }
    panic!("no publish succeeded");
}

#[actix_web::test]
async fn attach_stands_when_owner_rows_cannot_be_removed() {
    let (app, fx) = hooked_fixture(Hook::RemovalFails).await;
    assert_eq!(publish(&app, ALICE, "acme/z", "1.0.0").await, 200);
    acme_unattached(&fx).await;
    fx.org
        .attach(&alice(), &net(), "acme", REG, "acme", cargo())
        .await
        .expect("the attach happened, so the call says so");
    assert_eq!(fx.store.all_namespaces(REG).await.unwrap().len(), 1);
    assert_eq!(owner_rows(&fx, "acme/z").await.len(), 1);
    let events = fx
        .repo
        .list_events(EventFilter {
            actions: vec![AccessAction::OrgNamespaceAttached],
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        events[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("owner_rows_left=1")),
        "{:?}",
        events[0].detail
    );
}

#[actix_web::test]
async fn member_add_finds_a_user_beyond_fifty_recent_subjects() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    let old = chrono::Utc::now() - chrono::Duration::days(30);
    fx.repo
        .record_access(event("static-token:dan", old))
        .await
        .unwrap();
    for i in 0..60 {
        fx.repo
            .record_access(event(&format!("static-token:dan{i}"), chrono::Utc::now()))
            .await
            .unwrap();
    }
    fx.org
        .set_member(
            &alice(),
            &net(),
            "acme",
            "user:static-token:dan",
            OrgRole::Member,
        )
        .await
        .expect("dan signed in, if long ago");
}

#[actix_web::test]
async fn a_static_token_user_is_known_without_an_event() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    fx.hot.write().await.static_token_principals = vec!["static-token:zoey".to_owned()];
    fx.org
        .set_member(
            &alice(),
            &net(),
            "acme",
            "user:static-token:zoey",
            OrgRole::Member,
        )
        .await
        .expect("zoey is declared by a static token");
    let m = unprocessable(
        fx.org
            .set_member(
                &alice(),
                &net(),
                "acme",
                "user:static-token:yann",
                OrgRole::Member,
            )
            .await,
    );
    assert!(m.contains("no user by that name"), "{m}");
    let m = unprocessable(
        fx.org
            .set_member(&alice(), &net(), "acme", "user:oidc:zoey", OrgRole::Member)
            .await,
    );
    assert!(
        m.contains("no user by that name"),
        "the provider is part of the name: {m}"
    );
    let found = fx
        .org
        .lookup_subjects(&alice(), "acme", "zoe")
        .await
        .unwrap();
    assert_eq!(found, vec!["user:static-token:zoey".to_owned()]);
}

#[actix_web::test]
async fn a_token_owner_is_known_without_an_event() {
    let (_app, fx) = fixture(false).await;
    acme(&fx).await;
    fx.tokens.record("oidc:frank", "ops", false);
    fx.org
        .set_member(&alice(), &net(), "acme", "user:oidc:frank", OrgRole::Member)
        .await
        .expect("frank owns a token");
    let found = fx
        .org
        .lookup_subjects(&alice(), "acme", "fra")
        .await
        .unwrap();
    assert_eq!(found, vec!["user:oidc:frank".to_owned()]);
}

#[actix_web::test]
async fn member_add_reports_a_store_error_as_an_error() {
    let (_app, fx) = fixture_on(
        REG,
        "cargo",
        registry_grants(REG, RegistryKind::Cargo, false),
        None,
        Some(Arc::new(DownLog)),
    )
    .await;
    fx.store
        .create_org(
            batlehub_core::entities::Organisation {
                slug: "acme".into(),
                name: "acme".into(),
                description: String::new(),
                default_visibility: None,
                created_by: None,
                created_at: chrono::Utc::now(),
                migrated: false,
            },
            Some(OrgMember {
                subject: "user:static-token:alice".into(),
                role: OrgRole::Owner,
                verbs_pending: false,
            }),
        )
        .await
        .unwrap();
    let r = fx
        .org
        .set_member(
            &alice(),
            &net(),
            "acme",
            "user:static-token:dan",
            OrgRole::Member,
        )
        .await;
    assert!(matches!(r, Err(CoreError::Database(_))), "{r:?}");
}

struct DownLog;

#[async_trait]
impl PackageRepository for DownLog {
    async fn record_access(&self, _: AccessEvent) -> Result<(), CoreError> {
        Ok(())
    }
    async fn get_status(
        &self,
        _: &batlehub_core::entities::PackageId,
    ) -> Result<batlehub_core::entities::PackageStatus, CoreError> {
        Err(down())
    }
    async fn set_status(
        &self,
        _: &batlehub_core::entities::PackageId,
        _: batlehub_core::entities::PackageStatus,
    ) -> Result<(), CoreError> {
        Err(down())
    }
    async fn delete_package(
        &self,
        _: &batlehub_core::entities::PackageId,
    ) -> Result<bool, CoreError> {
        Err(down())
    }
    async fn list_packages(
        &self,
        _: batlehub_core::entities::PackageFilter,
    ) -> Result<Vec<batlehub_core::entities::PackageSummary>, CoreError> {
        Err(down())
    }
    async fn count_packages(
        &self,
        _: batlehub_core::entities::PackageFilter,
    ) -> Result<u64, CoreError> {
        Err(down())
    }
    async fn list_events(&self, _: EventFilter) -> Result<Vec<AccessEvent>, CoreError> {
        Err(down())
    }
    async fn count_events(&self, _: EventFilter) -> Result<u64, CoreError> {
        Err(down())
    }
    async fn event_subject_seen(&self, _: &str) -> Result<bool, CoreError> {
        Err(down())
    }
}

fn down() -> CoreError {
    CoreError::Database("access log down".into())
}

async fn http<S: TestService>(
    app: &S,
    method: actix_web::http::Method,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value, Option<String>) {
    let mut req = TestRequest::default().method(method).uri(uri);
    if let Some(t) = token {
        req = req.insert_header(("Authorization", bearer(t)));
    }
    if let Some(b) = body {
        req = req.set_json(b);
    }
    let resp = call_service(app, req.to_request()).await;
    let status = resp.status().as_u16();
    let deprecation = resp
        .headers()
        .get("Deprecation")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = actix_web::test::read_body(resp).await;
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json, deprecation)
}

async fn st<S: TestService>(
    app: &S,
    method: actix_web::http::Method,
    uri: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> u16 {
    http(app, method, uri, token, body).await.0
}

use actix_web::http::Method;
use serde_json::json;

#[actix_web::test]
async fn org_routes_matrix() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    seen(&fx.repo, &["erin"]).await;
    let (a, b, c, m, adm) = (
        Some(ALICE),
        Some(BOB),
        Some(CAROL),
        Some(MALLORY),
        Some(ADMIN_TOKEN),
    );
    let o = "/api/v1/orgs/acme";
    for uri in [
        o.to_owned(),
        format!("{o}/namespaces"),
        format!("{o}/packages"),
    ] {
        for (who, want) in [
            (a, 200),
            (b, 200),
            (c, 200),
            (adm, 200),
            (m, 404),
            (None, 404),
        ] {
            assert_eq!(
                st(&app, Method::GET, &uri, who, None).await,
                want,
                "{uri} {who:?}"
            );
        }
    }
    for (who, want) in [
        (a, 200),
        (b, 200),
        (c, 200),
        (adm, 200),
        (m, 404),
        (None, 404),
    ] {
        assert_eq!(
            st(&app, Method::GET, &format!("{o}/members"), who, None).await,
            want,
            "members {who:?}"
        );
    }
    let (_, list, _) = http(&app, Method::GET, "/api/v1/orgs", m, None).await;
    assert_eq!(
        list["items"],
        json!([]),
        "the outsider's list does not show acme"
    );
    assert_eq!(list["total"], 0);
    let (_, list, _) = http(&app, Method::GET, "/api/v1/orgs", c, None).await;
    assert_eq!(list["items"][0]["slug"], "acme");
    assert_eq!(list["items"][0]["role"], "member");
    let subjects = format!("{o}/subjects?q=eri");
    for (who, want) in [
        (a, 200),
        (adm, 200),
        (b, 403),
        (c, 403),
        (m, 404),
        (None, 403),
    ] {
        assert_eq!(
            st(&app, Method::GET, &subjects, who, None).await,
            want,
            "subjects {who:?}"
        );
    }
    let (_, found, _) = http(&app, Method::GET, &subjects, a, None).await;
    assert_eq!(found, json!(["user:static-token:erin"]));
    for (who, want) in [
        (b, 403),
        (c, 403),
        (m, 404),
        (None, 403),
        (a, 200),
        (adm, 200),
    ] {
        let body = json!({ "description": "Internal platform libraries." });
        assert_eq!(
            st(&app, Method::PATCH, o, who, Some(body)).await,
            want,
            "edit {who:?}"
        );
    }
    let erin = format!("{o}/members/user:static-token:erin");
    for (who, want) in [(b, 403), (c, 403), (m, 404), (None, 403), (a, 204)] {
        let body = json!({ "role": "member" });
        assert_eq!(
            st(&app, Method::PUT, &erin, who, Some(body)).await,
            want,
            "add {who:?}"
        );
    }
    for (who, want) in [(b, 403), (m, 404), (None, 403), (a, 204)] {
        assert_eq!(
            st(&app, Method::DELETE, &erin, who, None).await,
            want,
            "remove {who:?}"
        );
    }
    assert_eq!(
        st(
            &app,
            Method::DELETE,
            &format!("{o}/members/user:static-token:carol"),
            c,
            None
        )
        .await,
        204,
        "a member leaves"
    );
    for (who, want) in [(b, 403), (m, 404), (None, 403), (a, 200)] {
        assert_eq!(
            st(&app, Method::POST, &format!("{o}/handover"), who, None).await,
            want,
            "handover {who:?}"
        );
    }
    fx.org
        .edit(
            &alice(),
            &net(),
            "acme",
            None,
            None,
            Some(Some(Visibility::Internal)),
        )
        .await
        .unwrap();
    for (who, want) in [(b, 403), (m, 404), (None, 403), (a, 200), (adm, 200)] {
        assert_eq!(
            st(
                &app,
                Method::POST,
                &format!("{o}/visibility/apply"),
                who,
                None
            )
            .await,
            want,
            "visibility apply {who:?}"
        );
    }
    let attach = |p: &str| Some(json!({ "registry": REG, "prefix": p }));
    let ns = format!("{o}/namespaces");
    for (who, want) in [(b, 403), (m, 404), (None, 403), (a, 201)] {
        assert_eq!(
            st(&app, Method::POST, &ns, who, attach("tools")).await,
            want,
            "attach {who:?}"
        );
    }
    assert_eq!(
        st(
            &app,
            Method::POST,
            &ns,
            a,
            Some(json!({ "registry": "nope", "prefix": "x" }))
        )
        .await,
        403,
        "no `namespaces:claim` on an unknown registry"
    );
    for (who, want) in [(b, 403), (m, 404), (None, 403), (a, 204)] {
        assert_eq!(
            st(
                &app,
                Method::DELETE,
                &format!("{ns}/{REG}/tools"),
                who,
                None
            )
            .await,
            want,
            "detach {who:?}"
        );
    }
    for (who, want) in [(b, 403), (m, 404), (None, 403), (a, 409)] {
        assert_eq!(
            st(&app, Method::DELETE, o, who, None).await,
            want,
            "delete {who:?}"
        );
    }
    let create = |slug: &str| Some(json!({ "slug": slug }));
    assert_eq!(
        st(&app, Method::POST, "/api/v1/orgs", m, create("m")).await,
        403
    );
    assert_eq!(
        st(&app, Method::POST, "/api/v1/orgs", None, create("n")).await,
        403
    );
    let (s, page, _) = http(&app, Method::POST, "/api/v1/orgs", adm, create("platform")).await;
    assert_eq!(s, 201);
    assert_eq!(page["role"], "owner", "the creator is the first owner");
    let (s, mine, _) = http(&app, Method::GET, "/api/v1/me/orgs", b, None).await;
    assert_eq!(s, 200);
    assert_eq!(mine[0]["slug"], "acme");
    assert_eq!(mine[0]["role"], "maintainer");
    assert_eq!(
        st(&app, Method::GET, "/api/v1/me/orgs", None, None).await,
        403
    );
    assert_eq!(
        st(&app, Method::GET, "/api/v1/admin/orgs", a, None).await,
        403
    );
    let (s, all, _) = http(&app, Method::GET, "/api/v1/admin/orgs", adm, None).await;
    assert_eq!(s, 200);
    assert_eq!(all.as_array().map(Vec::len), Some(2));
    assert_eq!(
        st(&app, Method::DELETE, "/api/v1/orgs/platform", adm, None).await,
        204
    );
    assert_eq!(
        st(&app, Method::GET, "/api/v1/orgs/platform", adm, None).await,
        404
    );
    assert_eq!(
        st(&app, Method::POST, "/api/v1/orgs", adm, create("platform")).await,
        409
    );
}

#[actix_web::test]
async fn org_page_carries_counts_for_members_only() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let (_, page, _) = http(&app, Method::GET, "/api/v1/orgs/acme", Some(CAROL), None).await;
    assert_eq!(page["package_count"], 1);
    assert_eq!(
        page["member_counts"],
        json!({ "owners": 1, "maintainers": 1, "members": 1 })
    );
    assert_eq!(page["namespaces"][0]["registry"], REG);
    assert_eq!(page["namespaces"][0]["prefix"], "acme");
    let (s, page, _) = http(&app, Method::GET, "/api/v1/orgs/acme", Some(MALLORY), None).await;
    assert_eq!(s, 200, "a reader of a public package sees the page");
    assert!(page["member_counts"].is_null(), "…not the people: {page}");
    assert!(page["owners"].is_null());
    assert_eq!(
        page["namespaces"],
        json!([{ "registry": REG, "prefix": "acme" }]),
        "…nor the operator's facts"
    );
}

#[actix_web::test]
async fn hidden_org_404_parity_http() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    for (suffix, method, body) in [
        ("", Method::GET, None),
        ("/members", Method::GET, None),
        (
            "/namespaces",
            Method::POST,
            Some(json!({ "registry": REG, "prefix": "x" })),
        ),
        (
            "/members/user:static-token:mallory",
            Method::PUT,
            Some(json!({ "role": "owner" })),
        ),
    ] {
        let hidden = http(
            &app,
            method.clone(),
            &format!("/api/v1/orgs/acme{suffix}"),
            Some(MALLORY),
            body.clone(),
        )
        .await;
        let unknown = http(
            &app,
            method,
            &format!("/api/v1/orgs/nope{suffix}"),
            Some(MALLORY),
            body,
        )
        .await;
        assert_eq!(hidden.0, 404, "{suffix}");
        assert_eq!((hidden.0, hidden.1), (unknown.0, unknown.1), "{suffix}");
    }
}

#[actix_web::test]
async fn overlap_409_omits_hidden_name_http() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    seen(&fx.repo, &["mallory"]).await;
    fx.org
        .create(&admin(), &net(), "beta", None, "")
        .await
        .unwrap();
    fx.org
        .set_member(
            &admin(),
            &net(),
            "beta",
            "user:static-token:mallory",
            OrgRole::Owner,
        )
        .await
        .unwrap();
    let ns = "/api/v1/orgs/beta/namespaces";
    let body = Some(json!({ "registry": REG, "prefix": "acme/tools" }));
    let (s, err, _) = http(&app, Method::POST, ns, Some(MALLORY), body.clone()).await;
    assert_eq!(s, 409);
    let msg = err.to_string();
    assert!(msg.contains("another organisation"), "{msg}");
    assert!(
        !msg.contains("organisation 'acme'"),
        "hidden org named: {msg}"
    );
    let (s, err, _) = http(&app, Method::POST, ns, Some(ADMIN_TOKEN), body).await;
    assert_eq!(s, 409);
    assert!(
        err.to_string().contains("organisation 'acme'"),
        "positive control: {err}"
    );
}

#[actix_web::test]
async fn members_list_member_only_http() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let uri = "/api/v1/orgs/acme/members";
    assert_eq!(
        st(&app, Method::GET, "/api/v1/orgs/acme", Some(MALLORY), None).await,
        200
    );
    assert_eq!(st(&app, Method::GET, uri, Some(MALLORY), None).await, 403);
    let (s, members, _) = http(&app, Method::GET, uri, Some(CAROL), None).await;
    assert_eq!(s, 200);
    assert_eq!(members.as_array().map(Vec::len), Some(3));
}

#[actix_web::test]
async fn maintainer_cannot_add_member_http() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    seen(&fx.repo, &["mallory", "bob"]).await;
    let set = |s: &str| format!("/api/v1/orgs/acme/members/{s}");
    let owner = Some(json!({ "role": "owner" }));
    assert_eq!(
        st(
            &app,
            Method::PUT,
            &set("user:static-token:mallory"),
            Some(BOB),
            owner.clone()
        )
        .await,
        403
    );
    assert_eq!(
        st(
            &app,
            Method::PUT,
            &set("user:static-token:bob"),
            Some(BOB),
            owner.clone()
        )
        .await,
        403
    );
    assert_eq!(
        st(
            &app,
            Method::PUT,
            &set("group::acme-dev"),
            Some(BOB),
            owner.clone()
        )
        .await,
        403
    );
    assert_eq!(
        st(
            &app,
            Method::PUT,
            &set("user:static-token:carol"),
            Some(CAROL),
            owner.clone()
        )
        .await,
        403
    );
    assert_eq!(
        st(
            &app,
            Method::PUT,
            &set("user:static-token:mallory"),
            Some(ALICE),
            owner
        )
        .await,
        204
    );
}

#[actix_web::test]
async fn last_owner_refusal_reads_like_the_mock() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    let (s, err, _) = http(
        &app,
        Method::DELETE,
        "/api/v1/orgs/acme/members/user:static-token:alice",
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, 409);
    assert!(
        err.to_string()
            .contains("alice is the last owner of acme; add another owner first"),
        "{err}"
    );
}

fn visibility_uri(name: &str) -> String {
    format!("/api/v1/admin/registries/{REG}/packages/{name}/visibility")
}

#[actix_web::test]
async fn owner_override_capped() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/x", "1.0.0").await, 200);
    let mut tiers = batlehub_core::entities::RegistryPolicyTiers::open(RegistryKind::Cargo, REG);
    tiers.registry.visibility = Some(Visibility::Internal);
    fx.hot.write().await.policy_tiers = [(REG.to_owned(), Arc::new(tiers))].into();
    let put = |v: &str| Some(json!({ "visibility": v }));
    let (s, err, _) = http(
        &app,
        Method::PUT,
        &visibility_uri("acme/x"),
        Some(ALICE),
        put("public"),
    )
    .await;
    assert_eq!(s, 422);
    assert!(
        err.to_string().contains("(internal)"),
        "names the floor: {err}"
    );
    assert_eq!(
        st(
            &app,
            Method::PUT,
            &visibility_uri("acme/x"),
            Some(ALICE),
            put("team")
        )
        .await,
        204,
        "narrower is the owner's to choose"
    );
    assert_eq!(
        st(
            &app,
            Method::PUT,
            &visibility_uri("acme/x"),
            Some(ADMIN_TOKEN),
            put("public")
        )
        .await,
        204,
        "the operator's own decision"
    );
}

#[actix_web::test]
async fn package_visibility_gate_is_the_package_resource() {
    let (app, fx) = fixture(true).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/x", "1.0.0").await, 200);
    let put = |v: &str| Some(json!({ "visibility": v }));
    let uri = visibility_uri("acme/x");
    assert_eq!(
        st(&app, Method::PUT, &uri, Some(BOB), put("internal")).await,
        403
    );
    assert_eq!(
        st(&app, Method::PUT, &uri, Some(CAROL), put("internal")).await,
        403
    );
    assert_eq!(
        st(&app, Method::PUT, &uri, Some(ALICE), put("internal")).await,
        204
    );
    assert_eq!(st(&app, Method::GET, &uri, Some(CAROL), None).await, 200);
    assert_eq!(st(&app, Method::GET, &uri, Some(MALLORY), None).await, 403);
    assert_eq!(publish(&app, ALICE, "lone", "1.0.0").await, 200);
    let (s, err, _) = http(
        &app,
        Method::PUT,
        &visibility_uri("lone"),
        Some(ADMIN_TOKEN),
        put("team"),
    )
    .await;
    assert_eq!(
        s, 422,
        "team outside every organisation locks the package: {err}"
    );
}

#[actix_web::test]
async fn removed_member_cannot_change_visibility() {
    let (app, fx) = fixture(true).await;
    seen(&fx.repo, &["alice", "carol"]).await;
    assert_eq!(publish(&app, CAROL, "acme/x", "1.0.0").await, 200);
    let uri = visibility_uri("acme/x");
    let put = |v: &str| Some(json!({ "visibility": v }));
    assert_eq!(
        st(&app, Method::PUT, &uri, Some(CAROL), put("internal")).await,
        204,
        "positive control: a package owner holds owners:write at the package"
    );
    fx.org
        .create(&admin(), &net(), "acme", None, "")
        .await
        .unwrap();
    for (s, r) in [
        ("user:static-token:alice", OrgRole::Owner),
        ("user:static-token:carol", OrgRole::Owner),
    ] {
        fx.org
            .set_member(&admin(), &net(), "acme", s, r)
            .await
            .unwrap();
    }
    fx.org
        .attach(&alice(), &net(), "acme", REG, "acme", cargo())
        .await
        .expect("carol is a member");
    assert_eq!(
        st(&app, Method::PUT, &uri, Some(CAROL), put("public")).await,
        204,
        "as an org owner"
    );
    fx.org
        .remove_member(&alice(), &net(), "acme", "user:static-token:carol")
        .await
        .unwrap();
    assert_eq!(
        st(&app, Method::PUT, &uri, Some(CAROL), put("internal")).await,
        403
    );
}

#[actix_web::test]
async fn cargo_owner_add_refused_under_org() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme", "1.0.0").await, 200);
    fx.ownership
        .initialize_owner(REG, "acme", "static-token:alice")
        .await
        .unwrap();
    let uri = format!("/proxy/{REG}/api/v1/crates/acme/owners");
    let users = Some(json!({ "users": ["static-token:mallory"] }));
    let (s, err, _) = http(&app, Method::PUT, &uri, Some(ALICE), users.clone()).await;
    assert_eq!(s, 409, "{err}");
    assert!(err.to_string().contains("/orgs/acme"), "{err}");
    assert_eq!(
        st(&app, Method::DELETE, &uri, Some(ALICE), users).await,
        409
    );
    let (s, list, _) = http(&app, Method::GET, &uri, Some(CAROL), None).await;
    assert_eq!(s, 200);
    let logins: Vec<&str> = list["users"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|u| u["login"].as_str())
        .collect();
    assert_eq!(logins, ["user:static-token:alice", "group::acme-dev"]);
}

#[actix_web::test]
async fn package_owner_endpoints_gate_at_the_package() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/x", "1.0.0").await, 200);
    let uri = format!("/api/v1/admin/registries/{REG}/packages/acme%2Fx/owners");
    assert_eq!(
        st(&app, Method::GET, &uri, Some(ALICE), None).await,
        200,
        "org owner"
    );
    assert_eq!(
        st(&app, Method::GET, &uri, Some(BOB), None).await,
        200,
        "maintainer: owners:read"
    );
    assert_eq!(st(&app, Method::GET, &uri, Some(CAROL), None).await, 403);
    let add = Some(json!({ "principal_type": "user", "principal_id": "static-token:mallory" }));
    assert_eq!(
        st(&app, Method::POST, &uri, Some(BOB), add.clone()).await,
        403
    );
    assert_eq!(st(&app, Method::POST, &uri, Some(ALICE), add).await, 409);
    assert!(owner_rows(&fx, "acme/x").await.is_empty());
}

async fn add_legacy_owner_rows(fx: &Fx, name: &str, principals: &[&str]) {
    let owners = fx.local.ownership.as_ref().expect("ownership port");
    for principal in principals {
        owners
            .add_owner(
                REG,
                name,
                OwnerEntry {
                    principal_type: "user".into(),
                    principal_id: (*principal).into(),
                    role: "owner".into(),
                    granted_by: None,
                },
            )
            .await
            .expect("legacy owner row");
    }
}

#[actix_web::test]
async fn legacy_owner_row_cannot_set_visibility_under_org() {
    let (app, fx) = fixture(true).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/x", "1.0.0").await, 200);
    add_legacy_owner_rows(&fx, "acme/x", &["static-token:mallory"]).await;
    let uri = visibility_uri("acme/x");
    let put = |v: &str| Some(json!({ "visibility": v }));
    assert_eq!(
        st(&app, Method::PUT, &uri, Some(MALLORY), put("internal")).await,
        403
    );
    assert_eq!(
        st(&app, Method::PUT, &uri, Some(ALICE), put("internal")).await,
        204
    );
    assert_eq!(
        st(&app, Method::PUT, &uri, Some(ADMIN_TOKEN), put("public")).await,
        204
    );
}

#[actix_web::test]
async fn legacy_owner_row_cannot_remove_owners_under_org() {
    let (app, fx) = fixture(true).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/x", "1.0.0").await, 200);
    add_legacy_owner_rows(
        &fx,
        "acme/x",
        &[
            "static-token:mallory",
            "static-token:carol",
            "static-token:erin",
        ],
    )
    .await;
    let remove = |principal: &str| {
        format!("/api/v1/admin/registries/{REG}/packages/acme%2Fx/owners/user/{principal}")
    };
    assert_eq!(
        st(
            &app,
            Method::DELETE,
            &remove("static-token:carol"),
            Some(MALLORY),
            None
        )
        .await,
        403
    );
    assert_eq!(owner_rows(&fx, "acme/x").await.len(), 3);
    assert_eq!(
        st(
            &app,
            Method::DELETE,
            &remove("static-token:carol"),
            Some(ALICE),
            None
        )
        .await,
        204
    );
    assert_eq!(
        st(
            &app,
            Method::DELETE,
            &remove("static-token:erin"),
            Some(ADMIN_TOKEN),
            None
        )
        .await,
        204
    );
    assert_eq!(owner_rows(&fx, "acme/x").await.len(), 1);
}

#[actix_web::test]
async fn old_namespace_routes_carry_deprecation() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    let (s, claims, dep) = http(
        &app,
        Method::GET,
        "/api/v1/me/namespaces",
        Some(CAROL),
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(dep.as_deref(), Some("@1796342400"));
    assert_eq!(claims[0]["prefix"], "acme");
    let (_, _, dep) = http(
        &app,
        Method::GET,
        &format!("/api/v1/admin/registries/{REG}/namespaces"),
        Some(MALLORY),
        None,
    )
    .await;
    assert_eq!(dep.as_deref(), Some("@1796342400"), "on a refusal too");
    let pk = format!("/api/v1/me/namespaces/{REG}/acme/packages");
    assert_eq!(st(&app, Method::GET, &pk, Some(CAROL), None).await, 200);
    assert_eq!(st(&app, Method::GET, &pk, Some(MALLORY), None).await, 403);
}

async fn org_with_package<S: TestService>(app: &S, fx: &Fx, slug: &str, vis: Visibility) {
    fx.org
        .create(&admin(), &net(), slug, None, "")
        .await
        .expect("admin creates");
    fx.org
        .attach(&admin(), &net(), slug, REG, slug, cargo())
        .await
        .expect("attach");
    let name = format!("{slug}/x");
    assert_eq!(publish(app, ADMIN_TOKEN, &name, "1.0.0").await, 200);
    fx.ns.set_visibility(REG, &name, vis).await.unwrap();
}

#[actix_web::test]
async fn anonymous_org_list_shows_only_orgs_with_a_public_package() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    org_with_package(&app, &fx, "open", Visibility::Public).await;
    org_with_package(&app, &fx, "inner", Visibility::Internal).await;
    org_with_package(&app, &fx, "hidden", Visibility::Team).await;
    org_with_package(&app, &fx, "secret", Visibility::Private).await;
    let slugs = |v: &serde_json::Value| -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["slug"].as_str().unwrap().to_owned())
            .collect()
    };
    let (s, anon, _) = http(&app, Method::GET, "/api/v1/orgs", None, None).await;
    assert_eq!(s, 200);
    assert_eq!(slugs(&anon), ["open"], "acme has no package yet");
    assert_eq!(anon["total"], 1);
    let (_, user, _) = http(&app, Method::GET, "/api/v1/orgs", Some(MALLORY), None).await;
    assert_eq!(slugs(&user), ["inner", "open"]);
    let (_, member, _) = http(&app, Method::GET, "/api/v1/orgs", Some(CAROL), None).await;
    assert_eq!(slugs(&member), ["acme", "inner", "open"]);
    let (_, all, _) = http(&app, Method::GET, "/api/v1/orgs", Some(ADMIN_TOKEN), None).await;
    assert_eq!(all["total"], 5, "an admin sees every org");
    for slug in ["hidden", "secret"] {
        let uri = format!("/api/v1/orgs/{slug}");
        assert_eq!(st(&app, Method::GET, &uri, None, None).await, 404, "{slug}");
        assert_eq!(st(&app, Method::GET, &uri, Some(MALLORY), None).await, 404);
    }
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    assert_eq!(publish(&app, BOB, "acme/core", "1.0.0").await, 200);
    fx.ns
        .set_visibility(REG, "acme/core", Visibility::Team)
        .await
        .unwrap();
    let (_, anon, _) = http(&app, Method::GET, "/api/v1/orgs", None, None).await;
    assert_eq!(slugs(&anon), ["acme", "open"], "acme/ui is public now");
    let (_, pk, _) = http(&app, Method::GET, "/api/v1/orgs/acme/packages", None, None).await;
    assert_eq!(pk["total"], 1);
    assert_eq!(pk["items"][0]["name"], "acme/ui");
    let (_, pk, _) = http(
        &app,
        Method::GET,
        "/api/v1/orgs/acme/packages",
        Some(CAROL),
        None,
    )
    .await;
    assert_eq!(pk["total"], 2, "a member sees the team package");
}

#[actix_web::test]
async fn org_list_pages_are_bounded() {
    let (app, fx) = fixture(false).await;
    for slug in ["a1", "a2", "a3"] {
        fx.org
            .create(&admin(), &net(), slug, None, "")
            .await
            .expect("create");
    }
    let get = |q: &'static str| {
        let app = &app;
        async move {
            http(
                app,
                Method::GET,
                &format!("/api/v1/orgs{q}"),
                Some(ADMIN_TOKEN),
                None,
            )
            .await
            .1
        }
    };
    let p0 = get("?per_page=2").await;
    assert_eq!(p0["items"].as_array().unwrap().len(), 2);
    assert_eq!(
        (p0["total"].as_u64(), p0["per_page"].as_u64()),
        (Some(3), Some(2))
    );
    assert_eq!(p0["items"][0]["slug"], "a1", "by slug");
    let p1 = get("?page=1&per_page=2").await;
    assert_eq!(p1["items"][0]["slug"], "a3");
    assert_eq!(p1["items"].as_array().unwrap().len(), 1);
    assert_eq!(get("?per_page=100000").await["per_page"], 100, "capped");
    assert_eq!(get("?per_page=0").await["per_page"], 1, "at least one");
    assert_eq!(get("?page=99").await["items"], json!([]));
    assert_eq!(get("").await["per_page"], 50, "the default");
}

async fn member_rows<S: TestService>(
    app: &S,
    token: &str,
) -> std::collections::HashMap<String, serde_json::Value> {
    let (s, body, _) = http(
        app,
        Method::GET,
        "/api/v1/orgs/acme/members",
        Some(token),
        None,
    )
    .await;
    assert_eq!(s, 200, "{body}");
    body.as_array()
        .unwrap()
        .iter()
        .map(|m| (m["subject"].as_str().unwrap().to_owned(), m.clone()))
        .collect()
}

#[actix_web::test]
async fn group_member_is_not_seen_until_a_token_carries_it() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    let rows = member_rows(&app, CAROL).await;
    assert_eq!(rows["group::acme-dev"]["seen"], false);
    assert!(rows["user:static-token:alice"].get("seen").is_none());
    fx.tokens.record("static-token:bob", "acme-dev", false);
    let rows = member_rows(&app, CAROL).await;
    assert_eq!(
        rows["group::acme-dev"]["seen"], true,
        "a revoked token still saw it"
    );
}

#[actix_web::test]
async fn removing_a_user_names_the_groups_that_keep_it() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    fx.tokens.record("static-token:carol", "acme-dev", true);
    fx.tokens.record("static-token:carol", "elsewhere", true);
    fx.tokens.record("static-token:alice", "acme-dev", false);
    let owner = member_rows(&app, ALICE).await;
    assert_eq!(
        owner["user:static-token:carol"]["via_groups"],
        json!(["group::acme-dev"])
    );
    assert_eq!(
        owner["user:static-token:alice"]["via_groups"],
        json!([]),
        "a dead token keeps nobody in"
    );
    assert!(owner["group::acme-dev"].get("via_groups").is_none());
    let admin_view = member_rows(&app, ADMIN_TOKEN).await;
    assert_eq!(
        admin_view["user:static-token:carol"]["via_groups"],
        json!(["group::acme-dev"])
    );
    let member = member_rows(&app, CAROL).await;
    assert!(
        member["user:static-token:carol"]
            .get("via_groups")
            .is_none(),
        "{member:?}"
    );
}

#[actix_web::test]
async fn namespace_operator_facts_for_members_and_admins_only() {
    use batlehub_core::entities::{PolicyNode, RegistryPolicyTiers, RuleOverride};
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let mut tiers = RegistryPolicyTiers::open(RegistryKind::Cargo, REG);
    let mut node = PolicyNode::new(Tier::Namespace, "namespace:acme");
    node.visibility = Some(Visibility::Internal);
    node.rules = vec![RuleOverride {
        gate: "release_age".into(),
        settings: json!({ "min_age_secs": 0 }),
    }];
    tiers.namespaces.push(("acme".into(), node));
    {
        let mut h = fx.hot.write().await;
        h.policy_tiers = [(REG.to_owned(), Arc::new(tiers))].into();
        let mut g = registry_grants(REG, RegistryKind::Cargo, false);
        g.namespaces.push((
            "acme".into(),
            Node::new(Tier::Namespace, "namespace:acme", None).with_org_grants_off(true),
        ));
        h.grants.insert(REG.to_owned(), Arc::new(g));
    }
    let expected = json!({
        "visibility_floor": "internal",
        "sealed": false,
        "org_grants_off": true,
        "rules": ["release_age min_age_secs=0"],
    });
    let (_, page, _) = http(&app, Method::GET, "/api/v1/orgs/acme", Some(CAROL), None).await;
    assert_eq!(page["namespaces"][0]["operator"], expected);
    let (_, list, _) = http(
        &app,
        Method::GET,
        "/api/v1/orgs/acme/namespaces",
        Some(CAROL),
        None,
    )
    .await;
    assert_eq!(list[0]["operator"], expected);
    let (_, all, _) = http(
        &app,
        Method::GET,
        "/api/v1/admin/orgs",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(all[0]["namespaces"][0]["operator"], expected);
    let (s, page, _) = http(&app, Method::GET, "/api/v1/orgs/acme", Some(MALLORY), None).await;
    assert_eq!(s, 200);
    assert!(page["namespaces"][0].get("operator").is_none(), "{page}");
    let (_, list, _) = http(
        &app,
        Method::GET,
        "/api/v1/orgs/acme/namespaces",
        Some(MALLORY),
        None,
    )
    .await;
    assert!(list[0].get("operator").is_none(), "{list}");
    {
        let mut h = fx.hot.write().await;
        let mut g = registry_grants(REG, RegistryKind::Cargo, false);
        g.namespaces.push((
            "acme".into(),
            Node::new(Tier::Namespace, "namespace:acme", Some(GrantMap::new())),
        ));
        h.grants.insert(REG.to_owned(), Arc::new(g));
    }
    let (_, page, _) = http(&app, Method::GET, "/api/v1/orgs/acme", Some(ALICE), None).await;
    assert_eq!(page["namespaces"][0]["operator"]["sealed"], true);
    assert_eq!(page["namespaces"][0]["operator"]["org_grants_off"], false);
}

#[actix_web::test]
async fn package_detail_names_its_org_only_to_who_may_see_it() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    let uri = format!("/api/v1/explore/packages/{REG}/acme");
    let (s, body, _) = http(&app, Method::GET, &uri, Some(MALLORY), None).await;
    assert_eq!(s, 200, "{body}");
    assert!(
        body.get("organisation").is_none(),
        "a hidden org is not named: {body}"
    );
    let (_, body, _) = http(&app, Method::GET, &uri, None, None).await;
    assert!(
        body.get("organisation").is_none(),
        "nor to anonymous: {body}"
    );
    assert!(fx
        .org
        .owning_org(&mallory(), REG, "acme")
        .await
        .unwrap()
        .is_none());
    let (_, body, _) = http(&app, Method::GET, &uri, Some(CAROL), None).await;
    assert_eq!(
        body["organisation"],
        json!({ "slug": "acme", "name": "Acme" })
    );
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    let (_, body, _) = http(&app, Method::GET, &uri, Some(MALLORY), None).await;
    assert_eq!(body["organisation"]["slug"], "acme");
    let (_, body, _) = http(
        &app,
        Method::GET,
        &format!("/api/v1/explore/packages/{REG}/other"),
        Some(CAROL),
        None,
    )
    .await;
    assert!(body.get("organisation").is_none(), "{body}");
}

#[actix_web::test]
async fn package_counts_and_owner_rows_left() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    assert_eq!(publish(&app, BOB, "acme/ui", "1.0.0").await, 200);
    assert_eq!(publish(&app, BOB, "acme/core", "1.0.0").await, 200);
    assert_eq!(publish(&app, BOB, "acme/core", "1.0.1").await, 200);
    fx.ns
        .set_visibility(REG, "acme/core", Visibility::Private)
        .await
        .unwrap();
    let (_, mine, _) = http(&app, Method::GET, "/api/v1/me/orgs", Some(CAROL), None).await;
    assert_eq!(
        mine[0]["package_count"], 2,
        "one per package, private included"
    );
    let (_, mine, _) = http(&app, Method::GET, "/api/v1/me/orgs", Some(MALLORY), None).await;
    assert_eq!(mine, json!([]));
    let (_, all, _) = http(
        &app,
        Method::GET,
        "/api/v1/admin/orgs",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(
        (
            all[0]["package_count"].clone(),
            all[0]["owner_rows_left"].clone()
        ),
        (json!(2), json!(0))
    );
    fx.ownership
        .add_owner(
            REG,
            "acme/ui",
            OwnerEntry {
                principal_type: "user".into(),
                principal_id: "static-token:dan".into(),
                role: "maintainer".into(),
                granted_by: None,
            },
        )
        .await
        .unwrap();
    let (_, all, _) = http(
        &app,
        Method::GET,
        "/api/v1/admin/orgs",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(all[0]["owner_rows_left"], 1);
    let (_, page, _) = http(&app, Method::GET, "/api/v1/orgs/acme", Some(ALICE), None).await;
    assert_eq!(page["owner_rows_left"], 1);
    let (_, page, _) = http(&app, Method::GET, "/api/v1/orgs/acme", Some(CAROL), None).await;
    assert!(page.get("owner_rows_left").is_none(), "{page}");
    let (_, mine, _) = http(&app, Method::GET, "/api/v1/me/orgs", Some(CAROL), None).await;
    assert!(mine[0].get("owner_rows_left").is_none(), "{mine}");
}

async fn ownerless_migrated_org(fx: &Fx) {
    fx.store
        .create_org(
            batlehub_core::entities::Organisation {
                slug: "legacy".into(),
                name: "Legacy".into(),
                description: String::new(),
                default_visibility: None,
                created_by: None,
                created_at: chrono::Utc::now(),
                migrated: true,
            },
            None,
        )
        .await
        .unwrap();
}

#[actix_web::test]
async fn rename_with_an_invalid_edit_leaves_the_slug() {
    let (app, fx) = fixture(false).await;
    ownerless_migrated_org(&fx).await;
    let adm = Some(ADMIN_TOKEN);
    let body = json!({ "slug": "renamed", "name": "" });
    assert_eq!(
        st(&app, Method::PATCH, "/api/v1/orgs/legacy", adm, Some(body)).await,
        422
    );
    assert_eq!(
        st(&app, Method::GET, "/api/v1/orgs/legacy", adm, None).await,
        200,
        "the old slug still resolves"
    );
    assert_eq!(
        st(&app, Method::GET, "/api/v1/orgs/renamed", adm, None).await,
        404
    );
    let body = json!({ "slug": "renamed", "name": "Renamed" });
    let (s, page, _) = http(&app, Method::PATCH, "/api/v1/orgs/legacy", adm, Some(body)).await;
    assert_eq!(s, 200, "the slug was never tombstoned: {page}");
    assert_eq!(page["name"], "Renamed");
}

#[actix_web::test]
async fn unchanged_default_wider_than_a_later_floor_does_not_block_an_edit() {
    let (app, fx) = fixture(false).await;
    acme(&fx).await;
    fx.org
        .edit(
            &alice(),
            &net(),
            "acme",
            None,
            None,
            Some(Some(Visibility::Public)),
        )
        .await
        .expect("no floor yet");
    let mut tiers = batlehub_core::entities::RegistryPolicyTiers::open(RegistryKind::Cargo, REG);
    tiers.registry.visibility = Some(Visibility::Internal);
    fx.hot.write().await.policy_tiers = [(REG.to_owned(), Arc::new(tiers))].into();
    let o = "/api/v1/orgs/acme";
    for body in [
        json!({ "description": "only this" }),
        json!({ "name": "Acme", "description": "as the Settings tab sends it", "default_visibility": "public" }),
    ] {
        assert_eq!(
            st(&app, Method::PATCH, o, Some(ALICE), Some(body.clone())).await,
            200,
            "{body}"
        );
    }
    let body = json!({ "default_visibility": "team" });
    assert_eq!(
        st(&app, Method::PATCH, o, Some(ALICE), Some(body)).await,
        200
    );
    let body = json!({ "default_visibility": "public" });
    assert_eq!(
        st(&app, Method::PATCH, o, Some(ALICE), Some(body)).await,
        422,
        "a change still meets the floor"
    );
}
