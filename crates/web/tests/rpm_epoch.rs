//! RFC 0054 storage path, legacy read and migration; legacy objects are seeded by [`to_legacy`].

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
            _ => {
                assert!(read(&storage, &key("repodata/primary.xml.gz"))
                    .await
                    .is_some());
                put(&storage, &key("repodata/primary.xml.gz"), b"stale".to_vec()).await;
                put(&storage, &key("_migration/rpm-epoch"), b"1".to_vec()).await;
            }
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

#[actix_web::test]
async fn a_legacy_sidecar_naming_another_package_is_not_moved() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("ds-base", 389, "a"))
            .await
            .0,
        201
    );
    to_legacy(&storage, DS_BASE, DS_BASE_LEGACY).await;
    let mut pkg = sidecar_of(&storage, DS_BASE_LEGACY).await.unwrap();
    pkg.name = "ds".into();
    pkg.version = "base-1.0".into();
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
    let b = rpm_built("389-ds-base", 0, "b");
    assert_eq!(publish(&app, ADMIN_TOKEN, b.clone()).await.0, 201);
    assert_eq!(
        get(&app, &format!("packages/{DS_BASE_LEGACY}.rpm")).await,
        (200, b)
    );
    drop(storage);
}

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
        "packages/1-a/b.rpm",
        "packages/0-ds-base-1.0-1.x86_64.rpm",
    ] {
        assert_eq!(get(&app, path).await.0, 404, "{path}");
    }
}

enum Hook {
    MigrateOnExists {
        key: String,
        skip: usize,
    },
    RewriteAfterStore {
        trigger: String,
        key: String,
        bytes: Vec<u8>,
    },
    FailRetrieve {
        key: String,
    },
}

struct Hooked {
    inner: Storage,
    hook: std::sync::Mutex<Option<Hook>>,
}

impl Hooked {
    fn wrap(inner: Storage, hook: Hook) -> Storage {
        Arc::new(Self {
            inner,
            hook: std::sync::Mutex::new(Some(hook)),
        })
    }

    fn take_if(&self, pick: impl Fn(&mut Hook) -> bool) -> Option<Hook> {
        let mut slot = self.hook.lock().unwrap();
        if slot.as_mut().is_some_and(pick) {
            slot.take()
        } else {
            None
        }
    }
}

type R<T> = Result<T, batlehub_core::error::CoreError>;

#[async_trait::async_trait]
impl StorageBackend for Hooked {
    async fn store(&self, key: &str, data: bytes::Bytes, meta: StorageMeta) -> R<()> {
        self.inner.store(key, data, meta).await?;
        if let Some(Hook::RewriteAfterStore { key, bytes, .. }) =
            self.take_if(|h| matches!(h, Hook::RewriteAfterStore { trigger, .. } if trigger == key))
        {
            self.inner
                .store(&key, bytes.into(), StorageMeta::default())
                .await?;
        }
        Ok(())
    }
    async fn retrieve(&self, key: &str) -> R<Option<batlehub_core::ports::StoredArtifact>> {
        if self
            .take_if(|h| matches!(h, Hook::FailRetrieve { key: k } if k == key))
            .is_some()
        {
            return Err(batlehub_core::error::CoreError::Storage("injected".into()));
        }
        self.inner.retrieve(key).await
    }
    async fn exists(&self, key: &str) -> R<bool> {
        let fire = self.take_if(|h| match h {
            Hook::MigrateOnExists { key: k, skip } if k == key => {
                if *skip == 0 {
                    return true;
                }
                *skip -= 1;
                false
            }
            _ => false,
        });
        if fire.is_some() {
            RpmEpochMigration::default()
                .migrate_batch(self.inner.as_ref(), REG, None)
                .await?;
        }
        self.inner.exists(key).await
    }
    async fn delete(&self, key: &str) -> R<bool> {
        self.inner.delete(key).await
    }
    async fn delete_by_prefix(&self, prefix: &str) -> R<usize> {
        self.inner.delete_by_prefix(prefix).await
    }
    async fn stat_by_prefix(&self, prefix: &str) -> R<(u64, u64)> {
        self.inner.stat_by_prefix(prefix).await
    }
    async fn list_keys(&self, prefix: &str) -> R<Vec<String>> {
        self.inner.list_keys(prefix).await
    }
}

