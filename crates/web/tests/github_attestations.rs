//! RFC 0052: GitHub artifact attestations through a `github` registry.
//!
//! The one rule every case here guards: mise reads a `404` on this path as
//! "this tool has no attestations" and skips its check, so the route answers
//! `404` only when GitHub did, for a repository the registry can see.

use crate::common;
#[allow(unused_imports)]
use common::*;

use std::sync::Arc;

use actix_web::test::{call_service, read_body, TestRequest};
use batlehub_adapters::registry::github::GithubRegistryClient;
use batlehub_adapters::registry::UpstreamHttpOptions;
use batlehub_config::schema::RegistryMode;
use batlehub_core::ports::RegistryClient;
use mockito::{Matcher, Server};

const REG: &str = "gh";
const DIGEST: &str = "sha256:a476449f0000000000000000000000000000000000000000000000000000a033";

fn bundle() -> serde_json::Value {
    serde_json::json!({"mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json"})
}

async fn app(server: &Server) -> impl TestService {
    let parts = local_registry_app_parts(REG, "github", RegistryMode::Proxy, None);
    let client = GithubRegistryClient::new(server.url(), &UpstreamHttpOptions::default())
        .unwrap()
        .with_attestation_blob_origin(server.url());
    parts
        .proxy_svc
        .hot
        .write()
        .await
        .registries
        .insert(REG.to_owned(), Arc::new(client) as Arc<dyn RegistryClient>);
    build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await
}

fn path(registry: &str, repo: &str) -> String {
    format!("/proxy/{registry}/repos/{repo}/attestations/{DIGEST}")
}

async fn status_of(app: &impl TestService, uri: &str) -> u16 {
    call_service(app, TestRequest::get().uri(uri).to_request())
        .await
        .status()
        .as_u16()
}

#[actix_web::test]
async fn every_bundle_is_inlined_and_the_expiring_url_dropped() {
    let mut server = Server::new_async().await;
    let blob = format!("{}/blob/1?sig=SAS", server.url());
    server
        .mock(
            "GET",
            format!("/repos/cli/cli/attestations/{DIGEST}").as_str(),
        )
        .match_query(Matcher::UrlEncoded("per_page".into(), "30".into()))
        .with_body(
            serde_json::json!({"attestations": [{"bundle": null, "bundle_url": blob}]}).to_string(),
        )
        .create_async()
        .await;
    server
        .mock("GET", "/blob/1")
        .match_query(Matcher::Any)
        .with_body(
            snap::raw::Encoder::new()
                .compress_vec(bundle().to_string().as_bytes())
                .unwrap(),
        )
        .create_async()
        .await;
    let app = app(&server).await;
    let resp = call_service(
        &app,
        TestRequest::get()
            .uri(&format!("{}?per_page=30", path(REG, "cli/cli")))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status().as_u16(), 200);
    let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
    assert_eq!(doc["attestations"][0]["bundle"], bundle());
    assert!(doc["attestations"][0].get("bundle_url").is_none());
}

#[actix_web::test]
async fn githubs_404_is_relayed_for_a_visible_repository() {
    let mut server = Server::new_async().await;
    server
        .mock(
            "GET",
            format!("/repos/junegunn/fzf/attestations/{DIGEST}").as_str(),
        )
        .with_status(404)
        .create_async()
        .await;
    server
        .mock("GET", "/repos/junegunn/fzf")
        .with_body("{}")
        .create_async()
        .await;
    assert_eq!(
        status_of(&app(&server).await, &path(REG, "junegunn/fzf")).await,
        404
    );
}

