//! RFC 0058 phases 1–2 against a mockito Hub; anonymous reads `gpt2`, which must not admit `openai-community/gpt2`, its redirect target.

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
use batlehub_core::ports::RegistryClient;
use mockito::{Matcher, Server, ServerGuard};

const REG: &str = "hf";
const REPO: &str = "openai-community/gpt2";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const PR_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";
const BODY: &[u8] = b"weights";
const BODY_SHA256: &str = "9a129038d9a00aed0cf6a7ea059ca50a813449061ab87848cf1a13eafdf33b2c";
const BODY_GIT: &str = "3ab313fff6f41bb35969cd359e9ddfb8033b3ac2";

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
    let read = [Action::ReleasesList, Action::ReleasesRead];
    let registry = GrantMap::new()
        .grant(SubjectMatcher::Role(Role::User), read)
        .grant(
            SubjectMatcher::Role(Role::Admin),
            Action::ALL.iter().copied(),
        );
    RegistryGrants {
        kind: RegistryKind::Huggingface,
        registry: Node::new(Tier::Registry, REG, Some(registry)),
        namespaces: vec![
            (
                "gpt2".to_owned(),
                Node::new(
                    Tier::Namespace,
                    "gpt2",
                    Some(GrantMap::new().grant(SubjectMatcher::Anyone, read)),
                ),
            ),
            (
                "acme".to_owned(),
                Node::new(
                    Tier::Namespace,
                    "acme",
                    Some(
                        GrantMap::new()
                            .grant(SubjectMatcher::Role(Role::User), [Action::ReleasesPublish]),
                    ),
                ),
            ),
        ],
    }
}

fn entry(path: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "file", "oid": BODY_GIT, "size": BODY.len(), "path": path,
        "lfs": {"oid": BODY_SHA256, "size": BODY.len(), "pointerSize": 134},
        "xetHash": "deadbeef",
    })
}

const FILES: [&str; 4] = [
    "model.safetensors",
    "pytorch_model.bin",
    "modeling_gpt2.py",
    "README.md",
];

async fn hub_repo(server: &mut ServerGuard, id: &str, gated: serde_json::Value, private: bool) {
    let esc = regex_escape(id);
    let siblings: Vec<_> = FILES
        .iter()
        .map(|f| serde_json::json!({"rfilename": f}))
        .collect();
    server
        .mock(
            "GET",
            Matcher::Regex(format!("^/api/models/{esc}/revision/")),
        )
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": id, "sha": SHA, "lastModified": "2024-01-01T00:00:00.000Z",
                "gated": gated, "private": private, "siblings": siblings,
                "cardData": {"license": "other"},
            })
            .to_string(),
        )
        .create_async()
        .await;
    server
        .mock("GET", Matcher::Regex(format!("^/api/models/{esc}/refs")))
        .with_body(
            serde_json::json!({
                "branches": [{"name": "main", "ref": "refs/heads/main", "targetCommit": SHA}],
                "tags": [], "converts": [],
                "pullRequests": [{"name": "refs/pr/1", "ref": "refs/pr/1", "targetCommit": PR_SHA}],
            })
            .to_string(),
        )
        .create_async()
        .await;
    let all: Vec<_> = FILES.iter().map(|f| entry(f)).collect();
    let page = serde_json::Value::Array(all);
    let link = format!(
        "<{}/api/models/{id}/tree/{SHA}?cursor=Q1VSU09S&limit=2>; rel=\"next\"",
        server.url()
    );
    server
        .mock("GET", Matcher::Regex(format!("^/api/models/{esc}/tree/")))
        .with_header("link", &link)
        .with_body(page.to_string())
        .create_async()
        .await;
    server
        .mock(
            "POST",
            Matcher::Regex(format!("^/api/models/{esc}/paths-info/")),
        )
        .with_body(page.to_string())
        .create_async()
        .await;
    server
        .mock("GET", Matcher::Regex(format!("^/{esc}/resolve/{SHA}/")))
        .with_body(BODY)
        .create_async()
        .await;
}

fn regex_escape(s: &str) -> String {
    s.chars()
        .flat_map(|c| {
            let esc = matches!(
                c,
                '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' | '\\'
            );
            esc.then_some('\\').into_iter().chain([c])
        })
        .collect()
}

async fn app_with(server: &Server, policy: HuggingfacePolicy) -> impl TestService {
    app_with_parts(server, policy, |_| {}).await
}

async fn app_with_parts(
    server: &Server,
    policy: HuggingfacePolicy,
    tweak: impl FnOnce(&mut batlehub_core::services::ProxyService),
) -> impl TestService {
    let mut parts = hub_parts(server, policy).await;
    tweak(Arc::get_mut(&mut parts.proxy_svc).expect("the only handle"));
    build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await
}

async fn hub_parts(server: &Server, policy: HuggingfacePolicy) -> LocalRegistryAppParts {
    let parts = local_registry_app_parts(REG, "huggingface", RegistryMode::Proxy, None);
    let client =
        HuggingfaceRegistryClient::new(server.url(), REG, &UpstreamHttpOptions::default()).unwrap();
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        hot.registries
            .insert(REG.to_owned(), Arc::new(client) as Arc<dyn RegistryClient>);
        hot.huggingface.insert(REG.to_owned(), policy);
        hot.grants.insert(REG.to_owned(), Arc::new(grants()));
    }
    parts
}

async fn app(server: &Server) -> impl TestService {
    app_with(server, policy()).await
}

async fn hub() -> ServerGuard {
    let mut server = Server::new_async().await;
    hub_repo(&mut server, REPO, serde_json::Value::Bool(false), false).await;
    server
}

fn get(uri: &str, token: Option<&str>) -> actix_http::Request {
    with_token(TestRequest::get().uri(uri), token).to_request()
}

fn with_token(req: TestRequest, token: Option<&str>) -> TestRequest {
    match token {
        Some(t) => req.insert_header(("Authorization", bearer(t))),
        None => req,
    }
}

async fn json_of(resp: actix_web::dev::ServiceResponse) -> serde_json::Value {
    serde_json::from_slice(&read_body(resp).await).unwrap()
}

fn header<'a>(resp: &'a actix_web::dev::ServiceResponse, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

fn api(tail: &str) -> String {
    format!("/proxy/{REG}/api/models/{REPO}{tail}")
}

fn resolve(rev: &str, path: &str) -> String {
    format!("/proxy/{REG}/{REPO}/resolve/{rev}/{path}")
}

#[actix_web::test]
async fn every_read_route_needs_a_grant() {
    let server = hub().await;
    let app = app(&server).await;
    let uris = [
        api(""),
        api("/revision/main"),
        api(&format!("/tree/{SHA}")),
        api(&format!("/tree/{SHA}/sub")),
        api("/refs"),
        resolve(SHA, "model.safetensors"),
    ];
    for uri in &uris {
        let resp = call_service(&app, get(uri, Some(USER_TOKEN))).await;
        assert_eq!(resp.status().as_u16(), 200, "{uri}");
        let resp = call_service(&app, get(uri, None)).await;
        assert!(
            matches!(resp.status().as_u16(), 401 | 403),
            "{uri}: {}",
            resp.status()
        );
    }
    let post = |token| {
        with_token(
            TestRequest::post()
                .uri(&api(&format!("/paths-info/{SHA}")))
                .insert_header(("content-type", "application/x-www-form-urlencoded"))
                .set_payload("paths=model.safetensors&expand=true"),
            token,
        )
        .to_request()
    };
    assert_eq!(
        call_service(&app, post(Some(USER_TOKEN))).await.status(),
        200
    );
    let anon = call_service(&app, post(None)).await.status().as_u16();
    assert!(matches!(anon, 401 | 403), "{anon}");
    let head = with_token(
        TestRequest::default()
            .method(actix_web::http::Method::HEAD)
            .uri(&resolve(SHA, "model.safetensors")),
        None,
    )
    .to_request();
    let anon = call_service(&app, head).await.status().as_u16();
    assert!(matches!(anon, 401 | 403), "{anon}");
}

