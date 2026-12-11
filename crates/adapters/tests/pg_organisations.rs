//! RFC 0015-bis migration 076 (claims → organisations) and the startup repair
//! of Galaxy separators, against real Postgres.
//!
//! Each test makes its own database, migrates it to 075, writes the claims an
//! old binary would have left, then runs the rest: migration 076 can only be
//! tested on the data it moves.
//!
//!   DATABASE_URL=postgresql://batlehub:changeme@localhost/batlehub \
//!     cargo test -p batlehub-adapters --test it pg_organisations::

use crate::common;

use std::collections::BTreeSet;
use std::sync::Arc;

use sqlx::migrate::Migrator;
use sqlx::{PgPool, Row};

use batlehub_adapters::db::governance::team_namespace::fix_dotted_separators;
use batlehub_adapters::db::PgOrganisationStore;
use batlehub_adapters::migrations::embedded_migrator;
use batlehub_core::entities::{
    resolve, validate_slug, Action, CallerNet, GrantMap, Identity, Node, OrgRole, PackageId,
    RegistryGrants, RegistryKind, Role, Subject, SubjectMatcher, Tier,
};
use batlehub_core::ports::OrganisationPort;
use batlehub_core::services::hot_config::{new_hot_lock, HotConfig};
use batlehub_core::services::organisation::{org_write_gate, OrgService};

macro_rules! require_db {
    () => {
        match common::require_db_url() {
            Some(url) => url,
            None => {
                eprintln!("skipping: DATABASE_URL not set");
                return;
            }
        }
    };
}

/// A fresh database on the server `url` names, migrated up to 075, and its name.
async fn database_at_075(url: &str, tag: &str) -> (PgPool, String) {
    let admin = PgPool::connect(url).await.expect("connect");
    let name = format!(
        "orgmig_{tag}_{}_{}",
        std::process::id(),
        chrono::Utc::now().timestamp_micros()
    );
    {
        let _one_at_a_time = common::CREATE_DATABASE.lock().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await
            .expect("create database");
    }
    let base = url.rsplit_once('/').map_or(url, |(b, _)| b);
    let pool = PgPool::connect(&format!("{base}/{name}"))
        .await
        .expect("connect to the fresh database");
    let full = embedded_migrator();
    let upto_075 =
        Migrator::with_migrations(full.iter().filter(|m| m.version < 76).cloned().collect());
    upto_075.run(&pool).await.expect("migrate to 075");
    (pool, name)
}

async fn drop_database(url: &str, pool: PgPool, name: &str) {
    pool.close().await;
    let admin = PgPool::connect(url).await.expect("connect");
    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {name}"
    )))
    .execute(&admin)
    .await;
}

async fn claim(pool: &PgPool, registry: &str, prefix: &str, group: &str, sep: char) {
    sqlx::query(
        "INSERT INTO team_namespaces (registry, prefix, group_id, claimed_by, separator) \
         VALUES ($1, $2, $3, 'old-admin', $4)",
    )
    .bind(registry)
    .bind(prefix)
    .bind(group)
    .bind(sep.to_string())
    .execute(pool)
    .await
    .expect("claim");
}

async fn run_076(pool: &PgPool) {
    let mut m = embedded_migrator();
    m.set_ignore_missing(true);
    m.run(pool).await.expect("migration 076 must not abort");
}

/// Finding 3: the second `acme` group used to get `acme-2`, which a group
/// literally named `acme-2` already held — a primary-key violation that rolled
/// the migration back and kept the server from starting. Every slug case of §14
/// (spaces, provider prefix, DN, non-ASCII, empty, collision) in one move.
#[tokio::test]
async fn migration_076_slugs_never_collide() {
    let url = require_db!();
    let (pool, db) = database_at_075(&url, "slugs").await;
    let claims = [
        ("@acme", "acme"),
        ("@acme-big", "Acme"),   // another group, same base slug
        ("@acme-two", "acme-2"), // the base the old suffix produced
        ("@acme-three", "ACME!"),
        ("@plat", "Platform Team"),
        ("@plat2", "PlatformTeam"), // one organisation with `Platform Team`
        ("@oidc", "oidc1:platform"),
        ("@dn", "CN=Ops,DC=example"),
        ("@jp", "日本"),
        ("@jp2", "中文"),
    ];
    for (prefix, group) in claims {
        claim(&pool, "npm", prefix, group, '/').await;
    }
    run_076(&pool).await;

    let orgs = PgOrganisationStore::new(pool.clone());
    let all = orgs.list_orgs().await.unwrap();
    let slugs: BTreeSet<String> = all.iter().map(|o| o.slug.clone()).collect();
    assert_eq!(
        slugs.len(),
        9,
        "one organisation per space-stripped group: {slugs:?}"
    );
    for s in &slugs {
        validate_slug(s).unwrap_or_else(|e| panic!("{e}"));
    }
    assert!(
        slugs.contains("acme-2"),
        "the literal group keeps its slug: {slugs:?}"
    );
    assert!(slugs.contains("acme"), "{slugs:?}");
    assert!(slugs.contains("oidc1-platform"), "{slugs:?}");
    assert!(slugs.contains("cn-ops-dc-example"), "{slugs:?}");
    assert_eq!(
        slugs.iter().filter(|s| s.starts_with("acme--")).count(),
        2,
        "`Acme` and `ACME!` are suffixed: {slugs:?}"
    );
    assert_eq!(
        slugs.iter().filter(|s| s.starts_with("org--")).count(),
        2,
        "the two empty bases: {slugs:?}"
    );
    assert!(all.iter().all(|o| o.migrated));

    // Every claim moved, every group a maintainer, nobody an owner (§15 d. 15).
    let dump = orgs.dump().await.unwrap();
    assert_eq!(dump.namespaces.len(), claims.len());
    assert!(dump
        .members
        .iter()
        .all(|(_, m)| m.role.to_string() == "maintainer"));
    let subjects: BTreeSet<&str> = dump
        .members
        .iter()
        .map(|(_, m)| m.subject.as_str())
        .collect();
    for s in [
        "group::Platform Team",
        "group::PlatformTeam",
        "group:oidc1:platform",
        "group::acme-2",
    ] {
        assert!(subjects.contains(s), "{s} missing from {subjects:?}");
    }
    let plat = dump
        .namespaces
        .iter()
        .find(|n| n.prefix == "@plat")
        .unwrap();
    let plat2 = dump
        .namespaces
        .iter()
        .find(|n| n.prefix == "@plat2")
        .unwrap();
    assert_eq!(plat.slug, plat2.slug, "space-stripped groups stay one");
    drop_database(&url, pool, &db).await;
}

