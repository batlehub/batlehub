//! RFC 0054: a non-zero RPM epoch is its own path segment, the legacy
//! `<epoch>-<nevra>` objects are moved by a background migration, and their
//! old path is still served for one release.
//!
//! Legacy objects are seeded by hand from a fresh publish ([`to_legacy`]),
//! the layout the server wrote before RFC 0054.

use crate::common;
#[allow(unused_imports)]
use common::*;

use std::sync::Arc;

use actix_web::test::{call_service, read_body, TestRequest};

use batlehub_adapters::repo::rpm::RpmPackage;
use batlehub_config::schema::RegistryMode;
use batlehub_core::entities::{Immutable, RegistryKind, VersioningRules};
use batlehub_core::ports::{StorageBackend, StorageMeta};
use batlehub_web::handlers::proxy::repo::rpm_migration::{RpmEpochMigration, BATCH_MAX_OBJECTS};

const REG: &str = "yum";
const UPLOAD: &str = "/proxy/yum/rpm/upload";
const DS_BASE: &str = "389/ds-base-1.0-1.x86_64";
const DS_BASE_LEGACY: &str = "389-ds-base-1.0-1.x86_64";

fn rpm_built(name: &str, epoch: u32, summary: &str) -> Vec<u8> {
    let pkg = rpm::PackageBuilder::new(name, "1.0", "MIT", "x86_64", summary)
        .epoch(epoch)
        .build()
        .unwrap();
    let mut buf = Vec::new();
    pkg.write(&mut buf).unwrap();
    buf
}

type Storage = Arc<dyn StorageBackend>;

fn key(path: &str) -> String {
    format!("local:{REG}/{path}")
}

fn sidecar(path: &str) -> String {
    key(&format!("_index/rpm/{path}.json"))
}

fn blob(path: &str) -> String {
    key(&format!("packages/{path}.rpm"))
}

async fn read(storage: &Storage, k: &str) -> Option<Vec<u8>> {
    let a = storage.retrieve(k).await.unwrap()?;
    Some(
        batlehub_core::ports::collect_byte_stream(a.stream)
            .await
            .unwrap()
            .to_vec(),
    )
}

async fn put(storage: &Storage, k: &str, bytes: Vec<u8>) {
    storage
        .store(k, bytes.into(), StorageMeta::default())
        .await
        .unwrap();
}

async fn sidecar_of(storage: &Storage, path: &str) -> Option<RpmPackage> {
    read(storage, &sidecar(path))
        .await
        .map(|b| serde_json::from_slice(&b).unwrap())
}

/// Copy the pair stored at `path` to `legacy`, as the pre-RFC 0054 layout
/// held it; `keep` leaves the new pair in place too.
async fn copy_to_legacy(storage: &Storage, path: &str, legacy: &str, keep: bool) {
    let mut pkg = sidecar_of(storage, path).await.unwrap();
    pkg.location = format!("packages/{legacy}.rpm");
    put(
        storage,
        &blob(legacy),
        read(storage, &blob(path)).await.unwrap(),
    )
    .await;
    put(storage, &sidecar(legacy), serde_json::to_vec(&pkg).unwrap()).await;
    if !keep {
        storage.delete(&blob(path)).await.unwrap();
        storage.delete(&sidecar(path)).await.unwrap();
    }
}

async fn to_legacy(storage: &Storage, path: &str, legacy: &str) {
    copy_to_legacy(storage, path, legacy, false).await;
}

async fn app_and_storage(
    mode: RegistryMode,
) -> (
    impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse<actix_web::body::BoxBody>,
        Error = actix_web::Error,
    >,
    Storage,
) {
    let parts = local_registry_app_parts(REG, "rpm", mode, None);
    let storage = parts.local_svc.storage.clone();
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    (app, storage)
}

async fn publish<S: TestService>(app: &S, token: &str, body: Vec<u8>) -> (u16, String) {
    let resp = call_service(
        app,
        TestRequest::put()
            .uri(UPLOAD)
            .insert_header(("Authorization", bearer(token)))
            .set_payload(body)
            .to_request(),
    )
    .await;
    let status = resp.status().as_u16();
    (
        status,
        String::from_utf8_lossy(&read_body(resp).await).into_owned(),
    )
}

