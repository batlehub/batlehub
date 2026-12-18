//! RFC 0058 phase 7, the Xet read side, against the real fixture of 7A; `xet_above_bytes` is 1 000 here.

use crate::common;
#[allow(unused_imports)]
use common::*;

use std::sync::Arc;

use actix_web::test::{call_service, read_body, TestRequest};
use batlehub_adapters::registry::huggingface::HuggingfaceRegistryClient;
use batlehub_adapters::registry::UpstreamHttpOptions;
use batlehub_config::schema::RegistryMode;
use batlehub_core::entities::{
    Action, FormatAction, GrantMap, HuggingfaceAccess, HuggingfacePolicy, HuggingfaceRepoType,
    Node, RegistryGrants, RegistryKind, Role, SubjectMatcher, Tier,
};
use batlehub_core::ports::{hash_upload_token, HfPassVerdict, RegistryClient};
use batlehub_core::services::proxy::FillCoordinator;
use batlehub_core::services::signed_url::{SignedUrlService, XorbUrl};
use batlehub_core::services::ProxyService;
use mockito::{Matcher, Server, ServerGuard};

const REG: &str = "hf";
const REPO: &str = "hf-internal-testing/tiny-random-gpt2";
const SHA: &str = "71034c5d8bde858ff824298bdedc65515b97d2b9";
const OTHER: &str = "acme/other";
const OTHER_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const FILE: &str = "f8accece953fd366d4ce30597b97acc1ccedc3c785187a5ef6ecb4a8e1755122";
const XORB: &str = "b8cfb9c1f6d87757ddb987f60b3f039fa0462d47dedb9a789cf89491a155a55f";
const LFS_OID: &str = "8111d5afb0715dbf5a31396d31432cb56370ba23f6650a035ea0fc8a20b4e500";
const SIZE: u64 = 453_864;
const PICKLE: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const OTHER_FILE: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const TAMPERED: &str = "acme/tampered";
const TAMPERED_SHA: &str = "1111111111111111111111111111111111111111";
const SPLIT: &str = "acme/split";
const SPLIT_SHA: &str = "2222222222222222222222222222222222222222";
const SPLIT_FILE: &str = FILE;
const RANGE: &str = "486722-904005";
const DOC: &str = include_str!(
    "../../core/src/services/protocols/huggingface/testdata/tiny-random-gpt2.model.safetensors.reconstruction.json"
);
const XORB_BYTES: &[u8] = include_bytes!(
    "../../core/src/services/protocols/huggingface/testdata/tiny-random-gpt2.model.safetensors.xorb"
);
const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

fn policy() -> HuggingfacePolicy {
    HuggingfacePolicy {
        repo_types: vec![HuggingfaceRepoType::Model],
        gated: HuggingfaceAccess::Deny,
        private: HuggingfaceAccess::Deny,
        pickle: FormatAction::Deny,
        remote_code: FormatAction::Deny,
        xet_above_bytes: 1_000,
        path_allow: vec![],
    }
}

fn grants() -> RegistryGrants {
    let read = [Action::ReleasesList, Action::ReleasesRead];
    RegistryGrants {
        kind: RegistryKind::Huggingface,
        registry: Node::new(
            Tier::Registry,
            REG,
            Some(GrantMap::new().grant(SubjectMatcher::Role(Role::User), read)),
        ),
        namespaces: vec![],
    }
}

fn file_entry(path: &str, xet: &str, (oid, size): (&str, u64)) -> serde_json::Value {
    serde_json::json!({
        "type": "file", "oid": "3ab313fff6f41bb35969cd359e9ddfb8033b3ac2", "size": 134,
        "path": path, "lfs": {"oid": oid, "size": size, "pointerSize": 134},
        "xetHash": xet,
    })
}

async fn hub_repo(server: &mut ServerGuard, id: &str, sha: &str, files: &[(&str, &str)]) {
    hub_repo_with(server, id, sha, files, (LFS_OID, SIZE)).await;
}

async fn hub_repo_with(
    server: &mut ServerGuard,
    id: &str,
    sha: &str,
    files: &[(&str, &str)],
    lfs: (&str, u64),
) {
    let siblings: Vec<_> = files
        .iter()
        .map(|(f, _)| serde_json::json!({"rfilename": f}))
        .collect();
    server
        .mock(
            "GET",
            Matcher::Regex(format!("^/api/models/{id}/revision/")),
        )
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": id, "sha": sha, "lastModified": "2024-01-01T00:00:00.000Z",
                "gated": false, "private": false, "siblings": siblings,
            })
            .to_string(),
        )
        .create_async()
        .await;
    server
        .mock("GET", Matcher::Regex(format!("^/api/models/{id}/refs")))
        .with_body(
            serde_json::json!({
                "branches": [{"name": "main", "ref": "refs/heads/main", "targetCommit": sha}],
                "tags": [], "converts": [], "pullRequests": [],
            })
            .to_string(),
        )
        .create_async()
        .await;
    let page: Vec<_> = files.iter().map(|(f, x)| file_entry(f, x, lfs)).collect();
    let page = serde_json::Value::Array(page).to_string();
    server
        .mock("GET", Matcher::Regex(format!("^/api/models/{id}/tree/")))
        .with_body(&page)
        .create_async()
        .await;
    server
        .mock(
            "POST",
            Matcher::Regex(format!("^/api/models/{id}/paths-info/")),
        )
        .with_body(&page)
        .create_async()
        .await;
}

async fn hub() -> ServerGuard {
    let mut server = hub_repos().await;
    reconstructions(&mut server).await;
    server
}

async fn hub_repos() -> ServerGuard {
    let mut server = Server::new_async().await;
    let files = [("model.safetensors", FILE), ("pytorch_model.bin", PICKLE)];
    hub_repo(&mut server, REPO, SHA, &files).await;
    hub_repo(
        &mut server,
        OTHER,
        OTHER_SHA,
        &[("model.safetensors", OTHER_FILE)],
    )
    .await;
    hub_repo_with(
        &mut server,
        TAMPERED,
        TAMPERED_SHA,
        &[("model.safetensors", FILE)],
        (&"0".repeat(64), SIZE),
    )
    .await;
    hub_repo(
        &mut server,
        SPLIT,
        SPLIT_SHA,
        &[("model.safetensors", SPLIT_FILE)],
    )
    .await;
    for (id, sha) in [
        (REPO, SHA),
        (OTHER, OTHER_SHA),
        (TAMPERED, TAMPERED_SHA),
        (SPLIT, SPLIT_SHA),
    ] {
        server
            .mock(
                "GET",
                format!("/api/models/{id}/xet-read-token/{sha}").as_str(),
            )
            .with_body(
                serde_json::json!({
                    "casUrl": format!("{}/cas", server.url()),
                    "accessToken": "upstream-cas",
                    "exp": chrono::Utc::now().timestamp() + 900,
                })
                .to_string(),
            )
            .create_async()
            .await;
    }
    server
}

