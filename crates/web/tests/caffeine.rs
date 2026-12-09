//! Caffeine pack registries (RFC 0055 §4.2–§4.4): publish, the three reads,
//! policy and search, driven through the router against the in-memory stores.

use crate::common;
#[allow(unused_imports)]
use common::*;

use std::sync::Arc;
use std::time::Duration;

use actix_web::test::{call_service, read_body, read_body_json, TestRequest};
use batlehub_adapters::in_memory::{InMemoryScanQueue, InMemoryVerdictRepository};
use batlehub_config::schema::RegistryMode;
use batlehub_core::{
    entities::{Identity, Role, SecurityMode, SecurityPolicy, Visibility},
    ports::{ScanQueue, TeamNamespacePort, VerdictRepository},
    rules::VerdictGateRule,
    services::{CaffeineGitPolicy, LocalRegistryService, RegistryPolicy, VerdictService},
};
use serde_json::Value;
use sha2::{Digest, Sha256};

const REG: &str = "packs";

fn url(path: &str) -> String {
    format!("/proxy/{REG}/caffeine/{path}")
}

fn file(name: &str, version: &str) -> String {
    url(&format!("{name}/{version}/{name}-{version}.tar.zst"))
}

fn put(uri: &str, body: Vec<u8>, token: Option<&str>) -> actix_http::Request {
    let mut req = TestRequest::put().uri(uri);
    if let Some(token) = token {
        req = req.insert_header(("Authorization", bearer(token)));
    }
    req.set_payload(body).to_request()
}

fn admin() -> Identity {
    Identity {
        user_id: Some("admin".into()),
        role: Role::Admin,
        auth_provider: Some("static-token".into()),
        groups: vec![],
    }
}

/// A local caffeine registry, and its service for the lifecycle calls the
/// HTTP surface of this step does not carry (yank with a reason, unlist,
/// delete).
pub async fn make_local_caffeine_app(
    mode: RegistryMode,
) -> (impl TestService, Arc<LocalRegistryService>) {
    let parts = local_registry_app_parts(REG, "caffeine", mode, None);
    let svc = Arc::clone(&parts.local_svc);
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    (app, svc)
}