/// Review finding 5: an all-spaces claim body was stored as group `''`, whose
/// organisation name failed the length check and aborted the whole move.
#[tokio::test]
async fn migration_076_empty_group_becomes_an_ownerless_org() {
    let url = require_db!();
    let (pool, db) = database_at_075(&url, "emptygroup").await;
    claim(&pool, "npm", "@blank", "", '/').await;
    claim(&pool, "npm", "@spaces", "   ", '/').await;
    claim(&pool, "npm", "@acme", "acme", '/').await;
    run_076(&pool).await;

    let orgs = PgOrganisationStore::new(pool.clone());
    let dump = orgs.dump().await.unwrap();
    let blank = dump
        .namespaces
        .iter()
        .find(|n| n.prefix == "@blank")
        .expect("the empty-group claim moved");
    let spaces = dump
        .namespaces
        .iter()
        .find(|n| n.prefix == "@spaces")
        .expect("the all-spaces claim moved");
    assert_eq!(blank.slug, spaces.slug, "both strip to the same empty key");
    let org = orgs
        .list_orgs()
        .await
        .unwrap()
        .into_iter()
        .find(|o| o.slug == blank.slug)
        .expect("the organisation exists");
    assert_eq!(org.name, org.slug, "named after its slug");
    assert!(
        dump.members.iter().all(|(slug, _)| *slug != blank.slug),
        "a claim that matched nobody has no member: {:?}",
        dump.members
    );
    assert!(dump
        .members
        .iter()
        .any(|(slug, m)| slug == "acme" && m.subject == "group::acme"));
    drop_database(&url, pool, &db).await;
}

/// The `npm` grants of an estate whose claim on `@acme` belongs to group
/// `acme-devs`: users read; `publish_to`, when given, also publishes and yanks.
fn npm_grants(publish_to: Option<&str>) -> RegistryGrants {
    let mut map = GrantMap::new().grant(
        SubjectMatcher::Role(Role::User),
        [Action::ReleasesRead, Action::ReleasesList],
    );
    if let Some(g) = publish_to {
        map = map.grant(
            SubjectMatcher::parse(g).expect("parses"),
            [Action::ReleasesPublish, Action::ReleasesYank],
        );
    }
    RegistryGrants {
        kind: RegistryKind::Npm,
        registry: Node::new(Tier::Registry, "registry:npm", Some(map)),
        namespaces: Vec::new(),
    }
}

/// Review finding 6: 076 makes a claim group `maintainer`, whose role verbs
/// (publish, yank) a claim never granted. The moved row is flagged: it passes
/// the write gate exactly as the claim's membership check did, publishes only
/// where a registry grant already let it, and gains its role's verbs only once
/// an owner or admin sets its role.
#[tokio::test]
async fn migration_076_claim_group_gains_no_verbs_until_confirmed() {
    let url = require_db!();
    let (pool, db) = database_at_075(&url, "verbspending").await;
    claim(&pool, "npm", "@acme", "acme-devs", '/').await;
    run_076(&pool).await;

    let store = Arc::new(PgOrganisationStore::new(pool.clone()));
    let [(slug, row)] = store.dump().await.unwrap().members.try_into().unwrap();
    assert_eq!(
        (slug.as_str(), row.role),
        ("acme-devs", OrgRole::Maintainer)
    );
    assert!(row.verbs_pending, "the data move flags the claim group");

    let dev = Identity {
        user_id: Some("dev".into()),
        role: Role::User,
        auth_provider: Some("oidc".into()),
        groups: vec!["acme-devs".into()],
    };
    let hot = new_hot_lock(HotConfig {
        org_store: Some(store.clone() as Arc<dyn OrganisationPort>),
        ..HotConfig::default()
    });
    let svc = OrgService::new(store.clone() as Arc<dyn OrganisationPort>, hot.clone());
    svc.rebuild().await.unwrap();
    let pkg = PackageId::new("npm", "@acme/ui", "1.0.0");
    let held = |grants: &RegistryGrants| {
        let snap = hot.try_read().expect("unlocked").org_grants.snapshot();
        resolve(
            &grants.path_with_orgs(&snap, &pkg.name),
            &Subject::Identity(dev.clone()),
        )
    };

    // Today's estate: the claim fenced `@acme` and granted nothing.
    let plain = npm_grants(None);
    let before = held(&plain);
    assert!(before.holds(Action::ReleasesRead));
    assert!(
        !before.holds(Action::ReleasesPublish) && !before.holds(Action::ReleasesYank),
        "a pending maintainer row grants no role verb"
    );
    // A registry grant that gave the group publish keeps working through the gate.
    let granted = npm_grants(Some("group::acme-devs"));
    assert!(held(&granted).holds(Action::ReleasesPublish));
    let ns = org_write_gate(&hot, None, &pkg, &dev, Action::ReleasesPublish)
        .await
        .expect("a pending maintainer is still a writing member");
    assert_eq!(ns.map(|n| n.slug), Some("acme-devs".to_owned()));

    // Confirmation: an admin sets the role (the same one) and the verbs apply.
    let admin = Identity {
        role: Role::Admin,
        ..Identity::anonymous()
    };
    svc.set_member(
        &admin,
        &CallerNet::default(),
        "acme-devs",
        "group::acme-devs",
        OrgRole::Maintainer,
    )
    .await
    .unwrap();
    let [(_, row)] = store.dump().await.unwrap().members.try_into().unwrap();
    assert!(!row.verbs_pending, "set_member clears the flag");
    let after = held(&plain);
    assert!(after.holds(Action::ReleasesPublish) && after.holds(Action::ReleasesYank));
    drop_database(&url, pool, &db).await;
}