async fn legacy_ds_base<S: TestService>(app: &S, storage: &Storage, summary: &str) -> Vec<u8> {
    let a = rpm_built("ds-base", 389, summary);
    assert_eq!(publish(app, ADMIN_TOKEN, a.clone()).await.0, 201);
    to_legacy(storage, DS_BASE, DS_BASE_LEGACY).await;
    a
}

#[actix_web::test]
async fn a_rule6_retry_overtaken_by_the_migration_is_409_and_writes_nothing() {
    let mut parts = local_registry_app_parts(REG, "rpm", RegistryMode::Local, None);
    let inner = parts.local_svc.storage.clone();
    let hooked = Hooked::wrap(
        inner.clone(),
        Hook::MigrateOnExists {
            key: sidecar(DS_BASE),
            skip: 1,
        },
    );
    Arc::get_mut(&mut parts.local_svc).unwrap().storage = hooked;
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let a = rpm_built("ds-base", 389, "a");
    let seed = local_registry_app_parts(REG, "rpm", RegistryMode::Local, None);
    let seed_storage = seed.local_svc.storage.clone();
    let seed_app =
        build_local_registry_app(seed, batlehub_web::CargoIndexMap::default(), None).await;
    assert_eq!(publish(&seed_app, ADMIN_TOKEN, a.clone()).await.0, 201);
    for k in [blob(DS_BASE), sidecar(DS_BASE)] {
        put(&inner, &k, read(&seed_storage, &k).await.unwrap()).await;
    }
    to_legacy(&inner, DS_BASE, DS_BASE_LEGACY).await;

    let (status, body) = publish(&app, ADMIN_TOKEN, rpm_built("ds-base", 389, "other")).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("changed while this publish ran"), "{body}");
    assert_eq!(read(&inner, &blob(DS_BASE)).await.unwrap(), a);
    assert!(read(&inner, &blob(DS_BASE_LEGACY)).await.is_none());
    assert!(read(&inner, &sidecar(DS_BASE_LEGACY)).await.is_none());
}

#[actix_web::test]
async fn the_migration_never_records_a_checksum_the_copy_lacks() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    let a = legacy_ds_base(&app, &storage, "a").await;
    put(
        &storage,
        &blob(DS_BASE_LEGACY),
        rpm_built("ds-base", 389, "b"),
    )
    .await;
    assert_eq!(migrate(&storage).await, 0);
    assert!(read(&storage, &sidecar(DS_BASE)).await.is_none());
    assert!(read(&storage, &sidecar(DS_BASE_LEGACY)).await.is_some());
    assert_ne!(read(&storage, &blob(DS_BASE_LEGACY)).await.unwrap(), a);
    let (status, body) = publish(&app, ADMIN_TOKEN, rpm_built("389-ds-base", 0, "c")).await;
    assert_eq!(status, 409);
    assert!(body.contains("the migration cannot move it"), "{body}");
    storage.delete(&blob(DS_BASE)).await.unwrap();
    assert_eq!(migrate(&storage).await, 0);
    assert!(read(&storage, &blob(DS_BASE)).await.is_none());
}

#[actix_web::test]
async fn migration_never_deletes_a_publish_that_took_the_legacy_path() {
    let (app, inner) = app_and_storage(RegistryMode::Local).await;
    legacy_ds_base(&app, &inner, "a").await;
    let mut republished = sidecar_of(&inner, DS_BASE_LEGACY).await.unwrap();
    republished.sha256 = "f".repeat(64);
    let storage = Hooked::wrap(
        inner.clone(),
        Hook::RewriteAfterStore {
            trigger: key("_migration/rpm-epoch"),
            key: sidecar(DS_BASE_LEGACY),
            bytes: serde_json::to_vec(&republished).unwrap(),
        },
    );
    assert_eq!(migrate(&storage).await, 0);
    assert!(read(&inner, &blob(DS_BASE_LEGACY)).await.is_some());
    assert_eq!(
        sidecar_of(&inner, DS_BASE_LEGACY).await.unwrap().sha256,
        "f".repeat(64)
    );
    assert!(read(&inner, &sidecar(DS_BASE)).await.is_none());
    assert!(read(&inner, &blob(DS_BASE)).await.is_none());
}