async fn publish<S: TestService>(app: &S, name: &str, version: &str, extra: &str) -> (u16, Value) {
    let resp = call_service(
        app,
        put(
            &file(name, version),
            caffeine_pack(name, version, extra),
            Some(ADMIN_TOKEN),
        ),
    )
    .await;
    let status = resp.status().as_u16();
    let body = read_body(resp).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn status_of<S: TestService>(app: &S, uri: &str) -> (u16, Value) {
    let resp = call_service(app, admin_get(uri)).await;
    let status = resp.status().as_u16();
    let body = read_body(resp).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[actix_web::test]
async fn a_published_pack_is_listed_described_and_served_back_byte_exact() {
    let (app, _) = make_local_caffeine_app(RegistryMode::Local).await;
    let pack = caffeine_pack("notify", "2.1.0", "keywords: [chat]\n");
    let resp = call_service(
        &app,
        put(&file("notify", "2.1.0"), pack.clone(), Some(ADMIN_TOKEN)),
    )
    .await;
    assert_eq!(resp.status(), 201);
    let meta: Value = read_body_json(resp).await;
    assert_eq!(meta["name"], "notify");
    assert_eq!(meta["version"], "2.1.0");
    assert_eq!(meta["sha256"], hex::encode(Sha256::digest(&pack)));
    assert_eq!(meta["size"], pack.len());
    assert_eq!(meta["description"], "the notify pack");
    assert_eq!(meta["keywords"], serde_json::json!(["chat"]));
    assert_eq!(meta["requires"], serde_json::json!({}));
    assert_eq!(meta["provenance"], serde_json::json!({"kind": "publish"}));
    assert_eq!(meta["publisher"], "admin");
    for field in ["yank_reason", "quarantine"] {
        assert!(
            meta.as_object().unwrap().contains_key(field),
            "{field} is always present"
        );
        assert!(meta[field].is_null());
    }

    let (status, list) = status_of(&app, &url("-/packs/notify")).await;
    assert_eq!(status, 200);
    assert_eq!(list["name"], "notify");
    assert_eq!(list["latest"], "2.1.0");
    assert_eq!(list["versions"][0]["version"], "2.1.0");
    assert_eq!(list["versions"][0]["yanked"], false);

    let (status, one) = status_of(&app, &url("-/packs/notify/2.1.0")).await;
    assert_eq!(status, 200);
    assert_eq!(one, meta);

    assert_eq!(get_bytes(&app, &file("notify", "2.1.0")).await, pack);
    let (status, _) = status_of(&app, &url("-/packs/absent")).await;
    assert_eq!(status, 404);
}

#[actix_web::test]
async fn a_dependency_must_be_held_here() {
    let (app, _) = make_local_caffeine_app(RegistryMode::Local).await;
    assert_eq!(publish(&app, "fmt", "0.4.0", "").await.0, 201);
    let (status, meta) = publish(
        &app,
        "notify",
        "2.1.0",
        "requires:\n  fmt: { hub: fmt, version: 0.4.0 }\n",
    )
    .await;
    assert_eq!(status, 201, "{meta}");
    assert_eq!(
        meta["requires"],
        serde_json::json!({"fmt": {"hub": "fmt", "version": "0.4.0"}})
    );

    let (status, err) = publish(
        &app,
        "site",
        "1.0.0",
        "requires:\n  fmt: { hub: fmt, version: 0.5.0 }\n  gone: { hub: gone, version: 1.0.0 }\n",
    )
    .await;
    assert_eq!(status, 400);
    let text = err["error"].as_str().unwrap();
    assert!(
        text.contains("site 1.0.0 requires packs this registry does not hold or you cannot see:"),
        "{text}"
    );
    assert!(
        text.contains("fmt (hub: fmt @ 0.5.0)") && text.contains("gone (hub: gone @ 1.0.0)"),
        "{text}"
    );

    let (status, err) = publish(
        &app,
        "site",
        "1.0.0",
        "requires:\n  tools: { git: https://github.com/acme/tools, ref: v0.3.0 }\n",
    )
    .await;
    assert_eq!(status, 400);
    assert!(err["error"]
        .as_str()
        .unwrap()
        .contains("tools (git: https://github.com/acme/tools @ v0.3.0) — a hub version can only require hub packs"));
    let (status, _) = status_of(&app, &url("-/packs/site")).await;
    assert_eq!(status, 404, "a refused publish stores nothing");
}

/// Every §4.4 archive row once, end to end, as the status the client sees.
#[actix_web::test]
async fn every_validation_refusal_is_answered_and_stores_nothing() {
    let (app, _) = make_local_caffeine_app(RegistryMode::Local).await;
    let pipeline = ("pipelines/a.yaml", "steps: []\n".to_owned());
    let yaml = |s: &str| ("pack.yaml", s.to_owned());
    let symlink = {
        let mut tar = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_cksum();
        tar.append_link(&mut h, "evil", "/etc/passwd").unwrap();
        let body = b"name: p\nversion: 1.0.0\n";
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, "pack.yaml", &body[..]).unwrap();
        zstd::stream::encode_all(&tar.into_inner().unwrap()[..], 1).unwrap()
    };
    let many: Vec<String> = (0..5_001).map(|i| format!("pipelines/{i}.yaml")).collect();
    let cases: Vec<(&str, Vec<u8>, u16)> = vec![
        ("not zstd", b"plain text".to_vec(), 400),
        ("a symlink", symlink, 400),
        (
            "no pack.yaml",
            caffeine_pack_of(std::slice::from_ref(&pipeline)),
            400,
        ),
        (
            "pack.yaml does not parse",
            caffeine_pack_of(&[
                yaml("name: p\nversion: 1.0.0\nunknown: 1\n"),
                pipeline.clone(),
            ]),
            400,
        ),
        (
            "name differs",
            caffeine_pack_of(&[yaml("name: q\nversion: 1.0.0\n"), pipeline.clone()]),
            400,
        ),
        (
            "version differs",
            caffeine_pack_of(&[yaml("name: p\nversion: 1.0.1\n"), pipeline.clone()]),
            400,
        ),
        (
            "no pipelines",
            caffeine_pack_of(&[yaml("name: p\nversion: 1.0.0\n")]),
            400,
        ),
        (
            "too many entries",
            caffeine_pack_of(
                &many
                    .iter()
                    .map(|p| (p.as_str(), String::new()))
                    .collect::<Vec<_>>(),
            ),
            413,
        ),
        (
            "a bomb",
            caffeine_pack_of(&[
                yaml("name: p\nversion: 1.0.0\n"),
                pipeline.clone(),
                ("big", "0".repeat(65 * 1024 * 1024)),
            ]),
            413,
        ),
        ("a body above 16 MiB", vec![0u8; 16 * 1024 * 1024 + 1], 413),
    ];
    for (what, body, expected) in cases {
        let resp = call_service(&app, put(&file("p", "1.0.0"), body, Some(ADMIN_TOKEN))).await;
        assert_eq!(resp.status().as_u16(), expected, "{what}");
        let err: Value = read_body_json(resp).await;
        assert!(err["error"].is_string(), "{what}: {err}");
    }
    let resp = call_service(
        &app,
        put(
            &file("p", "1.0.0"),
            caffeine_pack_of(&[yaml("name: p\nversion: 1.0.1\n"), pipeline]),
            Some(ADMIN_TOKEN),
        ),
    )
    .await;
    let err: Value = read_body_json(resp).await;
    assert_eq!(
        err["error"], "pack.yaml version 1.0.1 does not match the coordinate 1.0.0",
        "the kind's body carries the refusal, not the reason phrase"
    );
    assert_eq!(status_of(&app, &url("-/packs/p")).await.0, 404);
}

#[actix_web::test]
async fn caffeine_publish_traversal_version_returns_400() {
    let (app, _) = make_local_caffeine_app(RegistryMode::Local).await;
    for uri in [
        url("p/..%2F..%2Fetc%2Fx/p-..%2F..%2Fetc%2Fx.tar.zst"),
        url("p/1.0/p-1.0.tar.zst"),
        url("..%2Fevil/1.0.0/..%2Fevil-1.0.0.tar.zst"),
        // `-` is the prefix of every `-/…` route, never a pack.
        url("-/1.0.0/--1.0.0.tar.zst"),
        // The file name is exactly the coordinate's.
        url("p/1.0.0/q-1.0.0.tar.zst"),
        url("p/1.0.0/p-1.0.0.tgz"),
    ] {
        let resp = call_service(
            &app,
            put(&uri, caffeine_pack("p", "1.0.0", ""), Some(ADMIN_TOKEN)),
        )
        .await;
        assert_eq!(resp.status(), 400, "{uri}");
        assert_eq!(status_of(&app, &uri).await.0, 400, "GET {uri}");
    }
}

#[actix_web::test]
async fn an_anonymous_publish_is_refused_before_the_archive_is_read() {
    let (app, _) = make_local_caffeine_app(RegistryMode::Local).await;
    let resp = call_service(
        &app,
        put(&file("p", "1.0.0"), b"not even zstd".to_vec(), None),
    )
    .await;
    assert!(
        matches!(resp.status().as_u16(), 401 | 403),
        "{}",
        resp.status()
    );
}

#[actix_web::test]
async fn a_republish_of_the_same_bytes_is_200_and_of_others_409() {
    let (app, _) = make_local_caffeine_app(RegistryMode::Local).await;
    let pack = caffeine_pack("p", "1.0.0", "");
    let first = call_service(
        &app,
        put(&file("p", "1.0.0"), pack.clone(), Some(ADMIN_TOKEN)),
    )
    .await;
    assert_eq!(first.status(), 201);
    let first: Value = read_body_json(first).await;
    let again = call_service(&app, put(&file("p", "1.0.0"), pack, Some(ADMIN_TOKEN))).await;
    assert_eq!(again.status(), 200);
    let again: Value = read_body_json(again).await;
    assert_eq!(again, first, "the stored metadata");
    let (status, err) = publish(&app, "p", "1.0.0", "keywords: [other, bytes]\n").await;
    assert_eq!(status, 409, "{err}");
}

#[actix_web::test]
async fn yanked_unlisted_blocked_and_deleted_versions() {
    let (app, svc) = make_local_caffeine_app(RegistryMode::Local).await;
    for v in ["1.0.0", "1.1.0", "1.2.0", "1.3.0"] {
        assert_eq!(publish(&app, "p", v, "").await.0, 201, "{v}");
    }
    svc.yank(
        REG,
        "p",
        "1.3.0",
        &admin(),
        Some("posts to the wrong channel"),
    )
    .await
    .unwrap();
    svc.unlist(REG, "p", "1.2.0", &admin()).await.unwrap();
    block_version(&app, REG, "p", "1.1.0").await;

    let (_, list) = status_of(&app, &url("-/packs/p")).await;
    assert_eq!(list["latest"], "1.0.0", "never a yanked version: {list}");
    let listed: Vec<&str> = list["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["version"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        ["1.3.0", "1.0.0"],
        "unlisted and blocked are absent"
    );
    assert_eq!(list["versions"][0]["yanked"], true);

    let (status, yanked) = status_of(&app, &url("-/packs/p/1.3.0")).await;
    assert_eq!(status, 200);
    assert_eq!(yanked["yanked"], true);
    assert_eq!(yanked["yank_reason"], "posts to the wrong channel");
    assert_eq!(
        status_of(&app, &file("p", "1.3.0")).await.0,
        200,
        "a lock that pins it installs"
    );
    assert_eq!(
        status_of(&app, &url("-/packs/p/1.2.0")).await.0,
        200,
        "unlisted: readable by coordinate"
    );
    assert_eq!(status_of(&app, &file("p", "1.2.0")).await.0, 200);
    assert_eq!(
        status_of(&app, &url("-/packs/p/1.1.0")).await.0,
        403,
        "blocked: refused by coordinate"
    );
    assert_eq!(status_of(&app, &file("p", "1.1.0")).await.0, 403);

    assert!(svc
        .delete_version(REG, "p", "1.0.0", &admin())
        .await
        .unwrap());
    assert_eq!(status_of(&app, &url("-/packs/p/1.0.0")).await.0, 404);
    assert_eq!(status_of(&app, &file("p", "1.0.0")).await.0, 404);
    let (_, list) = status_of(&app, &url("-/packs/p")).await;
    assert_eq!(list["latest"], Value::Null, "only the yanked one is left");
    assert_eq!(
        publish(&app, "p", "1.0.0", "").await.0,
        409,
        "the coordinate is burned"
    );
}

/// RFC 0018 on a caffeine registry: a fresh publish is `SCAN_PENDING`, hidden
/// from the list, described with its hold, and its archive is the `503` +
/// `Retry-After` caffeine retries (§15 r19).
#[actix_web::test]
async fn a_held_version_is_unlisted_described_and_retried() {
    let parts = local_registry_app_parts(REG, "caffeine", RegistryMode::Local, None);
    {
        let queue = InMemoryScanQueue::new();
        let verdicts = InMemoryVerdictRepository::new();
        let service = Arc::new(VerdictService::new(
            Arc::clone(&verdicts) as Arc<dyn VerdictRepository>,
            Arc::clone(&queue) as Arc<dyn ScanQueue>,
        ));
        let mut policy = SecurityPolicy::defaults_for(REG);
        policy.mode = SecurityMode::Block;
        // No age hold: the one code is SCAN_PENDING, the hold caffeine retries.
        policy.min_age = Duration::ZERO;
        let mut hot = parts.proxy_svc.hot.write().await;
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: None,
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![Box::new(VerdictGateRule::new(
                    service,
                    policy.clone(),
                    None,
                ))],
            }),
        );
        hot.security.insert(REG.to_owned(), policy);
        hot.verdicts = Some(verdicts as Arc<dyn VerdictRepository>);
        hot.scan_queue = Some(queue as Arc<dyn ScanQueue>);
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let (status, meta) = publish(&app, "p", "1.0.0", "").await;
    assert_eq!(status, 201);
    assert!(meta["quarantine"]["reason"].is_string(), "{meta}");

    let (_, list) = status_of(&app, &url("-/packs/p")).await;
    assert_eq!(list["latest"], Value::Null, "{list}");
    assert_eq!(list["versions"], serde_json::json!([]));
    assert_eq!(
        status_of(&app, &url("-/search?q=p")).await,
        (200, serde_json::json!([])),
        "a held version is never in search"
    );
    let (status, one) = status_of(&app, &url("-/packs/p/1.0.0")).await;
    assert_eq!(status, 200);
    assert!(
        one["quarantine"]["reason"]
            .as_str()
            .unwrap()
            .contains("SCAN_PENDING"),
        "{one}"
    );

    let resp = call_service(&app, admin_get(&file("p", "1.0.0"))).await;
    assert_eq!(resp.status(), 503);
    assert!(resp.headers().get("Retry-After").is_some());
    let body: Value = read_body_json(resp).await;
    assert_eq!(body["code"], "denied", "the kind's native body: {body}");
    // A refusal that is not a hold keeps its own answer.
    assert_eq!(status_of(&app, &file("p", "9.9.9")).await.0, 404);
}

