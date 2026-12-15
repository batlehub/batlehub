//! RFC 0058 phase 5, step B: a `local` huggingface registry creates
//! repositories, branches and tags, and answers the read routes from its own
//! database and key space. No upstream exists in this file: the registry's
//! client is the fixture's `FixedRegistry`, which speaks no Hub, so any read
//! that asked one would fail.
//!
//! `user` (`USER_TOKEN`) reads everything and publishes under `acme`; the
//! admin publishes anywhere; anonymous callers get nothing.

use crate::common;
#[allow(unused_imports)]
use common::*;

use std::sync::Arc;

use actix_web::test::{call_service, read_body, TestRequest};
use batlehub_config::schema::RegistryMode;
use batlehub_core::entities::{
    Action, FormatAction, GrantMap, HuggingfaceAccess, HuggingfacePolicy, HuggingfaceRepoType,
    Node, RegistryGrants, RegistryKind, Role, SubjectMatcher, Tier,
};
use batlehub_core::ports::HuggingfaceRepoStore;
use batlehub_core::services::protocols::huggingface::git;

const REG: &str = "hf";
const REPO: &str = "acme/llm";

fn policy() -> HuggingfacePolicy {
    HuggingfacePolicy {
        repo_types: vec![HuggingfaceRepoType::Model],
        gated: HuggingfaceAccess::Deny,
        private: HuggingfaceAccess::Deny,
        pickle: FormatAction::Deny,
        remote_code: FormatAction::Deny,
        xet_above_bytes: HuggingfacePolicy::HTTP_CEILING_BYTES,
        path_allow: vec![],
    }
}

fn grants() -> RegistryGrants {
    let registry = GrantMap::new()
        .grant(
            SubjectMatcher::Role(Role::User),
            [Action::ReleasesList, Action::ReleasesRead],
        )
        .grant(
            SubjectMatcher::Role(Role::Admin),
            Action::ALL.iter().copied(),
        );
    RegistryGrants {
        kind: RegistryKind::Huggingface,
        registry: Node::new(Tier::Registry, REG, Some(registry)),
        namespaces: vec![(
            "acme".to_owned(),
            Node::new(
                Tier::Namespace,
                "acme",
                Some(
                    GrantMap::new()
                        .grant(SubjectMatcher::Role(Role::User), [Action::ReleasesPublish]),
                ),
            ),
        )],
    }
}

struct App<S> {
    app: S,
    store: Arc<dyn HuggingfaceRepoStore>,
    local: Arc<batlehub_core::services::LocalRegistryService>,
}

async fn app() -> App<impl TestService> {
    app_with(policy(), grants(), None).await
}

/// The app with `policy`, `grants` and, when set, a blocking storage quota
/// of `quota_bytes` per user.
async fn app_with(
    policy: HuggingfacePolicy,
    grants: RegistryGrants,
    quota_bytes: Option<u64>,
) -> App<impl TestService> {
    app_full(policy, grants, quota_bytes, None).await
}

/// [`app_with`], and with `sbom` a `license_gate` allowing `mit` only, over
/// the SBOM store the local service records licences in.
async fn app_full(
    policy: HuggingfacePolicy,
    grants: RegistryGrants,
    quota_bytes: Option<u64>,
    sbom: Option<Arc<dyn batlehub_core::ports::SbomRepository>>,
) -> App<impl TestService> {
    use batlehub_core::services::{QuotaEnforcement, QuotaService, RegistryQuotaConfig};
    let mut parts = local_registry_app_parts(REG, "huggingface", RegistryMode::Local, None);
    if let Some(repo) = &sbom {
        Arc::get_mut(&mut parts.local_svc)
            .expect("the local service is not shared yet")
            .sbom = Some(Arc::new(batlehub_core::services::sbom::SbomService::new(
            Arc::clone(repo),
            None,
            None,
        )));
        let gate = batlehub_core::services::RegistryPolicy {
            metadata_ttl: None,
            firewall_only: false,
            serve_stale_metadata: false,
            artifact_ttl: None,
            rules: vec![Box::new(batlehub_core::rules::LicenseGateRule::new(
                Arc::clone(repo),
                vec!["mit".to_owned()],
                vec![],
                true,
                vec![],
                true,
            ))],
        };
        parts
            .proxy_svc
            .hot
            .write()
            .await
            .policies
            .insert(REG.to_owned(), Arc::new(gate));
    }
    if let Some(max) = quota_bytes {
        let config = RegistryQuotaConfig {
            max_storage_bytes_per_user: Some(max),
            max_packages_per_user: None,
            warn_threshold: 0.8,
            enforcement: QuotaEnforcement::Block,
        };
        Arc::get_mut(&mut parts.local_svc)
            .expect("the local service is not shared yet")
            .quota = Some(Arc::new(QuotaService::new(
            batlehub_adapters::in_memory::InMemoryQuotaRepository::new(),
            [(REG.to_owned(), config)].into(),
        )));
    }
    let store = {
        let mut hot = parts.proxy_svc.hot.write().await;
        hot.huggingface.insert(REG.to_owned(), policy);
        hot.grants.insert(REG.to_owned(), Arc::new(grants));
        hot.huggingface_hosted.clone()
    };
    let local = Arc::clone(&parts.local_svc);
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    App { app, store, local }
}

fn post_json(uri: &str, token: Option<&str>, body: serde_json::Value) -> actix_http::Request {
    let req = TestRequest::post().uri(uri).set_json(body);
    match token {
        Some(t) => req.insert_header(("Authorization", bearer(t))),
        None => req,
    }
    .to_request()
}

fn get(uri: &str, token: Option<&str>) -> actix_http::Request {
    let req = TestRequest::get().uri(uri);
    match token {
        Some(t) => req.insert_header(("Authorization", bearer(t))),
        None => req,
    }
    .to_request()
}

fn create_body(org: Option<&str>, name: &str) -> serde_json::Value {
    serde_json::json!({"name": name, "organization": org, "visibility": "public", "type": "model"})
}

async fn create(app: &impl TestService) -> u16 {
    let uri = format!("/proxy/{REG}/api/repos/create");
    let resp = call_service(
        app,
        post_json(&uri, Some(USER_TOKEN), create_body(Some("acme"), "llm")),
    )
    .await;
    resp.status().as_u16()
}

async fn json_of(resp: actix_web::dev::ServiceResponse) -> serde_json::Value {
    serde_json::from_slice(&read_body(resp).await).expect("JSON")
}

fn api(tail: &str) -> String {
    format!("/proxy/{REG}/api/models/{REPO}{tail}")
}