#[actix_web::test]
async fn head_answers_the_file_headers_from_the_tree_index() {
    let server = hub().await;
    let app = app(&server).await;
    let req = with_token(
        TestRequest::default()
            .method(actix_web::http::Method::HEAD)
            .uri(&resolve(SHA, "model.safetensors")),
        Some(USER_TOKEN),
    )
    .to_request();
    let resp = call_service(&app, req).await;
    assert_eq!(resp.status().as_u16(), 200);
    let etag = format!("\"{BODY_SHA256}\"");
    assert_eq!(header(&resp, "x-repo-commit"), Some(SHA));
    assert_eq!(header(&resp, "x-linked-etag"), Some(etag.as_str()));
    assert_eq!(header(&resp, "etag"), Some(etag.as_str()));
    assert_eq!(header(&resp, "x-linked-size"), Some("7"));
    assert_eq!(header(&resp, "x-batlehub-ref-kind"), Some("commit"));
    assert_eq!(header(&resp, "x-batlehub-resolved-commit"), Some(SHA));
    assert_eq!(header(&resp, "x-batlehub-ref-requested"), Some(SHA));
    assert!(resp.headers().get("location").is_none());
    assert!(resp.headers().get("x-xet-hash").is_none());
    assert!(resp.headers().get("x-hf-warning").is_none());
    assert_eq!(header(&resp, "accept-ranges"), Some("bytes"));
    assert!(read_body(resp).await.is_empty());
}