async fn get<S: TestService>(app: &S, path: &str) -> (u16, Vec<u8>) {
    let resp = call_service(
        app,
        TestRequest::get()
            .uri(&format!("/proxy/{REG}/rpm/{path}"))
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .to_request(),
    )
    .await;
    let status = resp.status().as_u16();
    (status, read_body(resp).await.to_vec())
}

async fn primary<S: TestService>(app: &S) -> String {
    let (status, gz) = get(app, "repodata/primary.xml.gz").await;
    assert_eq!(status, 200);
    let mut xml = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&gz[..]), &mut xml).unwrap();
    xml
}

fn locations(xml: &str) -> Vec<&str> {
    xml.match_indices("<location href=\"")
        .map(|(i, m)| {
            let rest = &xml[i + m.len()..];
            &rest[..rest.find('"').unwrap()]
        })
        .collect()
}

async fn migrate(storage: &Storage) -> usize {
    RpmEpochMigration::default()
        .migrate_batch(storage.as_ref(), REG, None)
        .await
        .unwrap()
        .moved
}

/// §2 motivation 1: the epoch-bearing `ds-base` and the real Fedora name
/// `389-ds-base` were one file; the second publish answered `409`.
#[actix_web::test]
async fn an_epoch_and_a_name_that_collided_both_publish() {
    let (app, _) = app_and_storage(RegistryMode::Local).await;
    let a = rpm_built("ds-base", 389, "a");
    let b = rpm_built("389-ds-base", 0, "b");
    assert_eq!(publish(&app, ADMIN_TOKEN, a.clone()).await.0, 201);
    assert_eq!(publish(&app, ADMIN_TOKEN, b.clone()).await.0, 201);
    let xml = primary(&app).await;
    let mut locs = locations(&xml);
    locs.sort_unstable();
    assert_eq!(
        locs,
        [
            format!("packages/{DS_BASE_LEGACY}.rpm"),
            format!("packages/{DS_BASE}.rpm")
        ]
    );
    assert_eq!(get(&app, &format!("packages/{DS_BASE}.rpm")).await.1, a);
    assert_eq!(
        get(&app, &format!("packages/{DS_BASE_LEGACY}.rpm")).await.1,
        b
    );
}

/// Rule 6: a retry of a NEVRA still at its legacy path is written there and
/// answered as today, never copied to the new path.
#[actix_web::test]
async fn a_retry_of_a_legacy_object_is_written_where_it_was() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    let a = rpm_built("ds-base", 389, "a");
    assert_eq!(publish(&app, ADMIN_TOKEN, a.clone()).await.0, 201);
    to_legacy(&storage, DS_BASE, DS_BASE_LEGACY).await;

    let (status, body) = publish(&app, ADMIN_TOKEN, a.clone()).await;
    assert_eq!(
        (status, body.as_str()),
        (201, "published ds-base-1.0-1.x86_64")
    );
    assert!(sidecar_of(&storage, DS_BASE).await.is_none());
    assert_eq!(read(&storage, &blob(DS_BASE_LEGACY)).await.unwrap(), a);
    assert_eq!(
        locations(&primary(&app).await),
        [format!("packages/{DS_BASE_LEGACY}.rpm")]
    );
}

/// Rule 6 and §15 q5: the publish policy reads the legacy key a retry writes
/// to, so `immutable` still refuses other bytes there.
#[actix_web::test]
async fn rule6_republish_with_other_bytes_on_immutable_registry_is_409() {
    let parts = local_registry_app_parts(REG, "rpm", RegistryMode::Local, None);
    with_policy_tiers(
        &parts,
        REG,
        versioning_tiers(
            REG,
            RegistryKind::Rpm,
            VersioningRules {
                enforce_semver: false,
                allow_prerelease: true,
                version_pattern: None,
                immutable: Immutable::Always,
                monotonic: false,
                dry_run: false,
            },
        ),
    )
    .await;
    let storage = parts.local_svc.storage.clone();
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let a = rpm_built("ds-base", 389, "a");
    assert_eq!(publish(&app, ADMIN_TOKEN, a.clone()).await.0, 201);
    to_legacy(&storage, DS_BASE, DS_BASE_LEGACY).await;

    let (status, _) = publish(&app, ADMIN_TOKEN, rpm_built("ds-base", 389, "other")).await;
    assert_eq!(status, 409);
    assert_eq!(read(&storage, &blob(DS_BASE_LEGACY)).await.unwrap(), a);
    assert!(read(&storage, &blob(DS_BASE)).await.is_none());
}

