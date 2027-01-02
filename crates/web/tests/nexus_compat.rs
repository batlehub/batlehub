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

async fn get_json(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse<
            actix_web::body::EitherBody<actix_web::body::BoxBody>,
        >,
        Error = actix_web::Error,
    >,
    uri: &str,
    token: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut req = TestRequest::get().uri(uri).insert_header(("host", HUB));
    if let Some(token) = token {
        req = req.insert_header(("Authorization", bearer(token)));
    }
    let resp = call_service(app, req.to_request()).await;
    let status = resp.status().as_u16();
    let body = read_body(resp).await;
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    )
}

async fn publish_npm(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse<
            actix_web::body::EitherBody<actix_web::body::BoxBody>,
        >,
        Error = actix_web::Error,
    >,
    name: &str,
    version: &str,
) {
    let publish = TestRequest::put()
        .uri(&format!(
            "/repository/npm-hosted/{}",
            name.replace('/', "%2f")
        ))
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .set_json(npm_publish_payload(name, version))
        .to_request();
    assert_eq!(call_service(app, publish).await.status(), 200);
}

#[actix_web::test]
async fn the_rest_api_lists_a_published_version_as_a_component() {
    let app = make_host_routed_app(spec()).await;
    publish_npm(&app, "lodash", "4.17.21").await;

    let (status, page) = get_json(
        &app,
        "/service/rest/v1/components?repository=npm-hosted",
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    let item = &page["items"][0];
    assert_eq!(
        (
            &item["repository"],
            &item["format"],
            &item["name"],
            &item["version"]
        ),
        (
            &"npm-hosted".into(),
            &"npm".into(),
            &"lodash".into(),
            &"4.17.21".into()
        )
    );
    assert_eq!(page["continuationToken"], serde_json::Value::Null);
    let asset = &item["assets"][0];
    assert_eq!(asset["path"], "/lodash/-/lodash-4.17.21.tgz");
    let url = asset["downloadUrl"].as_str().expect("downloadUrl");
    assert_eq!(
        url,
        "http://hub.example.com/repository/npm-hosted/lodash/-/lodash-4.17.21.tgz"
    );
    assert_eq!(asset["checksum"]["sha256"].as_str().map(str::len), Some(64));

    let download = TestRequest::get()
        .uri(url.trim_start_matches("http://hub.example.com"))
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let resp = call_service(&app, download).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(body_text(resp).await, "fake-tarball-content");

    let id = item["id"].as_str().expect("id");
    let (status, one) = get_json(
        &app,
        &format!("/service/rest/v1/components/{id}"),
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!((status, &one["version"]), (200, &"4.17.21".into()));
    let asset_id = asset["id"].as_str().expect("asset id");
    let (status, a) = get_json(
        &app,
        &format!("/service/rest/v1/assets/{asset_id}"),
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!((status, &a["path"]), (200, &asset["path"]));
    let (status, _) = get_json(
        &app,
        &format!("/service/rest/v1/assets/{id}"),
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(status, 404);
}

#[actix_web::test]
async fn components_page_a_hundred_at_a_time() {
    let app = make_host_routed_app(spec()).await;
    for i in 0..102 {
        publish_npm(&app, &format!("pkg{i:03}"), "1.0.0").await;
    }
    let (_, first) = get_json(
        &app,
        "/service/rest/v1/components?repository=npm-hosted",
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(first["items"].as_array().map(Vec::len), Some(100));
    let token = first["continuationToken"].as_str().expect("a token");
    let (_, second) = get_json(
        &app,
        &format!("/service/rest/v1/components?repository=npm-hosted&continuationToken={token}"),
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(second["items"].as_array().map(Vec::len), Some(2));
    assert_eq!(second["items"][1]["name"], "pkg101");
    assert_eq!(second["continuationToken"], serde_json::Value::Null);
}

#[actix_web::test]
async fn search_finds_by_group_and_downloads_the_one_asset() {
    let app = make_host_routed_app(spec()).await;
    publish_npm(&app, "@acme/util", "1.0.0").await;
    publish_npm(&app, "@acme/util", "1.10.0").await;
    publish_npm(&app, "@other/util", "2.0.0").await;

    let (status, page) = get_json(
        &app,
        "/service/rest/v1/search?group=acme&name=util&sort=version",
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    let versions: Vec<&str> = page["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|c| c["version"].as_str())
        .collect();
    assert_eq!(versions, ["1.10.0", "1.0.0"]);

    let several = TestRequest::get()
        .uri("/service/rest/v1/search/assets/download?group=acme&name=util")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let resp = call_service(&app, several).await;
    assert_eq!(resp.status(), 400);
    assert_eq!(
        body_text(resp).await,
        "ValidationErrorXO{id='*', message='Search returned multiple assets, please refine \
         search criteria to find a single asset or use the sort query parameter to retrieve the \
         first result.'}"
    );

    let latest = TestRequest::get()
        .uri("/service/rest/v1/search/assets/download?group=acme&name=util&sort=version")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let resp = call_service(&app, latest).await;
    assert_eq!(resp.status(), 302);
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    assert_eq!(
        location.as_deref(),
        Some("http://hub.example.com/repository/npm-group/@acme/util/-/util-1.10.0.tgz")
    );
    let follow = TestRequest::get()
        .uri(
            location
                .as_deref()
                .unwrap_or_default()
                .trim_start_matches("http://hub.example.com"),
        )
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    assert_eq!(call_service(&app, follow).await.status(), 200);

    let none = TestRequest::get()
        .uri("/service/rest/v1/search/assets/download?group=nobody")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let resp = call_service(&app, none).await;
    assert_eq!(resp.status(), 404);
    assert_eq!(
        body_text(resp).await,
        "ValidationErrorXO{id='*', message='Asset search returned no results'}"
    );
}

#[actix_web::test]
async fn the_repositories_are_the_nexus_names() {
    let app = make_host_routed_app(spec()).await;
    let (status, repos) = get_json(&app, "/service/rest/v1/repositories", Some(USER_TOKEN)).await;
    assert_eq!(status, 200);
    let names: Vec<&str> = repos
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|r| r["name"].as_str())
        .collect();
    assert!(
        names.contains(&"npm-group") && names.contains(&"maven-releases"),
        "{names:?}"
    );
    let (status, one) = get_json(
        &app,
        "/service/rest/v1/repositories/maven-releases",
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        (&one["format"], &one["type"], &one["url"]),
        (
            &"maven2".into(),
            &"hosted".into(),
            &"http://hub.example.com/repository/maven-releases".into()
        )
    );
    let (status, _) = get_json(&app, "/service/rest/v1/repositories/nope", Some(USER_TOKEN)).await;
    assert_eq!(status, 404);
    let (status, _) = get_json(
        &app,
        "/service/rest/v1/components?repository=nope",
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(status, 404);
}

#[actix_web::test]
async fn an_unknown_or_forged_id_is_404() {
    let app = make_host_routed_app(spec()).await;
    publish_npm(&app, "lodash", "1.0.0").await;
    for id in ["garbage", "MQ", "MR9ucG0taG9zdGVkH2xvZGFzaB85LjkuOQ"] {
        let (status, _) = get_json(
            &app,
            &format!("/service/rest/v1/components/{id}"),
            Some(USER_TOKEN),
        )
        .await;
        assert_eq!(status, 404, "{id}");
    }
}

#[actix_web::test]
async fn the_rest_api_is_absent_while_nexus_compat_is_off() {
    let app = make_host_routed_app(HostRoutedSpec {
        registries: &[("npm1", "npm")],
        ..Default::default()
    })
    .await;
    for uri in [
        "/service/rest/v1/status",
        "/service/rest/v1/repositories",
        "/service/rest/v1/search",
    ] {
        let (status, _) = get_json(&app, uri, Some(USER_TOKEN)).await;
        assert_eq!(status, 404, "{uri}");
    }
}

#[actix_web::test]
async fn a_repository_the_caller_may_not_read_is_not_listed_or_found() {
    let app = make_host_routed_app(spec()).await;
    publish_npm(&app, "secret", "1.0.0").await;
    let list = "/service/rest/v1/components?repository=npm-hosted";
    let (_, user) = get_json(&app, list, Some(USER_TOKEN)).await;
    let id = user["items"][0]["id"]
        .as_str()
        .expect("the user reads it")
        .to_owned();

    let (status, _) = get_json(&app, list, None).await;
    assert_eq!(status, 404);
    let (status, _) = get_json(&app, &format!("/service/rest/v1/components/{id}"), None).await;
    assert_eq!(status, 404);
    let (_, repos) = get_json(&app, "/service/rest/v1/repositories", None).await;
    assert_eq!(repos, serde_json::json!([]));
    let (_, found) = get_json(&app, "/service/rest/v1/search?name=secret", None).await;
    assert_eq!(found["items"], serde_json::json!([]));
}

#[actix_web::test]
async fn maven_assets_are_searched_by_coordinate_and_extension() {
    let app = make_host_routed_app(spec()).await;
    let pom = r#"<?xml version="1.0" encoding="UTF-8"?>
<project><modelVersion>4.0.0</modelVersion><groupId>com.example</groupId>
<artifactId>mylib</artifactId><version>1.0.0</version></project>"#;
    let deploy = TestRequest::put()
        .uri("/repository/maven-releases/com/example/mylib/1.0.0/mylib-1.0.0.pom")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .insert_header(("Content-Type", "application/xml"))
        .set_payload(pom)
        .to_request();
    assert_eq!(call_service(&app, deploy).await.status(), 201);

    let (status, page) = get_json(
        &app,
        "/service/rest/v1/search/assets?repository=maven-releases&maven.groupId=com.example\
         &maven.artifactId=mylib&maven.extension=pom",
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    let asset = &page["items"][0];
    assert_eq!(asset["path"], "/com/example/mylib/1.0.0/mylib-1.0.0.pom");
    assert_eq!(asset["maven2"]["extension"], "pom");
    assert_eq!(asset["maven2"]["groupId"], "com.example");
    assert_eq!(page["items"].as_array().map(Vec::len), Some(1));
    let (_, none) = get_json(
        &app,
        "/service/rest/v1/search/assets?maven.artifactId=mylib&maven.classifier=sources",
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(none["items"], serde_json::json!([]));
}

fn upload_form(parts: &[(&str, Option<&str>, &[u8])]) -> (Vec<u8>, String) {
    let boundary = "nexusuploadboundary";
    let mut body = Vec::new();
    for (name, filename, bytes) in parts {
        let disposition = match filename {
            Some(f) => format!("form-data; name=\"{name}\"; filename=\"{f}\""),
            None => format!("form-data; name=\"{name}\""),
        };
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: {disposition}\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (body, format!("multipart/form-data; boundary={boundary}"))
}

async fn upload(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse<
            actix_web::body::EitherBody<actix_web::body::BoxBody>,
        >,
        Error = actix_web::Error,
    >,
    repository: &str,
    token: Option<&str>,
    parts: &[(&str, Option<&str>, &[u8])],
) -> (u16, String) {
    let (body, ct) = upload_form(parts);
    let mut req = TestRequest::post()
        .uri(&format!(
            "/service/rest/v1/components?repository={repository}"
        ))
        .insert_header(("host", HUB))
        .insert_header(("Content-Type", ct))
        .set_payload(body);
    if let Some(token) = token {
        req = req.insert_header(("Authorization", bearer(token)));
    }
    let resp = call_service(app, req.to_request()).await;
    let status = resp.status().as_u16();
    (status, body_text(resp).await)
}

fn npm_tarball(name: &str, version: &str) -> Vec<u8> {
    let manifest = serde_json::json!({ "name": name, "version": version }).to_string();
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "package/package.json", manifest.as_bytes())
        .expect("append");
    tar.into_inner().expect("tar").finish().expect("gzip")
}

async fn component_names(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse<
            actix_web::body::EitherBody<actix_web::body::BoxBody>,
        >,
        Error = actix_web::Error,
    >,
    repository: &str,
) -> Vec<(String, String)> {
    let (status, page) = get_json(
        app,
        &format!("/service/rest/v1/components?repository={repository}"),
        Some(USER_TOKEN),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    page["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|c| {
            (
                c["name"].as_str().unwrap_or_default().to_owned(),
                c["version"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

#[actix_web::test]
async fn an_npm_tarball_uploads_as_a_component_and_installs() {
    let app = make_host_routed_app(spec()).await;
    let tgz = npm_tarball("@acme/widget", "2.0.0");
    let (status, body) = upload(
        &app,
        "npm-hosted",
        Some(USER_TOKEN),
        &[("npm.asset", Some("widget-2.0.0.tgz"), &tgz)],
    )
    .await;
    assert_eq!(status, 204, "{body}");
    assert_eq!(
        component_names(&app, "npm-hosted").await,
        [("widget".to_owned(), "2.0.0".to_owned())]
    );
    let get = TestRequest::get()
        .uri("/repository/npm-hosted/@acme/widget/-/widget-2.0.0.tgz")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    let resp = call_service(&app, get).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(read_body(resp).await.to_vec(), tgz);
}

#[actix_web::test]
async fn a_maven_upload_puts_the_jar_and_a_generated_pom() {
    let app = make_host_routed_app(spec()).await;
    let (status, body) = upload(
        &app,
        "maven-releases",
        Some(USER_TOKEN),
        &[
            ("maven2.groupId", None, b"org.acme"),
            ("maven2.artifactId", None, b"tool"),
            ("maven2.version", None, b"1.2.0"),
            ("maven2.asset1", Some("tool.jar"), b"JAR BYTES"),
            ("maven2.asset1.extension", None, b"jar"),
        ],
    )
    .await;
    assert_eq!(status, 204, "{body}");
    assert_eq!(
        component_names(&app, "maven-releases").await,
        [("tool".to_owned(), "1.2.0".to_owned())]
    );
    for (file, want) in [
        ("tool-1.2.0.jar", "JAR BYTES"),
        ("tool-1.2.0.pom", "<artifactId>tool</artifactId>"),
    ] {
        let get = TestRequest::get()
            .uri(&format!(
                "/repository/maven-releases/org/acme/tool/1.2.0/{file}"
            ))
            .insert_header(("host", HUB))
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .to_request();
        let resp = call_service(&app, get).await;
        assert_eq!(resp.status(), 200, "{file}");
        let text = body_text(resp).await;
        assert!(text.contains(want), "{file}: {text}");
    }
}

#[actix_web::test]
async fn a_python_distribution_uploads_under_its_filename_coordinate() {
    let app = make_host_routed_app(spec()).await;
    let (status, body) = upload(
        &app,
        "pypi-hosted",
        Some(USER_TOKEN),
        &[("pypi.asset", Some("My_Pkg-0.3.1.tar.gz"), b"sdist")],
    )
    .await;
    assert_eq!(status, 204, "{body}");
    assert_eq!(
        component_names(&app, "pypi-hosted").await,
        [("my-pkg".to_owned(), "0.3.1".to_owned())]
    );
}

#[actix_web::test]
async fn a_nupkg_uploads_as_a_component() {
    let app = make_host_routed_app(spec()).await;
    let nupkg = make_sample_nupkg("Acme.Lib", "3.0.0", "lib");
    let (status, body) = upload(
        &app,
        "nuget-hosted",
        Some(USER_TOKEN),
        &[("nuget.asset", Some("Acme.Lib.3.0.0.nupkg"), &nupkg)],
    )
    .await;
    assert_eq!(status, 204, "{body}");
    assert_eq!(component_names(&app, "nuget-hosted").await.len(), 1);
}

#[actix_web::test]
async fn an_upload_is_refused_as_its_native_publish_is() {
    let app = make_host_routed_app(spec()).await;
    let tgz = npm_tarball("anon", "1.0.0");
    let asset = [("npm.asset", Some("anon-1.0.0.tgz"), tgz.as_slice())];
    let (status, _) = upload(&app, "npm-hosted", None, &asset).await;
    assert_eq!(
        status, 404,
        "an anonymous caller cannot browse the repository"
    );
    let (status, _) = upload(&app, "nowhere", Some(USER_TOKEN), &asset).await;
    assert_eq!(status, 404);
    let (status, body) = upload(
        &app,
        "npm-hosted",
        Some(USER_TOKEN),
        &[("pypi.asset", None, b"x")],
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = upload(&app, "cargo-hosted", Some(USER_TOKEN), &asset).await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = upload(
        &app,
        "npm-hosted",
        Some(USER_TOKEN),
        &[("npm.asset", Some("x.tgz"), b"not a tarball")],
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(component_names(&app, "npm-hosted").await.is_empty());
}

#[actix_web::test]
async fn a_component_is_deleted_by_its_id() {
    let app = make_host_routed_app(spec()).await;
    publish_npm(&app, "gone", "1.0.0").await;
    let (_, page) = get_json(
        &app,
        "/service/rest/v1/components?repository=npm-hosted",
        Some(USER_TOKEN),
    )
    .await;
    let id = page["items"][0]["id"].as_str().expect("id").to_owned();
    let delete = |token: Option<&str>| {
        let mut req = TestRequest::delete()
            .uri(&format!("/service/rest/v1/components/{id}"))
            .insert_header(("host", HUB));
        if let Some(token) = token {
            req = req.insert_header(("Authorization", bearer(token)));
        }
        req.to_request()
    };
    assert_eq!(call_service(&app, delete(None)).await.status(), 404);
    assert_eq!(
        call_service(&app, delete(Some(USER_TOKEN))).await.status(),
        204
    );
    assert!(component_names(&app, "npm-hosted").await.is_empty());
    assert_eq!(
        call_service(&app, delete(Some(USER_TOKEN))).await.status(),
        404
    );
    let get = TestRequest::get()
        .uri("/repository/npm-hosted/gone/-/gone-1.0.0.tgz")
        .insert_header(("host", HUB))
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .to_request();
    assert_eq!(call_service(&app, get).await.status(), 404);
}

#[actix_web::test]
async fn a_gem_uploads_as_a_component() {
    let app = make_host_routed_app(HostRoutedSpec {
        registries: &[("gems1", "rubygems")],
        nexus: &[("rubygems-hosted", "gems1")],
        ..Default::default()
    })
    .await;
    let gem = make_gem("shiny", "0.4.0");
    let (status, body) = upload(
        &app,
        "rubygems-hosted",
        Some(USER_TOKEN),
        &[("rubygems.asset", Some("shiny-0.4.0.gem"), &gem)],
    )
    .await;
    assert_eq!(status, 204, "{body}");
    assert_eq!(
        component_names(&app, "rubygems-hosted").await,
        [("shiny".to_owned(), "0.4.0".to_owned())]
    );
}