fn anon_get(uri: &str) -> actix_http::Request {
    TestRequest::get().uri(uri).to_request()
}

async fn names<S: TestService>(app: &S, query: &str) -> Vec<String> {
    let (status, body) = status_of(app, &url(&format!("-/search?{query}"))).await;
    assert_eq!(status, 200, "{query}: {body}");
    body.as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_owned())
        .collect()
}

#[actix_web::test]
async fn the_policy_is_the_registry_config_read_per_request() {
    let parts = local_registry_app_parts(REG, "caffeine", RegistryMode::Local, None);
    let hot = parts.proxy_svc.hot.clone();
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let policy = url("-/policy");

    let resp = call_service(&app, anon_get(&policy)).await;
    assert_eq!(resp.status(), 200);
    let body: Value = read_body_json(resp).await;
    assert_eq!(
        body,
        serde_json::json!({"direct_git": "allow", "allowed_git_hosts": []}),
        "no [registries.caffeine]: allow, any host"
    );

    hot.write().await.caffeine_policy.insert(
        REG.to_owned(),
        CaffeineGitPolicy {
            deny_direct_git: true,
            allowed_git_hosts: vec![],
        },
    );
    assert_eq!(
        status_of(&app, &policy).await,
        (
            200,
            serde_json::json!({"direct_git": "deny", "allowed_git_hosts": []})
        ),
        "a reload applies to the next request"
    );

    hot.write().await.caffeine_policy.insert(
        REG.to_owned(),
        CaffeineGitPolicy {
            deny_direct_git: false,
            allowed_git_hosts: vec!["github.com".into(), "git.acme.internal".into()],
        },
    );
    // T13: built only from config — publishing packs, even one whose
    // requires name a git host, changes nothing in it.
    assert_eq!(publish(&app, "fmt", "0.4.0", "").await.0, 201);
    assert_eq!(
        status_of(&app, &policy).await,
        (
            200,
            serde_json::json!({"direct_git": "allow", "allowed_git_hosts": ["github.com", "git.acme.internal"]})
        )
    );
}