/// Rule 6 and §15 q5: replacing the legacy bytes still needs
/// `releases:overwrite`; the new-path key, absent, would have skipped it.
/// The same publisher both times, so no ownership gate answers in its place.
#[actix_web::test]
async fn rule6_republish_without_overwrite_grant_is_403() {
    use batlehub_core::entities::{
        Action, GrantMap, Node, RegistryGrants, Role, SubjectMatcher, Tier,
    };
    let parts = local_registry_app_parts(REG, "rpm", RegistryMode::Local, None);
    let grants = RegistryGrants {
        kind: RegistryKind::Rpm,
        registry: Node::new(
            Tier::Registry,
            REG,
            Some(GrantMap::new().grant(
                SubjectMatcher::Role(Role::User),
                [
                    Action::ReleasesRead,
                    Action::ReleasesList,
                    Action::ReleasesPublish,
                ],
            )),
        ),
        namespaces: Vec::new(),
    };
    parts
        .local_svc
        .hot
        .write()
        .await
        .grants
        .insert(REG.to_owned(), Arc::new(grants));
    let storage = parts.local_svc.storage.clone();
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let a = rpm_built("ds-base", 389, "a");
    assert_eq!(publish(&app, USER_TOKEN, a.clone()).await.0, 201);
    to_legacy(&storage, DS_BASE, DS_BASE_LEGACY).await;

    let (status, _) = publish(&app, USER_TOKEN, rpm_built("ds-base", 389, "other")).await;
    assert_eq!(status, 403);
    assert_eq!(read(&storage, &blob(DS_BASE_LEGACY)).await.unwrap(), a);
}

/// Rule 5 and §4.5: until the migration moves `(389, ds-base)`, publishing
/// `389-ds-base` is refused with a text that reads as a retry.
#[actix_web::test]
async fn the_rule5_409_names_the_pending_move() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("ds-base", 389, "a"))
            .await
            .0,
        201
    );
    to_legacy(&storage, DS_BASE, DS_BASE_LEGACY).await;

    let (status, body) = publish(&app, ADMIN_TOKEN, rpm_built("389-ds-base", 0, "b")).await;
    assert_eq!(status, 409);
    assert!(
        body.contains(
            "389-ds-base-1.0-1.x86_64 (epoch 0) would be stored as \
             '389-ds-base-1.0-1.x86_64.rpm', which still holds ds-base-1.0-1.x86_64 (epoch \
             389) at its old path; it moves within 15 minutes of the upgrade, retry then"
        ),
        "{body}"
    );

    assert_eq!(migrate(&storage).await, 1);
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("389-ds-base", 0, "b"))
            .await
            .0,
        201
    );
}

/// §6.1: while both sidecars of one package exist, `primary.xml` lists it
/// once, at its epoch-segment location.
#[actix_web::test]
async fn primary_lists_a_package_once_when_both_sidecars_exist() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("ds-base", 389, "a"))
            .await
            .0,
        201
    );
    copy_to_legacy(&storage, DS_BASE, DS_BASE_LEGACY, true).await;
    // Any publish regenerates the index.
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("hello", 0, "h"))
            .await
            .0,
        201
    );
    let xml = primary(&app).await;
    let locs = locations(&xml);
    assert_eq!(
        locs.iter()
            .filter(|l| l.contains("ds-base"))
            .collect::<Vec<_>>(),
        [&format!("packages/{DS_BASE}.rpm")]
    );
}

/// §6.3: a legacy object is moved, listed once at its new path, its legacy
/// keys and the marker are gone, and a second pass moves nothing.
#[actix_web::test]
async fn the_migration_moves_a_legacy_object_once() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    let a = rpm_built("ds-base", 389, "a");
    assert_eq!(publish(&app, ADMIN_TOKEN, a.clone()).await.0, 201);
    to_legacy(&storage, DS_BASE, DS_BASE_LEGACY).await;
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("hello", 0, "h"))
            .await
            .0,
        201
    );

    let migration = RpmEpochMigration::default();
    let first = migration
        .migrate_batch(storage.as_ref(), REG, None)
        .await
        .unwrap();
    assert_eq!((first.moved, first.more), (1, false));
    assert_eq!(read(&storage, &blob(DS_BASE)).await.unwrap(), a);
    assert_eq!(
        sidecar_of(&storage, DS_BASE).await.unwrap().location,
        format!("packages/{DS_BASE}.rpm")
    );
    assert!(read(&storage, &blob(DS_BASE_LEGACY)).await.is_none());
    assert!(read(&storage, &sidecar(DS_BASE_LEGACY)).await.is_none());
    assert!(read(&storage, &key("_migration/rpm-epoch")).await.is_none());
    let xml = primary(&app).await;
    let mut locs = locations(&xml);
    locs.sort_unstable();
    assert_eq!(
        locs,
        [
            format!("packages/{DS_BASE}.rpm").as_str(),
            "packages/hello-1.0-1.x86_64.rpm"
        ]
    );

    let second = migration
        .migrate_batch(storage.as_ref(), REG, None)
        .await
        .unwrap();
    assert_eq!(second.moved, 0);
}