/// Review finding 6, the twins: both stores keep a member's `verbs_pending`
/// through every read (`members`, `orgs_for_subjects`, `dump`), and a
/// `set_member` replaces it along with the role.
#[tokio::test]
async fn verbs_pending_round_trips_in_both_stores() {
    use batlehub_adapters::in_memory::InMemoryOrganisationStore;
    use batlehub_core::entities::{OrgMember, Organisation};

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "pendingtwin").await;
    run_076(&pool).await;
    let pg: Arc<dyn OrganisationPort> = Arc::new(PgOrganisationStore::new(pool.clone()));
    let mem: Arc<dyn OrganisationPort> = InMemoryOrganisationStore::new();
    let row = |pending: bool| OrgMember {
        subject: "group::acme-devs".into(),
        role: OrgRole::Maintainer,
        verbs_pending: pending,
    };
    for store in [&pg, &mem] {
        let org = Organisation {
            slug: "acme".into(),
            name: "acme".into(),
            description: String::new(),
            default_visibility: None,
            created_by: None,
            created_at: chrono::Utc::now(),
            migrated: true,
        };
        store.create_org(org, None).await.unwrap();
        store.set_member("acme", row(true)).await.unwrap();
        assert_eq!(store.members("acme").await.unwrap(), vec![row(true)]);
        assert_eq!(
            store
                .orgs_for_subjects(&["group::acme-devs".into()])
                .await
                .unwrap(),
            vec![("acme".to_owned(), row(true))]
        );
        assert_eq!(
            store.dump().await.unwrap().members,
            vec![("acme".to_owned(), row(true))]
        );
        store.set_member("acme", row(false)).await.unwrap();
        assert_eq!(store.members("acme").await.unwrap(), vec![row(false)]);
    }
    drop_database(&url, pool, &db).await;
}

/// Finding 2: migration 076 copies a Galaxy claim's wrong `/` into
/// `org_namespaces`; the startup repair, which runs after the migrations,
/// mends both tables, and a second run changes nothing.
#[tokio::test]
async fn galaxy_separator_repaired_in_org_namespaces() {
    let url = require_db!();
    let (pool, db) = database_at_075(&url, "galaxy").await;
    claim(&pool, "galaxy", "acme", "ansible-team", '/').await;
    claim(&pool, "npm", "@acme", "npm-team", '/').await;
    run_076(&pool).await;

    let orgs = PgOrganisationStore::new(pool.clone());
    assert!(
        orgs.find_namespace("galaxy", "acme.tools")
            .await
            .unwrap()
            .is_none(),
        "the defect: the copied row matches the exact name only"
    );

    let fixed = fix_dotted_separators(&pool, &["galaxy".to_owned()])
        .await
        .unwrap();
    assert_eq!(fixed, 2, "one row in each table");
    assert_eq!(
        fix_dotted_separators(&pool, &["galaxy".to_owned()])
            .await
            .unwrap(),
        0,
        "idempotent"
    );

    let ns = orgs
        .find_namespace("galaxy", "acme.tools")
        .await
        .unwrap()
        .expect("the repaired row covers the collection");
    assert_eq!(ns.separator, '.');
    let npm: String = sqlx::query("SELECT separator FROM org_namespaces WHERE registry = 'npm'")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(npm, "/", "other registries untouched");
    drop_database(&url, pool, &db).await;
}

/// Finding 5: naming a member is an exact lookup on the access log, not a
/// capped substring search.
#[tokio::test]
async fn event_subject_seen_is_exact() {
    use batlehub_adapters::db::packages::PoolOptions;
    use batlehub_adapters::db::PgPackageRepository;
    use batlehub_core::entities::{AccessEvent, PackageId, Role};
    use batlehub_core::ports::PackageRepository;

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "seen").await;
    run_076(&pool).await;
    let base = url.rsplit_once('/').map_or(url.as_str(), |(b, _)| b);
    let repo = PgPackageRepository::new(
        &format!("{base}/{db}"),
        PoolOptions {
            max_connections: 2,
            min_connections: 1,
            acquire_timeout_secs: 10,
        },
    )
    .await
    .expect("connect");
    for user in ["oidc:dan", "oidc:dana", "oidc:dan2"] {
        repo.record_access(AccessEvent::allowed_download(
            PackageId::new("npm", "x", "1.0.0"),
            Some(user.to_owned()),
            Role::User,
        ))
        .await
        .unwrap();
    }
    repo.flush_access_events().await;
    assert!(repo.event_subject_seen("oidc:dan").await.unwrap());
    assert!(
        !repo.event_subject_seen("oidc:da").await.unwrap(),
        "no prefix match"
    );
    assert!(
        !repo.event_subject_seen("oidc:%").await.unwrap(),
        "no pattern"
    );
    drop(repo);
    drop_database(&url, pool, &db).await;
}