#[actix_web::test]
async fn policy_and_search_need_the_listing_right() {
    let parts = local_registry_app_parts(REG, "caffeine", RegistryMode::Local, None);
    parts.proxy_svc.hot.write().await.grants.insert(
        REG.to_owned(),
        Arc::new(fixture_grants(
            REG,
            "caffeine",
            &RegistryMode::Local,
            &rbac_policy_deny_anonymous_perms(),
        )),
    );
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    assert_eq!(publish(&app, "notify", "1.0.0", "").await.0, 201);
    for path in ["-/policy", "-/search?q=notify"] {
        let resp = call_service(&app, anon_get(&url(path))).await;
        assert!(
            matches!(resp.status().as_u16(), 401 | 403),
            "{path}: {}",
            resp.status()
        );
        assert_eq!(status_of(&app, &url(path)).await.0, 200, "{path} as admin");
    }
}

#[actix_web::test]
async fn search_matches_every_word_in_name_description_or_keywords() {
    let (app, _) = make_local_caffeine_app(RegistryMode::Local).await;
    for (name, extra) in [
        ("notify", "keywords: [Chat, alerts]\n"),
        ("a-notify", ""),
        ("site-care", ""),
        ("fmt", "keywords: [format]\n"),
    ] {
        assert_eq!(publish(&app, name, "1.0.0", extra).await.0, 201, "{name}");
    }
    assert_eq!(
        names(&app, "q=notify").await,
        ["notify", "a-notify"],
        "the exact name first, then by name"
    );
    assert_eq!(
        names(&app, "q=CHAT").await,
        ["notify"],
        "a keyword, any case"
    );
    assert_eq!(
        names(&app, "q=care+PACK").await,
        ["site-care"],
        "words are AND'ed across name and description"
    );
    assert_eq!(names(&app, "q=chat+format").await, Vec::<String>::new());
    assert_eq!(names(&app, "q=pack&limit=2").await, ["a-notify", "fmt"]);
    assert_eq!(names(&app, "q=zzz").await, Vec::<String>::new());
    assert_eq!(names(&app, "q=").await, Vec::<String>::new(), "no word");

    let (_, rows) = status_of(&app, &url("-/search?q=fmt")).await;
    assert_eq!(
        rows,
        serde_json::json!([{"name": "fmt", "description": "the fmt pack", "latest": "1.0.0", "publisher": "admin"}])
    );

    let eleven = ["a"; 11].join("+");
    let long = "a".repeat(65);
    for query in [
        format!("q={eleven}"),
        format!("q={long}"),
        "q=a&limit=0".to_owned(),
        "q=a&limit=51".to_owned(),
    ] {
        let (status, err) = status_of(&app, &url(&format!("-/search?{query}"))).await;
        assert_eq!(status, 400, "{query}");
        assert!(err["error"].is_string(), "{query}: {err}");
    }
    assert_eq!(names(&app, &format!("q={}", "a".repeat(64))).await.len(), 0);
}