#[actix_web::test]
async fn an_interrupted_step7_still_promises_a_retry() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    legacy_ds_base(&app, &storage, "a").await;
    copy_to_legacy(&storage, DS_BASE_LEGACY, DS_BASE, true).await;
    storage.delete(&blob(DS_BASE_LEGACY)).await.unwrap();

    let (status, body) = publish(&app, ADMIN_TOKEN, rpm_built("389-ds-base", 0, "b")).await;
    assert_eq!(status, 409);
    assert!(body.contains("retry then"), "{body}");
    assert_eq!(migrate(&storage).await, 1);
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("389-ds-base", 0, "b"))
            .await
            .0,
        201
    );
}

#[actix_web::test]
async fn one_failing_object_does_not_stop_the_others() {
    let (app, inner) = app_and_storage(RegistryMode::Local).await;
    for epoch in [1u32, 2] {
        assert_eq!(
            publish(&app, ADMIN_TOKEN, rpm_built("p", epoch, "s"))
                .await
                .0,
            201
        );
        to_legacy(
            &inner,
            &format!("{epoch}/p-1.0-1.x86_64"),
            &format!("{epoch}-p-1.0-1.x86_64"),
        )
        .await;
    }
    let storage = Hooked::wrap(
        inner.clone(),
        Hook::FailRetrieve {
            key: blob("1-p-1.0-1.x86_64"),
        },
    );
    let out = RpmEpochMigration::default()
        .migrate_batch(storage.as_ref(), REG, None)
        .await
        .unwrap();
    assert_eq!((out.moved, out.more), (1, false));
    assert!(read(&inner, &sidecar("2/p-1.0-1.x86_64")).await.is_some());
    assert!(read(&inner, &sidecar("1-p-1.0-1.x86_64")).await.is_some());
    assert_eq!(migrate(&inner).await, 1);
}

#[actix_web::test]
async fn the_rule5_409_on_an_immutable_registry_still_names_the_pending_move() {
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
    legacy_ds_base(&app, &storage, "a").await;
    let (status, body) = publish(&app, ADMIN_TOKEN, rpm_built("389-ds-base", 0, "b")).await;
    assert_eq!(status, 409);
    assert!(body.contains("retry then"), "{body}");
}

#[actix_web::test]
async fn the_rule5_409_promises_no_retry_for_an_object_set_aside() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    legacy_ds_base(&app, &storage, "a").await;
    let mut other = sidecar_of(&storage, DS_BASE_LEGACY).await.unwrap();
    other.location = format!("packages/{DS_BASE}.rpm");
    other.sha256 = "0".repeat(64);
    put(
        &storage,
        &sidecar(DS_BASE),
        serde_json::to_vec(&other).unwrap(),
    )
    .await;
    put(&storage, &blob(DS_BASE), rpm_built("ds-base", 389, "b")).await;

    let (status, body) = publish(&app, ADMIN_TOKEN, rpm_built("389-ds-base", 0, "c")).await;
    assert_eq!(status, 409);
    assert!(body.contains("the migration cannot move it"), "{body}");
    assert!(!body.contains("retry"), "{body}");
}

#[actix_web::test]
async fn an_epoch_path_held_by_a_pre_slash_name_is_refused() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    let orig = rpm_built("x", 5, "orig");
    assert_eq!(publish(&app, ADMIN_TOKEN, orig.clone()).await.0, 201);
    let path = "5/x-1.0-1.x86_64";
    let mut held = sidecar_of(&storage, path).await.unwrap();
    held.name = "5/x".into();
    held.epoch = 0;
    put(&storage, &sidecar(path), serde_json::to_vec(&held).unwrap()).await;

    let (status, body) = publish(&app, ADMIN_TOKEN, rpm_built("x", 5, "new")).await;
    assert_eq!(status, 409);
    assert!(
        body.contains("already holds 5/x-1.0-1.x86_64 (epoch 0)"),
        "{body}"
    );
    assert_eq!(read(&storage, &blob(path)).await.unwrap(), orig);
}