/// RFC 0015-bis §7.5: which organisations a viewer sees, and which of their
/// packages, is decided by `PgTeamNamespaceStore`'s SQL — the explore
/// listing's gate — and by the in-memory store's Rust twin. Same rows in
/// both, every viewer, with and without a readable scope sealing a prefix:
/// the two must answer the same. Also pins the rule itself, and the paging.
#[tokio::test]
async fn org_visibility_sql_agrees_with_the_in_memory_twin() {
    use std::sync::Arc;

    use batlehub_adapters::db::PgTeamNamespaceStore;
    use batlehub_adapters::in_memory::{InMemoryOrganisationStore, InMemoryTeamNamespaceStore};
    use batlehub_adapters::local_registry::{InMemoryLocalRegistry, PostgresLocalRegistry};
    use batlehub_core::entities::{
        ExploreViewer, OrgMember, OrgNamespace, OrgRole, Organisation, PublishedPackage,
        ReadableRule, ReadableScope, Visibility,
    };
    use batlehub_core::ports::{LocalRegistryBackend, TeamNamespacePort};

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "vis").await;
    run_076(&pool).await;

    const REG: &str = "reg";
    let pg_orgs = PgOrganisationStore::new(pool.clone());
    let pg_local = PostgresLocalRegistry::new(pool.clone());
    let pg = PgTeamNamespaceStore::new(pool.clone());
    let mem_orgs = InMemoryOrganisationStore::new();
    let mem_local = Arc::new(InMemoryLocalRegistry::new());
    let mem = InMemoryTeamNamespaceStore::with_backend_and_orgs(
        mem_local.clone() as Arc<dyn LocalRegistryBackend>,
        mem_orgs.clone() as Arc<dyn OrganisationPort>,
    );

    // (slug, members, namespace prefix, packages)
    type Seed = (
        &'static str,
        &'static [(&'static str, OrgRole)],
        Option<&'static str>,
        &'static [(&'static str, Visibility)],
    );
    let seeds: &[Seed] = &[
        (
            "pub-org",
            &[],
            Some("pub"),
            &[("pub/a", Visibility::Public), ("pub/b", Visibility::Team)],
        ),
        (
            "int-org",
            &[],
            Some("int"),
            &[("int/a", Visibility::Internal)],
        ),
        (
            "team-org",
            &[("group:oidc:devs", OrgRole::Maintainer)],
            Some("team"),
            &[("team/a", Visibility::Team)],
        ),
        (
            "space-org",
            &[("group:oidc:Dev Ops", OrgRole::Member)],
            Some("space"),
            &[("space/a", Visibility::Team)],
        ),
        (
            "priv-org",
            &[],
            Some("priv"),
            &[("priv/a", Visibility::Private)],
        ),
        (
            "empty-org",
            &[("user:oidc:alice", OrgRole::Owner)],
            None,
            &[],
        ),
        (
            "sealed-org",
            &[],
            Some("sealed"),
            &[("sealed/a", Visibility::Public)],
        ),
    ];
    let now = chrono::Utc::now();
    for (slug, members, prefix, packages) in seeds {
        let org = Organisation {
            slug: (*slug).to_owned(),
            name: (*slug).to_owned(),
            description: String::new(),
            default_visibility: None,
            created_by: None,
            created_at: now,
            migrated: false,
        };
        for store in [&pg_orgs as &dyn OrganisationPort, &*mem_orgs] {
            store.create_org(org.clone(), None).await.expect("create");
            for (subject, role) in *members {
                store
                    .set_member(
                        slug,
                        OrgMember {
                            subject: (*subject).to_owned(),
                            role: *role,
                            verbs_pending: false,
                        },
                    )
                    .await
                    .expect("member");
            }
            if let Some(p) = prefix {
                store
                    .attach_namespace(OrgNamespace {
                        slug: (*slug).to_owned(),
                        registry: REG.to_owned(),
                        prefix: (*p).to_owned(),
                        separator: '/',
                    })
                    .await
                    .expect("attach");
            }
        }
        for (name, vis) in *packages {
            for version in ["1.0.0", "1.1.0"] {
                let pkg = PublishedPackage {
                    yank_reason: None,
                    registry: REG.to_owned(),
                    name: (*name).to_owned(),
                    version: version.to_owned(),
                    checksum: format!("{:064x}", 0u64),
                    yanked: false,
                    deprecated: false,
                    deprecation_message: None,
                    unlisted: false,
                    index_metadata: serde_json::json!({}),
                    published_at: now + chrono::Duration::seconds(i64::from(version == "1.1.0")),
                    published_by: None,
                    signature_bytes: None,
                    signature_type: None,
                    visibility: *vis,
                    retention_keep: false,
                };
                for backend in [&pg_local as &dyn LocalRegistryBackend, &*mem_local] {
                    backend.publish(pkg.clone()).await.expect("publish");
                    backend
                        .commit_publish(REG, name, version)
                        .await
                        .expect("commit");
                }
            }
            // The in-memory fixture keeps visibility apart from the version rows.
            mem.set_visibility(REG, name, *vis).await.expect("vis");
        }
    }

    let viewer = |admin: bool, authed: bool, user: Option<&str>, groups: &[&str]| ExploreViewer {
        is_admin: admin,
        is_authenticated: authed,
        groups: groups.iter().map(|g| (*g).to_owned()).collect(),
        user: user.map(str::to_owned),
    };
    let viewers = [
        ("anonymous", viewer(false, false, None, &[])),
        ("user", viewer(false, true, Some("oidc:mallory"), &[])),
        ("alice", viewer(false, true, Some("oidc:alice"), &[])),
        (
            "devs",
            viewer(false, true, Some("oidc:bob"), &["oidc:devs"]),
        ),
        ("spaced", viewer(false, true, None, &["oidc:DevOps"])),
        ("admin", viewer(true, true, Some("oidc:root"), &[])),
    ];
    let sealed = vec![ReadableScope {
        registry: REG.to_owned(),
        default: true,
        rules: vec![ReadableRule {
            prefix: "sealed".to_owned(),
            separator: "/".to_owned(),
            readable: false,
        }],
        packages: vec![],
    }];
    let strip = |rows: Vec<batlehub_core::entities::OrgPackage>| {
        rows.into_iter()
            .map(|p| (p.registry, p.name, p.latest, p.visibility))
            .collect::<Vec<_>>()
    };
    for readable in [vec![], sealed.clone()] {
        for (who, v) in &viewers {
            let sql = pg.visible_orgs(v, &readable, None, 100, 0).await.unwrap();
            let rust = mem.visible_orgs(v, &readable, None, 100, 0).await.unwrap();
            assert_eq!(sql, rust, "orgs, {who}, sealed={}", !readable.is_empty());
            for (slug, ..) in seeds {
                let sql = pg
                    .org_packages(slug, None, v, &readable, 100, 0)
                    .await
                    .unwrap();
                let rust = mem
                    .org_packages(slug, None, v, &readable, 100, 0)
                    .await
                    .unwrap();
                assert_eq!(sql.1, rust.1, "{slug} total, {who}");
                assert_eq!(strip(sql.0), strip(rust.0), "{slug} rows, {who}");
            }
        }
    }

    // The rule itself, on the SQL side.
    let slugs = |v: &ExploreViewer, r: &[ReadableScope]| {
        let (pg, v, r) = (&pg, v.clone(), r.to_vec());
        async move { pg.visible_orgs(&v, &r, None, 100, 0).await.unwrap().0 }
    };
    let anon = &viewers[0].1;
    assert_eq!(
        slugs(anon, &[]).await,
        ["pub-org", "sealed-org"],
        "anonymous: only orgs with a public package; never a private one"
    );
    assert_eq!(slugs(anon, &sealed).await, ["pub-org"], "a seal hides it");
    assert_eq!(
        slugs(&viewers[1].1, &[]).await,
        ["int-org", "pub-org", "sealed-org"]
    );
    assert_eq!(
        slugs(&viewers[2].1, &[]).await,
        ["empty-org", "int-org", "pub-org", "sealed-org"],
        "a member sees an org with no namespace"
    );
    assert!(slugs(&viewers[3].1, &[])
        .await
        .contains(&"team-org".to_owned()));
    assert!(slugs(&viewers[4].1, &[])
        .await
        .contains(&"space-org".to_owned()));
    assert_eq!(slugs(&viewers[5].1, &[]).await.len(), seeds.len(), "admin");
    // One slug: the page check; a hidden org is simply absent.
    let (one, total) = pg
        .visible_orgs(anon, &[], Some("priv-org"), 1, 0)
        .await
        .unwrap();
    assert!(one.is_empty() && total == 0, "priv-org hidden");
    // Paging: by slug, the total unaffected.
    let (page, total) = pg.visible_orgs(anon, &[], None, 1, 1).await.unwrap();
    assert_eq!((page, total), (vec!["sealed-org".to_owned()], 2));
    // The newest version, one row per package; the anonymous caller does not
    // see the `team` package of an org it may otherwise see.
    let (rows, total) = pg
        .org_packages("pub-org", None, anon, &[], 100, 0)
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(
        (rows[0].name.as_str(), rows[0].latest.as_str()),
        ("pub/a", "1.1.0")
    );
    let (_, total) = pg
        .org_packages("pub-org", Some("other"), anon, &[], 100, 0)
        .await
        .unwrap();
    assert_eq!(total, 0, "the registry filter");

    // §4.5's Packages columns: one count per org in one statement, every
    // published package (private included), the same as the Rust twin; an org
    // with none is absent.
    let all: Vec<String> = seeds.iter().map(|(s, ..)| (*s).to_owned()).collect();
    let mut sql = pg.org_package_counts(&all).await.unwrap();
    let mut rust = mem.org_package_counts(&all).await.unwrap();
    sql.sort();
    rust.sort();
    assert_eq!(sql, rust);
    assert!(sql.contains(&("pub-org".to_owned(), 2)), "{sql:?}");
    assert!(sql.contains(&("priv-org".to_owned(), 1)), "{sql:?}");
    assert!(!sql.iter().any(|(s, _)| s == "empty-org"));

    drop((pg, pg_orgs, pg_local));
    drop_database(&url, pool, &db).await;
}