#[actix_web::test]
async fn get_streams_the_file_with_the_same_headers() {
    let server = hub().await;
    let app = app(&server).await;
    let resp = call_service(
        &app,
        get(&resolve(SHA, "model.safetensors"), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(header(&resp, "x-repo-commit"), Some(SHA));
    assert_eq!(header(&resp, "x-linked-size"), Some("7"));
    assert!(resp.headers().get("location").is_none());
    assert_eq!(read_body(resp).await.as_ref(), BODY);
}

#[actix_web::test]
async fn a_branch_resolves_to_its_commit_with_a_warning() {
    let server = hub().await;
    let app = app(&server).await;
    let req = with_token(
        TestRequest::default()
            .method(actix_web::http::Method::HEAD)
            .uri(&resolve("main", "model.safetensors")),
        Some(USER_TOKEN),
    )
    .to_request();
    let resp = call_service(&app, req).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(header(&resp, "x-repo-commit"), Some(SHA));
    assert_eq!(header(&resp, "x-batlehub-ref-kind"), Some("branch"));
    let warning = header(&resp, "x-hf-warning").unwrap_or_default();
    assert!(warning.starts_with("MUTABLE_REF; "), "{warning}");
}

#[actix_web::test]
async fn an_encoded_revision_is_decoded_once() {
    let server = hub().await;
    let app = app(&server).await;
    let resp = call_service(&app, get(&api("/revision/refs%2Fpr%2F1"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(header(&resp, "x-batlehub-ref-requested"), Some("refs/pr/1"));
    assert_eq!(header(&resp, "x-batlehub-resolved-commit"), Some(PR_SHA));
    // Decoded twice, `%252F` would become `refs/pr/1` and be asked as-is.
    let resp = call_service(
        &app,
        get(&api("/revision/refs%252Fpr%252F1"), Some(USER_TOKEN)),
    )
    .await;
    assert_ne!(resp.status().as_u16(), 200);
}

#[actix_web::test]
async fn traversal_is_refused_with_400() {
    let server = hub().await;
    let app = app(&server).await;
    for uri in [
        resolve(SHA, "..%2F..%2Fetc%2Fpasswd"),
        resolve("..%2F..", "model.safetensors"),
        api(&format!("/tree/{SHA}/..%2F..")),
        format!("/proxy/{REG}/api/models/..%2Fx/refs"),
    ] {
        let status = call_service(&app, get(&uri, Some(USER_TOKEN)))
            .await
            .status();
        assert_eq!(status.as_u16(), 400, "{uri}");
    }
}

/// Anonymous holds `gpt2`, which is `openai-community/gpt2` upstream.
#[actix_web::test]
async fn a_grant_on_the_legacy_name_does_not_admit_the_canonical_one() {
    let mut server = hub().await;
    hub_repo(
        &mut server,
        "gpt2/tiny",
        serde_json::Value::Bool(false),
        false,
    )
    .await;
    server
        .mock("GET", "/api/models/gpt2")
        .with_status(307)
        .with_header("location", "/api/models/openai-community/gpt2")
        .create_async()
        .await;
    server
        .mock("GET", "/api/models/openai-community/gpt2")
        .with_body("{}")
        .create_async()
        .await;
    let app = app(&server).await;
    let status = call_service(
        &app,
        get(&format!("/proxy/{REG}/api/models/gpt2/refs"), None),
    )
    .await
    .status()
    .as_u16();
    assert!(matches!(status, 401 | 403), "{status}");
    let status = call_service(
        &app,
        get(&format!("/proxy/{REG}/api/models/gpt2/tiny/refs"), None),
    )
    .await
    .status();
    assert_eq!(status.as_u16(), 200);
}

#[actix_web::test]
async fn a_refused_legacy_name_does_not_say_whether_the_hub_has_it() {
    let mut server = hub().await;
    server
        .mock("GET", "/api/models/bert")
        .with_status(307)
        .with_header("location", "/api/models/google-bert/bert")
        .create_async()
        .await;
    server
        .mock("GET", "/api/models/google-bert/bert")
        .with_body("{}")
        .create_async()
        .await;
    server
        .mock("GET", "/api/models/ghost")
        .with_status(404)
        .create_async()
        .await;
    let app = app(&server).await;
    let mut answers = Vec::new();
    for name in ["bert", "ghost"] {
        let resp = call_service(
            &app,
            get(&format!("/proxy/{REG}/api/models/{name}/refs"), None),
        )
        .await;
        let status = resp.status().as_u16();
        let body = String::from_utf8_lossy(&actix_web::test::read_body(resp).await).into_owned();
        assert!(!body.contains("google-bert"), "{body}");
        answers.push((status, body.replace(name, "NAME")));
    }
    assert!(matches!(answers[0].0, 401 | 403), "{answers:?}");
    assert_eq!(answers[0], answers[1]);
}

#[actix_web::test]
async fn gated_and_private_repositories_are_refused() {
    for (gated, private) in [
        (serde_json::json!("auto"), false),
        (serde_json::Value::Bool(false), true),
    ] {
        let mut server = Server::new_async().await;
        hub_repo(&mut server, REPO, gated, private).await;
        let app = app(&server).await;
        let uris = [
            api(""),
            api("/revision/main"),
            api(&format!("/tree/{SHA}")),
            api(&format!("/tree/{SHA}/sub")),
            api("/refs"),
            resolve(SHA, "model.safetensors"),
        ];
        let paths_info = || {
            with_token(
                TestRequest::post()
                    .uri(&api(&format!("/paths-info/{SHA}")))
                    .insert_header(("content-type", "application/x-www-form-urlencoded"))
                    .set_payload("paths=model.safetensors"),
                Some(USER_TOKEN),
            )
            .to_request()
        };
        let resp = call_service(&app, paths_info()).await;
        assert_eq!(resp.status().as_u16(), 403, "paths-info");
        for uri in uris {
            let resp = call_service(&app, get(&uri, Some(USER_TOKEN))).await;
            assert_eq!(resp.status().as_u16(), 403, "{uri}");
            let message = header(&resp, "x-error-message").unwrap_or_default();
            assert!(
                message.contains("gated") || message.contains("private"),
                "{message}"
            );
            assert!(resp.headers().get("x-error-code").is_none());
        }
        let mut open = policy();
        open.gated = HuggingfaceAccess::Allow;
        open.private = HuggingfaceAccess::Allow;
        let app = app_with(&server, open).await;
        for uri in [api("/revision/main"), api("/refs")] {
            let status = call_service(&app, get(&uri, Some(USER_TOKEN)))
                .await
                .status();
            assert_eq!(status.as_u16(), 200, "{uri}");
        }
    }
}

#[actix_web::test]
async fn pickle_and_remote_code_deny_and_warn() {
    let server = hub().await;
    let app = app(&server).await;
    let doc =
        json_of(call_service(&app, get(&api("/revision/main"), Some(USER_TOKEN))).await).await;
    let names: Vec<&str> = doc["siblings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["rfilename"].as_str())
        .collect();
    assert_eq!(names, ["model.safetensors", "README.md"]);
    let tree =
        json_of(call_service(&app, get(&api(&format!("/tree/{SHA}")), Some(USER_TOKEN))).await)
            .await;
    let paths: Vec<&str> = tree
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert_eq!(paths, ["model.safetensors", "README.md"]);
    assert!(tree
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e.get("xetHash").is_none()));
    for file in ["pytorch_model.bin", "modeling_gpt2.py"] {
        let resp = call_service(&app, get(&resolve(SHA, file), Some(USER_TOKEN))).await;
        assert_eq!(resp.status().as_u16(), 403, "{file}");
        assert!(header(&resp, "x-error-message").is_some());
        assert!(resp.headers().get("x-error-code").is_none());
    }

    let mut warn = policy();
    warn.pickle = FormatAction::Warn;
    warn.remote_code = FormatAction::Warn;
    let app = app_with(&server, warn).await;
    for (file, code) in [
        ("pytorch_model.bin", "PICKLE_WEIGHTS; "),
        ("modeling_gpt2.py", "REMOTE_CODE; "),
    ] {
        let req = with_token(
            TestRequest::default()
                .method(actix_web::http::Method::HEAD)
                .uri(&resolve(SHA, file)),
            Some(USER_TOKEN),
        )
        .to_request();
        let resp = call_service(&app, req).await;
        assert_eq!(resp.status().as_u16(), 200, "{file}");
        let warning = header(&resp, "x-hf-warning").unwrap_or_default();
        assert!(warning.starts_with(code), "{warning}");
    }
}

#[actix_web::test]
async fn path_allow_admits_only_its_globs() {
    let server = hub().await;
    let mut narrow = policy();
    narrow.path_allow = vec![glob::Pattern::new("*.safetensors").unwrap()];
    let app = app_with(&server, narrow).await;
    let ok = call_service(
        &app,
        get(&resolve(SHA, "model.safetensors"), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(ok.status().as_u16(), 200);
    let resp = call_service(&app, get(&resolve(SHA, "README.md"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 403);
    assert!(header(&resp, "x-error-message")
        .unwrap_or_default()
        .contains("path_allow"));
    let tree =
        json_of(call_service(&app, get(&api(&format!("/tree/{SHA}")), Some(USER_TOKEN))).await)
            .await;
    assert_eq!(tree.as_array().unwrap().len(), 1);
}

#[actix_web::test]
async fn the_tree_link_is_rewritten_here() {
    let server = hub().await;
    let app = app(&server).await;
    let resp = call_service(&app, get(&api("/tree/main?limit=2"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 200);
    let link = header(&resp, "link").unwrap_or_default().to_owned();
    assert!(!link.contains(&server.url()), "{link}");
    assert!(
        link.contains(&format!(
            "/proxy/{REG}/api/models/{REPO}/tree/{SHA}?limit=2&cursor=Q1VSU09S>"
        )),
        "{link}"
    );
    assert!(link.ends_with("; rel=\"next\""), "{link}");
    let resp = call_service(
        &app,
        get(
            &api(&format!("/tree/main?cursor={}", "a".repeat(1025))),
            Some(USER_TOKEN),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 400);
}

#[actix_web::test]
async fn the_tree_link_encodes_a_non_ascii_long_dir_and_is_never_cut() {
    let server = hub().await;
    let app = app(&server).await;
    let long = "a".repeat(600);
    let dir = format!("donn%C3%A9es/{long}");
    let resp = call_service(
        &app,
        get(&api(&format!("/tree/main/{dir}?limit=2")), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let link = header(&resp, "link").unwrap_or_default().to_owned();
    let next = format!("/proxy/{REG}/api/models/{REPO}/tree/{SHA}/{dir}?limit=2&cursor=Q1VSU09S");
    assert!(link.contains(&format!("{next}>")), "{link}");
    let page2 = call_service(&app, get(&next, Some(USER_TOKEN))).await;
    assert_eq!(page2.status().as_u16(), 200);
}

#[actix_web::test]
async fn a_repository_named_like_a_route_keyword_is_routed_as_the_repository() {
    let mut server = Server::new_async().await;
    hub_repo(
        &mut server,
        "acme/tree",
        serde_json::Value::Bool(false),
        false,
    )
    .await;
    let app = app(&server).await;
    let base = format!("/proxy/{REG}/api/models/acme/tree");
    let refs = call_service(&app, get(&format!("{base}/refs"), Some(USER_TOKEN))).await;
    assert_eq!(refs.status().as_u16(), 200);
    assert_eq!(json_of(refs).await["branches"][0]["targetCommit"], SHA);
    let tree = call_service(&app, get(&format!("{base}/tree/{SHA}"), Some(USER_TOKEN))).await;
    assert_eq!(tree.status().as_u16(), 200);
    assert!(json_of(tree).await.is_array());
}

#[actix_web::test]
async fn a_hub_429_is_relayed_with_its_rate_limit_headers() {
    let mut server = Server::new_async().await;
    server
        .mock(
            "GET",
            Matcher::Regex(format!("^/api/models/{}/tree/", regex_escape(REPO))),
        )
        .with_status(429)
        .with_header("retry-after", "7")
        .with_header("ratelimit", "\"api\";r=0;t=7")
        .create_async()
        .await;
    hub_repo(&mut server, REPO, serde_json::Value::Bool(false), false).await;
    let app = app(&server).await;
    let resp = call_service(&app, get(&api(&format!("/tree/{SHA}")), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 429);
    assert_eq!(header(&resp, "retry-after"), Some("7"));
    assert_eq!(header(&resp, "ratelimit"), Some("\"api\";r=0;t=7"));
}

#[actix_web::test]
async fn paths_info_is_bounded() {
    let server = hub().await;
    let app = app(&server).await;
    let body = vec!["paths=a"; 1001].join("&");
    let req = TestRequest::post()
        .uri(&api(&format!("/paths-info/{SHA}")))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .insert_header(("content-type", "application/x-www-form-urlencoded"))
        .set_payload(body)
        .to_request();
    assert_eq!(call_service(&app, req).await.status().as_u16(), 400);
}

#[actix_web::test]
async fn paths_info_in_another_order_is_answered_from_the_same_kept_document() {
    use batlehub_core::entities::ForgeRefsPolicy;
    use batlehub_core::services::hot_config::RegistryPolicy;
    use std::time::Duration;

    let mut server = hub().await;
    let mut parts = hub_parts(&server, policy()).await;
    {
        let svc = Arc::get_mut(&mut parts.proxy_svc).expect("the only handle");
        let mut hot = svc.hot.try_write().expect("not yet shared");
        hot.ref_resolutions =
            Some(batlehub_adapters::in_memory::InMemoryRefResolutionRepository::new());
        hot.forge_refs.insert(
            REG.to_owned(),
            ForgeRefsPolicy {
                branch_ttl: Duration::ZERO,
                ..ForgeRefsPolicy::default()
            },
        );
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: Some(Duration::ZERO),
                firewall_only: false,
                serve_stale_metadata: true,
                artifact_ttl: None,
                rules: vec![],
            }),
        );
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let paths_info = |body: &'static str| {
        TestRequest::post()
            .uri(&api("/paths-info/main"))
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .insert_header(("content-type", "application/x-www-form-urlencoded"))
            .set_payload(body)
            .to_request()
    };
    let resp = call_service(&app, paths_info("paths=a&paths=b")).await;
    assert_eq!(resp.status().as_u16(), 200);
    server.reset();
    let resp = call_service(&app, paths_info("paths=b&paths=a&paths=b")).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(header(&resp, "x-batlehub-ref-stale"), Some("true"));
}

#[actix_web::test]
async fn refs_drop_blocked_commits() {
    let server = hub().await;
    let app = app(&server).await;
    block_version(&app, REG, REPO, PR_SHA).await;
    let doc = json_of(call_service(&app, get(&api("/refs"), Some(USER_TOKEN))).await).await;
    assert_eq!(doc["pullRequests"], serde_json::json!([]));
    assert_eq!(doc["branches"][0]["targetCommit"], SHA);
}

/// RFC 0058 phase 3, case 13.
#[actix_web::test]
async fn a_file_over_the_limit_is_refused_from_its_tree_size() {
    let mut server = Server::new_async().await;
    hub_repo(&mut server, REPO, serde_json::Value::Bool(false), false).await;
    let fetched = server
        .mock(
            "GET",
            Matcher::Regex(format!("^/{}/resolve/", regex_escape(REPO))),
        )
        .expect(0)
        .create_async()
        .await;
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let set = Arc::clone(&slot);
    let app = app_with_parts(&server, policy(), move |svc| {
        *set.lock().unwrap() = Some(svc.hot.clone());
    })
    .await;
    let hot = slot.lock().unwrap().take().unwrap();
    hot.write()
        .await
        .registry_artifact_limits
        .insert(REG.to_owned(), BODY.len() as u64 - 1);
    let file = resolve(SHA, "model.safetensors");
    for head in [true, false] {
        let req = TestRequest::default()
            .method(if head {
                actix_web::http::Method::HEAD
            } else {
                actix_web::http::Method::GET
            })
            .uri(&file)
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .to_request();
        let resp = call_service(&app, req).await;
        assert_eq!(resp.status().as_u16(), 403, "head={head}");
        let message = header(&resp, "x-error-message")
            .unwrap_or_default()
            .to_owned();
        assert!(message.contains("byte limit"), "{message}");
    }
    fetched.assert_async().await;
}

#[actix_web::test]
async fn a_blocked_ref_name_leaves_refs_and_is_refused() {
    let server = hub().await;
    let app = app(&server).await;
    block_version(&app, REG, REPO, "main").await;
    let doc = json_of(call_service(&app, get(&api("/refs"), Some(USER_TOKEN))).await).await;
    assert_eq!(doc["branches"], serde_json::json!([]));
    assert_eq!(doc["pullRequests"][0]["targetCommit"], PR_SHA);

    let resp = call_service(
        &app,
        get(&resolve("main", "model.safetensors"), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
    let message = header(&resp, "x-error-message")
        .unwrap_or_default()
        .to_owned();
    assert!(message.contains("blocked: ref 'main'"), "{message}");
    assert!(header(&resp, "x-error-code").is_none());

    let resp = call_service(
        &app,
        get(&resolve(SHA, "model.safetensors"), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
}

#[actix_web::test]
async fn a_blocked_ref_is_refused_in_its_refs_heads_spelling_and_the_reverse() {
    let server = hub().await;
    let app = app(&server).await;
    block_version(&app, REG, REPO, "main").await;
    let resp = call_service(
        &app,
        get(
            &resolve("refs%2Fheads%2Fmain", "model.safetensors"),
            Some(USER_TOKEN),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);

    let server2 = hub().await;
    let app2 = self::app(&server2).await;
    block_version(&app2, REG, REPO, "refs/heads/main").await;
    let resp = call_service(
        &app2,
        get(&resolve("main", "model.safetensors"), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 403);
}

/// RFC 0058 §5.5: the first request is judged, not waved through as "unknown".
#[actix_web::test]
async fn the_model_card_licence_is_judged_on_the_first_request() {
    use batlehub_adapters::in_memory::InMemorySbomRepository;
    use batlehub_core::ports::SbomRepository;
    use batlehub_core::rules::LicenseGateRule;
    use batlehub_core::services::RegistryPolicy;
    use std::time::Duration;

    let server = hub().await;
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let set = Arc::clone(&slot);
    let app = app_with_parts(&server, policy(), move |svc| {
        *set.lock().unwrap() = Some(svc.hot.clone());
    })
    .await;
    let hot_lock = slot.lock().unwrap().take().unwrap();
    let gate = |allow: &str| {
        Arc::new(RegistryPolicy {
            metadata_ttl: Some(Duration::from_secs(300)),
            firewall_only: false,
            serve_stale_metadata: false,
            artifact_ttl: None,
            rules: vec![Box::new(LicenseGateRule::new(
                InMemorySbomRepository::new() as Arc<dyn SbomRepository>,
                vec![allow.to_owned()],
                vec![],
                true,
                vec![],
                true,
            ))],
        })
    };
    hot_lock
        .write()
        .await
        .policies
        .insert(REG.to_owned(), gate("mit"));
    let file = resolve(SHA, "model.safetensors");
    let resp = call_service(&app, get(&file, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 403);
    let message = header(&resp, "x-error-message")
        .unwrap_or_default()
        .to_owned();
    assert!(message.contains("licence 'other'"), "{message}");

    hot_lock
        .write()
        .await
        .policies
        .insert(REG.to_owned(), gate("other"));
    let resp = call_service(&app, get(&file, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 200);
}

#[actix_web::test]
async fn whoami_lists_the_publishable_namespaces() {
    let server = hub().await;
    let app = app(&server).await;
    let resp = call_service(
        &app,
        get(&format!("/proxy/{REG}/api/whoami-v2"), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let doc = json_of(resp).await;
    assert_eq!(doc["name"], "user-1");
    assert_eq!(
        doc["orgs"],
        serde_json::json!([{"type": "org", "name": "acme"}])
    );
    let resp = call_service(&app, get(&format!("/proxy/{REG}/api/whoami-v2"), None)).await;
    assert_eq!(resp.status().as_u16(), 401);
}

/// `xet-read-token` is served since phase 7; the write routes are `local` only (phase 5).
#[actix_web::test]
async fn unknown_api_paths_are_404_and_writes_405() {
    let server = hub().await;
    let app = app(&server).await;
    for uri in [
        format!("/proxy/{REG}/api/models"),
        format!("/proxy/{REG}/api/spaces/a/b"),
    ] {
        let status = call_service(&app, get(&uri, Some(USER_TOKEN)))
            .await
            .status();
        assert_eq!(status.as_u16(), 404, "{uri}");
    }
    let req = TestRequest::post()
        .uri(&format!("/proxy/{REG}/api/repos/create"))
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({"name": "x", "type": "model"}))
        .to_request();
    assert_eq!(call_service(&app, req).await.status().as_u16(), 405);
    let req = TestRequest::post()
        .uri(&format!("/proxy/{REG}/api/validate-yaml"))
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({"content": "# x\n"}))
        .to_request();
    assert_eq!(call_service(&app, req).await.status().as_u16(), 405);
}

#[actix_web::test]
async fn a_hub_token_is_refused_with_the_instruction() {
    let server = hub().await;
    let app = app(&server).await;
    let req = TestRequest::get()
        .uri(&api("/refs"))
        .insert_header(("Authorization", "Bearer hf_0123456789"))
        .to_request();
    let resp = call_service(&app, req).await;
    assert_eq!(resp.status().as_u16(), 401);
    assert!(header(&resp, "x-error-message")
        .unwrap_or_default()
        .contains("batlehub-cli auth token"));
}

#[actix_web::test]
async fn a_full_budget_is_429_with_retry_after() {
    use batlehub_core::services::transfer_budget::{TransferBudget, TransferClass, MAX_WAITERS};
    let server = hub().await;
    let budget = TransferBudget::new(1);
    let _held = budget
        .acquire(TransferClass::Download, "someone else")
        .await
        .unwrap();
    for i in 0..MAX_WAITERS {
        let b = Arc::clone(&budget);
        actix_web::rt::spawn(async move {
            let _ = b.acquire(TransferClass::Download, &format!("w{i}")).await;
        });
    }
    while budget.waiting() < MAX_WAITERS {
        actix_web::rt::task::yield_now().await;
    }
    let fills =
        batlehub_core::services::proxy::FillCoordinator::default().with_budget(Arc::clone(&budget));
    let app = app_with_parts(&server, policy(), |svc| svc.fills = Arc::new(fills)).await;
    let resp = call_service(
        &app,
        get(&resolve(SHA, "model.safetensors"), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 429);
    assert!(resp.headers().get("retry-after").is_some());
}

/// Answered before `huggingface_hub`'s 10 s read timeout reads it as a reset.
#[actix_web::test]
async fn a_download_is_refused_429_within_the_client_read_timeout() {
    use batlehub_core::services::transfer_budget::{TransferBudget, TransferClass, DOWNLOAD_WAIT};
    let server = hub().await;
    let budget = TransferBudget::new(1);
    let _held = budget
        .acquire(TransferClass::Download, "someone else")
        .await
        .unwrap();
    let fills =
        batlehub_core::services::proxy::FillCoordinator::default().with_budget(Arc::clone(&budget));
    let app = app_with_parts(&server, policy(), |svc| svc.fills = Arc::new(fills)).await;
    let started = std::time::Instant::now();
    let resp = call_service(
        &app,
        get(&resolve(SHA, "model.safetensors"), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 429);
    let waited = started.elapsed();
    assert!(waited >= DOWNLOAD_WAIT, "{waited:?}");
    assert!(waited < std::time::Duration::from_secs(10), "{waited:?}");
}

#[derive(Default)]
struct ByteScanner(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl batlehub_core::ports::ArtifactScanner for ByteScanner {
    fn name(&self) -> &str {
        "bytes"
    }
    fn supports(&self, _: RegistryKind) -> bool {
        true
    }
    fn needs_artifact(&self) -> bool {
        true
    }
    async fn scan(
        &self,
        _: &batlehub_core::ports::ScanInput,
    ) -> Result<Vec<batlehub_core::entities::Finding>, batlehub_core::ports::ScannerError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![])
    }
}

/// RFC 0058 §6.5, §14 q6: a fail-closed `scanner_error` must not hold a commit for good.
#[actix_web::test]
async fn a_security_registry_holds_a_commit_until_scanned_and_sends_no_weights() {
    use batlehub_adapters::in_memory::{
        InMemoryScanQueue, InMemoryVerdictRepository, InMemoryWorkerRegistry,
    };
    use batlehub_core::entities::{ScannerErrorMode, SecurityPolicy, VerdictState};
    use batlehub_core::ports::{ArtifactScanner, ScanQueue, VerdictRepository};
    use batlehub_core::rules::VerdictGateRule;
    use batlehub_core::services::{RegistryPolicy, ScanWorker, VerdictService, WorkerConfig};
    use std::time::Duration;

    let server = hub().await;
    let queue = InMemoryScanQueue::new();
    let verdicts = InMemoryVerdictRepository::new();
    let service = Arc::new(VerdictService::new(
        Arc::clone(&verdicts) as Arc<dyn VerdictRepository>,
        Arc::clone(&queue) as Arc<dyn ScanQueue>,
    ));
    let mut sec = SecurityPolicy::defaults_for(REG);
    sec.scanners = vec!["bytes".to_owned()];
    sec.required_scanners = vec!["bytes".to_owned()];
    sec.scanner_error = ScannerErrorMode::Quarantine;
    sec.min_age = Duration::ZERO;
    sec.mature_age = Duration::from_secs(100 * 365 * 86_400);
    let scanner = Arc::new(ByteScanner::default());
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let set = Arc::clone(&slot);
    let app = app_with_parts(&server, policy(), move |svc| {
        *set.lock().unwrap() = Some(svc.hot.clone());
    })
    .await;
    let hot_lock = slot.lock().unwrap().take().unwrap();
    {
        let mut hot = hot_lock.write().await;
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: Some(Duration::from_secs(300)),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![Box::new(VerdictGateRule::new(
                    Arc::clone(&service),
                    sec.clone(),
                    None,
                ))],
            }),
        );
        hot.security.insert(REG.to_owned(), sec);
        hot.verdicts = Some(Arc::clone(&verdicts) as Arc<dyn VerdictRepository>);
        hot.scan_queue = Some(Arc::clone(&queue) as Arc<dyn ScanQueue>);
    }
    let worker = ScanWorker {
        config: WorkerConfig {
            worker_id: "test-worker".into(),
            max_concurrent: 1,
            registries: vec![],
            job_timeout: Duration::from_secs(5),
            max_attempts: 2,
            idle_poll: Duration::from_millis(10),
        },
        queue: Arc::clone(&queue) as Arc<dyn ScanQueue>,
        verdicts: service,
        workers: Some(InMemoryWorkerRegistry::new()),
        sboms: None,
        hot: hot_lock.clone(),
        scanners: std::collections::HashMap::from([(
            "bytes".to_owned(),
            Arc::clone(&scanner) as Arc<dyn ArtifactScanner>,
        )]),
        enrichers: Default::default(),
        storage: None,
        scan_max_bytes: 64 * 1024 * 1024,
        notifier: None,
        events: None,
        status_writes: Default::default(),
    };

    let file = resolve(SHA, "model.safetensors");
    let resp = call_service(&app, get(&file, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 403);
    let message = header(&resp, "x-error-message")
        .unwrap_or_default()
        .to_owned();
    assert!(message.contains("SCAN_PENDING"), "{message}");

    let report = worker.run_once().await.unwrap();
    assert_eq!((report.leased, report.completed), (1, 1));
    let resp = call_service(&app, get(&file, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(read_body(resp).await.as_ref(), BODY);
    assert_eq!(
        scanner.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no file was sent to a byte scanner"
    );
    let stored = verdicts
        .get(&batlehub_core::entities::PackageId::new(REG, REPO, SHA))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, VerdictState::Allowed);
}

fn ranged(range: &str) -> actix_http::Request {
    with_token(
        TestRequest::get()
            .uri(&resolve(SHA, "model.safetensors"))
            .insert_header(("Range", range)),
        Some(USER_TOKEN),
    )
    .to_request()
}

/// RFC 0058 §5.3 L3
#[actix_web::test]
async fn a_cached_file_answers_a_range() {
    let server = hub().await;
    let app = app(&server).await;
    let whole = call_service(
        &app,
        get(&resolve(SHA, "model.safetensors"), Some(USER_TOKEN)),
    )
    .await;
    assert_eq!(whole.status().as_u16(), 200);
    assert_eq!(header(&whole, "accept-ranges"), Some("bytes"));
    assert_eq!(read_body(whole).await.as_ref(), BODY);

    for (range, body, content_range) in [
        ("bytes=2-4", &b"igh"[..], "bytes 2-4/7"),
        ("bytes=3-", b"ghts", "bytes 3-6/7"),
        ("bytes=5-99", b"ts", "bytes 5-6/7"),
    ] {
        let resp = call_service(&app, ranged(range)).await;
        assert_eq!(resp.status().as_u16(), 206, "{range}");
        assert_eq!(header(&resp, "content-range"), Some(content_range));
        assert_eq!(
            actix_web::body::MessageBody::size(resp.response().body()),
            actix_web::body::BodySize::Sized(body.len() as u64)
        );
        assert_eq!(header(&resp, "accept-ranges"), Some("bytes"));
        assert_eq!(header(&resp, "x-repo-commit"), Some(SHA));
        assert_eq!(header(&resp, "x-linked-size"), Some("7"));
        assert_eq!(read_body(resp).await.as_ref(), body, "{range}");
    }

    let resp = call_service(&app, ranged("bytes=9-")).await;
    assert_eq!(resp.status().as_u16(), 416);
    assert_eq!(header(&resp, "content-range"), Some("bytes */7"));

    for range in ["bytes=0-1,3-4", "bytes=-3", "bytes=4-2", "items=0-1"] {
        let resp = call_service(&app, ranged(range)).await;
        assert_eq!(resp.status().as_u16(), 200, "{range}");
        assert!(resp.headers().get("content-range").is_none());
        assert_eq!(read_body(resp).await.as_ref(), BODY, "{range}");
    }
}

#[actix_web::test]
async fn a_cold_file_answers_a_range_from_its_fill() {
    for (range, body) in [("bytes=3-", &b"ghts"[..]), ("bytes=1-2", b"ei")] {
        let server = hub().await;
        let app = app(&server).await;
        let resp = call_service(&app, ranged(range)).await;
        assert_eq!(resp.status().as_u16(), 206, "{range}");
        assert_eq!(read_body(resp).await.as_ref(), body, "{range}");
    }
}

/// RFC 0058 §4.2 *When the Hub is down*.
#[actix_web::test]
async fn a_branch_is_served_stale_while_the_hub_is_down() {
    use batlehub_core::entities::ForgeRefsPolicy;
    use batlehub_core::services::hot_config::RegistryPolicy;
    use std::time::Duration;

    let mut server = hub().await;
    let app = app_with_parts(&server, policy(), |svc| {
        let mut hot = svc.hot.try_write().expect("not yet shared");
        hot.ref_resolutions =
            Some(batlehub_adapters::in_memory::InMemoryRefResolutionRepository::new());
        hot.forge_refs.insert(
            REG.to_owned(),
            ForgeRefsPolicy {
                branch_ttl: Duration::ZERO,
                ..ForgeRefsPolicy::default()
            },
        );
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: Some(Duration::ZERO),
                firewall_only: false,
                serve_stale_metadata: true,
                artifact_ttl: None,
                rules: vec![],
            }),
        );
    })
    .await;
    let uri = resolve("main", "model.safetensors");
    let head = |uri: &str| {
        with_token(
            TestRequest::default()
                .method(actix_web::http::Method::HEAD)
                .uri(uri),
            Some(USER_TOKEN),
        )
        .to_request()
    };
    assert_eq!(call_service(&app, head(&uri)).await.status().as_u16(), 200);
    let resp = call_service(&app, get(&uri, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp.headers().get("x-batlehub-ref-stale").is_none());
    assert_eq!(read_body(resp).await.as_ref(), BODY);

    server.reset();
    for req in [head(&uri), get(&uri, Some(USER_TOKEN))] {
        let resp = call_service(&app, req).await;
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(header(&resp, "x-repo-commit"), Some(SHA));
        assert_eq!(header(&resp, "x-batlehub-ref-stale"), Some("true"));
        let warning = header(&resp, "x-hf-warning").unwrap_or_default();
        assert!(warning.starts_with("MUTABLE_REF; "), "{warning}");
        let body = read_body(resp).await;
        assert!(body.is_empty() || body.as_ref() == BODY);
    }
    let resp = call_service(&app, get(&api("/revision/main"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 502);
    server
        .mock("GET", Matcher::Regex("/revision/".into()))
        .with_body(serde_json::json!({"id": REPO, "sha": SHA, "siblings": []}).to_string())
        .create_async()
        .await;
    let resp = call_service(&app, get(&api("/revision/main"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(header(&resp, "x-batlehub-resolved-commit"), Some(SHA));
    assert_eq!(header(&resp, "x-batlehub-ref-stale"), Some("true"));

    let resp = call_service(
        &app,
        get(
            &resolve("never-seen", "model.safetensors"),
            Some(USER_TOKEN),
        ),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 502);
    let message = header(&resp, "x-error-message").unwrap_or_default();
    assert!(
        message.starts_with(&format!(
            "upstream unreachable and nothing cached for {REPO} at never-seen"
        )),
        "{message}"
    );

    server
        .mock("GET", Matcher::Regex("/refs".into()))
        .with_status(403)
        .create_async()
        .await;
    let resp = call_service(&app, get(&uri, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 403);
    assert!(resp.headers().get("x-batlehub-ref-stale").is_none());
    let message = header(&resp, "x-error-message").unwrap_or_default();
    assert!(message.contains("the Hub answered 403"), "{message}");
}

/// RFC 0058 §4.2
#[actix_web::test]
async fn the_api_documents_are_served_stale_while_the_hub_is_down() {
    use batlehub_core::entities::ForgeRefsPolicy;
    use batlehub_core::services::hot_config::RegistryPolicy;
    use std::time::Duration;

    let mut server = hub().await;
    let mut parts = hub_parts(&server, policy()).await;
    {
        let svc = Arc::get_mut(&mut parts.proxy_svc).expect("the only handle");
        let mut hot = svc.hot.try_write().expect("not yet shared");
        hot.ref_resolutions =
            Some(batlehub_adapters::in_memory::InMemoryRefResolutionRepository::new());
        hot.forge_refs.insert(
            REG.to_owned(),
            ForgeRefsPolicy {
                branch_ttl: Duration::ZERO,
                ..ForgeRefsPolicy::default()
            },
        );
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: Some(Duration::ZERO),
                firewall_only: false,
                serve_stale_metadata: true,
                artifact_ttl: None,
                rules: vec![],
            }),
        );
    }
    let svc = Arc::clone(&parts.proxy_svc);
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let page2 = format!("/tree/{SHA}?recursive=true&cursor=Q1VSU09S");
    let paths_info = || {
        TestRequest::post()
            .uri(&api("/paths-info/main"))
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .insert_header(("content-type", "application/x-www-form-urlencoded"))
            .set_payload("paths=model.safetensors&paths=README.md")
            .to_request()
    };
    let gets = [
        "",
        "/revision/main",
        "/tree/main?recursive=true",
        &page2,
        "/refs",
    ];
    let mut held = Vec::new();
    for tail in gets {
        let resp = call_service(&app, get(&api(tail), Some(USER_TOKEN))).await;
        assert_eq!(resp.status().as_u16(), 200, "{tail}");
        assert!(resp.headers().get("x-batlehub-ref-stale").is_none());
        held.push(json_of(resp).await);
    }
    let resp = call_service(&app, paths_info()).await;
    assert_eq!(resp.status().as_u16(), 200);
    held.push(json_of(resp).await);
    assert_eq!(held[2].as_array().map(Vec::len), Some(2), "{}", held[2]);
    server
        .mock(
            "GET",
            Matcher::Regex(format!("/tree/{SHA}/additional_chat_templates")),
        )
        .with_status(404)
        .with_header("x-error-code", "EntryNotFound")
        .create_async()
        .await;
    let absent = api("/tree/main/additional_chat_templates");
    let resp = call_service(&app, get(&absent, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 404);

    server.reset();
    for (tail, before) in gets.iter().zip(&held) {
        let resp = call_service(&app, get(&api(tail), Some(USER_TOKEN))).await;
        assert_eq!(resp.status().as_u16(), 200, "{tail}");
        if tail.contains("main") || tail.is_empty() || *tail == "/refs" {
            assert_eq!(
                header(&resp, "x-batlehub-ref-stale"),
                Some("true"),
                "{tail}"
            );
        }
        assert_eq!(&json_of(resp).await, before, "{tail}");
    }
    let resp = call_service(&app, paths_info()).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(header(&resp, "x-batlehub-ref-stale"), Some("true"));
    assert_eq!(&json_of(resp).await, &held[5]);
    let resp = call_service(&app, get(&absent, Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 404);

    let mut narrowed = policy();
    narrowed.path_allow = vec![glob::Pattern::new("model.safetensors").unwrap()];
    svc.hot
        .write()
        .await
        .huggingface
        .insert(REG.to_owned(), narrowed);
    let tree = json_of(
        call_service(
            &app,
            get(&api("/tree/main?recursive=true"), Some(USER_TOKEN)),
        )
        .await,
    )
    .await;
    let paths: Vec<_> = tree
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["path"])
        .collect();
    assert_eq!(paths, ["model.safetensors"]);
    let info = json_of(call_service(&app, get(&api(""), Some(USER_TOKEN))).await).await;
    assert_eq!(info["siblings"].as_array().map(Vec::len), Some(1), "{info}");

    let resp = call_service(&app, get(&api("/tree/main/onnx"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 502);

    server
        .mock("GET", Matcher::Any)
        .with_status(403)
        .create_async()
        .await;
    let resp = call_service(&app, get(&api("/revision/main"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 403);
    let resp = call_service(&app, get(&api("/refs"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 502);
    let message = header(&resp, "x-error-message").unwrap_or_default();
    assert_eq!(message, "the Hub answered 403");
}

const WARM_SERVED: [&str; 3] = ["model.safetensors", "config.json", "README.md"];
const WARM_REFUSED: [&str; 2] = ["pytorch_model.bin", "modeling_gpt2.py"];

fn warm_body(path: &str) -> String {
    // One shared SHA-256 would let the held-content link serve the second file without asking the Hub.
    format!("the bytes of {path}")
}

async fn warm_hub(fetches: impl Fn(&str) -> usize) -> (ServerGuard, Vec<mockito::Mock>) {
    use sha2::Digest;
    let mut server = Server::new_async().await;
    let esc = regex_escape(REPO);
    let files: Vec<&str> = WARM_SERVED.iter().chain(&WARM_REFUSED).copied().collect();
    let entries: Vec<_> = files
        .iter()
        .map(|f| {
            let body = warm_body(f);
            serde_json::json!({
                "type": "file", "oid": BODY_GIT, "size": body.len(), "path": f,
                "lfs": {"oid": hex::encode(sha2::Sha256::digest(&body)), "size": body.len(), "pointerSize": 134},
            })
        })
        .collect();
    let page = serde_json::Value::Array(entries).to_string();
    server
        .mock(
            "GET",
            Matcher::Regex(format!("^/api/models/{esc}/revision/")),
        )
        .with_body(
            serde_json::json!({
                "id": REPO, "sha": SHA, "lastModified": "2024-01-01T00:00:00.000Z",
                "gated": false, "private": false, "siblings": [],
            })
            .to_string(),
        )
        .create_async()
        .await;
    server
        .mock("GET", Matcher::Regex(format!("^/api/models/{esc}/refs")))
        .with_body(
            serde_json::json!({
                "branches": [{"name": "main", "ref": "refs/heads/main", "targetCommit": SHA}],
                "tags": [], "converts": [], "pullRequests": [],
            })
            .to_string(),
        )
        .create_async()
        .await;
    server
        .mock("GET", Matcher::Regex(format!("^/api/models/{esc}/tree/")))
        .with_body(&page)
        .create_async()
        .await;
    server
        .mock(
            "POST",
            Matcher::Regex(format!("^/api/models/{esc}/paths-info/")),
        )
        .with_body(&page)
        .create_async()
        .await;
    let mut resolves = Vec::new();
    for f in files {
        resolves.push(
            server
                .mock("GET", format!("/{REPO}/resolve/{SHA}/{f}").as_str())
                .with_body(warm_body(f))
                .expect(fetches(f))
                .create_async()
                .await,
        );
    }
    (server, resolves)
}

async fn warm_app(
    server: &Server,
    policy: HuggingfacePolicy,
) -> (impl TestService, Arc<batlehub_core::services::ProxyService>) {
    let parts = hub_parts(server, policy).await;
    let proxy = Arc::clone(&parts.proxy_svc);
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    (app, proxy)
}

#[actix_web::test]
async fn warming_fills_every_served_file_once_and_a_read_hits_the_cache() {
    let (server, resolves) = warm_hub(|f| usize::from(WARM_SERVED.contains(&f))).await;
    let (app, proxy) = warm_app(&server, policy()).await;

    let report = proxy.hf_warm(REG, REPO, 2).await;
    assert_eq!(
        (report.warmed, report.skipped, report.errors),
        (3, 2, 0),
        "{:?}",
        report.failures
    );

    let again = proxy.hf_warm(REG, &format!("{REPO}@main"), 2).await;
    assert_eq!((again.warmed, again.skipped, again.errors), (0, 5, 0));

    for f in WARM_SERVED {
        let resp = call_service(&app, get(&resolve("main", f), Some(USER_TOKEN))).await;
        assert_eq!(resp.status().as_u16(), 200, "{f}");
        assert_eq!(read_body(resp).await.as_ref(), warm_body(f).as_bytes());
    }
    for m in resolves {
        m.assert_async().await;
    }
}

#[actix_web::test]
async fn warming_fetches_nothing_outside_path_allow() {
    let allowed = ["model.safetensors", "README.md"];
    let (server, resolves) = warm_hub(|f| usize::from(allowed.contains(&f))).await;
    let mut p = policy();
    p.path_allow = vec![
        glob::Pattern::new("*.safetensors").unwrap(),
        glob::Pattern::new("*.md").unwrap(),
    ];
    let (_app, proxy) = warm_app(&server, p).await;

    let report = proxy.hf_warm(REG, &format!("{REPO}@{SHA}"), 4).await;
    assert_eq!((report.warmed, report.skipped, report.errors), (2, 3, 0));
    for m in resolves {
        m.assert_async().await;
    }
}

#[derive(Clone, Default)]
struct LogBuf(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[actix_web::test]
async fn an_unbounded_warm_logs_the_total_size() {
    let total: usize = WARM_SERVED
        .iter()
        .chain(&WARM_REFUSED)
        .map(|f| warm_body(f).len())
        .sum();
    for (path_allow, logged) in [(vec![], true), (vec!["*.md"], false)] {
        let (server, _resolves) = warm_hub(|_| 0).await;
        let mut p = policy();
        p.path_allow = path_allow
            .into_iter()
            .map(|g| glob::Pattern::new(g).unwrap())
            .collect();
        let (_app, proxy) = warm_app(&server, p).await;
        let buf = LogBuf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        proxy.hf_warm(REG, REPO, 1).await;
        let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            log.contains("huggingface.unbounded-warm") && log.contains(&format!("bytes={total}")),
            logged,
            "{log}"
        );
    }
}

/// RFC 0058 §4.5
#[actix_web::test]
async fn the_explorer_lists_a_commit_with_its_licence_gate_and_cached_size() {
    let server = hub().await;
    let app = app_with_parts(&server, policy(), |svc| {
        svc.artifact_meta = batlehub_adapters::in_memory::InMemoryArtifactMetaRepository::arc();
    })
    .await;
    for file in ["model.safetensors", "README.md"] {
        let resp = call_service(&app, get(&resolve(SHA, file), Some(USER_TOKEN))).await;
        assert_eq!(resp.status().as_u16(), 200, "{file}");
        let _ = read_body(resp).await;
    }
    let uri = format!(
        "/api/v1/explore/packages/{REG}/{}",
        REPO.replace('/', "%2F")
    );
    let resp = call_service(&app, get(&uri, Some(ADMIN_TOKEN))).await;
    let status = resp.status().as_u16();
    let body = json_of(resp).await;
    assert_eq!(status, 200, "{body}");
    let rows = body["versions"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "one row per commit, not per file: {body}");
    let row = &rows[0];
    assert_eq!(row["version"], SHA);
    assert_eq!(row["download_count"], 2);
    assert_eq!(row["license"], "other", "the model card's: {row}");
    assert_eq!(row["hub"]["gated"], false, "{row}");
    assert_eq!(row["hub"]["cached_files"], 2, "{row}");
    assert_eq!(row["hub"]["cached_bytes"], 2 * BODY.len(), "{row}");
    assert_eq!(body["selected"]["hub"], row["hub"]);
}

/// RFC 0058 §16.4: commits have no order.
#[actix_web::test]
async fn the_explorer_opens_on_mains_commit() {
    use batlehub_core::entities::{AccessAction, AccessEvent, AccessResult, PackageId, RefKind};
    use batlehub_core::ports::{RefResolutionRepository, StoredRefResolution};
    for main_at in [SHA, PR_SHA] {
        let server = hub().await;
        let refs = batlehub_adapters::in_memory::InMemoryRefResolutionRepository::new();
        let parts = hub_parts(&server, policy()).await;
        parts.proxy_svc.hot.write().await.ref_resolutions = Some(refs.clone());
        let other = if main_at == SHA { PR_SHA } else { SHA };
        for (git_ref, kind, sha, ago) in [
            ("main", RefKind::Branch, main_at, 60),
            ("v1", RefKind::Tag, other, 0),
        ] {
            let resolution = StoredRefResolution {
                kind,
                sha: sha.to_owned(),
                resolved_at: chrono::Utc::now() - chrono::Duration::seconds(ago),
                previous: None,
            };
            refs.upsert(REG, REPO, git_ref, &resolution).await.unwrap();
        }
        for sha in [SHA, PR_SHA] {
            parts
                .proxy_svc
                .repo
                .record_access(AccessEvent {
                    action_raw: None,
                    reason_code: None,
                    id: uuid::Uuid::new_v4(),
                    user_id: Some("seed".to_owned()),
                    user_role: Role::User,
                    package_id: Some(PackageId::new(REG, REPO, sha)),
                    action: AccessAction::Download,
                    result: AccessResult::Allowed,
                    timestamp: chrono::Utc::now(),
                    ip_address: None,
                    user_agent: None,
                    throttled_count: None,
                    detail: None,
                })
                .await
                .unwrap();
        }
        let app =
            build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
        let uri = format!(
            "/api/v1/explore/packages/{REG}/{}",
            REPO.replace('/', "%2F")
        );
        let resp = call_service(&app, get(&uri, Some(ADMIN_TOKEN))).await;
        let body = json_of(resp).await;
        assert_eq!(body["versions"].as_array().map(Vec::len), Some(2), "{body}");
        assert_eq!(body["default_version"], main_at, "{body}");
        assert_eq!(body["versions"][0]["version"], main_at, "{body}");
    }
}

/// §4.5's text; heavy case 32 found a `403` here.
#[actix_web::test]
async fn a_commit_past_the_tree_cap_is_refused_413_with_the_cap() {
    use batlehub_core::ports::{HuggingfaceRepoStore, InMemoryHuggingfaceRepoStore};
    use batlehub_core::services::protocols::huggingface::tree_index::TreeIndex;
    let server = hub().await;
    let store = Arc::new(InMemoryHuggingfaceRepoStore::default());
    let ttl = std::time::Duration::from_secs(60);
    assert!(store
        .acquire_walk(REG, REPO, SHA, "w", ttl)
        .await
        .unwrap()
        .is_some());
    assert!(store.mark_refused(REG, REPO, SHA, "w").await.unwrap());
    let app = app_with_parts(&server, policy(), |svc| {
        let index = Arc::new(TreeIndex::new(store, "test"));
        svc.hot
            .try_write()
            .expect("unshared")
            .huggingface_tree_index = index;
    })
    .await;
    for method in [actix_web::http::Method::HEAD, actix_web::http::Method::GET] {
        let req = with_token(
            TestRequest::default()
                .method(method.clone())
                .uri(&resolve(SHA, "model.safetensors")),
            Some(USER_TOKEN),
        )
        .to_request();
        let resp = call_service(&app, req).await;
        assert_eq!(resp.status().as_u16(), 413, "{method}");
    }
    let resp = call_service(&app, get(&resolve(SHA, "config.json"), Some(USER_TOKEN))).await;
    assert_eq!(resp.status().as_u16(), 413);
    let body = String::from_utf8_lossy(&read_body(resp).await).into_owned();
    assert!(
        body.contains(
            "has more than 1000000 files; this instance serves at most 1000000 per commit"
        ),
        "{body}"
    );
}