async fn reconstructions(server: &mut ServerGuard) {
    let doc = DOC.replace(
        &format!("https://us.aws.cdn.hf.co/xorbs/default/{XORB}?<signature removed>"),
        &format!(
            "{}/cdn/{XORB}?X-Amz-Signature=upstream-secret",
            server.url()
        ),
    );
    server
        .mock("GET", format!("/cas/v2/reconstructions/{FILE}").as_str())
        .match_header("range", Matcher::Regex("^bytes=0-".to_owned()))
        .with_body(doc)
        .create_async()
        .await;
    server
        .mock("GET", format!("/cas/v2/reconstructions/{FILE}").as_str())
        .match_header("range", Matcher::Regex("^bytes=9".to_owned()))
        .with_status(416)
        .create_async()
        .await;
}

async fn cdn(server: &mut ServerGuard, body: Vec<u8>, hits: usize) -> mockito::Mock {
    server
        .mock("GET", Matcher::Regex(format!("^/cdn/{XORB}")))
        .match_header("range", "bytes=486722-904005")
        .with_status(206)
        .with_header("content-range", "bytes 486722-904005/904006")
        .with_body(body)
        .expect(hits)
        .create_async()
        .await
}

async fn app(server: &Server, policy: HuggingfacePolicy) -> (impl TestService, Arc<ProxyService>) {
    let meta = batlehub_adapters::in_memory::NoopArtifactMetaRepository::arc();
    app_with_meta(server, policy, meta).await
}

async fn app_with_meta(
    server: &Server,
    policy: HuggingfacePolicy,
    meta: Arc<dyn batlehub_core::ports::ArtifactMetaRepository>,
) -> (impl TestService, Arc<ProxyService>) {
    app_with_fills(server, policy, meta, None).await
}

async fn app_with_fills(
    server: &Server,
    policy: HuggingfacePolicy,
    meta: Arc<dyn batlehub_core::ports::ArtifactMetaRepository>,
    fills: Option<FillCoordinator>,
) -> (impl TestService, Arc<ProxyService>) {
    app_with_defaults(server, policy, meta, fills, ConfigureAppDefaults::default()).await
}

async fn app_with_defaults(
    server: &Server,
    policy: HuggingfacePolicy,
    meta: Arc<dyn batlehub_core::ports::ArtifactMetaRepository>,
    fills: Option<FillCoordinator>,
    defaults: ConfigureAppDefaults,
) -> (impl TestService, Arc<ProxyService>) {
    let mut parts = local_registry_app_parts_with_artifact_meta(
        REG,
        "huggingface",
        RegistryMode::Proxy,
        None,
        None,
        meta,
    );
    if let Some(fills) = fills {
        let mut svc = (*parts.proxy_svc).clone();
        svc.fills = Arc::new(fills);
        parts.proxy_svc = Arc::new(svc);
    }
    let client =
        HuggingfaceRegistryClient::new(server.url(), REG, &UpstreamHttpOptions::default()).unwrap();
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        hot.registries
            .insert(REG.to_owned(), Arc::new(client) as Arc<dyn RegistryClient>);
        hot.huggingface.insert(REG.to_owned(), policy);
        hot.grants.insert(REG.to_owned(), Arc::new(grants()));
        hot.signed_url = Some(Arc::new(SignedUrlService::new(SECRET, vec![], 300)));
    }
    let svc = Arc::clone(&parts.proxy_svc);
    let app = build_local_registry_app_with_defaults(
        parts,
        batlehub_web::CargoIndexMap::default(),
        defaults,
    )
    .await;
    (app, svc)
}

fn get(uri: &str, token: Option<&str>) -> TestRequest {
    let req = TestRequest::get().uri(uri);
    match token {
        Some(t) => req.insert_header(("Authorization", format!("Bearer {t}"))),
        None => req,
    }
}

fn header<'a>(resp: &'a actix_web::dev::ServiceResponse, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

fn local(url: &str) -> String {
    url.get(url.find("/proxy/").expect("an instance URL")..)
        .expect("path")
        .to_owned()
}

async fn cas_token(app: &impl TestService, id: &str, sha: &str) -> String {
    let uri = format!("/proxy/{REG}/api/models/{id}/xet-read-token/{sha}");
    let resp = call_service(app, get(&uri, Some(USER_TOKEN)).to_request()).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    body["accessToken"].as_str().expect("token").to_owned()
}

fn reconstruction(file: &str, token: &str, range: &str) -> actix_http::Request {
    get(
        &format!("/proxy/{REG}/_xet/v2/reconstructions/{file}"),
        Some(token),
    )
    .insert_header(("Range", range))
    .to_request()
}

async fn xorb_url(app: &impl TestService) -> String {
    let token = cas_token(app, REPO, SHA).await;
    let resp = call_service(app, reconstruction(FILE, &token, "bytes=0-1023")).await;
    assert_eq!(resp.status(), 200);
    let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    local(doc["xorbs"][XORB][0]["url"].as_str().expect("url"))
}