/// Review finding 8: migration 076 copies nested claims as nested
/// organisations, and a package belongs to the longest prefix. The SQL
/// listings, counts, visibility arm and `namespace_packages` leave a nested
/// organisation's packages out of its parent's, as the in-memory twin does.
#[tokio::test]
async fn nested_orgs_sql_agrees_with_the_in_memory_twin() {
    use std::sync::Arc;

    use batlehub_adapters::db::PgTeamNamespaceStore;
    use batlehub_adapters::in_memory::{InMemoryOrganisationStore, InMemoryTeamNamespaceStore};
    use batlehub_adapters::local_registry::{InMemoryLocalRegistry, PostgresLocalRegistry};
    use batlehub_core::entities::{
        ExploreViewer, OrgNamespace, Organisation, PublishedPackage, Visibility,
    };
    use batlehub_core::ports::{LocalRegistryBackend, TeamNamespacePort};

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "nested").await;
    run_076(&pool).await;

    const REG: &str = "reg";
    let pg_orgs = PgOrganisationStore::new(pool.clone());
    let pg_local = PostgresLocalRegistry::new(pool.clone());
    let pg = PgTeamNamespaceStore::new(pool.clone());
    let mem_orgs = InMemoryOrganisationStore::new();
    let mem_local = Arc::new(InMemoryLocalRegistry::new());
    let mem = InMemoryTeamNamespaceStore::with_backend_and_orgs(
        mem_local.clone() as Arc<dyn LocalRegistryBackend>,
        mem_orgs.clone() as Arc<dyn OrganisationPort>,
    );
    let ns = |slug: &str, prefix: &str| OrgNamespace {
        slug: slug.into(),
        registry: REG.into(),
        prefix: prefix.into(),
        separator: '/',
    };
    let now = chrono::Utc::now();
    for slug in ["platform", "security"] {
        let org = Organisation {
            slug: slug.to_owned(),
            name: slug.to_owned(),
            description: String::new(),
            default_visibility: None,
            created_by: None,
            created_at: now,
            migrated: true,
        };
        for store in [&pg_orgs as &dyn OrganisationPort, &*mem_orgs] {
            store.create_org(org.clone(), None).await.expect("create");
        }
    }
    for store in [&pg_orgs as &dyn OrganisationPort, &*mem_orgs] {
        store
            .attach_namespace(ns("platform", "acme"))
            .await
            .expect("attach");
    }
    // As migration 076 copies a nested claim: no overlap check.
    sqlx::query(
        "INSERT INTO org_namespaces (org_slug, registry, prefix, separator) \
         VALUES ('security', $1, 'acme/secret', '/')",
    )
    .bind(REG)
    .execute(&pool)
    .await
    .expect("nested row");
    mem_orgs
        .insert_migrated_namespace(ns("security", "acme/secret"))
        .await;

    for (name, vis) in [
        ("acme/ui", Visibility::Private),
        ("acme/secret", Visibility::Public),
        ("acme/secret/x", Visibility::Public),
        ("acmex/y", Visibility::Public),
    ] {
        for version in ["1.0.0", "1.1.0"] {
            let pkg = PublishedPackage {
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
                published_at: now + chrono::Duration::seconds(i64::from(version == "1.1.0")),
                published_by: None,
                signature_bytes: None,
                signature_type: None,
                visibility: vis,
                retention_keep: false,
            };
            for backend in [&pg_local as &dyn LocalRegistryBackend, &*mem_local] {
                backend.publish(pkg.clone()).await.expect("publish");
                backend
                    .commit_publish(REG, name, version)
                    .await
                    .expect("commit");
            }
        }
        mem.set_visibility(REG, name, vis).await.expect("vis");
    }

    let admin = ExploreViewer {
        is_admin: true,
        ..Default::default()
    };
    let anon = ExploreViewer::default();
    let names = |rows: Vec<batlehub_core::entities::OrgPackage>| {
        rows.into_iter()
            .map(|p| (p.name, p.latest, p.visibility))
            .collect::<Vec<_>>()
    };
    for slug in ["platform", "security"] {
        let sql = pg
            .org_packages(slug, None, &admin, &[], 100, 0)
            .await
            .unwrap();
        let rust = mem
            .org_packages(slug, None, &admin, &[], 100, 0)
            .await
            .unwrap();
        assert_eq!(sql.1, rust.1, "{slug} total");
        assert_eq!(names(sql.0), names(rust.0), "{slug} rows");
    }
    let (rows, _) = pg
        .org_packages("platform", None, &admin, &[], 100, 0)
        .await
        .unwrap();
    assert_eq!(names(rows).len(), 1, "platform owns acme/ui only");

    let all = vec!["platform".to_owned(), "security".to_owned()];
    let mut sql = pg.org_package_counts(&all).await.unwrap();
    let mut rust = mem.org_package_counts(&all).await.unwrap();
    sql.sort();
    rust.sort();
    assert_eq!(sql, rust);
    assert_eq!(
        sql,
        [("platform".to_owned(), 1), ("security".to_owned(), 2)]
    );

    // The only public packages are security's: platform is not visible for them.
    let sql = pg.visible_orgs(&anon, &[], None, 100, 0).await.unwrap();
    let rust = mem.visible_orgs(&anon, &[], None, 100, 0).await.unwrap();
    assert_eq!(sql, rust);
    assert_eq!(sql.0, ["security"]);

    // `namespace_packages`: attached or not, the longest prefix owns, and one
    // row per package with its newest version.
    for n in [
        ns("platform", "acme"),
        ns("security", "acme/secret"),
        ns("newcomer", "acme"),
    ] {
        let sql = pg.namespace_packages(&n).await.unwrap();
        let rust = mem.namespace_packages(&n).await.unwrap();
        assert_eq!(names(sql.clone()), names(rust), "{n:?}");
        assert!(sql.iter().all(|p| p.latest == "1.1.0"), "{n:?}");
    }
    let only = |rows: Vec<batlehub_core::entities::OrgPackage>| {
        rows.into_iter().map(|p| p.name).collect::<Vec<_>>()
    };
    assert_eq!(
        only(
            pg.namespace_packages(&ns("platform", "acme"))
                .await
                .unwrap()
        ),
        ["acme/ui"]
    );
    assert_eq!(
        only(
            pg.namespace_packages(&ns("security", "acme/secret"))
                .await
                .unwrap()
        ),
        ["acme/secret", "acme/secret/x"]
    );

    drop((pg, pg_orgs, pg_local));
    drop_database(&url, pool, &db).await;
}