#[actix_web::test]
async fn search_never_shows_a_yanked_unlisted_blocked_or_hidden_pack() {
    let ns_store = batlehub_adapters::in_memory::InMemoryTeamNamespaceStore::new();
    let mut parts = local_registry_app_parts(REG, "caffeine", RegistryMode::Local, None);
    let cur = Arc::clone(&parts.local_svc);
    parts.local_svc = Arc::new(LocalRegistryService {
        backend: cur.backend.clone(),
        storage: cur.storage.clone(),
        hot: cur.hot.clone(),
        quota: cur.quota.clone(),
        ownership: cur.ownership.clone(),
        team_namespace: Some(ns_store.clone() as Arc<dyn TeamNamespacePort>),
        sbom: cur.sbom.clone(),
        explore_cache: cur.explore_cache.clone(),
        package_repo: cur.package_repo.clone(),
        readme: cur.readme.clone(),
    });
    let svc = Arc::clone(&parts.local_svc);
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    for (name, version) in [
        ("pk-shown", "1.0.0"),
        ("pk-shown", "2.0.0"),
        ("pk-yanked", "1.0.0"),
        ("pk-unlisted", "1.0.0"),
        ("pk-blocked", "1.0.0"),
        ("pk-hidden", "1.0.0"),
    ] {
        assert_eq!(publish(&app, name, version, "").await.0, 201, "{name}");
    }
    svc.yank(REG, "pk-shown", "2.0.0", &admin(), None)
        .await
        .unwrap();
    svc.yank(REG, "pk-yanked", "1.0.0", &admin(), None)
        .await
        .unwrap();
    svc.unlist(REG, "pk-unlisted", "1.0.0", &admin())
        .await
        .unwrap();
    block_version(&app, REG, "pk-blocked", "1.0.0").await;
    ns_store
        .set_visibility(REG, "pk-hidden", Visibility::Internal)
        .await
        .unwrap();

    let resp = call_service(&app, anon_get(&url("-/search?q=pk"))).await;
    assert_eq!(resp.status(), 200);
    let rows: Value = read_body_json(resp).await;
    assert_eq!(
        rows,
        serde_json::json!([{"name": "pk-shown", "description": "the pk-shown pack", "latest": "1.0.0", "publisher": "admin"}]),
        "T8: a pack the caller cannot see is absent, not redacted"
    );
    assert_eq!(
        names(&app, "q=pk").await,
        ["pk-hidden", "pk-shown"],
        "the control: a caller who may see it finds it"
    );
}

// ── Import (RFC 0055 §4.3 "Import", phase 3) ────────────────────────────────
//
// A fake forge registry `gh` serving real GitHub-shaped source tarballs, so
// the archiver that repacks them is the shipped one; it counts every call,
// so "nothing was sent" is asserted, not assumed.

mod import {
    use super::*;

    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use async_trait::async_trait;
    use batlehub_core::{
        entities::{
            Action, GrantMap, Node, PackageId, PackageMetadata, RefKind, RegistryGrants,
            RegistryKind, SubjectMatcher, Tier,
        },
        error::CoreError,
        ports::{
            DocumentKind, FetchedArtifact, ForgeCommit, ForgeRegistry, RegistryClient,
            ResolvedTarget, VersionDocument,
        },
        services::caffeine::{CaffeineImportConfig, CaffeineImportSlots},
    };

    const C1: &str = "1111111111111111111111111111111111111111";
    const C2: &str = "2222222222222222222222222222222222222222";
    const ROUTE: &str = "/api/v1/admin/registries/packs/caffeine/import";