/// §6.3: each state a crash can leave is resumed by one pass, ending with
/// one `primary.xml` entry and no marker.
#[actix_web::test]
async fn the_migration_resumes_every_crash_state() {
    for state in [
        "new blob only",
        "both pairs",
        "new pair, legacy sidecar",
        "marker only",
    ] {
        let (app, storage) = app_and_storage(RegistryMode::Local).await;
        let a = rpm_built("ds-base", 389, "a");
        assert_eq!(publish(&app, ADMIN_TOKEN, a.clone()).await.0, 201);
        match state {
            "new blob only" => {
                copy_to_legacy(&storage, DS_BASE, DS_BASE_LEGACY, true).await;
                storage.delete(&sidecar(DS_BASE)).await.unwrap();
            }
            "both pairs" => copy_to_legacy(&storage, DS_BASE, DS_BASE_LEGACY, true).await,
            "new pair, legacy sidecar" => {
                copy_to_legacy(&storage, DS_BASE, DS_BASE_LEGACY, true).await;
                storage.delete(&blob(DS_BASE_LEGACY)).await.unwrap();
            }
            _ => put(&storage, &key("_migration/rpm-epoch"), b"1".to_vec()).await,
        }
        migrate(&storage).await;
        assert!(
            read(&storage, &key("_migration/rpm-epoch")).await.is_none(),
            "{state}"
        );
        assert!(
            read(&storage, &sidecar(DS_BASE_LEGACY)).await.is_none(),
            "{state}"
        );
        assert_eq!(read(&storage, &blob(DS_BASE)).await.unwrap(), a, "{state}");
        assert_eq!(
            locations(&primary(&app).await),
            [format!("packages/{DS_BASE}.rpm")],
            "{state}"
        );
    }
}

#[actix_web::test]
async fn a_legacy_sidecar_without_blob_is_not_deleted() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("ds-base", 389, "a"))
            .await
            .0,
        201
    );
    to_legacy(&storage, DS_BASE, DS_BASE_LEGACY).await;
    storage.delete(&blob(DS_BASE_LEGACY)).await.unwrap();
    assert_eq!(migrate(&storage).await, 0);
    assert!(read(&storage, &sidecar(DS_BASE_LEGACY)).await.is_some());
    assert!(read(&storage, &sidecar(DS_BASE)).await.is_none());
}

/// §6.3 step 3: other bytes already at the new path are never overwritten,
/// and the legacy pair is left for the operator.
#[actix_web::test]
async fn migration_never_overwrites_the_new_path() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    let old = rpm_built("ds-base", 389, "old");
    assert_eq!(publish(&app, ADMIN_TOKEN, old.clone()).await.0, 201);
    to_legacy(&storage, DS_BASE, DS_BASE_LEGACY).await;
    let new = rpm_built("ds-base", 389, "new");
    put(&storage, &blob(DS_BASE), new.clone()).await;
    let mut moved = sidecar_of(&storage, DS_BASE_LEGACY).await.unwrap();
    moved.location = format!("packages/{DS_BASE}.rpm");
    moved.sha256 = "0".repeat(64);
    put(
        &storage,
        &sidecar(DS_BASE),
        serde_json::to_vec(&moved).unwrap(),
    )
    .await;

    assert_eq!(migrate(&storage).await, 0);
    assert_eq!(read(&storage, &blob(DS_BASE)).await.unwrap(), new);
    assert_eq!(read(&storage, &blob(DS_BASE_LEGACY)).await.unwrap(), old);
}