/// RFC 0015-bis §13: the owner rows left under an organisation's namespaces,
/// counted in one statement per call with the one matcher, the same as the
/// in-memory twin: `acmex/c` is not under `acme`, a package is counted once
/// however many rows it has, two registries are two packages, and the nested
/// `acme/web` (as 076 can leave it) keeps its own: the longest prefix owns.
#[tokio::test]
async fn owned_under_sql_agrees_with_the_in_memory_twin() {
    use batlehub_adapters::db::PgOwnershipStore;
    use batlehub_adapters::in_memory::InMemoryOwnershipStore;
    use batlehub_core::entities::OrgNamespace;
    use batlehub_core::ports::{OwnerEntry, OwnershipPort};

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "owned").await;
    run_076(&pool).await;
    let pg = PgOwnershipStore::new(pool.clone());
    let mem = InMemoryOwnershipStore::new();
    let row = |who: &str| OwnerEntry {
        principal_type: "user".into(),
        principal_id: who.into(),
        role: "maintainer".into(),
        granted_by: None,
    };
    for store in [&pg as &dyn OwnershipPort, &*mem] {
        for (reg, name, who) in [
            ("r1", "acme/a", "oidc:a"),
            ("r1", "acme/b", "oidc:a"),
            ("r1", "acme/b", "oidc:b"),
            ("r1", "acme", "oidc:a"),
            ("r1", "acmex/c", "oidc:a"),
            ("r2", "acme/a", "oidc:a"),
            ("r1", "zz/q", "oidc:a"),
            ("r1", "acme/web", "oidc:a"),
            ("r1", "acme/web/x", "oidc:b"),
        ] {
            store.add_owner(reg, name, row(who)).await.expect("owner");
        }
    }
    let ns = |slug: &str, reg: &str, prefix: &str| OrgNamespace {
        slug: slug.into(),
        registry: reg.into(),
        prefix: prefix.into(),
        separator: '/',
    };
    let namespaces = [
        ns("acme", "r1", "acme"),
        ns("acme", "r2", "acme"),
        ns("other", "r1", "nobody"),
        ns("web", "r1", "acme/web"),
    ];
    let mut sql = pg.owned_under(&namespaces).await.unwrap().unwrap();
    let mut rust = mem.owned_under(&namespaces).await.unwrap().unwrap();
    sql.sort();
    rust.sort();
    assert_eq!(sql, rust);
    assert_eq!(sql, [("acme".to_owned(), 4), ("web".to_owned(), 2)]);
    assert_eq!(pg.owned_under(&[]).await.unwrap().unwrap(), []);
    drop(pg);
    drop_database(&url, pool, &db).await;
}

