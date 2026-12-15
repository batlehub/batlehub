//! RFC 0058 phase 6: a `hybrid` huggingface registry owns a repository per
//! name, decided at creation (§5.7). A repository created here is answered
//! from the hosted store and the Hub is never asked about it; any other is
//! proxied. Creating a name the Hub has needs `huggingface:repo:claim`, and a
//! Hub that cannot be asked (an outage, or a `401` `whoami-v2` does not vouch
//! for) refuses the creation with `503`.
//!
//! The Hub is a mockito server. `user` (`USER_TOKEN`) reads everything and
//! publishes under `acme` and `openai-community`; the claim, when a test
//! grants it, is on `openai-community`.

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
    Identity, Node, RegistryGrants, RegistryKind, Role, SubjectMatcher, Tier,
};
use batlehub_core::ports::RegistryClient;
use mockito::{Matcher, Mock, Server, ServerGuard};

const REG: &str = "hf";
const HUB_REPO: &str = "openai-community/gpt2";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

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

fn grants(claim: bool) -> RegistryGrants {
    let registry = GrantMap::new()
        .grant(
            SubjectMatcher::Role(Role::User),
            [Action::ReleasesList, Action::ReleasesRead],
        )
        .grant(
            SubjectMatcher::Role(Role::Admin),
            Action::ALL.iter().copied(),
        );
    let publish = |org: &str, claim: bool| {
        let mut verbs = vec![Action::ReleasesPublish];
        if claim {
            verbs.push(Action::HuggingfaceRepoClaim);
        }
        (
            org.to_owned(),
            Node::new(
                Tier::Namespace,
                org,
                Some(GrantMap::new().grant(SubjectMatcher::Role(Role::User), verbs)),
            ),
        )
    };
    RegistryGrants {
        kind: RegistryKind::Huggingface,
        registry: Node::new(Tier::Registry, REG, Some(registry)),
        namespaces: vec![publish("acme", false), publish("openai-community", claim)],
    }
}

struct App<S> {
    app: S,
    proxy: Arc<batlehub_core::services::ProxyService>,
}

async fn hybrid_app(server: &Server, claim: bool) -> App<impl TestService> {
    let parts = local_registry_app_parts(REG, "huggingface", RegistryMode::Hybrid, None);
    let client =
        HuggingfaceRegistryClient::new(server.url(), REG, &UpstreamHttpOptions::default()).unwrap();
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        hot.registries
            .insert(REG.to_owned(), Arc::new(client) as Arc<dyn RegistryClient>);
        hot.huggingface.insert(REG.to_owned(), policy());
        hot.huggingface_hybrid.insert(REG.to_owned());
        hot.grants.insert(REG.to_owned(), Arc::new(grants(claim)));
    }
    let proxy = Arc::clone(&parts.proxy_svc);
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    App { app, proxy }
}

fn regex_escape(s: &str) -> String {
    s.replace('.', "\\.")
}

/// The Hub's info document of `id`: its status is the claim check's answer.
async fn info(server: &mut ServerGuard, id: &str, status: usize) -> Mock {
    server
        .mock("GET", format!("/api/models/{id}").as_str())
        .with_status(status)
        .with_body("{}")
        .create_async()
        .await
}