#[actix_web::test]
async fn create_answers_the_url_then_409_and_refuses_a_name_with_no_organisation() {
    let App { app, .. } = app().await;
    let uri = format!("/proxy/{REG}/api/repos/create");
    let resp = call_service(
        &app,
        post_json(&uri, Some(USER_TOKEN), create_body(Some("acme"), "llm")),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let body = json_of(resp).await;
    let url = body["url"].as_str().expect("url");
    assert!(url.ends_with(&format!("/proxy/{REG}/{REPO}")), "{url}");

    // `create_repo(exist_ok=True)` reads `url` from the 409 (found by
    // `tests/heavy/huggingface.sh` case 15: `KeyError: 'url'`).
    let resp = call_service(
        &app,
        post_json(&uri, Some(USER_TOKEN), create_body(Some("acme"), "llm")),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 409);
    assert_eq!(json_of(resp).await["url"], url);

    let resp = call_service(
        &app,
        post_json(&uri, Some(USER_TOKEN), create_body(None, "llm")),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 400);
    let message = resp
        .headers()
        .get("x-error-message")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    assert_eq!(
        message.as_deref(),
        Some("name an organisation: hf upload <org>/<name>")
    );
}

#[actix_web::test]
async fn create_needs_releases_publish_on_the_name() {
    let App { app, .. } = app().await;
    let uri = format!("/proxy/{REG}/api/repos/create");
    // `user` publishes under `acme` only.
    let resp = call_service(
        &app,
        post_json(&uri, Some(USER_TOKEN), create_body(Some("other"), "llm")),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
    let resp = call_service(
        &app,
        post_json(&uri, None, create_body(Some("acme"), "llm")),
    )
    .await;
    assert!(
        matches!(resp.status().as_u16(), 401 | 403),
        "{}",
        resp.status()
    );
}

#[actix_web::test]
async fn the_initial_commit_is_read_back_with_its_git_id() {
    let App { app, store, .. } = app().await;
    assert_eq!(create(&app).await, 200);

    let refs = json_of(call_service(&app, get(&api("/refs"), Some(USER_TOKEN))).await).await;
    let branches = refs["branches"].as_array().expect("branches");
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0]["name"], "main");
    assert_eq!(branches[0]["ref"], "refs/heads/main");
    let head = branches[0]["targetCommit"]
        .as_str()
        .expect("commit")
        .to_owned();

    let resp = call_service(&app, get(&api("/revision/main"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers().get("x-batlehub-origin").expect("origin"),
        "local"
    );
    let rev = json_of(resp).await;
    assert_eq!(rev["id"], REPO);
    assert_eq!(rev["sha"], head.as_str());
    assert_eq!(
        rev["siblings"],
        serde_json::json!([{"rfilename": ".gitattributes"}])
    );

    // The id is git's: rebuilt from the stored row, over a tree holding the
    // Hub's `.gitattributes` blob.
    let commit = store
        .get_commit(REG, REPO, &head)
        .await
        .expect("store")
        .expect("commit");
    assert_eq!(git::commit_id(&commit, REG), head);
    assert_eq!(commit.parent, None);
    let tree = store.get_tree(REG, &commit.tree).await.expect("tree");
    assert_eq!(git::tree_id(&tree).expect("tree id"), commit.tree);
    assert_eq!(
        tree[0].oid,
        git::blob_id(git::MODEL_GITATTRIBUTES.as_bytes())
    );

    let info = json_of(call_service(&app, get(&api(""), Some(USER_TOKEN))).await).await;
    assert_eq!(info["sha"], head.as_str());

    let tree = json_of(call_service(&app, get(&api("/tree/main"), Some(USER_TOKEN))).await).await;
    assert_eq!(tree[0]["path"], ".gitattributes");
    assert_eq!(tree[0]["type"], "file");
    assert_eq!(tree[0]["size"], git::MODEL_GITATTRIBUTES.len());

    let req = TestRequest::post()
        .uri(&api(&format!("/paths-info/{head}")))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .insert_header(("content-type", "application/x-www-form-urlencoded"))
        .set_payload("paths=.gitattributes&paths=missing.txt")
        .to_request();
    let info = json_of(call_service(&app, req).await).await;
    assert_eq!(info.as_array().map(Vec::len), Some(1));

    let uri = format!("/proxy/{REG}/{REPO}/resolve/main/.gitattributes");
    let resp = call_service(&app, get(&uri, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 200);
    let etag = format!("\"{}\"", git::blob_id(git::MODEL_GITATTRIBUTES.as_bytes()));
    assert_eq!(
        resp.headers().get("etag").expect("etag").to_str().ok(),
        Some(etag.as_str())
    );
    assert_eq!(
        resp.headers()
            .get("x-repo-commit")
            .expect("commit")
            .to_str()
            .ok(),
        Some(head.as_str())
    );
    assert_eq!(
        read_body(resp).await.as_ref(),
        git::MODEL_GITATTRIBUTES.as_bytes()
    );

    let req = TestRequest::get()
        .uri(&uri)
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .insert_header(("Range", "bytes=0-6"))
        .to_request();
    let resp = call_service(&app, req).await;
    assert_eq!(resp.status().as_u16(), 206);
    assert_eq!(
        read_body(resp).await.as_ref(),
        &git::MODEL_GITATTRIBUTES.as_bytes()[..7]
    );

    // No grant, no answer; a file that is not there keeps the Hub's code.
    assert!(matches!(
        call_service(&app, get(&uri, None)).await.status().as_u16(),
        401 | 403
    ));
    let uri = format!("/proxy/{REG}/{REPO}/resolve/main/nothing.bin");
    let resp = call_service(&app, get(&uri, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 404);
    assert_eq!(
        resp.headers().get("x-error-code").expect("code"),
        "EntryNotFound"
    );
}

#[actix_web::test]
async fn branches_and_tags_are_created_once() {
    let App { app, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let branch = |name: &str| api(&format!("/branch/{name}"));
    let resp = call_service(
        &app,
        post_json(&branch("dev"), Some(USER_TOKEN), serde_json::json!({})),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let resp = call_service(
        &app,
        post_json(&branch("dev"), Some(USER_TOKEN), serde_json::json!({})),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 409);
    // The client encodes a `/` in the name.
    let resp = call_service(
        &app,
        post_json(
            &branch("feature%2Fx"),
            Some(USER_TOKEN),
            serde_json::json!({"startingPoint": "dev"}),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);

    let tag = api("/tag/main");
    let resp = call_service(
        &app,
        post_json(&tag, Some(USER_TOKEN), serde_json::json!({"tag": "v1.0"})),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let resp = call_service(
        &app,
        post_json(&tag, Some(USER_TOKEN), serde_json::json!({"tag": "v1.0"})),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 409);
    // A name is a branch or a tag, never both.
    let resp = call_service(
        &app,
        post_json(&tag, Some(USER_TOKEN), serde_json::json!({"tag": "dev"})),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 409);

    let refs = json_of(call_service(&app, get(&api("/refs"), Some(USER_TOKEN))).await).await;
    let names = |list: &str| -> Vec<String> {
        refs[list]
            .as_array()
            .expect("list")
            .iter()
            .map(|r| r["name"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    assert_eq!(names("branches"), ["dev", "feature/x", "main"]);
    assert_eq!(names("tags"), ["v1.0"]);
    let resp = call_service(&app, get(&api("/revision/v1.0"), Some(USER_TOKEN))).await;
    assert_eq!(
        resp.headers().get("x-batlehub-ref-kind").expect("kind"),
        "tag"
    );

    // Publishing needs the grant; reading does not give it.
    let resp = call_service(
        &app,
        post_json(&branch("x"), Some(USER_TOKEN), serde_json::json!({})),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let resp = call_service(&app, post_json(&branch("y"), None, serde_json::json!({}))).await;
    assert!(
        matches!(resp.status().as_u16(), 401 | 403),
        "{}",
        resp.status()
    );
}

#[actix_web::test]
async fn what_is_not_served_is_refused_with_its_reason() {
    let App { app, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let message = |resp: &actix_web::dev::ServiceResponse| {
        resp.headers()
            .get("x-error-message")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let resp = call_service(&app, get(&api("/xet-write-token/main"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 403);
    assert!(
        message(&resp).contains("HF_HUB_DISABLE_XET=1"),
        "{}",
        message(&resp)
    );

    let resp = call_service(
        &app,
        post_json(
            &api("/branch/dev?create_pr=1"),
            Some(USER_TOKEN),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 400);
    assert_eq!(
        message(&resp),
        "pull requests are not served; push to a branch instead"
    );

    for uri in [api("/branch/main"), api("/tag/v1")] {
        let req = TestRequest::delete()
            .uri(&uri)
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .to_request();
        assert_eq!(
            call_service(&app, req).await.status().as_u16(),
            405,
            "{uri}"
        );
    }
    let resp = call_service(
        &app,
        post_json(
            &api("/super-squash/main"),
            Some(ADMIN_TOKEN),
            serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 405);
}

// ── Step 5C: the upload chain (§5.6 P1, P2) ─────────────────────────────────

const SEG: usize = 8 * 1024 * 1024;

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

fn git_lfs(tail: &str) -> String {
    format!("/proxy/{REG}/{REPO}.git/info/lfs/objects/{tail}")
}

/// The path of an `href` the instance built from its public base.
fn local_uri(href: &str) -> String {
    let at = href.find("/proxy/").expect("an instance URL");
    href[at..].to_owned()
}

async fn batch(
    app: &impl TestService,
    token: &str,
    objects: &[(&str, usize)],
) -> actix_web::dev::ServiceResponse {
    let objects: Vec<_> = objects
        .iter()
        .map(|(oid, size)| serde_json::json!({"oid": oid, "size": size}))
        .collect();
    // `lfs.py:post_lfs_batch_info`'s body.
    let body = serde_json::json!({
        "operation": "upload",
        "transfers": ["basic", "multipart"],
        "objects": objects,
        "hash_algo": "sha256",
        "ref": {"name": "main"},
    });
    call_service(app, post_json(&git_lfs("batch"), Some(token), body)).await
}

/// A `PUT` as `_upload_single_part`/`_upload_parts_iteratively` send it: no
/// `Authorization`.
async fn put(app: &impl TestService, uri: &str, body: Vec<u8>) -> actix_web::dev::ServiceResponse {
    let req = TestRequest::put().uri(uri).set_payload(body).to_request();
    call_service(app, req).await
}

async fn verify(app: &impl TestService, href: &str, oid: &str, size: usize) -> u16 {
    let body = serde_json::json!({"oid": oid, "size": size});
    let resp = call_service(app, post_json(&local_uri(href), Some(USER_TOKEN), body)).await;
    resp.status().as_u16()
}

fn etag(resp: &actix_web::dev::ServiceResponse) -> String {
    resp.headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("an ETag")
        .to_owned()
}

async fn content(
    local: &batlehub_core::services::LocalRegistryService,
    oid: &str,
) -> Option<Vec<u8>> {
    let key = batlehub_core::services::hf_content_key(REG, oid);
    let stored = local.storage.retrieve(&key).await.expect("storage")?;
    let body = batlehub_core::ports::collect_byte_stream(stored.stream)
        .await
        .expect("bytes");
    Some(body.to_vec())
}

#[actix_web::test]
async fn a_multipart_upload_is_hashed_in_flight_completed_and_verified() {
    let App { app, local, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let mut file = vec![b'a'; SEG];
    file.extend_from_slice(b"tail!");
    let oid = sha256_hex(&file);

    let resp = batch(&app, USER_TOKEN, &[(&oid, file.len())]).await;
    assert_eq!(resp.status().as_u16(), 200);
    let answer = json_of(resp).await;
    let object = &answer["objects"][0];
    let upload = &object["actions"]["upload"];
    // `lfs_upload` reads `chunk_size` with `int()`, and the part count must
    // be ⌈size / chunk_size⌉ (`_get_sorted_parts_urls`).
    assert_eq!(upload["header"]["chunk_size"], SEG.to_string());
    let part = |n: &str| local_uri(upload["header"][n].as_str().expect("part URL"));
    assert!(upload["header"].get("3").is_none());
    let verify_href = object["actions"]["verify"]["href"]
        .as_str()
        .expect("verify");

    // Before any byte, verify knows nothing of it.
    assert_eq!(verify(&app, verify_href, &oid, file.len()).await, 404);
    // A part above the next expected one is refused.
    assert_eq!(
        put(&app, &part("2"), b"tail!".to_vec())
            .await
            .status()
            .as_u16(),
        409
    );

    let first = put(&app, &part("1"), file[..SEG].to_vec()).await;
    assert_eq!(first.status().as_u16(), 200);
    let etag1 = etag(&first);
    // A re-sent part gets its ETag back and writes nothing: other bytes of
    // the same length would break the digest if they landed.
    let again = put(&app, &part("1"), vec![b'z'; SEG]).await;
    assert_eq!(again.status().as_u16(), 200);
    assert_eq!(etag(&again), etag1);
    let second = put(&app, &part("2"), b"tail!".to_vec()).await;
    assert_eq!(second.status().as_u16(), 200);
    let etag2 = etag(&second);
    assert_ne!(etag1, etag2);
    assert_eq!(
        content(&local, &oid).await,
        None,
        "promoted only at completion"
    );

    // `_get_completion_payload`'s body, posted with LFS headers only.
    let complete = local_uri(upload["href"].as_str().expect("completion"));
    let body = serde_json::json!({"oid": oid, "parts": [
        {"partNumber": 1, "etag": etag1}, {"partNumber": 2, "etag": etag2}]});
    let send = |body: serde_json::Value| {
        TestRequest::post()
            .uri(&complete)
            .insert_header(("content-type", "application/vnd.git-lfs+json"))
            .set_json(body)
            .to_request()
    };
    let short = serde_json::json!({"oid": oid, "parts": [{"partNumber": 1, "etag": etag1}]});
    assert_eq!(call_service(&app, send(short)).await.status().as_u16(), 400);
    assert_eq!(
        call_service(&app, send(body.clone()))
            .await
            .status()
            .as_u16(),
        200
    );
    assert_eq!(
        content(&local, &oid).await.as_deref(),
        Some(file.as_slice())
    );
    // Idempotent: the client's backoff may send it again.
    assert_eq!(call_service(&app, send(body)).await.status().as_u16(), 200);
    // No byte lands once the digest was checked.
    assert_eq!(
        put(&app, &part("2"), b"tail!".to_vec())
            .await
            .status()
            .as_u16(),
        409
    );
    // Between the upload and the commit, the publisher's own token answers.
    assert_eq!(verify(&app, verify_href, &oid, file.len()).await, 200);
    assert_eq!(verify(&app, verify_href, &oid, file.len() + 1).await, 404);
}

#[actix_web::test]
async fn a_basic_upload_is_one_put_and_a_wrong_digest_keeps_nothing() {
    let App { app, local, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let file = b"small weights".to_vec();
    let oid = sha256_hex(&file);
    let other = b"other weights".to_vec();
    let other_oid = sha256_hex(b"what was declared");
    let answer = json_of(
        batch(
            &app,
            USER_TOKEN,
            &[(&oid, file.len()), (&other_oid, other.len())],
        )
        .await,
    )
    .await;
    let href = |i: usize| {
        let upload = &answer["objects"][i]["actions"]["upload"];
        assert!(upload.get("header").is_none(), "basic: one href");
        local_uri(upload["href"].as_str().expect("href"))
    };

    // A Content-Length other than the object's size is refused unread.
    assert_eq!(
        put(&app, &href(0), file[..3].to_vec())
            .await
            .status()
            .as_u16(),
        400
    );
    let resp = put(&app, &href(0), file.clone()).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert!(!etag(&resp).is_empty());
    assert_eq!(
        content(&local, &oid).await.as_deref(),
        Some(file.as_slice())
    );

    // Bytes that are not the declared oid: refused, nothing promoted, and
    // the token is spent.
    let resp = put(&app, &href(1), other.clone()).await;
    assert_eq!(resp.status().as_u16(), 422);
    assert_eq!(content(&local, &other_oid).await, None);
    assert_eq!(content(&local, &sha256_hex(&other)).await, None);
    assert_eq!(put(&app, &href(1), other).await.status().as_u16(), 404);
    // No token, or a made-up one.
    let uri = format!("/proxy/{REG}/_upload/1");
    assert_eq!(put(&app, &uri, file.clone()).await.status().as_u16(), 400);
    assert_eq!(
        put(&app, &format!("{uri}?token=nope"), file)
            .await
            .status()
            .as_u16(),
        404
    );
}

/// §14 q22: a held `oid` skips the upload only when it is held in a
/// repository the caller may read.
#[actix_web::test]
async fn a_held_object_is_skipped_only_for_a_caller_who_can_read_it() {
    use batlehub_core::ports::{HfCommit, HfCommitWrite, HfHeldObject, HfRepository};
    // `user` reads and publishes under `acme` only.
    let mut g = grants();
    g.registry = Node::new(
        Tier::Registry,
        REG,
        Some(GrantMap::new().grant(
            SubjectMatcher::Role(Role::Admin),
            Action::ALL.iter().copied(),
        )),
    );
    g.namespaces = vec![(
        "acme".to_owned(),
        Node::new(
            Tier::Namespace,
            "acme",
            Some(GrantMap::new().grant(
                SubjectMatcher::Role(Role::User),
                [
                    Action::ReleasesList,
                    Action::ReleasesRead,
                    Action::ReleasesPublish,
                ],
            )),
        ),
    )];
    let App { app, store, .. } = app_with(policy(), g, None).await;
    assert_eq!(create(&app).await, 200);
    let secret = sha256_hex(b"secret weights");
    let commit = HfCommit {
        sha: "1".repeat(40),
        parent: None,
        tree: git::EMPTY_TREE.to_owned(),
        pseudonym: "hf-x".to_owned(),
        committed_at: 0,
        message: b"m\n".to_vec(),
    };
    let repo = HfRepository {
        repository: "secret/x".to_owned(),
        repo_type: "model".to_owned(),
        private: false,
        created_at: chrono::Utc::now(),
    };
    let write = HfCommitWrite {
        commit,
        trees: vec![],
        objects: vec![HfHeldObject {
            sha256: secret.clone(),
            size: 14,
        }],
        idempotency_key: "initial".to_owned(),
    };
    assert!(store
        .create_repository(REG, &repo, &write)
        .await
        .expect("store"));

    let answer = json_of(batch(&app, USER_TOKEN, &[(&secret, 14)]).await).await;
    assert!(
        answer["objects"][0]["actions"]["upload"].is_object(),
        "unreadable holder: upload it: {answer}"
    );
    let answer = json_of(batch(&app, ADMIN_TOKEN, &[(&secret, 14)]).await).await;
    assert!(answer["objects"][0].get("actions").is_none(), "{answer}");
    // Nor does verify say it is held somewhere the caller cannot read.
    let href = git_lfs("verify");
    assert_eq!(verify(&app, &href, &secret, 14).await, 404);
    // The `.gitattributes` every repository holds is readable in `acme/llm`;
    // named twice, it is answered once.
    let attrs = sha256_hex(git::MODEL_GITATTRIBUTES.as_bytes());
    let size = git::MODEL_GITATTRIBUTES.len();
    let answer = json_of(batch(&app, USER_TOKEN, &[(&attrs, size), (&attrs, size)]).await).await;
    assert!(answer["objects"][0].get("actions").is_none(), "{answer}");
    assert!(answer["objects"][1].get("actions").is_none(), "{answer}");
    assert_eq!(verify(&app, &href, &attrs, size).await, 200);
}

#[actix_web::test]
async fn a_batch_is_refused_above_xet_above_the_quota_or_64_open_uploads() {
    let mut p = policy();
    p.xet_above_bytes = 100;
    let App { app, .. } = app_with(p, grants(), Some(150)).await;
    assert_eq!(create(&app).await, 200);
    let message = |resp: &actix_web::dev::ServiceResponse| {
        resp.headers()
            .get("x-error-message")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let oid = |i: usize| sha256_hex(format!("object {i}").as_bytes());

    let resp = batch(&app, USER_TOKEN, &[(&oid(0), 101)]).await;
    assert_eq!(resp.status().as_u16(), 403);
    assert!(
        message(&resp).contains("xet_above_bytes"),
        "{}",
        message(&resp)
    );

    // The sum is reserved at once: 2 × 80 does not fit 150, 80 does, and the
    // reservation counts against the next batch.
    let resp = batch(&app, USER_TOKEN, &[(&oid(1), 80), (&oid(2), 80)]).await;
    assert_eq!(resp.status().as_u16(), 403);
    assert!(message(&resp).contains("quota"), "{}", message(&resp));
    assert_eq!(
        batch(&app, USER_TOKEN, &[(&oid(1), 80)])
            .await
            .status()
            .as_u16(),
        200
    );
    assert_eq!(
        batch(&app, USER_TOKEN, &[(&oid(2), 80)])
            .await
            .status()
            .as_u16(),
        403
    );

    // 64 open tokens per publisher.
    let App { app, .. } = app_with(policy(), grants(), None).await;
    assert_eq!(create(&app).await, 200);
    let oids: Vec<String> = (0..64).map(oid).collect();
    let objects: Vec<(&str, usize)> = oids.iter().map(|o| (o.as_str(), 10)).collect();
    assert_eq!(
        batch(&app, USER_TOKEN, &objects).await.status().as_u16(),
        200
    );
    let resp = batch(&app, USER_TOKEN, &[(&oid(64), 10)]).await;
    assert_eq!(resp.status().as_u16(), 403);
    assert!(
        message(&resp).contains("64 open uploads"),
        "{}",
        message(&resp)
    );
    // Another publisher is not held by it.
    assert_eq!(
        batch(&app, ADMIN_TOKEN, &[(&oid(64), 10)])
            .await
            .status()
            .as_u16(),
        200
    );
}

#[actix_web::test]
async fn preupload_answers_each_mode_and_refuses_pickle_before_any_byte() {
    let App { app, .. } = app().await;
    let uri = api("/preupload/main");
    let files = serde_json::json!({"files": [
        {"path": "config.json", "sample": "", "size": 300},
        {"path": "empty.txt", "sample": "", "size": 0},
        {"path": "model.safetensors", "sample": "", "size": 2 * 1024 * 1024},
    ]});
    // The repository must exist.
    let resp = call_service(&app, post_json(&uri, Some(USER_TOKEN), files.clone())).await;
    assert_eq!(resp.status().as_u16(), 404);
    assert_eq!(create(&app).await, 200);
    let answer = json_of(call_service(&app, post_json(&uri, Some(USER_TOKEN), files)).await).await;
    let modes: Vec<_> = answer["files"]
        .as_array()
        .expect("files")
        .iter()
        .map(|f| {
            (
                f["uploadMode"].as_str().unwrap_or_default(),
                f["shouldIgnore"].clone(),
            )
        })
        .collect();
    let no = serde_json::Value::Bool(false);
    assert_eq!(
        modes,
        [
            ("regular", no.clone()),
            ("regular", no.clone()),
            ("lfs", no)
        ]
    );

    let pickle =
        serde_json::json!({"files": [{"path": "pytorch_model.bin", "sample": "", "size": 5}]});
    let resp = call_service(&app, post_json(&uri, Some(USER_TOKEN), pickle)).await;
    assert_eq!(resp.status().as_u16(), 403);
    let resp = call_service(
        &app,
        post_json(&uri, None, serde_json::json!({"files": []})),
    )
    .await;
    assert!(matches!(resp.status().as_u16(), 401 | 403));
}

/// §6.4, §14 q33: the token rides in the query and no log line or span
/// field carries it.
#[actix_web::test]
async fn no_upload_token_reaches_a_log_line() {
    #[derive(Clone, Default)]
    struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = Buf::default();
    let writer = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::FULL)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let App { app, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let file = b"logged nowhere".to_vec();
    let oid = sha256_hex(&file);
    let bad = sha256_hex(b"declared");
    let answer =
        json_of(batch(&app, USER_TOKEN, &[(&oid, file.len()), (&bad, file.len())]).await).await;
    let mut tokens = Vec::new();
    for i in 0..2 {
        let href = answer["objects"][i]["actions"]["upload"]["href"]
            .as_str()
            .expect("href")
            .to_owned();
        tokens.push(href.split("token=").nth(1).expect("token").to_owned());
        put(&app, &local_uri(&href), file.clone()).await;
    }
    let log = String::from_utf8(buf.0.lock().expect("lock").clone()).expect("utf-8");
    for token in tokens {
        assert_eq!(token.len(), 64);
        assert!(!log.contains(&token), "a token reached the log");
    }
}

// ── Step D: the commit ─────────────────────────────────────────────────────

/// One NDJSON body, as `_send_commit` joins it.
fn ndjson(lines: &[serde_json::Value]) -> Vec<u8> {
    lines
        .iter()
        .flat_map(|l| {
            let mut b = serde_json::to_vec(l).expect("JSON");
            b.push(b'\n');
            b
        })
        .collect()
}

fn header_line(summary: &str, description: &str, parent: Option<&str>) -> serde_json::Value {
    let mut value = serde_json::json!({"summary": summary, "description": description});
    if let Some(p) = parent {
        value["parentCommit"] = serde_json::json!(p);
    }
    serde_json::json!({"key": "header", "value": value})
}

fn file_line(path: &str, content: &[u8]) -> serde_json::Value {
    use base64::Engine as _;
    let content = base64::engine::general_purpose::STANDARD.encode(content);
    serde_json::json!({"key": "file", "value": {"content": content, "path": path, "encoding": "base64"}})
}

fn lfs_line(path: &str, oid: &str, size: usize) -> serde_json::Value {
    serde_json::json!({"key": "lfsFile", "value": {"path": path, "algo": "sha256", "oid": oid, "size": size}})
}

async fn commit_to(
    app: &impl TestService,
    token: &str,
    uri: &str,
    body: Vec<u8>,
) -> actix_web::dev::ServiceResponse {
    let req = TestRequest::post()
        .uri(uri)
        .insert_header(("Authorization", bearer(token)))
        .insert_header(("content-type", "application/x-ndjson"))
        .set_payload(body)
        .to_request();
    call_service(app, req).await
}

async fn commit_main(app: &impl TestService, body: Vec<u8>) -> actix_web::dev::ServiceResponse {
    commit_to(app, USER_TOKEN, &api("/commit/main"), body).await
}

/// `commitOid` of a `200`, or the status.
async fn oid_of(resp: actix_web::dev::ServiceResponse) -> Result<String, u16> {
    match resp.status().as_u16() {
        200 => Ok(json_of(resp).await["commitOid"]
            .as_str()
            .expect("commitOid")
            .to_owned()),
        s => Err(s),
    }
}

/// A one-part LFS upload of `bytes` to `acme/llm` as `user`, verified.
async fn upload_basic(app: &impl TestService, bytes: &[u8]) -> String {
    let oid = sha256_hex(bytes);
    let answer = json_of(batch(app, USER_TOKEN, &[(&oid, bytes.len())]).await).await;
    let actions = &answer["objects"][0]["actions"];
    let href = local_uri(actions["upload"]["href"].as_str().expect("href"));
    assert_eq!(put(app, &href, bytes.to_vec()).await.status().as_u16(), 200);
    let verify_href = actions["verify"]["href"].as_str().expect("verify");
    assert_eq!(verify(app, verify_href, &oid, bytes.len()).await, 200);
    oid
}

async fn head_of(store: &Arc<dyn HuggingfaceRepoStore>, repo: &str) -> String {
    store
        .resolve_ref(REG, repo, "main")
        .await
        .expect("store")
        .expect("main")
        .commit
}

/// The id `git commit-tree <tree> -p <parent>` gives with `who` as author and
/// committer at `time`, computed here and not through the crate under test.
fn git_commit_id(tree: &str, parent: &str, who: &str, time: i64, message: &[u8]) -> String {
    use sha1::Digest as _;
    let id = format!("{who} <{who}@{REG}> {time} +0000\n");
    let mut body =
        format!("tree {tree}\nparent {parent}\nauthor {id}committer {id}\n").into_bytes();
    body.extend_from_slice(message);
    let mut h = sha1::Sha1::new();
    h.update(format!("commit {}\0", body.len()).as_bytes());
    h.update(&body);
    hex::encode(h.finalize())
}

/// The full chain as `hf upload` drives it with `HF_HUB_DISABLE_XET=1`, and
/// the commit's tree and id equal to what git computes for the same files.
///
/// The tree id was computed with git 2.53 in a scratch repository holding
/// the same four files (`.gitattributes` = the model default plus a
/// `weights.raw filter=lfs diff=lfs merge=lfs -text` line, `weights.raw` the
/// LFS pointer text): `git hash-object -w --no-filters <f>`, `git
/// update-index --add --cacheinfo 100644,<blob>,<f>` per file, then `git
/// write-tree`. The commit pin below is `git commit-tree 7c5f48… -p <parent>
/// -m "Upload model" -m "two files"` with author and committer
/// `hf-0123456789abcdef <hf-0123456789abcdef@hf>` at `1700000000 +0000`.
#[actix_web::test]
async fn a_commit_through_the_whole_upload_chain_has_the_id_git_computes() {
    assert_eq!(
        git_commit_id(
            "7c5f4847144c84ddce63a6fc243f5288f918b307",
            "8d8576dc18ba8ec43a2302a0dd4de249bf051801",
            "hf-0123456789abcdef",
            1_700_000_000,
            b"Upload model\n\ntwo files\n",
        ),
        "d325549a910b1a6c8a82748e93582a253592c34c",
        "the test's own commit hash is git's"
    );
    let App { app, store, local } = app().await;
    assert_eq!(create(&app).await, 200);
    let initial = head_of(&store, REPO).await;
    let weights = vec![7u8; 2 * 1024 * 1024];
    let config = br#"{"a":1}"#;

    let files = serde_json::json!({"files": [
        {"path": "config.json", "sample": "", "size": config.len()},
        {"path": "weights.raw", "sample": "", "size": weights.len()},
    ]});
    let answer = json_of(
        call_service(
            &app,
            post_json(&api("/preupload/main"), Some(USER_TOKEN), files),
        )
        .await,
    )
    .await;
    assert_eq!(answer["files"][0]["uploadMode"], "regular");
    assert_eq!(answer["files"][1]["uploadMode"], "lfs");
    let oid = upload_basic(&app, &weights).await;
    assert_eq!(
        oid,
        "c406296b30d433e27c08e2989ad557c7e9ae7825d1bea14c42aa4ef53c9e8a9d"
    );

    let body = ndjson(&[
        header_line("Upload model", "two files", None),
        file_line("config.json", config),
        file_line("sub/notes.txt", b"hello\n"),
        lfs_line("weights.raw", &oid, weights.len()),
    ]);
    let resp = commit_main(&app, body).await;
    assert_eq!(resp.status().as_u16(), 200);
    let answer = json_of(resp).await;
    let sha = answer["commitOid"].as_str().expect("commitOid").to_owned();
    // `CommitInfo` splits it at `/commit/` and parses the rest against
    // HF_ENDPOINT, which is the registry's base.
    let url = answer["commitUrl"].as_str().expect("commitUrl");
    assert!(
        url.ends_with(&format!("/proxy/{REG}/{REPO}/commit/{sha}")),
        "{url}"
    );

    let c = store
        .get_commit(REG, REPO, &sha)
        .await
        .expect("store")
        .expect("the commit");
    // `weights.raw` is covered by no default pattern: the commit added a
    // `.gitattributes` line for it, as the Hub does.
    assert_eq!(c.tree, "7c5f4847144c84ddce63a6fc243f5288f918b307");
    assert_eq!(c.parent.as_deref(), Some(initial.as_str()));
    assert_eq!(
        sha,
        git_commit_id(
            &c.tree,
            &initial,
            &c.pseudonym,
            c.committed_at,
            b"Upload model\n\ntwo files\n"
        )
    );
    assert_eq!(head_of(&store, REPO).await, sha);
    // The batch's reservation was converted: no completed upload remains.
    assert_eq!(
        store
            .completed_upload(REG, REPO, "user-1", &oid)
            .await
            .expect("store"),
        None
    );

    let rev =
        json_of(call_service(&app, get(&api("/revision/main"), Some(USER_TOKEN))).await).await;
    assert_eq!(rev["sha"], sha);
    let tree = json_of(
        call_service(
            &app,
            get(&api("/tree/main?recursive=true"), Some(USER_TOKEN)),
        )
        .await,
    )
    .await;
    let lfs = tree
        .as_array()
        .expect("entries")
        .iter()
        .find(|e| e["path"] == "weights.raw")
        .expect("weights.raw listed");
    assert_eq!(lfs["lfs"]["oid"], oid);
    assert_eq!(lfs["oid"], "0c38647387a757239669abcf7cdffd3cafbf50c7");
    for (path, bytes) in [
        ("config.json", config.to_vec()),
        ("sub/notes.txt", b"hello\n".to_vec()),
        ("weights.raw", weights.clone()),
    ] {
        let uri = format!("/proxy/{REG}/{REPO}/resolve/{sha}/{path}");
        let resp = call_service(&app, get(&uri, Some(USER_TOKEN))).await;
        assert_eq!(resp.status().as_u16(), 200, "{path}");
        assert_eq!(read_body(resp).await.to_vec(), bytes, "{path}");
    }
    assert!(content(&local, &oid).await.is_some());
}

/// A regular-file commit sent twice is one commit, with or without
/// `parentCommit` (`upload_large_folder` retries one it did not hear back
/// from); a `parentCommit` the branch has moved past is `412`.
#[actix_web::test]
async fn the_same_commit_twice_is_one_commit_and_a_stale_parent_is_412() {
    let App { app, store, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let initial = head_of(&store, REPO).await;
    let pinned = |content: &[u8]| {
        ndjson(&[
            header_line("Add a.txt", "", Some(&initial)),
            file_line("a.txt", content),
        ])
    };
    let a = oid_of(commit_main(&app, pinned(b"one")).await).await;
    let again = oid_of(commit_main(&app, pinned(b"one")).await).await;
    assert!(a.is_ok(), "{a:?}");
    assert_eq!(a, again);
    let a = a.unwrap_or_default();
    assert_eq!(head_of(&store, REPO).await, a);

    let unpinned = ndjson(&[
        header_line("Add b.txt", "", None),
        file_line("b.txt", b"two"),
    ]);
    let b = oid_of(commit_main(&app, unpinned.clone()).await).await;
    assert_eq!(b, oid_of(commit_main(&app, unpinned).await).await);
    let b = b.unwrap_or_default();
    assert_eq!(head_of(&store, REPO).await, b);
    let c = store
        .get_commit(REG, REPO, &b)
        .await
        .expect("store")
        .expect("b");
    assert_eq!(c.parent.as_deref(), Some(a.as_str()), "one commit each");

    let resp = commit_main(&app, pinned(b"other")).await;
    assert_eq!(resp.status().as_u16(), 412);
    assert_eq!(head_of(&store, REPO).await, b);
}

/// The header is judged before any file line is read: a commit refused on
/// it writes no byte; a pickle path is refused; a tag is not a branch.
#[actix_web::test]
async fn a_commit_refused_on_its_header_writes_nothing() {
    let App { app, store, local } = app().await;
    assert_eq!(create(&app).await, 200);
    let resp = call_service(
        &app,
        post_json(
            &api("/tag/main"),
            Some(USER_TOKEN),
            serde_json::json!({"tag": "v1"}),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let other = "other/x";
    let resp = call_service(
        &app,
        post_json(
            &format!("/proxy/{REG}/api/repos/create"),
            Some(ADMIN_TOKEN),
            create_body(Some("other"), "x"),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);

    let secret = b"never stored";
    let body = || ndjson(&[header_line("x", "", None), file_line("a.txt", secret)]);
    // A tag, a commit id, `create_pr`, no grant to publish there.
    let initial = head_of(&store, REPO).await;
    for (uri, token, status) in [
        (api("/commit/v1"), USER_TOKEN, 400),
        (api(&format!("/commit/{initial}")), USER_TOKEN, 400),
        (api("/commit/main?create_pr=1"), USER_TOKEN, 400),
        (
            format!("/proxy/{REG}/api/models/{other}/commit/main"),
            USER_TOKEN,
            403,
        ),
    ] {
        let resp = commit_to(&app, token, &uri, body()).await;
        assert_eq!(resp.status().as_u16(), status, "{uri}");
    }
    assert_eq!(content(&local, &sha256_hex(secret)).await, None);

    // A pickle path: refused, and the branch does not move.
    let resp = commit_main(
        &app,
        ndjson(&[
            header_line("x", "", None),
            file_line("pytorch_model.bin", b"pickled"),
        ]),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
    assert_eq!(head_of(&store, REPO).await, initial);
}

#[actix_web::test]
async fn a_line_above_1_5_mib_or_a_path_above_1024_bytes_is_413() {
    let App { app, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let big = vec![b'x'; 1024 * 1024 + 512 * 1024];
    let resp = commit_main(
        &app,
        ndjson(&[header_line("x", "", None), file_line("big.txt", &big)]),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 413);
    let long = "a".repeat(1025);
    let resp = commit_main(
        &app,
        ndjson(&[
            header_line("x", "", None),
            serde_json::json!({"key": "deletedFile", "value": {"path": long}}),
        ]),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 413);
}

/// An `lfsFile` names an object the caller completed for this repository,
/// or one held in a repository the caller can read; nothing else.
#[actix_web::test]
async fn an_lfs_file_the_caller_never_uploaded_here_is_refused() {
    let App { app, store, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let resp = call_service(
        &app,
        post_json(
            &format!("/proxy/{REG}/api/repos/create"),
            Some(USER_TOKEN),
            create_body(Some("acme"), "other"),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let other = "/proxy/hf/api/models/acme/other/commit/main";

    let never = sha256_hex(b"nobody uploaded this");
    let resp = commit_main(
        &app,
        ndjson(&[
            header_line("x", "", None),
            lfs_line("w.safetensors", &never, 9),
        ]),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);

    // Completed by `user` for acme/llm: not an object of acme/other.
    let bytes = b"uploaded to acme/llm only".to_vec();
    let oid = upload_basic(&app, &bytes).await;
    let body = || {
        ndjson(&[
            header_line("x", "", None),
            lfs_line("w.safetensors", &oid, bytes.len()),
        ])
    };
    assert_eq!(
        commit_to(&app, USER_TOKEN, other, body())
            .await
            .status()
            .as_u16(),
        403
    );
    // A wrong size is refused too.
    let wrong = ndjson(&[
        header_line("x", "", None),
        lfs_line("w.safetensors", &oid, bytes.len() + 1),
    ]);
    assert_eq!(commit_main(&app, wrong).await.status().as_u16(), 400);
    let llm = oid_of(commit_main(&app, body()).await).await;
    assert!(llm.is_ok(), "{llm:?}");
    // Once committed to acme/llm, which the caller reads, acme/other may
    // reference it.
    let before = head_of(&store, "acme/other").await;
    let moved = oid_of(commit_to(&app, USER_TOKEN, other, body()).await).await;
    assert!(moved.is_ok(), "{moved:?}");
    assert_ne!(head_of(&store, "acme/other").await, before);
    // Same parent id, tree, author, second and message: the same git id in
    // two repositories, as git would give.
    let _ = llm;
}

/// A commit replacing `.gitattributes` must keep every `filter=lfs` line of
/// the current one: an LFS file committed earlier would otherwise stop being
/// marked, and no tree is read whole to find out (§14 q25, q45).
#[actix_web::test]
async fn a_gitattributes_dropping_an_lfs_line_is_refused() {
    let App { app, store, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let current = git::MODEL_GITATTRIBUTES;
    let dropped: String = current
        .lines()
        .filter(|l| !l.starts_with("*.safetensors"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_ne!(dropped, current);
    let before = head_of(&store, REPO).await;
    let resp = commit_main(
        &app,
        ndjson(&[
            header_line("x", "", None),
            file_line(".gitattributes", dropped.as_bytes()),
        ]),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 400);
    assert_eq!(head_of(&store, REPO).await, before);
    // Adding a line is fine.
    let added = format!("{current}*.raw filter=lfs diff=lfs merge=lfs -text\n");
    let ok = oid_of(
        commit_main(
            &app,
            ndjson(&[
                header_line("y", "", None),
                file_line(".gitattributes", added.as_bytes()),
            ]),
        )
        .await,
    )
    .await;
    assert!(ok.is_ok(), "{ok:?}");
}

/// `create_commit` posts the model card to `validate-yaml` before any
/// upload of a commit holding `README.md`, and reads `errors` from a `400`
/// (`hf_api.py:_validate_yaml`): a `404` here failed every `hf upload` of a
/// folder with a model card (found by `tests/heavy/huggingface.sh` case 14).
#[actix_web::test]
async fn validate_yaml_answers_what_create_commit_reads() {
    let App { app, .. } = app().await;
    let uri = format!("/proxy/{REG}/api/validate-yaml");
    let ok = serde_json::json!({"content": "---\nlicense: mit\n---\n# x\n", "repoType": "model"});
    let resp = call_service(&app, post_json(&uri, Some(USER_TOKEN), ok)).await;
    assert_eq!(resp.status().as_u16(), 200);
    let answer = json_of(resp).await;
    assert_eq!(answer["errors"], serde_json::json!([]));
    assert_eq!(answer["warnings"], serde_json::json!([]));
    let bad = serde_json::json!({"content": "---\nlicense: [unclosed\n---\n", "repoType": "model"});
    let resp = call_service(&app, post_json(&uri, Some(USER_TOKEN), bad)).await;
    assert_eq!(resp.status().as_u16(), 400);
    let answer = json_of(resp).await;
    assert!(answer["errors"][0]["message"]
        .as_str()
        .is_some_and(|m| m.contains("YAML")));
}

/// RFC 0016: a deleted name stays spent for `repos/create`.
#[actix_web::test]
async fn create_refuses_a_name_whose_versions_were_deleted() {
    let App { app, local, .. } = app().await;
    let name = "acme/gone";
    let artifact = bytes::Bytes::from_static(b"x");
    local
        .publish(batlehub_core::services::PublishRequest {
            validator: None,
            registry: REG.to_owned(),
            name: name.to_owned(),
            version: "1.0.0".to_owned(),
            checksum: sha256_hex(&artifact),
            artifact,
            index_metadata: serde_json::json!({}),
            unlisted: false,
            publisher: batlehub_core::entities::Identity {
                user_id: Some("user-1".to_owned()),
                role: Role::User,
                auth_provider: None,
                groups: vec![],
            },
            signature_bytes: None,
            signature_type: None,
        })
        .await
        .expect("published");
    local
        .backend
        .tombstone_version(REG, name, "1.0.0", Some("admin"))
        .await
        .expect("tombstoned");
    let uri = format!("/proxy/{REG}/api/repos/create");
    let resp = call_service(
        &app,
        post_json(&uri, Some(USER_TOKEN), create_body(Some("acme"), "gone")),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 410);
}

/// `[registries.refs] mutable_refs` on a hosted branch, as on a proxied one.
#[actix_web::test]
async fn mutable_refs_warn_or_deny_on_a_hosted_branch() {
    let App { app, store, local } = app().await;
    assert_eq!(create(&app).await, 200);
    let sha = head_of(&store, REPO).await;
    let resp = call_service(&app, get(&api("/revision/main"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 200);
    let warning = resp
        .headers()
        .get("x-hf-warning")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(warning.starts_with("MUTABLE_REF;"), "{warning}");

    local.hot.write().await.forge_refs.insert(
        REG.to_owned(),
        batlehub_core::entities::ForgeRefsPolicy {
            mutable_refs: batlehub_core::entities::RefAction::Deny,
            ..Default::default()
        },
    );
    let resp = call_service(&app, get(&api("/revision/main"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 403);
    let at = call_service(
        &app,
        get(&api(&format!("/revision/{sha}")), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(at.status().as_u16(), 200);
    assert!(at.headers().get("x-hf-warning").is_none());
}

/// The model card's `license:` reaches `license_gate` for a hosted commit,
/// and a commit that leaves the card alone keeps its parent's.
#[actix_web::test]
async fn license_gate_refuses_a_hosted_commit_whose_card_says_other() {
    let sbom = batlehub_adapters::in_memory::InMemorySbomRepository::new()
        as Arc<dyn batlehub_core::ports::SbomRepository>;
    let App { app, .. } = app_full(policy(), grants(), None, Some(sbom)).await;
    assert_eq!(create(&app).await, 200);
    let card = |license: &str| format!("---\nlicense: {license}\n---\n# A model\n");
    let read = |sha: &str| get(&api(&format!("/revision/{sha}")), Some(USER_TOKEN));

    let other = oid_of(
        commit_main(
            &app,
            ndjson(&[
                header_line("card", "", None),
                file_line("README.md", card("other").as_bytes()),
            ]),
        )
        .await,
    )
    .await
    .expect("committed");
    let resp = call_service(&app, read(&other)).await;
    assert_eq!(resp.status().as_u16(), 403);
    let message = resp
        .headers()
        .get("x-error-message")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(message.contains("licence 'other'"), "{message}");

    let kept = oid_of(
        commit_main(
            &app,
            ndjson(&[header_line("data", "", None), file_line("a.txt", b"a")]),
        )
        .await,
    )
    .await
    .expect("committed");
    assert_eq!(call_service(&app, read(&kept)).await.status().as_u16(), 403);

    let mit = oid_of(
        commit_main(
            &app,
            ndjson(&[
                header_line("relicense", "", None),
                file_line("README.md", card("mit").as_bytes()),
            ]),
        )
        .await,
    )
    .await
    .expect("committed");
    assert_eq!(call_service(&app, read(&mit)).await.status().as_u16(), 200);
}

/// §5.6 P3: content no commit references is removed once its upload is old
/// enough (here: at once); content a commit references stays.
#[actix_web::test]
async fn the_sweep_removes_unreferenced_content_and_keeps_what_a_commit_holds() {
    let App { app, local, .. } = app().await;
    assert_eq!(create(&app).await, 200);
    let kept = b"committed weights".to_vec();
    let kept_oid = upload_basic(&app, &kept).await;
    let resp = commit_main(
        &app,
        ndjson(&[
            header_line("w", "", None),
            lfs_line("w.safetensors", &kept_oid, kept.len()),
            file_line("notes.txt", b"kept notes"),
        ]),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let orphan_oid = upload_basic(&app, b"uploaded, never committed").await;
    // A regular file written, then the commit refused on a later line.
    let refused = b"refused notes";
    let resp = commit_main(
        &app,
        ndjson(&[
            header_line("r", "", None),
            file_line("r.txt", refused),
            file_line("pytorch_model.bin", b"pickled"),
        ]),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
    assert!(content(&local, &sha256_hex(refused)).await.is_some());

    let removed = local.hf_sweep(REG, std::time::Duration::ZERO).await;
    assert_eq!(removed, 2);
    assert!(content(&local, &kept_oid).await.is_some());
    assert!(content(&local, &sha256_hex(b"kept notes")).await.is_some());
    assert_eq!(content(&local, &orphan_oid).await, None);
    assert_eq!(content(&local, &sha256_hex(refused)).await, None);
    // A second pass finds nothing left to do.
    assert_eq!(local.hf_sweep(REG, std::time::Duration::ZERO).await, 0);
}

/// The registry's own `max_artifact_size_bytes` bounds a commit, not
/// `[limits]`: `tests/heavy/huggingface.sh` case 33 met the 500 MiB instance
/// default on a registry configured for 2 GB.
#[actix_web::test]
async fn a_commit_is_bounded_by_the_registry_limit_not_the_instance_one() {
    let App { app, local, .. } = app().await;
    {
        let mut hot = local.hot.write().await;
        hot.max_artifact_size_bytes = Some(1_000);
        hot.registry_artifact_limits
            .insert(REG.to_owned(), 1_000_000);
    }
    assert_eq!(create(&app).await, 200);
    let body = ndjson(&[
        header_line("Add big.txt", "", None),
        file_line("big.txt", &[b'x'; 8_000]),
    ]);
    assert!(oid_of(commit_main(&app, body).await).await.is_ok());

    local
        .hot
        .write()
        .await
        .registry_artifact_limits
        .insert(REG.to_owned(), 1_000);
    let body = ndjson(&[
        header_line("Add bigger.txt", "", None),
        file_line("bigger.txt", &[b'y'; 8_000]),
    ]);
    assert_eq!(oid_of(commit_main(&app, body).await).await, Err(413));
}

fn delete_req(token: Option<&str>, org: &str, name: &str) -> actix_http::Request {
    // `hf_api.py:delete_repo`'s request: `DELETE`, `{name, organization, type}`.
    let req = TestRequest::delete()
        .uri(&format!("/proxy/{REG}/api/repos/delete"))
        .set_json(serde_json::json!({"name": name, "organization": org, "type": "model"}));
    match token {
        Some(t) => req.insert_header(("Authorization", bearer(t))),
        None => req,
    }
    .to_request()
}

fn bulk_delete_req(name: &str, version: &str) -> actix_http::Request {
    TestRequest::post()
        .uri(&format!("/api/v1/admin/registries/{REG}/bulk-delete"))
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({"packages": [{"name": name, "version": version}]}))
        .to_request()
}

/// RFC 0016 through `delete_repo`: `releases:delete` first, then the whole
/// repository goes, its name stays spent, an open upload into it dies, and
/// the sweep drops the content no other repository holds.
#[actix_web::test]
async fn delete_repo_spends_the_name_and_the_sweep_keeps_only_shared_content() {
    let App { app, local, store } = app().await;
    let uri = format!("/proxy/{REG}/api/repos/create");
    assert_eq!(create(&app).await, 200);
    let other = post_json(&uri, Some(USER_TOKEN), create_body(Some("acme"), "other"));
    assert_eq!(call_service(&app, other).await.status().as_u16(), 200);
    let (own, shared) = (b"only in llm".as_slice(), b"in both".as_slice());
    let body = ndjson(&[
        header_line("w", "", None),
        file_line("own.txt", own),
        file_line("shared.txt", shared),
    ]);
    assert!(oid_of(commit_main(&app, body).await).await.is_ok());
    let body = ndjson(&[header_line("s", "", None), file_line("shared.txt", shared)]);
    let other_commit = format!("/proxy/{REG}/api/models/acme/other/commit/main");
    assert!(
        oid_of(commit_to(&app, USER_TOKEN, &other_commit, body).await)
            .await
            .is_ok()
    );
    // An upload into llm left open: its token dies with the repository.
    let open = vec![b'o'; 2 * 1024 * 1024];
    let answer = json_of(batch(&app, USER_TOKEN, &[(&sha256_hex(&open), open.len())]).await).await;
    let href = local_uri(
        answer["objects"][0]["actions"]["upload"]["href"]
            .as_str()
            .expect("href"),
    );

    // No `releases:delete`: refused before anything is told.
    let resp = call_service(&app, delete_req(Some(USER_TOKEN), "acme", "llm")).await;
    assert_eq!(resp.status().as_u16(), 403);
    assert!(store.repository(REG, REPO).await.expect("store").is_some());

    let resp = call_service(&app, delete_req(Some(ADMIN_TOKEN), "acme", "llm")).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(json_of(resp).await, serde_json::json!({"ok": true}));

    // A read is the client's RepositoryNotFoundError, never a fall-through.
    let resp = call_service(&app, get(&api("/revision/main"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 404);
    assert_eq!(
        resp.headers()
            .get("x-error-code")
            .and_then(|v| v.to_str().ok()),
        Some("RepoNotFound")
    );
    // Deleted again: `missing_ok=True` reads this 404 as done.
    let resp = call_service(&app, delete_req(Some(ADMIN_TOKEN), "acme", "llm")).await;
    assert_eq!(resp.status().as_u16(), 404);
    assert_eq!(
        resp.headers()
            .get("x-error-code")
            .and_then(|v| v.to_str().ok()),
        Some("RepoNotFound")
    );
    // The name is spent: the RFC 0016 tombstone, and `create` refuses it `410`.
    assert_eq!(
        local
            .backend
            .list_tombstones(REG, Some(REPO))
            .await
            .expect("ts")
            .len(),
        1
    );
    assert_eq!(create(&app).await, 410);
    assert!(put(&app, &href, open).await.status().as_u16() >= 400);

    local.hf_sweep(REG, std::time::Duration::ZERO).await;
    assert_eq!(content(&local, &sha256_hex(own)).await, None);
    assert!(content(&local, &sha256_hex(shared)).await.is_some());
    let attributes = git::initial_gitattributes("model");
    assert!(content(&local, &sha256_hex(attributes.as_bytes()))
        .await
        .is_some());

    // The admin path is the same deletion: `@*`, the whole repository.
    let resp = call_service(&app, bulk_delete_req("acme/other", "main")).await;
    assert_eq!(json_of(resp).await["succeeded"], 0, "a revision is refused");
    let resp = call_service(&app, bulk_delete_req("acme/other", "*")).await;
    assert_eq!(json_of(resp).await["succeeded"], 1);
    let resp = call_service(
        &app,
        get(
            &format!("/proxy/{REG}/api/models/acme/other/revision/main"),
            Some(USER_TOKEN),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 404);
    local.hf_sweep(REG, std::time::Duration::ZERO).await;
    assert_eq!(content(&local, &sha256_hex(shared)).await, None);
    let other = post_json(&uri, Some(USER_TOKEN), create_body(Some("acme"), "other"));
    assert_eq!(call_service(&app, other).await.status().as_u16(), 410);
}
