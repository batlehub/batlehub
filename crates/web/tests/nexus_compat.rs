use crate::common;
#[allow(unused_imports)]
use common::*;

use actix_web::test::{call_service, read_body, TestRequest};

use crate::host_routing::{
    json_ok, make_host_routed_app, npm_publish_payload, pypi_publish_body, HostRoutedSpec,
};

const HUB: &str = "hub.example.com";

fn spec() -> HostRoutedSpec<'static> {
    HostRoutedSpec {
        registries: &[
            ("npm1", "npm"),
            ("mvn", "maven"),
            ("pypi1", "pypi"),
            ("nuget1", "nuget"),
            ("crates1", "cargo"),
        ],
        by_host: &[],
        public: &[],
        nexus: &[
            ("npm-hosted", "npm1"),
            ("npm-group", "npm1"),
            ("maven-releases", "mvn"),
            ("pypi-hosted", "pypi1"),
            ("nuget-hosted", "nuget1"),
            ("cargo-hosted", "crates1"),
        ],
        ..Default::default()
    }
}

async fn body_text(
    resp: actix_web::dev::ServiceResponse<actix_web::body::EitherBody<actix_web::body::BoxBody>>,
) -> String {
    String::from_utf8(read_body(resp).await.to_vec()).expect("utf-8")
}

#[actix_web::test]
async fn npm_publishes_and_installs_under_its_nexus_names() {
    let app = make_host_routed_app(spec()).await;
    let publish = TestRequest::put()
        .uri("/repository/npm-hosted/lodash")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .set_json(npm_publish_payload("lodash", "4.17.21"))
        .to_request();
    assert_eq!(call_service(&app, publish).await.status(), 200);

    let read = TestRequest::get()
        .uri("/repository/npm-group/lodash/4.17.21")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let body = json_ok(call_service(&app, read).await).await;
    let tarball = "http://hub.example.com/repository/npm-group/lodash/4.17.21/tarball";
    assert_eq!(body["dist"]["tarball"], tarball);

    let download = TestRequest::get()
        .uri("/repository/npm-group/lodash/4.17.21/tarball")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let resp = call_service(&app, download).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(body_text(resp).await, "fake-tarball-content");
}

#[actix_web::test]
async fn the_native_path_is_unchanged_beside_the_nexus_one() {
    let app = make_host_routed_app(spec()).await;
    let publish = TestRequest::put()
        .uri("/proxy/npm1/lodash")
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .set_json(npm_publish_payload("lodash", "1.0.0"))
        .to_request();
    call_service(&app, publish).await;
    let read = TestRequest::get()
        .uri("/proxy/npm1/lodash/1.0.0")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let body = json_ok(call_service(&app, read).await).await;
    assert_eq!(
        body["dist"]["tarball"],
        "http://hub.example.com/proxy/npm1/lodash/1.0.0/tarball"
    );
}

#[actix_web::test]
async fn an_anonymous_publish_is_refused_as_on_the_native_path() {
    let app = make_host_routed_app(spec()).await;
    for uri in ["/repository/npm-hosted/lodash", "/proxy/npm1/lodash"] {
        let publish = TestRequest::put()
            .uri(uri)
            .insert_header(("host", HUB))
            .set_json(npm_publish_payload("lodash", "1.0.0"))
            .to_request();
        assert_eq!(call_service(&app, publish).await.status(), 401, "{uri}");
    }
}

#[actix_web::test]
async fn maven_deploys_and_resolves_without_the_maven2_segment() {
    let app = make_host_routed_app(spec()).await;
    let path = "com/example/mylib/1.0.0/mylib-1.0.0.pom";
    let pom = r#"<?xml version="1.0" encoding="UTF-8"?>
<project><modelVersion>4.0.0</modelVersion><groupId>com.example</groupId>
<artifactId>mylib</artifactId><version>1.0.0</version></project>"#;
    let deploy = TestRequest::put()
        .uri(&format!("/repository/maven-releases/{path}"))
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(pom)
        .to_request();
    assert_eq!(call_service(&app, deploy).await.status(), 201);

    let read = TestRequest::get()
        .uri(&format!("/repository/maven-releases/{path}"))
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let resp = call_service(&app, read).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(body_text(resp).await, pom);
}

#[actix_web::test]
async fn twine_uploads_at_the_root_and_pip_reads_simple_under_the_nexus_name() {
    let app = make_host_routed_app(spec()).await;
    let (body, content_type) = pypi_publish_body("my-pkg", "1.0.0");
    let upload = TestRequest::post()
        .uri("/repository/pypi-hosted/")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .insert_header(("Content-Type", content_type))
        .set_payload(body)
        .to_request();
    assert!(call_service(&app, upload).await.status().is_success());

    let simple = TestRequest::get()
        .uri("/repository/pypi-hosted/simple/my-pkg/")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let html = body_text(call_service(&app, simple).await).await;
    let link = "http://hub.example.com/repository/pypi-hosted/packages/my-pkg-1.0.0.tar.gz";
    assert!(html.contains(link), "{html}");
    assert!(!html.contains("/proxy/"), "{html}");

    let download = TestRequest::get()
        .uri("/repository/pypi-hosted/packages/my-pkg-1.0.0.tar.gz")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    assert_eq!(call_service(&app, download).await.status(), 200);
}

#[actix_web::test]
async fn the_nuget_service_index_is_rooted_at_the_nexus_name() {
    let app = make_host_routed_app(spec()).await;
    let read = TestRequest::get()
        .uri("/repository/nuget-hosted/index.json")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let body = json_ok(call_service(&app, read).await).await;
    let text = body.to_string();
    assert!(
        text.contains("http://hub.example.com/repository/nuget-hosted/nuget/v3/"),
        "{text}"
    );
    assert!(!text.contains("/proxy/"), "{text}");
}

#[actix_web::test]
async fn an_unknown_nexus_name_is_404() {
    let app = make_host_routed_app(spec()).await;
    let read = TestRequest::get()
        .uri("/repository/npm-proxy/lodash")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    assert_eq!(call_service(&app, read).await.status(), 404);
}

#[actix_web::test]
async fn the_cargo_config_sends_downloads_back_under_the_nexus_name() {
    let app = make_host_routed_app(spec()).await;
    let read = TestRequest::get()
        .uri("/repository/cargo-hosted/config.json")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let body = json_ok(call_service(&app, read).await).await;
    assert_eq!(
        body["dl"],
        "http://hub.example.com/repository/cargo-hosted/{crate}/{version}/download"
    );
}