    pub(super) struct Forge {
        tags: Mutex<HashMap<String, String>>,
        tarballs: HashMap<String, Vec<u8>>,
        calls: AtomicUsize,
    }

    impl Forge {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ForgeRegistry for Forge {
        async fn resolve_ref(&self, _: &str, git_ref: &str) -> Result<ResolvedTarget, CoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let sha = self.tags.lock().unwrap().get(git_ref).cloned();
            match sha {
                Some(sha) => Ok(ResolvedTarget {
                    kind: RefKind::Tag,
                    sha,
                    object_date: None,
                    publisher: None,
                }),
                None => Err(CoreError::NotFound(format!("no ref {git_ref}"))),
            }
        }
        async fn commit(&self, _: &str, sha: &str) -> Result<ForgeCommit, CoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ForgeCommit {
                sha: sha.to_owned(),
                committed_at: None,
                committer: None,
            })
        }
        async fn has_branch(&self, _: &str, _: &str) -> Result<bool, CoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }
        fn repo_web_url(&self, owner_repo: &str) -> Option<String> {
            Some(format!("https://github.com/{owner_repo}"))
        }
    }

    #[async_trait]
    impl RegistryClient for Forge {
        fn registry_type(&self) -> &str {
            "github"
        }
        fn forge(&self) -> Option<&dyn ForgeRegistry> {
            Some(self)
        }
        async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
            Ok(PackageMetadata::minimal(pkg.clone(), Value::Null))
        }
        async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                pkg.artifact.as_deref(),
                Some(format!("tarball/{}", pkg.version).as_str()),
                "the tarball of the resolved commit, never of the ref"
            );
            let body = self.tarballs.get(&pkg.version).cloned().unwrap_or_default();
            Ok(FetchedArtifact {
                stream: Box::pin(futures::stream::iter([Ok(bytes::Bytes::from(body))])),
                cache_control: None,
            })
        }
        async fn fetch_version_document(
            &self,
            _: &str,
            _: DocumentKind,
        ) -> Result<VersionDocument, CoreError> {
            Err(CoreError::NotSupported("no documents".into()))
        }
    }

    /// A GitHub source tarball: one `acme-notify-<sha7>/` top folder.
    fn source_tarball(commit: &str, files: &[(&str, String)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, body) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o664);
            header.set_mtime(1_700_000_000);
            header.set_cksum();
            let path = format!("acme-notify-{}/{path}", &commit[..7]);
            tar.append_data(&mut header, path, body.as_bytes()).unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    fn pack_files(name: &str, description: &str, extra: &str) -> Vec<(&'static str, String)> {
        vec![
            ("README.md", "# the repository\n".to_owned()),
            (
                "packs/notify/pack.yaml",
                format!("name: {name}\nversion: 2.1.0\ndescription: {description}\n{extra}"),
            ),
            ("packs/notify/pipelines/main.yaml", "steps: []\n".to_owned()),
            ("src/unrelated.rs", "fn main() {}\n".to_owned()),
        ]
    }

    fn forge(tarballs: HashMap<String, Vec<u8>>) -> Arc<Forge> {
        Arc::new(Forge {
            tags: Mutex::new(HashMap::from([("v2.1.0".to_owned(), C1.to_owned())])),
            tarballs,
            calls: AtomicUsize::new(0),
        })
    }

    fn anyone(kind: RegistryKind, registry: &str, verbs: &[Action]) -> Arc<RegistryGrants> {
        Arc::new(RegistryGrants {
            kind,
            registry: Node::new(
                Tier::Registry,
                format!("registry:{registry}"),
                Some(GrantMap::new().grant(SubjectMatcher::Anyone, verbs.to_vec())),
            ),
            namespaces: Vec::new(),
        })
    }

    /// The caffeine app with `gh` declared and imports from `acme/*` on.
    pub(super) async fn app_importing(
        forge: Arc<Forge>,
        configured: bool,
    ) -> (impl TestService, Arc<LocalRegistryService>) {
        let (app, svc) = make_local_caffeine_app(RegistryMode::Local).await;
        let mut hot = svc.hot.write().await;
        hot.registries
            .insert("gh".into(), forge as Arc<dyn RegistryClient>);
        if configured {
            hot.caffeine_imports.insert(
                REG.into(),
                CaffeineImportConfig {
                    import_from: vec!["gh".into()],
                    import_repos: vec!["acme/*".into()],
                },
            );
        }
        drop(hot);
        (app, svc)
    }

    fn body(repo: &str, git_ref: &str, name: &str) -> Value {
        serde_json::json!({
            "from": "gh", "repo": repo, "ref": git_ref, "subdir": "packs/notify", "name": name,
        })
    }

    pub(super) async fn import<S: TestService>(app: &S, token: &str, body: &Value) -> (u16, Value) {
        let resp = call_service(
            app,
            TestRequest::post()
                .uri(ROUTE)
                .insert_header(("Authorization", bearer(token)))
                .set_json(body)
                .to_request(),
        )
        .await;
        let status = resp.status().as_u16();
        let body = read_body(resp).await;
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    fn standard() -> Arc<Forge> {
        forge(HashMap::from([(
            C1.to_owned(),
            source_tarball(C1, &pack_files("notify", "the notify pack", "")),
        )]))
    }

    #[actix_web::test]
    async fn a_registry_that_imports_nothing_answers_404_and_sends_nothing() {
        let gh = standard();
        let (app, _) = app_importing(Arc::clone(&gh), false).await;
        let (status, err) =
            import(&app, ADMIN_TOKEN, &body("acme/notify", "v2.1.0", "notify")).await;
        assert_eq!(status, 404, "{err}");
        assert_eq!(gh.calls(), 0);
    }

    #[actix_web::test]
    async fn an_import_repacks_the_subdir_with_provenance_and_a_repeat_is_200_same_sha() {
        let gh = standard();
        let (app, _) = app_importing(Arc::clone(&gh), true).await;
        let (status, first) =
            import(&app, USER_TOKEN, &body("acme/notify", "v2.1.0", "notify")).await;
        assert_eq!(status, 201, "{first}");
        assert_eq!(first["created"], true);
        assert_eq!(first["held"], Value::Null);
        let pack = &first["pack"];
        assert_eq!(pack["version"], "2.1.0");
        assert_eq!(
            pack["provenance"],
            serde_json::json!({
                "kind": "import", "from": "gh", "url": "https://github.com/acme/notify",
                "ref": "v2.1.0", "commit": C1, "subdir": "packs/notify",
            })
        );
        assert_eq!(pack["publisher"], first["pack"]["publisher"]);

        // What is served is the subdir alone, repacked: it validates as a
        // pack and carries no file from outside `packs/notify`.
        let archive = get_bytes(&app, &file("notify", "2.1.0")).await;
        assert_eq!(hex::encode(Sha256::digest(&archive)), pack["sha256"]);
        let tar = zstd::stream::decode_all(&archive[..]).unwrap();
        let mut paths: Vec<String> = tar::Archive::new(&tar[..])
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect();
        paths.sort();
        assert!(paths.iter().any(|p| p == "pack.yaml"), "{paths:?}");
        assert!(
            !paths
                .iter()
                .any(|p| p.contains("unrelated") || p.contains("acme-notify")),
            "{paths:?}"
        );

        // The same commit again: the same bytes, nothing written (determinism).
        let (status, again) =
            import(&app, USER_TOKEN, &body("acme/notify", "v2.1.0", "notify")).await;
        assert_eq!(status, 200, "{again}");
        assert_eq!(again["created"], false);
        assert_eq!(again["pack"]["sha256"], pack["sha256"]);
    }

    #[actix_web::test]
    async fn a_moved_tag_is_409_and_the_stored_version_is_left_alone() {
        let gh = forge(HashMap::from([
            (
                C1.to_owned(),
                source_tarball(C1, &pack_files("notify", "first", "")),
            ),
            (
                C2.to_owned(),
                source_tarball(C2, &pack_files("notify", "moved", "")),
            ),
        ]));
        let (app, _) = app_importing(Arc::clone(&gh), true).await;
        let (status, first) =
            import(&app, USER_TOKEN, &body("acme/notify", "v2.1.0", "notify")).await;
        assert_eq!(status, 201, "{first}");
        gh.tags.lock().unwrap().insert("v2.1.0".into(), C2.into());
        let (status, err) =
            import(&app, USER_TOKEN, &body("acme/notify", "v2.1.0", "notify")).await;
        assert_eq!(status, 409, "{err}");
        assert_eq!(
            err["message"],
            "notify 2.1.0 is already held with another sha256; versions are immutable: release a \
             new version"
        );
        let (_, stored) = status_of(&app, &url("-/packs/notify/2.1.0")).await;
        assert_eq!(stored["sha256"], first["pack"]["sha256"]);
        assert_eq!(stored["provenance"]["commit"], C1);
    }

    #[actix_web::test]
    async fn a_wrong_name_and_a_missing_dependency_are_400_with_the_mock_messages() {
        let gh = forge(HashMap::from([
            (
                C1.to_owned(),
                source_tarball(C1, &pack_files("notifier", "x", "")),
            ),
            (
                C2.to_owned(),
                source_tarball(
                    C2,
                    &pack_files(
                        "notify",
                        "x",
                        "requires:\n  fmt: { hub: fmt, version: 0.4.0 }\n",
                    ),
                ),
            ),
        ]));
        gh.tags.lock().unwrap().insert("v2".into(), C2.into());
        let (app, svc) = app_importing(Arc::clone(&gh), true).await;
        let (status, err) =
            import(&app, USER_TOKEN, &body("acme/notify", "v2.1.0", "notify")).await;
        assert_eq!(status, 400, "{err}");
        assert_eq!(
            err["message"],
            "pack.yaml in packs/notify is named 'notifier', not 'notify'"
        );

        let (status, err) = import(&app, USER_TOKEN, &body("acme/notify", "v2", "notify")).await;
        assert_eq!(status, 400, "{err}");
        assert_eq!(
            err["message"],
            "notify 2.1.0 requires packs this registry does not hold or you cannot see:\n  fmt (hub: fmt @ 0.4.0)"
        );
        assert!(svc
            .get_version_meta(REG, "notify", "2.1.0")
            .await
            .unwrap()
            .is_none());
    }

    /// T5, T6, T9: a caller who may not publish the name, or may not read the
    /// repo through `gh`, is refused before the forge hears of it — so a
    /// private repo's broken `pack.yaml` is never described to them.
    #[actix_web::test]
    async fn rights_come_before_any_forge_request_and_leak_nothing() {
        let gh = forge(HashMap::from([(
            C1.to_owned(),
            source_tarball(C1, &pack_files("secret-name", "x", "")),
        )]));
        let (app, svc) = app_importing(Arc::clone(&gh), true).await;

        // No source:read in `gh`.
        svc.hot.write().await.grants.insert(
            "gh".into(),
            anyone(RegistryKind::Github, "gh", &[Action::ReleasesRead]),
        );
        let (status, err) =
            import(&app, USER_TOKEN, &body("acme/notify", "v2.1.0", "notify")).await;
        assert_eq!(status, 403, "{err}");
        assert_eq!(
            err["error"],
            "source:read on acme/notify in gh is required; nothing was fetched from gh"
        );
        assert!(!err.to_string().contains("secret-name"));

        // No releases:publish here.
        svc.hot.write().await.grants.insert(
            REG.into(),
            anyone(
                RegistryKind::Caffeine,
                REG,
                &[Action::ReleasesList, Action::ReleasesRead],
            ),
        );
        let (status, err) =
            import(&app, USER_TOKEN, &body("acme/notify", "v2.1.0", "notify")).await;
        assert_eq!(status, 403, "{err}");
        assert_eq!(
            err["error"],
            "releases:publish on notify is required; nothing was fetched from gh"
        );

        // Outside import_repos.
        let (status, err) = import(&app, ADMIN_TOKEN, &body("evil/thing", "v1", "notify")).await;
        assert_eq!(status, 404, "{err}");
        assert_eq!(gh.calls(), 0, "the forge heard of none of them");

        // The control: with both rights, the forge is asked and the error is
        // about the pack.
        svc.hot.write().await.grants.remove("gh");
        svc.hot.write().await.grants.insert(
            REG.into(),
            anyone(RegistryKind::Caffeine, REG, &[Action::ReleasesPublish]),
        );
        let (status, err) =
            import(&app, USER_TOKEN, &body("acme/notify", "v2.1.0", "notify")).await;
        assert_eq!(status, 400, "{err}");
        assert!(err.to_string().contains("secret-name"), "{err}");
        assert!(gh.calls() > 0);
    }

    /// The route alone, with no slot free: `429` and `Retry-After`, the forge
    /// untouched.
    #[actix_web::test]
    async fn a_full_replica_answers_429_with_retry_after() {
        let gh = standard();
        let (_, svc) = app_importing(Arc::clone(&gh), true).await;
        let app = actix_web::test::init_service(
            actix_web::App::new()
                .app_data(actix_web::web::Data::new(Arc::clone(&svc)))
                .app_data(actix_web::web::Data::new(
                    None::<Arc<batlehub_web::services::NotificationService>>,
                ))
                .app_data(actix_web::web::Data::new(CaffeineImportSlots(Arc::new(
                    tokio::sync::Semaphore::new(0),
                ))))
                .service(
                    batlehub_web::handlers::back_office::ops::caffeine_import::caffeine_import,
                ),
        )
        .await;
        let req = TestRequest::post()
            .uri(ROUTE)
            .set_json(body("acme/notify", "v2.1.0", "notify"))
            .to_request();
        actix_web::HttpMessage::extensions_mut(&req).insert(admin());
        let resp = call_service(&app, req).await;
        assert_eq!(resp.status(), 429);
        assert_eq!(resp.headers().get("retry-after").unwrap(), "30");
        assert_eq!(gh.calls(), 0);
    }
}