/// RFC 0015-bis §4.4/§4.5: the groups personal access tokens carry, read in
/// two bounded statements — any token for "seen", by the provider-less,
/// space-less name; live tokens only for "keeps access", by principal.
#[tokio::test]
async fn token_groups_are_read_by_name_and_by_live_principal() {
    use batlehub_adapters::db::packages::PoolOptions;
    use batlehub_adapters::db::PgPackageRepository;
    use batlehub_core::entities::Role;
    use batlehub_core::ports::{NewUserToken, TokenOwner, UserTokenRepository};

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "tokgroups").await;
    run_076(&pool).await;
    let base = url.rsplit_once('/').map_or(url.as_str(), |(b, _)| b);
    let repo = PgPackageRepository::new(
        &format!("{base}/{db}"),
        PoolOptions {
            max_connections: 2,
            min_connections: 1,
            acquire_timeout_secs: 10,
        },
    )
    .await
    .expect("connect");
    let mint = |user: &'static str, name: &'static str, groups: Vec<String>, days: i64| {
        let repo = &repo;
        async move {
            let owner = TokenOwner::new("oidc", user);
            repo.create_token(NewUserToken {
                id: uuid::Uuid::new_v4(),
                owner: &owner,
                name,
                token_hash: &format!("hash-{user}-{name}"),
                role: Role::User,
                expires_at: chrono::Utc::now() + chrono::Duration::days(days),
                groups: &groups,
            })
            .await
            .expect("mint")
        }
    };
    mint(
        "carol",
        "ci",
        vec!["oidc:Acme Dev".into(), "oidc:other".into()],
        30,
    )
    .await;
    let dead = mint("dan", "old", vec!["oidc:legacy".into()], 30).await;
    repo.revoke(dead.id, &TokenOwner::new("oidc", "dan"))
        .await
        .expect("revoke");
    let mut seen = repo
        .groups_on_tokens(&["AcmeDev".into(), "legacy".into(), "nobody".into()])
        .await
        .unwrap()
        .unwrap();
    seen.sort();
    assert_eq!(
        seen,
        ["oidc:Acme Dev", "oidc:legacy"],
        "a revoked token still saw it"
    );
    let mut live = repo
        .live_token_groups(&["oidc:carol".into(), "oidc:dan".into()])
        .await
        .unwrap()
        .unwrap();
    live.sort();
    assert_eq!(
        live,
        [
            ("oidc:carol".to_owned(), "oidc:Acme Dev".to_owned()),
            ("oidc:carol".to_owned(), "oidc:other".to_owned()),
        ],
        "dan's only token is revoked"
    );
    // §4.3: a token owner is a user this instance knows, whatever the token's state.
    let known = |p: &'static str, u: &'static str| {
        let repo = &repo;
        async move { repo.token_owner_seen(&TokenOwner::new(p, u)).await.unwrap() }
    };
    assert!(known("oidc", "carol").await);
    assert!(known("oidc", "dan").await, "a revoked token still counts");
    assert!(
        !known("gh", "carol").await,
        "the provider is part of the owner"
    );
    assert!(!known("oidc", "car").await, "no prefix match");
    assert!(!known("oidc", "%").await, "no pattern");
    // §4.4: the owner lookup, by principal or bare id prefix; `%` is literal.
    let mut found = repo.token_owners_matching("Ca", 50).await.unwrap();
    found.sort();
    assert_eq!(found, ["oidc:carol"]);
    assert_eq!(
        repo.token_owners_matching("oidc:d", 50).await.unwrap(),
        ["oidc:dan"]
    );
    assert!(repo
        .token_owners_matching("%", 50)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        repo.token_owners_matching("oidc", 1).await.unwrap().len(),
        1,
        "bounded"
    );
    drop(repo);
    drop_database(&url, pool, &db).await;
}

fn org_service(pool: &PgPool) -> std::sync::Arc<batlehub_core::services::organisation::OrgService> {
    use batlehub_core::services::hot_config::HotConfig;
    std::sync::Arc::new(batlehub_core::services::organisation::OrgService::new(
        std::sync::Arc::new(PgOrganisationStore::new(pool.clone())),
        std::sync::Arc::new(tokio::sync::RwLock::new(HotConfig::default())),
    ))
}

fn oidc_user(id: &str, role: batlehub_core::entities::Role) -> batlehub_core::entities::Identity {
    batlehub_core::entities::Identity {
        user_id: Some(id.to_owned()),
        role,
        auth_provider: Some("oidc".to_owned()),
        groups: vec![],
    }
}

/// Review finding 11: a deprecated claim whose group has an inner space looked
/// its group up with the space kept, against the stores' space-stripped key,
/// so it never found the organisation migration 076 made and created
/// `platformteam--2` beside it, then one more per claim.
#[tokio::test]
async fn a_spaced_claim_finds_the_migrated_org() {
    use batlehub_core::entities::{CallerNet, RegistryKind, Role};
    use batlehub_core::services::organisation::RegistryFacts;

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "spacedclaim").await;
    claim(&pool, "npm", "@old", "Platform Team", '/').await;
    run_076(&pool).await;
    let svc = org_service(&pool);
    let facts = || RegistryFacts {
        kind: RegistryKind::Npm,
        local_mode: true,
    };
    for (prefix, group) in [("@new", "Platform Team"), ("@newer", "PlatformTeam")] {
        let ns = svc
            .claim_for_group(
                &oidc_user("admin", Role::Admin),
                &CallerNet::default(),
                "npm",
                prefix,
                group,
                facts(),
            )
            .await
            .expect("claim");
        assert_eq!(ns.slug, "platformteam", "{group}");
    }
    let slugs: Vec<String> = PgOrganisationStore::new(pool.clone())
        .list_orgs()
        .await
        .unwrap()
        .into_iter()
        .map(|o| o.slug)
        .collect();
    assert_eq!(slugs, ["platformteam"]);
    drop(svc);
    drop_database(&url, pool, &db).await;
}