#[actix_web::test]
async fn a_large_file_is_offered_xet_on_head_and_a_small_one_is_not() {
    let server = hub().await;
    let (app, _) = app(&server, policy()).await;
    let head = |at| {
        TestRequest::default()
            .method(actix_web::http::Method::HEAD)
            .uri(&format!(
                "/proxy/{REG}/{REPO}/resolve/{SHA}/model.safetensors"
            ))
            .insert_header(("Authorization", bearer(at)))
            .to_request()
    };
    let resp = call_service(&app, head(USER_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-xet-hash"), Some(FILE));
    let link = header(&resp, "link").expect("Link");
    assert!(
        link.ends_with(&format!(
            "/proxy/{REG}/api/models/{REPO}/xet-read-token/{SHA}>; rel=\"xet-auth\""
        )),
        "{link}"
    );

    let mut small = policy();
    small.xet_above_bytes = HuggingfacePolicy::HTTP_CEILING_BYTES;
    let (app, _) = self::app(&server, small).await;
    let resp = call_service(&app, head(USER_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-xet-hash"), None);
    assert_eq!(header(&resp, "link"), None);
}

#[actix_web::test]
async fn a_xet_file_above_the_s3_part_ceiling_is_offered_on_s3() {
    let mut server = Server::new_async().await;
    let huge = 100_000_000_000;
    hub_repo_with(
        &mut server,
        REPO,
        SHA,
        &[("model.safetensors", FILE)],
        (LFS_OID, huge),
    )
    .await;
    let (app, svc) = app(&server, policy()).await;
    {
        let mut hot = svc.hot.write().await;
        hot.s3_registries.insert(REG.to_owned());
        hot.registry_artifact_limits
            .insert(REG.to_owned(), 500_000_000_000);
    }
    let resp = call_service(
        &app,
        TestRequest::default()
            .method(actix_web::http::Method::HEAD)
            .uri(&format!(
                "/proxy/{REG}/{REPO}/resolve/{SHA}/model.safetensors"
            ))
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-xet-hash"), Some(FILE));
}

#[actix_web::test]
async fn the_read_token_is_in_headers_and_body_and_stored_hashed() {
    let server = hub().await;
    let (app, svc) = app(&server, policy()).await;
    let uri = format!("/proxy/{REG}/api/models/{REPO}/xet-read-token/main");
    let resp = call_service(&app, get(&uri, None).to_request()).await;
    assert!(matches!(resp.status().as_u16(), 401 | 403), "anonymous");

    let resp = call_service(&app, get(&uri, Some(USER_TOKEN)).to_request()).await;
    assert_eq!(resp.status(), 200);
    let in_header = header(&resp, "x-xet-access-token")
        .expect("header")
        .to_owned();
    let cas_header = header(&resp, "x-xet-cas-url").expect("header").to_owned();
    let exp_header = header(&resp, "x-xet-token-expiration")
        .expect("header")
        .to_owned();
    let body: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    assert_eq!(body["accessToken"], in_header.as_str());
    assert_eq!(body["casUrl"], cas_header.as_str());
    assert!(
        cas_header.ends_with(&format!("/proxy/{REG}/_xet")),
        "{cas_header}"
    );
    assert_eq!(body["exp"].to_string(), exp_header);
    assert_eq!(in_header.len(), 64);

    let store = svc.hot.read().await.huggingface_hosted.clone();
    let row = store
        .cas_token(&hash_upload_token(&in_header), std::time::Duration::ZERO)
        .await
        .unwrap()
        .expect("stored by its hash");
    assert_eq!((row.repository.as_str(), row.commit.as_str()), (REPO, SHA));
    assert!(store
        .cas_token(&in_header, std::time::Duration::ZERO)
        .await
        .unwrap()
        .is_none());
}

#[actix_web::test]
async fn the_reconstruction_is_relayed_with_every_xorb_url_on_this_instance() {
    let server = hub().await;
    let (app, _) = app(&server, policy()).await;
    let token = cas_token(&app, REPO, SHA).await;
    let resp = call_service(&app, reconstruction(FILE, &token, "bytes=0-1023")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-xet-file-size"), Some("453864"));
    let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    assert_eq!(doc["terms"][0]["hash"], XORB);
    let fetches = doc["xorbs"][XORB].as_array().expect("fetches");
    assert_eq!(fetches.len(), 1);
    let url = fetches[0]["url"].as_str().expect("url");
    let ours = format!("/proxy/{REG}/_xet/xorbs/{XORB}/{RANGE}?token={token}&exp=");
    assert!(local(url).starts_with(&ours), "{url}");
    assert!(url.contains("&sig="), "{url}");
    assert!(
        !doc.to_string().contains("upstream-secret"),
        "an upstream URL leaked"
    );
    assert_eq!(fetches[0]["ranges"][0]["bytes"]["start"], 486_722);

    let resp = call_service(&app, reconstruction(FILE, &token, "bytes=900000-900001")).await;
    assert_eq!(resp.status(), 416);
}

#[actix_web::test]
async fn a_reconstruction_out_of_scope_or_policy_is_403_never_404() {
    let server = hub().await;
    let (app, _) = app(&server, policy()).await;
    let token = cas_token(&app, REPO, SHA).await;
    let other = cas_token(&app, OTHER, OTHER_SHA).await;
    for (file, token, why) in [
        (OTHER_FILE, &token, "another repository's file"),
        (FILE, &other, "a token of another repository"),
        (PICKLE, &token, "a file pickle = \"deny\" filters out"),
        (&"3".repeat(64), &token, "no file of the commit"),
    ] {
        let resp = call_service(&app, reconstruction(file, token, "bytes=0-1023")).await;
        assert_eq!(resp.status(), 403, "{why}");
    }
    let resp = call_service(&app, reconstruction(FILE, "not-issued", "bytes=0-1023")).await;
    assert_eq!(resp.status(), 401);
    let v1 = format!("/proxy/{REG}/_xet/v1/reconstructions/{FILE}");
    let resp = call_service(&app, get(&v1, Some(&token)).to_request()).await;
    assert_eq!(resp.status(), 404);

    let mut narrow = policy();
    narrow.path_allow = vec![glob::Pattern::new("*.json").unwrap()];
    let (app, _) = self::app(&server, narrow).await;
    let token = cas_token(&app, REPO, SHA).await;
    let resp = call_service(&app, reconstruction(FILE, &token, "bytes=0-1023")).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn a_xorb_range_is_fetched_once_then_served_from_the_cache() {
    let mut server = hub().await;
    let cdn = cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let (app, svc) = app(&server, policy()).await;
    let url = xorb_url(&app).await;
    for _ in 0..2 {
        let resp = call_service(&app, get(&url, None).to_request()).await;
        assert_eq!(resp.status(), 206);
        assert_eq!(
            header(&resp, "content-range"),
            Some("bytes 486722-904005/*")
        );
        assert_eq!(read_body(resp).await.as_ref(), XORB_BYTES);
    }
    cdn.assert_async().await;
    let key = format!("artifact:{REG}/hf-xet/{XORB}/{RANGE}");
    assert!(svc.storage.exists(&key).await.unwrap());

    let part = get(&url, None)
        .insert_header(("Range", "bytes=486722-486729"))
        .to_request();
    let resp = call_service(&app, part).await;
    assert_eq!(resp.status(), 206);
    assert_eq!(read_body(resp).await.as_ref(), &XORB_BYTES[..8]);
    let past = get(&url, None)
        .insert_header(("Range", "bytes=486722-904006"))
        .to_request();
    assert_eq!(call_service(&app, past).await.status(), 416);
}

#[actix_web::test]
async fn a_corrupt_upstream_range_is_refused_and_not_stored() {
    let mut server = hub().await;
    let mut corrupt = XORB_BYTES.to_vec();
    corrupt[0] = 7; // the first chunk header's version
    let cdn = server
        .mock("GET", Matcher::Regex(format!("^/cdn/{XORB}")))
        .match_header("range", "bytes=486722-904005")
        .with_status(206)
        .with_header("content-range", "bytes 486722-904005/904006")
        .with_body(corrupt)
        .expect_at_least(2)
        .create_async()
        .await;
    let (app, svc) = app(&server, policy()).await;
    let url = xorb_url(&app).await;
    for _ in 0..2 {
        let resp = call_service(&app, get(&url, None).to_request()).await;
        assert_eq!(resp.status(), 502);
    }
    cdn.assert_async().await;
    let key = format!("artifact:{REG}/hf-xet/{XORB}/{RANGE}");
    assert!(!svc.storage.exists(&key).await.unwrap());
}

#[actix_web::test]
async fn a_forged_or_expired_xorb_url_is_403() {
    let mut server = hub().await;
    cdn(&mut server, XORB_BYTES.to_vec(), 0).await;
    let (app, _) = app(&server, policy()).await;
    let url = xorb_url(&app).await;
    let (path, query) = url.split_once('?').expect("query");
    let token = query
        .split('&')
        .find_map(|p| p.strip_prefix("token="))
        .expect("token");
    let forged = [
        url.replace("&sig=", "&sig=A"),
        url.replace(RANGE, "486722-904004"),
        format!("{path}?token={token}&exp=1&sig=x"),
    ];
    for u in forged {
        assert_eq!(
            call_service(&app, get(&u, None).to_request())
                .await
                .status(),
            403,
            "{u}"
        );
    }
    let exp = chrono::Utc::now().timestamp() - 1;
    let sig = SignedUrlService::new(SECRET, vec![], 300).sign_xorb(&XorbUrl {
        registry: REG,
        token_id: &hash_upload_token(token),
        xorb: XORB,
        start: 486_722,
        end: 904_005,
        exp,
        held_for: "",
    });
    let expired = format!("{path}?token={token}&exp={exp}&sig={sig}");
    assert_eq!(
        call_service(&app, get(&expired, None).to_request())
            .await
            .status(),
        403
    );
}

/// Heavy case 26: xorb URLs must outlive the CAS token, as the Hub's do.
#[actix_web::test]
async fn a_xorb_url_is_served_after_its_cas_token_expired() {
    let mut server = hub().await;
    cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let (app, svc) = app(&server, policy()).await;
    let token = cas_token(&app, REPO, SHA).await;
    let resp = call_service(&app, reconstruction(FILE, &token, "bytes=0-1023")).await;
    assert_eq!(resp.status(), 200);
    let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    let url = local(doc["xorbs"][XORB][0]["url"].as_str().expect("url"));
    let exp: i64 = url
        .split('&')
        .find_map(|p| p.strip_prefix("exp="))
        .and_then(|e| e.parse().ok())
        .expect("exp");
    let now = chrono::Utc::now().timestamp();
    assert!(exp >= now + 49 * 60, "the URL lives {} s", exp - now);

    let store = svc.hot.read().await.huggingface_hosted.clone();
    let hash = hash_upload_token(&token);
    let mut row = store
        .cas_token(&hash, std::time::Duration::ZERO)
        .await
        .unwrap()
        .expect("issued");
    row.expires_at = chrono::Utc::now() - chrono::Duration::minutes(1);
    store.issue_cas_token(&row).await.unwrap();

    let resp = call_service(&app, reconstruction(FILE, &token, "bytes=0-1023")).await;
    assert_eq!(resp.status(), 401, "the token itself is not extended");
    let resp = call_service(&app, get(&url, None).to_request()).await;
    assert_eq!(resp.status(), 206);
    assert_eq!(read_body(resp).await.as_ref(), XORB_BYTES);
}

#[actix_web::test]
async fn a_cas_token_is_its_holder_and_a_blocked_holder_is_refused() {
    use batlehub_core::ports::UserBlockRepository;
    let mut server = hub().await;
    cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let blocks = Arc::new(batlehub_adapters::db::InMemoryUserBlockRepository::new())
        as Arc<dyn UserBlockRepository>;
    let meta = batlehub_adapters::in_memory::NoopArtifactMetaRepository::arc();
    let defaults = ConfigureAppDefaults {
        user_block_repo: Arc::clone(&blocks),
        ..Default::default()
    };
    let (app, svc) = app_with_defaults(&server, policy(), meta, None, defaults).await;
    let token = cas_token(&app, REPO, SHA).await;
    let url = {
        let resp = call_service(&app, reconstruction(FILE, &token, "bytes=0-1023")).await;
        assert_eq!(resp.status(), 200);
        let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
        local(doc["xorbs"][XORB][0]["url"].as_str().expect("url"))
    };

    let holder = |req: TestRequest| {
        let req = req
            .app_data(actix_web::web::Data::new(Arc::clone(&svc)))
            .to_http_request();
        async move {
            batlehub_web::handlers::proxy::huggingface::xet::cas_identity(&req)
                .await
                .unwrap()
                .user_id
        }
    };
    let bearer = format!("/proxy/{REG}/_xet/v2/reconstructions/{FILE}");
    assert_eq!(
        holder(get(&bearer, Some(&token))).await.as_deref(),
        Some("user-1")
    );
    assert_eq!(holder(get(&url, None)).await.as_deref(), Some("user-1"));
    assert_eq!(holder(get(&bearer, Some("not-issued"))).await, None);

    blocks.block("user-1", "admin", None).await.unwrap();
    let resp = call_service(&app, reconstruction(FILE, &token, "bytes=0-1023")).await;
    assert_eq!(resp.status(), 403);
    let resp = call_service(&app, get(&url, None).to_request()).await;
    assert_eq!(resp.status(), 403);
}

/// §6.4, §14 q33
#[actix_web::test]
async fn no_cas_token_reaches_a_log_line() {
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
    tracing::info!("capture-probe");

    let mut server = hub().await;
    cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let (app, _) = app(&server, policy()).await;
    let url = xorb_url(&app).await;
    let resp = call_service(&app, get(&url, None).to_request()).await;
    assert_eq!(resp.status(), 206);
    let token = url
        .split("token=")
        .nth(1)
        .and_then(|t| t.split('&').next())
        .expect("token")
        .to_owned();
    let log = String::from_utf8(buf.0.lock().expect("lock").clone()).expect("utf-8");
    // Not the fill's own `debug!`: tracing caches a callsite's interest process-wide.
    assert!(log.contains("capture-probe"), "the capture works: {log}");
    assert!(!log.contains(&token), "a CAS token reached the log");
    assert!(
        !log.contains("upstream-secret"),
        "an upstream xorb URL reached the log"
    );
}

async fn final_block_url(app: &impl TestService, id: &str, sha: &str) -> String {
    let token = cas_token(app, id, sha).await;
    let resp = call_service(app, reconstruction(FILE, &token, "bytes=0-453863")).await;
    assert_eq!(resp.status(), 200);
    let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    local(doc["xorbs"][XORB][0]["url"].as_str().expect("url"))
}

#[actix_web::test]
async fn a_whole_file_read_waits_for_the_pass_and_the_verdict_is_recorded() {
    let mut server = hub().await;
    let cdn = cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let (app, svc) = app(&server, policy()).await;
    let url = final_block_url(&app, REPO, SHA).await;
    assert!(url.contains(&format!("&file={FILE}&sig=")), "{url}");

    let resp = call_service(&app, get(&url, None).to_request()).await;
    assert_eq!(resp.status(), 206);
    assert_eq!(read_body(resp).await.as_ref(), XORB_BYTES);
    let store = svc.hot.read().await.huggingface_hosted.clone();
    let pass = store
        .file_pass(REG, FILE)
        .await
        .unwrap()
        .expect("a pass ran");
    assert_eq!(pass.verdict, Some(HfPassVerdict::Verified));
    let pass = audited(&svc, FILE).await;
    assert_eq!(pass.audit_verdict, Some(HfPassVerdict::Verified));

    let token = cas_token(&app, REPO, SHA).await;
    let resp = call_service(&app, reconstruction(FILE, &token, "bytes=0-453863")).await;
    let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    let url = doc["xorbs"][XORB][0]["url"].as_str().expect("url");
    assert!(!url.contains("&file="), "{url}");
    assert!(store
        .xet_terms(REG, FILE, "0-453863")
        .await
        .unwrap()
        .is_some_and(|t| !t.contains("upstream-secret")));

    let resp = call_service(&app, get(&local(url), None).to_request()).await;
    assert_eq!(resp.status(), 206, "served from the range cache");
    cdn.assert_async().await;
}

async fn audited(svc: &ProxyService, file: &str) -> batlehub_core::ports::HfFilePass {
    let store = svc.hot.read().await.huggingface_hosted.clone();
    for _ in 0..200 {
        if let Some(p) = store.file_pass(REG, file).await.unwrap() {
            if p.audit_verdict.is_some() {
                return p;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the audit of {file} did not end");
}

#[actix_web::test]
async fn a_file_that_does_not_hash_to_its_oid_is_purged_by_the_audit() {
    let mut server = hub().await;
    let cdn = cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let (app, svc) = app(&server, policy()).await;
    let url = final_block_url(&app, TAMPERED, TAMPERED_SHA).await;
    let unheld = url.replace(&format!("&file={FILE}"), "");
    assert_eq!(
        call_service(&app, get(&unheld, None).to_request())
            .await
            .status(),
        403
    );

    let pass = audited(&svc, FILE).await;
    assert_eq!(
        (pass.verdict, pass.audit_verdict),
        (Some(HfPassVerdict::Mismatch), Some(HfPassVerdict::Mismatch))
    );
    let key = format!("artifact:{REG}/hf-xet/{XORB}/{RANGE}");
    assert!(!svc.storage.exists(&key).await.unwrap(), "ranges purged");

    let resp = call_service(
        &app,
        get("/api/v1/admin/integrity", Some(ADMIN_TOKEN)).to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let tab: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    let row = &tab["items"][0];
    assert_eq!(row["state"], "sha256_mismatch", "{tab}");
    assert_eq!(
        (
            row["repository"].as_str(),
            row["commit"].as_str(),
            row["file"].as_str()
        ),
        (
            Some(TAMPERED),
            Some(TAMPERED_SHA),
            Some("model.safetensors")
        ),
        "{tab}"
    );
    let resp = call_service(
        &app,
        get("/api/v1/admin/integrity", Some(USER_TOKEN)).to_request(),
    )
    .await;
    assert_eq!(resp.status(), 403);

    // Heavy case 23: ranges staged after the purge outlived it.
    let token = cas_token(&app, TAMPERED, TAMPERED_SHA).await;
    let resp = call_service(&app, reconstruction(FILE, &token, "bytes=0-1023")).await;
    assert_eq!(resp.status(), 502);
    let resp = call_service(&app, get(&url, None).to_request()).await;
    assert_eq!(resp.status(), 502);
    assert!(!svc.storage.exists(&key).await.unwrap());
    cdn.assert_async().await;
}

#[actix_web::test]
async fn a_file_that_does_not_hash_to_its_xet_hash_fails_the_pass() {
    let mut server = hub().await;
    let doc = DOC.replace(
        &format!("https://us.aws.cdn.hf.co/xorbs/default/{XORB}?<signature removed>"),
        &format!(
            "{}/cdn/{XORB}?X-Amz-Signature=upstream-secret",
            server.url()
        ),
    );
    server
        .mock(
            "GET",
            format!("/cas/v2/reconstructions/{OTHER_FILE}").as_str(),
        )
        .with_body(doc)
        .create_async()
        .await;
    let cdn = cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let (_app, svc) = app(&server, policy()).await;
    let verdict = svc
        .hf_xet_file_pass(REG, (OTHER, OTHER_SHA), OTHER_FILE)
        .await
        .expect("the pass ends");
    assert_eq!(verdict, Some(HfPassVerdict::Mismatch));
    let store = svc.hot.read().await.huggingface_hosted.clone();
    let pass = store
        .file_pass(REG, OTHER_FILE)
        .await
        .unwrap()
        .expect("row");
    assert_eq!(
        (pass.verdict, pass.audit_verdict),
        (Some(HfPassVerdict::Mismatch), None)
    );
    let key = format!("artifact:{REG}/hf-xet/{XORB}/{RANGE}");
    assert!(!svc.storage.exists(&key).await.unwrap(), "ranges purged");
    cdn.assert_async().await;
}

fn split_fixture() -> ((u64, u64), (u64, u64), u64) {
    use batlehub_core::services::protocols::huggingface::chunk;
    let (mut at, mut idx, mut cut, mut first_len) = (0usize, 0, 0usize, 0u64);
    while at < XORB_BYTES.len() {
        let h: &[u8; chunk::CHUNK_HEADER_LEN] = XORB_BYTES[at..at + chunk::CHUNK_HEADER_LEN]
            .try_into()
            .unwrap();
        let header = chunk::parse_header(h).unwrap();
        if idx < 4 {
            first_len += u64::from(header.uncompressed_len);
        }
        at += chunk::CHUNK_HEADER_LEN + header.compressed_len as usize;
        idx += 1;
        if idx == 4 {
            cut = at;
        }
    }
    let base = 486_722u64;
    let a = (base, base + cut as u64 - 1);
    let b = (base + cut as u64, 904_005);
    (a, b, first_len)
}

fn split_doc(server: &ServerGuard, terms: &[(u64, u64, u32, u32, u64)]) -> String {
    let doc_terms: Vec<_> = terms
        .iter()
        .map(|(_, _, s, e, len)| {
            serde_json::json!({"hash": XORB, "unpacked_length": len, "range": {"start": s, "end": e}})
        })
        .collect();
    let fetches: Vec<_> = terms
        .iter()
        .map(|(bs, be, s, e, _)| {
            serde_json::json!({
                "url": format!("{}/cdn/{XORB}?X-Amz-Signature=upstream-secret", server.url()),
                "ranges": [{"chunks": {"start": s, "end": e}, "bytes": {"start": bs, "end": be}}],
            })
        })
        .collect();
    serde_json::json!({"offset_into_first_range": 0, "terms": doc_terms, "xorbs": {XORB: fetches}})
        .to_string()
}

#[actix_web::test]
async fn only_the_last_term_of_a_final_block_is_held() {
    let mut server = hub_repos().await;
    let ((a0, a1), (b0, b1), first_len) = split_fixture();
    let whole = split_doc(
        &server,
        &[
            (a0, a1, 13, 17, first_len),
            (b0, b1, 17, 21, SIZE - first_len),
        ],
    );
    server
        .mock(
            "GET",
            format!("/cas/v2/reconstructions/{SPLIT_FILE}").as_str(),
        )
        .with_body(whole)
        .create_async()
        .await;
    let (app, _svc) = app(&server, policy()).await;
    let token = cas_token(&app, SPLIT, SPLIT_SHA).await;
    let range = format!("bytes=0-{}", SIZE - 1);
    let resp = call_service(&app, reconstruction(SPLIT_FILE, &token, &range)).await;
    assert_eq!(resp.status(), 200);
    let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    let urls: Vec<_> = doc["xorbs"][XORB]
        .as_array()
        .expect("fetches")
        .iter()
        .map(|f| f["url"].as_str().expect("url").to_owned())
        .collect();
    assert_eq!(urls.len(), 2, "{urls:?}");
    assert!(
        urls[0].contains(&format!("/{a0}-{a1}?")) && !urls[0].contains("&file="),
        "{urls:?}"
    );
    assert!(
        urls[1].contains(&format!("/{b0}-{b1}?"))
            && urls[1].contains(&format!("&file={SPLIT_FILE}&sig=")),
        "{urls:?}"
    );
}

#[actix_web::test]
async fn an_interrupted_pass_resumes_from_its_checkpoint() {
    let mut server = hub_repos().await;
    let ((a0, a1), (b0, b1), first_len) = split_fixture();
    let cut = (a1 - a0 + 1) as usize;
    let second_len = SIZE - first_len;
    let whole = split_doc(
        &server,
        &[(a0, a1, 13, 17, first_len), (b0, b1, 17, 21, second_len)],
    );
    let tail = split_doc(&server, &[(b0, b1, 17, 21, second_len)]);
    let path = format!("/cas/v2/reconstructions/{SPLIT_FILE}");
    let from_zero = server
        .mock("GET", path.as_str())
        .match_header("range", Matcher::Regex("^bytes=0-".to_owned()))
        .with_body(whole)
        .expect(1)
        .create_async()
        .await;
    let from_cut = server
        .mock("GET", path.as_str())
        .match_header("range", format!("bytes={first_len}-{}", SIZE - 1).as_str())
        .with_body(tail)
        .expect(1)
        .create_async()
        .await;
    let cdn_range = |s: u64, e: u64| format!("bytes={s}-{e}");
    let first = server
        .mock("GET", Matcher::Regex(format!("^/cdn/{XORB}")))
        .match_header("range", cdn_range(a0, a1).as_str())
        .with_status(206)
        .with_header("content-range", &format!("bytes {a0}-{a1}/904006"))
        .with_body(&XORB_BYTES[..cut])
        .expect(1)
        .create_async()
        .await;
    let broken = server
        .mock("GET", Matcher::Regex(format!("^/cdn/{XORB}")))
        .match_header("range", cdn_range(b0, b1).as_str())
        .with_status(500)
        .create_async()
        .await;
    let (_app, svc) = app(&server, policy()).await;
    let store = svc.hot.read().await.huggingface_hosted.clone();

    assert!(svc
        .hf_xet_file_pass(REG, (SPLIT, SPLIT_SHA), SPLIT_FILE)
        .await
        .is_err());
    let cp = store
        .file_pass(REG, SPLIT_FILE)
        .await
        .unwrap()
        .expect("row");
    assert_eq!(cp.offset, first_len, "the first term's bytes were kept");
    assert!(cp.sha_state.is_some() && cp.verdict.is_none());

    broken.remove_async().await;
    server
        .mock("GET", Matcher::Regex(format!("^/cdn/{XORB}")))
        .match_header("range", cdn_range(b0, b1).as_str())
        .with_status(206)
        .with_header("content-range", &format!("bytes {b0}-{b1}/904006"))
        .with_body(&XORB_BYTES[cut..])
        .expect(1)
        .create_async()
        .await;
    let verdict = svc
        .hf_xet_file_pass(REG, (SPLIT, SPLIT_SHA), SPLIT_FILE)
        .await
        .expect("the pass ends");
    assert_eq!(verdict, Some(HfPassVerdict::Verified));
    from_zero.assert_async().await;
    from_cut.assert_async().await;
    first.assert_async().await;
}

// RFC 0058 §5.4.2 row 5, §6.4

#[actix_web::test]
async fn telemetry_is_absorbed_capped_and_absent_without_a_huggingface_registry() {
    let server = hub().await;
    let (app, svc) = app(&server, policy()).await;
    let post = |body: Vec<u8>| {
        TestRequest::post()
            .uri("/v1/telemetry")
            .insert_header(("Authorization", "Bearer a-cas-token"))
            .insert_header(("content-type", "application/json"))
            .set_payload(body)
            .to_request()
    };
    let resp = call_service(&app, post(b"{\"transfer\":1}".to_vec())).await;
    assert_eq!(resp.status(), 204);
    assert!(
        resp.response()
            .extensions()
            .get::<batlehub_web::middleware::auth::CredentialRejected>()
            .is_none(),
        "the CAS token it carries is not a rejected credential"
    );
    let resp = call_service(&app, post(vec![b'x'; 64 * 1024 + 1])).await;
    assert_eq!(resp.status(), 413);

    svc.hot.write().await.huggingface.clear();
    let resp = call_service(&app, post(b"{}".to_vec())).await;
    assert_eq!(resp.status(), 404);
}

/// L6
#[actix_web::test]
async fn a_xorb_range_is_counted_and_evicted_by_the_size_cap() {
    use batlehub_adapters::in_memory::InMemoryArtifactMetaRepository;
    use batlehub_core::ports::{ArtifactCacheMeta, ArtifactInventory};
    use batlehub_core::services::eviction::{EvictionConfig, EvictionReport, EvictionService};

    let mut server = hub().await;
    let cdn = cdn(&mut server, XORB_BYTES.to_vec(), 2).await;
    let meta = InMemoryArtifactMetaRepository::arc();
    let (app, svc) = app_with_meta(&server, policy(), meta.clone()).await;
    let url = xorb_url(&app).await;
    let read = || async {
        let resp = call_service(&app, get(&url, None).to_request()).await;
        assert_eq!(resp.status(), 206);
        assert_eq!(read_body(resp).await.as_ref(), XORB_BYTES);
    };
    read().await;

    let key = format!("artifact:{REG}/hf-xet/{XORB}/{RANGE}");
    let rows = meta.list_artifacts(REG).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].artifact_key, key);
    assert_eq!(rows[0].package_name, format!("xet:{XORB}"));
    assert_eq!(rows[0].size_bytes, Some(XORB_BYTES.len() as u64));
    assert_eq!(
        meta.total_size_bytes(REG).await.unwrap(),
        XORB_BYTES.len() as u64
    );
    assert!(meta
        .list_package_artifacts(REG, REPO)
        .await
        .unwrap()
        .is_empty());

    let eviction = EvictionService::new(
        meta.clone(),
        Arc::clone(&svc.storage),
        EvictionConfig {
            max_size_bytes: Some(1),
            registry: REG.to_owned(),
            ..Default::default()
        },
    );
    let evicted = eviction
        .run_lru_size_cap(&mut EvictionReport::live())
        .await
        .unwrap();
    assert_eq!(evicted, 1);
    assert!(!svc.storage.exists(&key).await.unwrap());
    assert!(meta.list_artifacts(REG).await.unwrap().is_empty());

    read().await;
    assert_eq!(meta.list_artifacts(REG).await.unwrap().len(), 1);
    cdn.assert_async().await;
}

/// §7.6
#[actix_web::test]
async fn a_xet_download_is_audited_once_per_token_and_file() {
    use batlehub_core::entities::{AccessAction, EventFilter};

    let mut server = hub().await;
    server
        .mock("GET", format!("/cas/v2/reconstructions/{FILE}").as_str())
        .match_header("range", Matcher::Regex("^bytes=1024-".to_owned()))
        .with_body(DOC)
        .create_async()
        .await;
    let (app, svc) = app(&server, policy()).await;
    let token = cas_token(&app, REPO, SHA).await;
    for range in ["bytes=0-1023", "bytes=0-1023", "bytes=1024-453863"] {
        let resp = call_service(&app, reconstruction(FILE, &token, range)).await;
        assert_eq!(resp.status(), 200, "{range}");
    }
    svc.repo.flush_access_events().await;
    let downloads = || async {
        svc.repo
            .list_events(EventFilter {
                actions: vec![AccessAction::Download],
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap()
    };
    let events = downloads().await;
    assert_eq!(events.len(), 1, "{events:?}");
    let pkg = events[0].package_id.as_ref().expect("a package");
    assert_eq!((pkg.name.as_str(), pkg.version.as_str()), (REPO, SHA));
    assert_eq!(pkg.artifact.as_deref(), Some("model.safetensors"));
    assert!(events[0].user_id.is_some(), "{events:?}");

    let token = cas_token(&app, REPO, SHA).await;
    let resp = call_service(&app, reconstruction(FILE, &token, "bytes=0-1023")).await;
    assert_eq!(resp.status(), 200);
    svc.repo.flush_access_events().await;
    assert_eq!(downloads().await.len(), 2);
}

/// Heavy case 24: a malformed final-block range is `mismatch`, not a pass retried while held requests wait.
#[actix_web::test]
async fn a_malformed_final_block_range_fails_the_pass_and_is_not_held() {
    let mut server = hub().await;
    let mut corrupt = XORB_BYTES.to_vec();
    corrupt[0] = 7;
    server
        .mock("GET", Matcher::Regex(format!("^/cdn/{XORB}")))
        .match_header("range", "bytes=486722-904005")
        .with_status(206)
        .with_header("content-range", "bytes 486722-904005/904006")
        .with_body(corrupt)
        .create_async()
        .await;
    let (app, svc) = app(&server, policy()).await;
    let url = final_block_url(&app, REPO, SHA).await;
    let started = std::time::Instant::now();
    let resp = call_service(&app, get(&url, None).to_request()).await;
    assert_eq!(resp.status(), 502);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "held"
    );
    let store = svc.hot.read().await.huggingface_hosted.clone();
    let mut verdict = None;
    for _ in 0..100 {
        verdict = store
            .file_pass(REG, FILE)
            .await
            .unwrap()
            .and_then(|p| p.verdict);
        if verdict.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(verdict, Some(HfPassVerdict::Mismatch));
    let key = format!("artifact:{REG}/hf-xet/{XORB}/{RANGE}");
    assert!(!svc.storage.exists(&key).await.unwrap());
}

fn chunk_spans() -> Vec<std::ops::Range<usize>> {
    use batlehub_core::services::protocols::huggingface::chunk;
    let (mut at, mut spans) = (0usize, Vec::new());
    while at < XORB_BYTES.len() {
        let h: &[u8; chunk::CHUNK_HEADER_LEN] = XORB_BYTES[at..at + chunk::CHUNK_HEADER_LEN]
            .try_into()
            .unwrap();
        let end =
            at + chunk::CHUNK_HEADER_LEN + chunk::parse_header(h).unwrap().compressed_len as usize;
        spans.push(at..end);
        at = end;
    }
    spans
}

#[actix_web::test]
async fn an_evicted_range_of_a_verified_file_is_restaged_only_with_its_verified_chunks() {
    let mut server = hub().await;
    let first = cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let (app, svc) = app(&server, policy()).await;
    let url = final_block_url(&app, REPO, SHA).await;
    assert_eq!(
        call_service(&app, get(&url, None).to_request())
            .await
            .status(),
        206
    );
    assert_eq!(
        audited(&svc, FILE).await.audit_verdict,
        Some(HfPassVerdict::Verified)
    );
    first.assert_async().await;
    first.remove_async().await;

    let key = format!("artifact:{REG}/hf-xet/{XORB}/{RANGE}");
    svc.storage.delete(&key).await.unwrap();
    let spans = chunk_spans();
    let swapped = [
        &XORB_BYTES[spans[1].clone()],
        &XORB_BYTES[spans[0].clone()],
        &XORB_BYTES[spans[1].end..],
    ]
    .concat();
    assert_eq!(swapped.len(), XORB_BYTES.len());
    let forged = cdn(&mut server, swapped, 1).await;
    let url = xorb_url(&app).await;
    assert_eq!(
        call_service(&app, get(&url, None).to_request())
            .await
            .status(),
        502
    );
    assert!(!svc.storage.exists(&key).await.unwrap(), "not stored");
    forged.assert_async().await;
}

#[actix_web::test]
async fn a_malformed_range_in_the_audit_is_retried_not_a_final_mismatch() {
    use batlehub_core::ports::HfPassOrigin;
    let mut server = hub().await;
    let mut corrupt = XORB_BYTES.to_vec();
    corrupt[0] = 7;
    let bad = cdn(&mut server, corrupt, 1).await;
    let (_app, svc) = app(&server, policy()).await;
    let store = svc.hot.read().await.huggingface_hosted.clone();
    let ttl = std::time::Duration::from_secs(60);
    store
        .take_file_pass(REG, FILE, "seed", ttl, &HfPassOrigin::default())
        .await
        .unwrap()
        .expect("taken");
    assert!(store
        .finish_file_pass(REG, FILE, "seed", HfPassVerdict::Verified)
        .await
        .unwrap());

    assert!(svc.hf_xet_file_pass(REG, (REPO, SHA), FILE).await.is_err());
    let pass = store.file_pass(REG, FILE).await.unwrap().expect("row");
    assert_eq!(
        (pass.verdict, pass.audit_verdict),
        (Some(HfPassVerdict::Verified), None)
    );
    bad.assert_async().await;
    bad.remove_async().await;

    let good = cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let verdict = svc
        .hf_xet_file_pass(REG, (REPO, SHA), FILE)
        .await
        .expect("ends");
    assert_eq!(verdict, Some(HfPassVerdict::Verified));
    let pass = store.file_pass(REG, FILE).await.unwrap().expect("row");
    assert_eq!(pass.audit_verdict, Some(HfPassVerdict::Verified));
    good.assert_async().await;
}

#[actix_web::test]
async fn a_range_fill_waiting_for_a_permit_keeps_its_lease_and_its_follower() {
    use batlehub_core::ports::InMemoryFillLeases;
    use batlehub_core::services::transfer_budget::{TransferBudget, TransferClass};
    let mut server = hub().await;
    let cdn = cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let leases = InMemoryFillLeases::with_ttl(std::time::Duration::from_millis(300));
    let fills = FillCoordinator::new(Arc::new(leases), "local".to_owned())
        .with_budget(TransferBudget::new(1));
    let meta = batlehub_adapters::in_memory::NoopArtifactMetaRepository::arc();
    let (app, svc) = app_with_fills(&server, policy(), meta, Some(fills)).await;
    let url = xorb_url(&app).await;
    let held = svc
        .fills
        .budget()
        .acquire(TransferClass::Xet, "someone")
        .await
        .unwrap();
    let release = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        drop(held);
    };
    let (a, b, ()) = futures::join!(
        call_service(&app, get(&url, None).to_request()),
        call_service(&app, get(&url, None).to_request()),
        release,
    );
    assert_eq!((a.status().as_u16(), b.status().as_u16()), (206, 206));
    cdn.assert_async().await;
}

#[actix_web::test]
async fn a_pass_over_ranges_it_staged_itself_verifies_from_the_fills_chunk_hashes() {
    let mut server = hub().await;
    let cdn = cdn(&mut server, XORB_BYTES.to_vec(), 1).await;
    let meta = batlehub_adapters::in_memory::InMemoryArtifactMetaRepository::arc();
    let (app, svc) = app_with_meta(&server, policy(), meta).await;
    let url = xorb_url(&app).await;
    assert_eq!(
        call_service(&app, get(&url, None).to_request())
            .await
            .status(),
        206
    );
    let key = format!("artifact:{REG}/hf-xet/{XORB}/{RANGE}");
    let mut bytes = XORB_BYTES.to_vec();
    if let Some(b) = bytes.last_mut() {
        *b ^= 0xff;
    }
    use batlehub_core::ports::StorageMeta;
    svc.storage
        .store(&key, bytes.into(), StorageMeta::default())
        .await
        .unwrap();
    let _ = svc.hf_xet_file_pass(REG, (REPO, SHA), FILE).await;
    let store = svc.hot.read().await.huggingface_hosted.clone();
    let pass = store.file_pass(REG, FILE).await.unwrap().expect("a pass");
    assert_eq!(pass.verdict, Some(HfPassVerdict::Verified));
    assert_ne!(pass.audit_verdict, Some(HfPassVerdict::Verified));
    cdn.assert_async().await;
}