/// RFC 0055 §15 r18: the yank route takes a reason, and the metadata shows it.
#[actix_web::test]
async fn bulk_yank_stores_its_reason_and_the_metadata_shows_it() {
    let (app, _) = make_local_caffeine_app(RegistryMode::Local).await;
    assert_eq!(publish(&app, "notify", "2.1.0", "").await.0, 201);
    let yank = |reason: String| {
        TestRequest::post()
            .uri(&format!("/api/v1/admin/registries/{REG}/bulk-yank"))
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .set_json(serde_json::json!({
                "packages": [{"name": "notify", "version": "2.1.0"}],
                "reason": reason,
            }))
            .to_request()
    };
    let resp = call_service(&app, yank("x".repeat(501))).await;
    assert_eq!(resp.status(), 400, "a reason is bounded");
    let resp = call_service(&app, yank("posts to the wrong channel\u{1b}[2J".into())).await;
    assert_eq!(resp.status(), 400, "and printable");
    let (_, meta) = status_of(&app, &url("-/packs/notify/2.1.0")).await;
    assert_eq!(meta["yanked"], false, "a refused reason yanks nothing");

    let resp = call_service(&app, yank("posts to the wrong channel, use 2.1.1".into())).await;
    assert_eq!(resp.status(), 200);
    let (_, meta) = status_of(&app, &url("-/packs/notify/2.1.0")).await;
    assert_eq!(meta["yanked"], true);
    assert_eq!(meta["yank_reason"], "posts to the wrong channel, use 2.1.1");
}