async fn whoami(server: &mut ServerGuard, status: usize) -> Mock {
    server
        .mock("GET", "/api/whoami-v2")
        .with_status(status)
        .with_body(r#"{"type":"user","name":"op"}"#)
        .create_async()
        .await
}

/// `id` at [`SHA`] on the Hub: what a proxied `revision` read asks.
async fn hub_repo(server: &mut ServerGuard, id: &str) {
    let esc = regex_escape(id);
    server
        .mock(
            "GET",
            Matcher::Regex(format!("^/api/models/{esc}/revision/")),
        )
        .with_header("content-type", "application/json")
        .with_body(
            serde_json::json!({
                "id": id, "sha": SHA, "lastModified": "2024-01-01T00:00:00.000Z",
                "gated": false, "private": false,
                "siblings": [{"rfilename": "config.json"}],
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
}

/// Any request about `id` beyond its info document: none is expected.
async fn never_asked(server: &mut ServerGuard, id: &str) -> Vec<Mock> {
    let esc = regex_escape(id);
    let mut mocks = Vec::new();
    for re in [format!("^/api/models/{esc}/"), format!("^/{esc}/")] {
        for method in ["GET", "HEAD", "POST"] {
            mocks.push(
                server
                    .mock(method, Matcher::Regex(re.clone()))
                    .expect(0)
                    .create_async()
                    .await,
            );
        }
    }
    mocks
}

fn create_req(id: &str) -> actix_http::Request {
    let (org, name) = id.split_once('/').expect("org/name");
    TestRequest::post()
        .uri(&format!("/proxy/{REG}/api/repos/create"))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .set_json(serde_json::json!({"name": name, "organization": org, "type": "model"}))
        .to_request()
}

fn get(uri: &str) -> actix_http::Request {
    TestRequest::get()
        .uri(uri)
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request()
}

async fn status_and_text(resp: actix_web::dev::ServiceResponse) -> (u16, String) {
    let status = resp.status().as_u16();
    (
        status,
        String::from_utf8_lossy(&read_body(resp).await).into_owned(),
    )
}

async fn sha_of(resp: actix_web::dev::ServiceResponse) -> String {
    let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).expect("JSON");
    doc["sha"].as_str().unwrap_or_default().to_owned()
}

fn header<'a>(resp: &'a actix_web::dev::ServiceResponse, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

#[actix_web::test]
async fn a_repository_created_here_is_answered_here_and_the_hub_is_never_asked() {
    let mut server = Server::new_async().await;
    let asked = info(&mut server, "acme/llm", 404).await;
    let none = never_asked(&mut server, "acme/llm").await;
    let App { app, .. } = hybrid_app(&server, false).await;

    assert_eq!(
        call_service(&app, create_req("acme/llm")).await.status(),
        200
    );
    // `create_repo(exist_ok=True)` again: answered here, the Hub not asked.
    assert_eq!(
        call_service(&app, create_req("acme/llm")).await.status(),
        409
    );
    for uri in [
        "/api/models/acme/llm",
        "/api/models/acme/llm/revision/main",
        "/api/models/acme/llm/tree/main",
        "/api/models/acme/llm/refs",
    ] {
        let resp = call_service(&app, get(&format!("/proxy/{REG}{uri}"))).await;
        assert_eq!(resp.status(), 200, "{uri}");
        assert_eq!(header(&resp, "x-batlehub-origin"), Some("local"), "{uri}");
    }
    let resp = call_service(
        &app,
        get(&format!(
            "/proxy/{REG}/acme/llm/resolve/main/.gitattributes"
        )),
    )
    .await;
    assert_eq!(resp.status(), 200);
    asked.assert_async().await;
    for m in none {
        m.assert_async().await;
    }
}

#[actix_web::test]
async fn a_repository_not_created_here_is_proxied() {
    let mut server = Server::new_async().await;
    hub_repo(&mut server, HUB_REPO).await;
    let App { app, .. } = hybrid_app(&server, false).await;
    let resp = call_service(
        &app,
        get(&format!("/proxy/{REG}/api/models/{HUB_REPO}/revision/main")),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_ne!(header(&resp, "x-batlehub-origin"), Some("local"));
    assert_eq!(sha_of(resp).await, SHA);
}

#[actix_web::test]
async fn creating_a_name_the_hub_has_needs_the_claim() {
    let mut server = Server::new_async().await;
    let asked = info(&mut server, HUB_REPO, 200).await;
    let App { app, .. } = hybrid_app(&server, false).await;
    let (status, text) = status_and_text(call_service(&app, create_req(HUB_REPO)).await).await;
    assert_eq!(status, 403, "{text}");
    assert!(
        text.contains("exists on the upstream of registry 'hf'")
            && text.contains("needs huggingface:repo:claim"),
        "{text}"
    );
    asked.assert_async().await;

    // A gated repository: the same refusal, word for word.
    let mut gated = Server::new_async().await;
    gated
        .mock("GET", format!("/api/models/{HUB_REPO}").as_str())
        .with_status(401)
        .with_header("x-error-code", "GatedRepo")
        .create_async()
        .await;
    let App { app, .. } = hybrid_app(&gated, false).await;
    let (status, gated_text) =
        status_and_text(call_service(&app, create_req(HUB_REPO)).await).await;
    assert_eq!((status, gated_text), (403, text));

    // The claim holder creates it, and the Hub is not asked.
    let mut claimed = Server::new_async().await;
    let not_asked = info(&mut claimed, HUB_REPO, 200).await.expect(0);
    let App { app, .. } = hybrid_app(&claimed, true).await;
    assert_eq!(call_service(&app, create_req(HUB_REPO)).await.status(), 200);
    not_asked.assert_async().await;
}

#[actix_web::test]
async fn a_claimed_name_is_no_longer_served_from_the_proxy_cache() {
    let mut server = Server::new_async().await;
    hub_repo(&mut server, HUB_REPO).await;
    let App { app, proxy } = hybrid_app(&server, true).await;
    let uri = format!("/proxy/{REG}/api/models/{HUB_REPO}/revision/main");
    let resp = call_service(&app, get(&uri)).await;
    assert_eq!(sha_of(resp).await, SHA, "proxied and cached");

    assert_eq!(call_service(&app, create_req(HUB_REPO)).await.status(), 200);
    let resp = call_service(&app, get(&uri)).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "x-batlehub-origin"), Some("local"));
    assert_ne!(sha_of(resp).await, SHA);

    // Every other way into the proxy path (a legacy alias, a warm, the
    // Explorer) passes the grant on the canonical name, which refuses it.
    let user = Identity {
        user_id: Some("user".to_owned()),
        role: Role::User,
        ..Identity::anonymous()
    };
    let err = proxy
        .hf_admit(REG, HUB_REPO, &user, Action::ReleasesRead)
        .await
        .expect_err("refused");
    assert!(
        err.to_string().contains("was created on registry 'hf'"),
        "{err}"
    );
}

#[actix_web::test]
async fn a_hub_that_cannot_be_asked_refuses_the_creation_but_not_the_claim_holder() {
    let mut server = Server::new_async().await;
    info(&mut server, "openai-community/new", 503).await;
    let App { app, .. } = hybrid_app(&server, false).await;
    let (status, text) =
        status_and_text(call_service(&app, create_req("openai-community/new")).await).await;
    assert_eq!(status, 503, "{text}");
    assert!(text.contains("huggingface:repo:claim"), "{text}");

    let App { app, .. } = hybrid_app(&server, true).await;
    assert_eq!(
        call_service(&app, create_req("openai-community/new"))
            .await
            .status(),
        200
    );
}

#[actix_web::test]
async fn a_401_is_absent_only_while_whoami_vouches_for_the_token() {
    let mut server = Server::new_async().await;
    info(&mut server, "acme/a", 401).await;
    info(&mut server, "acme/b", 401).await;
    // Believed for five minutes: two creations, one whoami-v2.
    let vouched = whoami(&mut server, 200).await.expect(1);
    let App { app, .. } = hybrid_app(&server, false).await;
    assert_eq!(call_service(&app, create_req("acme/a")).await.status(), 200);
    assert_eq!(call_service(&app, create_req("acme/b")).await.status(), 200);
    vouched.assert_async().await;

    let mut revoked = Server::new_async().await;
    info(&mut revoked, "acme/c", 401).await;
    whoami(&mut revoked, 401).await;
    let App { app, .. } = hybrid_app(&revoked, false).await;
    let (status, text) = status_and_text(call_service(&app, create_req("acme/c")).await).await;
    assert_eq!(status, 503, "{text}");
    assert!(text.contains("whoami-v2 answered 401"), "{text}");
}

#[actix_web::test]
async fn a_write_into_a_hub_repository_is_refused_with_the_reason() {
    let mut server = Server::new_async().await;
    let none = never_asked(&mut server, HUB_REPO).await;
    let App { app, .. } = hybrid_app(&server, true).await;
    let base = format!("/proxy/{REG}/api/models/{HUB_REPO}");
    let writes = [
        format!("{base}/preupload/main"),
        format!("{base}/branch/dev"),
        format!("/proxy/{REG}/{HUB_REPO}.git/info/lfs/objects/batch"),
    ];
    for uri in &writes {
        let req = TestRequest::post()
            .uri(uri)
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .set_json(serde_json::json!({"files": [], "operation": "upload", "objects": []}))
            .to_request();
        let (status, text) = status_and_text(call_service(&app, req).await).await;
        assert_eq!(status, 403, "{uri}: {text}");
        assert!(text.contains("it is the Hub's repository"), "{uri}: {text}");
    }
    // A caller with no grant to publish learns nothing about which names are
    // hosted: the grant refuses first.
    let req = TestRequest::post()
        .uri(&format!("{base}/preupload/main"))
        .set_json(serde_json::json!({"files": []}))
        .to_request();
    let (status, text) = status_and_text(call_service(&app, req).await).await;
    assert!(matches!(status, 401 | 403), "{status}");
    assert!(!text.contains("the Hub's repository"), "{text}");
    for m in none {
        m.assert_async().await;
    }
}

fn delete_req(token: &str, id: &str) -> actix_http::Request {
    let (org, name) = id.split_once('/').expect("org/name");
    TestRequest::delete()
        .uri(&format!("/proxy/{REG}/api/repos/delete"))
        .insert_header(("Authorization", bearer(token)))
        .set_json(serde_json::json!({"name": name, "organization": org, "type": "model"}))
        .to_request()
}

/// RFC 0016 on a hybrid registry: a repository deleted here keeps its name,
/// so neither a read nor a new creation reaches the Hub, which has the name.
#[actix_web::test]
async fn a_deleted_repository_never_falls_through_to_the_hub() {
    let mut server = Server::new_async().await;
    let none = never_asked(&mut server, HUB_REPO).await;
    let info_asked = info(&mut server, HUB_REPO, 200).await.expect(0);
    let App { app, proxy } = hybrid_app(&server, true).await;
    assert_eq!(call_service(&app, create_req(HUB_REPO)).await.status(), 200);
    assert_eq!(
        call_service(&app, delete_req(ADMIN_TOKEN, HUB_REPO))
            .await
            .status(),
        200
    );
    for uri in [
        format!("/proxy/{REG}/api/models/{HUB_REPO}/revision/main"),
        format!("/proxy/{REG}/api/models/{HUB_REPO}"),
        format!("/proxy/{REG}/{HUB_REPO}/resolve/main/config.json"),
    ] {
        let resp = call_service(&app, get(&uri)).await;
        assert_eq!(resp.status(), 404, "{uri}");
        assert_eq!(header(&resp, "x-error-code"), Some("RepoNotFound"), "{uri}");
    }
    // The claim does not bring the name back: it is spent.
    let (status, text) = status_and_text(call_service(&app, create_req(HUB_REPO)).await).await;
    assert_eq!(status, 410, "{text}");
    // Nor does any other way into the proxy path.
    let user = Identity {
        user_id: Some("user".to_owned()),
        role: Role::User,
        ..Identity::anonymous()
    };
    assert!(proxy
        .hf_admit(REG, HUB_REPO, &user, Action::ReleasesRead)
        .await
        .is_err());
    info_asked.assert_async().await;
    for m in none {
        m.assert_async().await;
    }
}

/// A name the Hub owns is not this registry's to delete; a caller with no
/// `releases:delete` is refused before learning which names are hosted.
#[actix_web::test]
async fn deleting_a_hub_repository_is_refused() {
    let mut server = Server::new_async().await;
    let none = never_asked(&mut server, HUB_REPO).await;
    let App { app, .. } = hybrid_app(&server, false).await;
    let (status, text) =
        status_and_text(call_service(&app, delete_req(ADMIN_TOKEN, HUB_REPO)).await).await;
    assert_eq!(status, 403, "{text}");
    assert!(text.contains("it is the Hub's repository"), "{text}");
    let (status, text) =
        status_and_text(call_service(&app, delete_req(USER_TOKEN, HUB_REPO)).await).await;
    assert_eq!(status, 403, "{text}");
    assert!(!text.contains("the Hub's repository"), "{text}");
    for m in none {
        m.assert_async().await;
    }
}