#[actix_web::test]
async fn a_nested_pre_slash_sidecar_is_not_moved() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    legacy_ds_base(&app, &storage, "a").await;
    let mut pkg = sidecar_of(&storage, DS_BASE_LEGACY).await.unwrap();
    pkg.name = "ds/base".into();
    let nested = "389-ds/base-1.0-1.x86_64";
    put(
        &storage,
        &sidecar(nested),
        serde_json::to_vec(&pkg).unwrap(),
    )
    .await;
    let bytes = read(&storage, &blob(DS_BASE_LEGACY)).await.unwrap();
    put(&storage, &blob(nested), bytes).await;
    migrate(&storage).await;
    assert!(read(&storage, &sidecar(nested)).await.is_some());
    assert!(read(&storage, &blob(nested)).await.is_some());
}

async fn remove<S: TestService>(app: &S, token: &str, id: &str) -> (u16, String) {
    let resp = call_service(
        app,
        TestRequest::delete()
            .uri(&format!(
                "/api/v1/admin/registries/{REG}/rpm/set-aside/{id}"
            ))
            .insert_header(("Authorization", bearer(token)))
            .to_request(),
    )
    .await;
    let status = resp.status().as_u16();
    (
        status,
        String::from_utf8_lossy(&read_body(resp).await).into_owned(),
    )
}

#[actix_web::test]
async fn a_set_aside_pair_is_removed_and_frees_its_name() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    legacy_ds_base(&app, &storage, "a").await;
    put(
        &storage,
        &blob(DS_BASE_LEGACY),
        rpm_built("ds-base", 389, "b"),
    )
    .await;
    assert_eq!(migrate(&storage).await, 0);

    assert_eq!(remove(&app, USER_TOKEN, DS_BASE_LEGACY).await.0, 403);
    let (status, body) = remove(&app, ADMIN_TOKEN, DS_BASE_LEGACY).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("the migration cannot move it"), "{body}");
    assert!(read(&storage, &blob(DS_BASE_LEGACY)).await.is_none());
    assert!(read(&storage, &sidecar(DS_BASE_LEGACY)).await.is_none());
    assert!(read(
        &storage,
        &key(&format!("_migration/rpm-epoch-corrupt/{DS_BASE_LEGACY}"))
    )
    .await
    .is_none());
    assert!(!primary(&app).await.contains(DS_BASE_LEGACY));
    let (status, body) = publish(&app, ADMIN_TOKEN, rpm_built("389-ds-base", 0, "c")).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(remove(&app, ADMIN_TOKEN, DS_BASE_LEGACY).await.0, 409);
}

#[actix_web::test]
async fn a_served_or_pending_pair_is_not_removed() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("x", 7, "a")).await.0,
        201
    );
    let (status, body) = remove(&app, ADMIN_TOKEN, "7/x-1.0-1.x86_64").await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("serves"), "{body}");
    legacy_ds_base(&app, &storage, "a").await;
    let (status, body) = remove(&app, ADMIN_TOKEN, DS_BASE_LEGACY).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("still moves"), "{body}");
    assert!(read(&storage, &blob(DS_BASE_LEGACY)).await.is_some());
    let absent = "nope-1.0-1.x86_64";
    assert_eq!(remove(&app, ADMIN_TOKEN, absent).await.0, 404);
    assert_eq!(remove(&app, ADMIN_TOKEN, "../x").await.0, 400);
}

#[actix_web::test]
async fn an_unreadable_or_mismatched_record_is_removed() {
    let (app, storage) = app_and_storage(RegistryMode::Local).await;
    put(&storage, &sidecar("5-junk"), b"not json".to_vec()).await;
    let (status, body) = remove(&app, ADMIN_TOKEN, "5-junk").await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("unreadable"), "{body}");
    assert!(read(&storage, &sidecar("5-junk")).await.is_none());

    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("x", 5, "orig"))
            .await
            .0,
        201
    );
    let path = "5/x-1.0-1.x86_64";
    let mut held = sidecar_of(&storage, path).await.unwrap();
    held.name = "5/x".into();
    held.epoch = 0;
    put(&storage, &sidecar(path), serde_json::to_vec(&held).unwrap()).await;
    let (status, body) = remove(&app, ADMIN_TOKEN, path).await;
    assert_eq!(status, 200, "{body}");
    assert!(read(&storage, &blob(path)).await.is_none());
    assert_eq!(
        publish(&app, ADMIN_TOKEN, rpm_built("x", 5, "new")).await.0,
        201
    );
}