/// §5.1: a name with a `/` stored before v1.7.0 fails `check_coordinate`
/// and is never moved.
#[actix_web::test]
async fn a_legacy_sidecar_with_a_slash_is_not_moved() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("ds-base", 389, "a"))
            .await
            .0,
        201
    );
    to_legacy(&storage, DS_BASE, DS_BASE_LEGACY).await;
    let mut pkg = sidecar_of(&storage, DS_BASE_LEGACY).await.unwrap();
    pkg.name = "ds/base".into();
    put(
        &storage,
        &sidecar(DS_BASE_LEGACY),
        serde_json::to_vec(&pkg).unwrap(),
    )
    .await;

    assert_eq!(migrate(&storage).await, 0);
    assert!(read(&storage, &blob(DS_BASE_LEGACY)).await.is_some());
    assert!(storage
        .list_keys(&key("packages/389/"))
        .await
        .unwrap()
        .is_empty());
}

/// §6.3: a batch stops after its bound and the next one continues.
#[actix_web::test]
async fn a_batch_stops_at_its_bound() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    let total = BATCH_MAX_OBJECTS + 1;
    for epoch in 1..=total as u32 {
        assert_eq!(
            publish(&app, ADMIN_TOKEN, rpm_built("p", epoch, "s"))
                .await
                .0,
            201
        );
        to_legacy(
            &storage,
            &format!("{epoch}/p-1.0-1.x86_64"),
            &format!("{epoch}-p-1.0-1.x86_64"),
        )
        .await;
    }
    let migration = RpmEpochMigration::default();
    let first = migration
        .migrate_batch(storage.as_ref(), REG, None)
        .await
        .unwrap();
    assert_eq!((first.moved, first.more), (BATCH_MAX_OBJECTS, true));
    let second = migration
        .migrate_batch(storage.as_ref(), REG, None)
        .await
        .unwrap();
    assert_eq!((second.moved, second.more), (1, false));
    assert_eq!(locations(&primary(&app).await).len(), total);
}

/// §6.2: after the move, the legacy path serves the moved bytes; a legacy
/// path whose epoch segment holds nothing stays a `404`.
#[actix_web::test]
async fn a_legacy_path_serves_only_its_own_epoch() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    let a = rpm_built("ds-base", 389, "a");
    assert_eq!(publish(&app, ADMIN_TOKEN, a.clone()).await.0, 201);
    assert_eq!(
        get(&app, &format!("packages/{DS_BASE_LEGACY}.rpm")).await,
        (200, a)
    );
    assert_eq!(
        get(&app, "packages/12-ds-base-1.0-1.x86_64.rpm").await.0,
        404
    );
    // The epoch-0 owner of the legacy path wins it once published.
    let b = rpm_built("389-ds-base", 0, "b");
    assert_eq!(publish(&app, ADMIN_TOKEN, b.clone()).await.0, 201);
    assert_eq!(
        get(&app, &format!("packages/{DS_BASE_LEGACY}.rpm")).await,
        (200, b)
    );
    drop(storage);
}

/// §6.2 and §7.1 row 2: in a hybrid registry the legacy path is answered
/// locally, before the fall-through to the upstream.
#[actix_web::test]
async fn hybrid_legacy_read_never_goes_upstream() {
    let (app, _) = app_and_storage(RegistryMode::Hybrid).await;
    let a = rpm_built("ds-base", 389, "a");
    assert_eq!(publish(&app, ADMIN_TOKEN, a.clone()).await.0, 201);
    assert_eq!(
        get(&app, &format!("packages/{DS_BASE_LEGACY}.rpm")).await,
        (200, a)
    );
}

/// §6.2: only `packages/<epoch>-<rest>.rpm` is rewritten; nothing else reads
/// a sidecar.
#[actix_web::test]
async fn legacy_read_ignores_paths_outside_its_shape() {
    let (app, _) = app_and_storage(RegistryMode::Local).await;
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("ds-base", 389, "a"))
            .await
            .0,
        201
    );
    for path in [
        "packages/0389-ds-base-1.0-1.x86_64.rpm",
        "packages/389-ds-base-1.0-1.x86_64.json",
        "x/389-ds-base-1.0-1.x86_64.rpm",
        "_index/rpm/389-ds-base-1.0-1.x86_64.json",
    ] {
        assert_eq!(get(&app, path).await.0, 404, "{path}");
    }
}