#[actix_web::test]
async fn attestation_errors_are_never_404() {
    let mut server = Server::new_async().await;
    // Private to a token the registry lacks: GitHub says 404 twice.
    server
        .mock(
            "GET",
            format!("/repos/org/private/attestations/{DIGEST}").as_str(),
        )
        .with_status(404)
        .create_async()
        .await;
    server
        .mock("GET", "/repos/org/private")
        .with_status(404)
        .create_async()
        .await;
    server
        .mock(
            "GET",
            format!("/repos/org/down/attestations/{DIGEST}").as_str(),
        )
        .with_status(500)
        .create_async()
        .await;
    let app = app(&server).await;
    assert_eq!(
        status_of(&app, &path(REG, "org/private")).await,
        502,
        "private_repo_404_is_502"
    );
    assert_eq!(status_of(&app, &path(REG, "org/down")).await, 502);
    assert_eq!(
        status_of(&app, &path("nope", "org/x")).await,
        503,
        "unknown_registry_is_503"
    );
}

#[actix_web::test]
async fn another_kind_answers_503_not_its_route_not_found() {
    let parts = local_registry_app_parts("fj", "forgejo", RegistryMode::Proxy, None);
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    assert_eq!(status_of(&app, &path("fj", "org/x")).await, 503);
}

#[actix_web::test]
async fn out_of_bounds_parameters_are_refused_before_upstream() {
    let server = Server::new_async().await;
    let app = app(&server).await;
    let base = path(REG, "cli/cli");
    assert_eq!(status_of(&app, &format!("{base}?per_page=500")).await, 400);
    let short = format!("/proxy/{REG}/repos/cli/cli/attestations/sha256:abc");
    assert_eq!(
        status_of(&app, &short).await,
        400,
        "a short digest is refused, never 404"
    );
    let long = "x".repeat(300);
    assert_eq!(
        status_of(&app, &format!("{base}?predicate_type=https://{long}")).await,
        400
    );
}

#[actix_web::test]
async fn a_repository_named_raw_reaches_the_attestation_route() {
    let mut server = Server::new_async().await;
    let m = server
        .mock(
            "GET",
            format!("/repos/o/raw/attestations/{DIGEST}").as_str(),
        )
        .with_body(r#"{"attestations":[{"bundle":{"x":1}}]}"#)
        .create_async()
        .await;
    assert_eq!(
        status_of(&app(&server).await, &path(REG, "o/raw")).await,
        200
    );
    m.assert_async().await;
}

/// Rule 6: a `404` and an empty `200` are remembered for the negative TTL, so
/// mise asking again does not ask GitHub again.
#[actix_web::test]
async fn a_negative_answer_is_remembered() {
    let mut server = Server::new_async().await;
    let none = server
        .mock(
            "GET",
            format!("/repos/junegunn/fzf/attestations/{DIGEST}").as_str(),
        )
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    server
        .mock("GET", "/repos/junegunn/fzf")
        .with_body("{}")
        .create_async()
        .await;
    let empty = server
        .mock(
            "GET",
            format!("/repos/cli/cli/attestations/{DIGEST}").as_str(),
        )
        .with_body(r#"{"attestations":[]}"#)
        .expect(1)
        .create_async()
        .await;
    let app = app(&server).await;
    for _ in 0..3 {
        assert_eq!(status_of(&app, &path(REG, "junegunn/fzf")).await, 404);
        let resp = call_service(
            &app,
            TestRequest::get().uri(&path(REG, "cli/cli")).to_request(),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 200);
        let doc: serde_json::Value = serde_json::from_slice(&read_body(resp).await).unwrap();
        assert_eq!(doc["attestations"], serde_json::json!([]));
    }
    none.assert_async().await;
    empty.assert_async().await;
}

/// Rule 7: concurrent lookups of one digest join a single upstream call.
#[actix_web::test]
async fn concurrent_lookups_join_one_upstream_call() {
    let mut server = Server::new_async().await;
    let one = server
        .mock(
            "GET",
            format!("/repos/cli/cli/attestations/{DIGEST}").as_str(),
        )
        .with_body(r#"{"attestations":[]}"#)
        .expect(1)
        .create_async()
        .await;
    let app = app(&server).await;
    let uri = path(REG, "cli/cli");
    let (a, b, c) = futures::join!(
        status_of(&app, &uri),
        status_of(&app, &uri),
        status_of(&app, &uri)
    );
    assert_eq!((a, b, c), (200, 200, 200));
    one.assert_async().await;
}