/// Review finding 14: the per-creator cap counted live organisations only, so
/// a create/delete loop never met it. A deleted organisation still counts, in
/// both twins; a slug renamed away does not count twice.
#[tokio::test]
async fn a_deleted_org_still_counts_against_its_creator() {
    use batlehub_adapters::in_memory::InMemoryOrganisationStore;
    use batlehub_core::entities::Organisation;

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "capcount").await;
    run_076(&pool).await;
    let pg = PgOrganisationStore::new(pool.clone());
    let mem = InMemoryOrganisationStore::new();
    let org = |slug: &str, migrated: bool| Organisation {
        slug: slug.to_owned(),
        name: slug.to_owned(),
        description: String::new(),
        default_visibility: None,
        created_by: Some("oidc:u".to_owned()),
        created_at: chrono::Utc::now(),
        migrated,
    };
    for store in [&pg as &dyn OrganisationPort, &*mem] {
        store.create_org(org("gone", false), None).await.unwrap();
        store.create_org(org("old", true), None).await.unwrap();
        store.delete_org("gone").await.unwrap();
        store.rename_org("old", "new").await.unwrap();
        assert_eq!(store.count_created_by("oidc:u").await.unwrap(), 2);
        assert_eq!(store.count_created_by("oidc:other").await.unwrap(), 0);
    }
    drop(pg);
    drop_database(&url, pool, &db).await;
}

/// Review finding 18: the last-owner guard read the owners, then wrote. Two
/// owners removing each other at once both passed it and left none; the store
/// now decides under the organisation's row lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_owners_removing_each_other_leave_one() {
    use batlehub_core::entities::{CallerNet, OrgMember, OrgRole, Organisation, Role};

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "lastowner").await;
    run_076(&pool).await;
    let store = PgOrganisationStore::new(pool.clone());
    let svc = org_service(&pool);
    for i in 0..20 {
        let slug = format!("acme{i}");
        store
            .create_org(
                Organisation {
                    slug: slug.clone(),
                    name: slug.clone(),
                    description: String::new(),
                    default_visibility: None,
                    created_by: None,
                    created_at: chrono::Utc::now(),
                    migrated: false,
                },
                None,
            )
            .await
            .unwrap();
        for who in ["alice", "bob"] {
            store
                .set_member(
                    &slug,
                    OrgMember {
                        subject: format!("user:oidc:{who}"),
                        role: OrgRole::Owner,
                        verbs_pending: false,
                    },
                )
                .await
                .unwrap();
        }
        // Each removes the other; a demotion races a removal the same way.
        let remove = |by: &'static str, whom: &'static str| {
            let (svc, slug) = (svc.clone(), slug.clone());
            tokio::spawn(async move {
                svc.remove_member(
                    &oidc_user(by, Role::User),
                    &CallerNet::default(),
                    &slug,
                    &format!("user:oidc:{whom}"),
                )
                .await
            })
        };
        let demote = || {
            let (svc, slug) = (svc.clone(), slug.clone());
            tokio::spawn(async move {
                svc.set_member(
                    &oidc_user("bob", Role::User),
                    &CallerNet::default(),
                    &slug,
                    "user:oidc:alice",
                    OrgRole::Member,
                )
                .await
            })
        };
        let first = remove("alice", "bob");
        let second = if i % 2 == 0 {
            remove("bob", "alice")
        } else {
            demote()
        };
        let (a, b) = (first.await.unwrap(), second.await.unwrap());
        let owners = store
            .members(&slug)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.role == OrgRole::Owner)
            .count();
        assert!(owners >= 1, "{slug} left with no owner: {a:?} {b:?}");
    }
    drop(svc);
    drop(store);
    drop_database(&url, pool, &db).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_overlapping_attaches_one_wins() {
    use batlehub_core::entities::{OrgNamespace, Organisation};

    let url = require_db!();
    let (pool, db) = database_at_075(&url, "attachrace").await;
    run_076(&pool).await;
    let store = Arc::new(PgOrganisationStore::new(pool.clone()));
    for slug in ["outer", "inner"] {
        store
            .create_org(
                Organisation {
                    slug: slug.into(),
                    name: slug.into(),
                    description: String::new(),
                    default_visibility: None,
                    created_by: None,
                    created_at: chrono::Utc::now(),
                    migrated: false,
                },
                None,
            )
            .await
            .unwrap();
    }
    for i in 0..20 {
        let registry = format!("npm{i}");
        let attach = |slug: &'static str, prefix: &'static str| {
            let (store, registry) = (Arc::clone(&store), registry.clone());
            tokio::spawn(async move {
                store
                    .attach_namespace(OrgNamespace {
                        slug: slug.into(),
                        registry,
                        prefix: prefix.into(),
                        separator: '/',
                    })
                    .await
            })
        };
        let (a, b) = (attach("outer", "@acme"), attach("inner", "@acme/tools"));
        let results = [a.await.unwrap(), b.await.unwrap()];
        assert_eq!(
            results.iter().filter(|r| r.is_ok()).count(),
            1,
            "{registry}: {results:?}"
        );
        assert!(
            results.iter().any(|r| matches!(
                r,
                Err(batlehub_core::error::CoreError::Conflict(m)) if m.starts_with("overlaps:")
            )),
            "{registry}: {results:?}"
        );
        assert_eq!(store.all_namespaces(&registry).await.unwrap().len(), 1);
    }
    drop(store);
    drop_database(&url, pool, &db).await;
}
