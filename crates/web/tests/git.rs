//! RFC 0056 §13, Integration: git over smart HTTP against an in-memory
//! mirror — the route table of §4.2, its order of checks, and the request
//! bounds of §6.5. The mirror answers a text naming what reached it, so a
//! test sees which refs the service advertised and whether it fetched.

use crate::common;
#[allow(unused_imports)]
use common::*;

use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use actix_web::test::{call_service, read_body, TestRequest};
use base64::Engine as _;
use batlehub_adapters::in_memory::InMemoryGitMirror;
use batlehub_config::schema::RegistryMode;
use batlehub_core::entities::{
    Action, GitOid, GitRef, GitRepo, GitSnapshot, GrantMap, Node, RegistryGrants, RegistryKind,
    Role, SubjectMatcher, Tier,
};
use batlehub_core::ports::{GitMirrorError, GitRefreshOutcome};
use batlehub_core::services::git::{GitFacet, GitRefreshes};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const ADV: &str = "application/x-git-upload-pack-advertisement";

/// Who may do what: admin everything, the user `releases:read` only (an
/// authenticated non-reader of source), anonymous nothing.
fn closed() -> RbacFixture {
    RbacFixture {
        roles: HashMap::from([
            (Role::Anonymous, vec![]),
            (Role::User, vec!["releases:read".to_owned()]),
            (Role::Admin, vec!["*".to_owned()]),
        ]),
        groups: HashMap::new(),
    }
}

/// Everyone may clone.
fn open() -> RbacFixture {
    RbacFixture {
        roles: HashMap::from([
            (
                Role::Anonymous,
                vec!["releases:read".to_owned(), "source:read".to_owned()],
            ),
            (
                Role::User,
                vec!["releases:read".to_owned(), "source:read".to_owned()],
            ),
            (Role::Admin, vec!["*".to_owned()]),
        ]),
        groups: HashMap::new(),
    }
}

fn snapshot(
    kind: RegistryKind,
    registry: &str,
    path: &str,
    generation: u64,
    main: &str,
) -> GitSnapshot {
    let r = |name: &str, sha: &str| GitRef {
        name: name.into(),
        target: GitOid::parse(sha).unwrap(),
        peeled: None,
        date: None,
    };
    GitSnapshot {
        repo: GitRepo::parse(kind, registry, path).unwrap(),
        generation,
        previous: generation.checked_sub(1).filter(|g| *g > 0),
        fetched_at: chrono::Utc::now(),
        head: Some("refs/heads/main".into()),
        refs: vec![r("refs/heads/main", main), r("refs/tags/v1", A)],
        packs: Vec::new(),
    }
}

/// A forge registry `name` of `kind` with `[git]` on for `repos` (off when
/// `None`), grants from `perms`, and short waits.
async fn lab(
    name: &str,
    kind: &str,
    perms: &RbacFixture,
    repos: Option<&[&str]>,
    mirror: Arc<InMemoryGitMirror>,
) -> impl TestService {
    let parts = lab_parts(name, kind, perms, repos, mirror).await;
    build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await
}

/// [`lab`]'s parts, for a test that edits the chain or blocks a version first.
async fn lab_parts(
    name: &str,
    kind: &str,
    perms: &RbacFixture,
    repos: Option<&[&str]>,
    mirror: Arc<InMemoryGitMirror>,
) -> LocalRegistryAppParts {
    let parts = local_registry_app_parts(name, kind, RegistryMode::Proxy, None);
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        hot.grants.insert(
            name.to_owned(),
            Arc::new(fixture_grants(name, kind, &RegistryMode::Proxy, perms)),
        );
        hot.git_refreshes = Arc::new(GitRefreshes::with_waits(
            Duration::from_millis(50),
            Duration::from_millis(150),
        ));
        if let Some(repos) = repos {
            hot.git.insert(
                name.to_owned(),
                Arc::new(GitFacet {
                    kind: kind.parse().unwrap(),
                    mirror,
                    repos: repos.iter().map(|s| (*s).to_owned()).collect(),
                    refs: vec!["refs/heads/*".into(), "refs/tags/*".into()],
                    max_repo_bytes: 1 << 20,
                    remote: "https://github.com".into(),
                }),
            );
        }
    }
    parts
}

async fn gh(perms: &RbacFixture, mirror: &Arc<InMemoryGitMirror>) -> impl TestService {
    lab(
        "gh",
        "github",
        perms,
        Some(&["rbenv/ruby-build", "pyenv/*"]),
        Arc::clone(mirror),
    )
    .await
}

fn held(mirror: &InMemoryGitMirror, path: &str, generation: u64, main: &str) {
    mirror.put(snapshot(RegistryKind::Github, "gh", path, generation, main));
}

fn info_refs(path: &str, token: Option<&str>) -> TestRequest {
    let mut req = TestRequest::get()
        .uri(&format!(
            "/proxy/gh/{path}/info/refs?service=git-upload-pack"
        ))
        .insert_header(("Git-Protocol", "version=2"));
    if let Some(t) = token {
        req = req.insert_header(("Authorization", bearer(t)));
    }
    req
}

fn upload_pack(path: &str, body: Vec<u8>) -> TestRequest {
    TestRequest::post()
        .uri(&format!("/proxy/gh/{path}/git-upload-pack"))
        .insert_header(("Git-Protocol", "version=2"))
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_payload(body)
}

async fn text(resp: actix_web::dev::ServiceResponse) -> String {
    String::from_utf8_lossy(&read_body(resp).await).into_owned()
}

fn header<'a>(resp: &'a actix_web::dev::ServiceResponse, name: &str) -> &'a str {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

// ── §4.2's route table ──────────────────────────────────────────────────────

#[actix_web::test]
async fn the_advertisement_is_served_with_git_s_headers() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let app = gh(&open(), &mirror).await;
    let resp = call_service(&app, info_refs("rbenv/ruby-build.git", None).to_request()).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "content-type"), ADV);
    assert_eq!(header(&resp, "cache-control"), "no-cache");
    let body = text(resp).await;
    assert!(body.starts_with("info/refs v2 gen 1\n"), "{body}");
    assert!(
        body.contains(&format!("{B} HEAD\n{B} refs/heads/main\n{A} refs/tags/v1")),
        "{body}"
    );
    assert_eq!(mirror.refresh_calls(), 0, "fresh: nothing fetched");
}

#[actix_web::test]
async fn a_cold_post_runs_every_step_and_answers_with_a_result() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let app = gh(&closed(), &mirror).await;
    let resp = call_service(
        &app,
        upload_pack("rbenv/ruby-build", b"0014command=ls-refs\n0000".to_vec()).to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        header(&resp, "content-type"),
        "application/x-git-upload-pack-result"
    );
    let body = text(resp).await;
    assert!(body.starts_with("upload-pack v2 gen 1\n"), "{body}");
    assert!(body.ends_with("0014command=ls-refs\n0000"), "{body}");

    // A POST is checked like a GET: anonymous is challenged.
    let resp = call_service(
        &app,
        TestRequest::post()
            .uri("/proxy/gh/rbenv/ruby-build/git-upload-pack")
            .set_payload("0000")
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 401);
}

/// Protocol v0 (§4.2, phase 3): a request without `Git-Protocol: version=2`
/// — libgit2, so cargo — reaches the mirror as v0, the `GET` and the `POST`
/// alike, after the same steps as v2.
#[actix_web::test]
async fn a_request_without_git_protocol_is_v0_on_both_routes() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let app = gh(&closed(), &mirror).await;
    let resp = call_service(
        &app,
        TestRequest::get()
            .uri("/proxy/gh/rbenv/ruby-build.git/info/refs?service=git-upload-pack")
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "content-type"), ADV);
    let body = text(resp).await;
    assert!(body.starts_with("info/refs v0 gen 1\n"), "{body}");
    assert!(body.contains(&format!("{B} refs/heads/main")), "{body}");

    let round = format!("0032want {B} multi_ack_detailed\n00000032have {A}\n0000");
    let resp = call_service(
        &app,
        TestRequest::post()
            .uri("/proxy/gh/rbenv/ruby-build.git/git-upload-pack")
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .set_payload(round.clone())
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        header(&resp, "content-type"),
        "application/x-git-upload-pack-result"
    );
    let body = text(resp).await;
    assert!(body.starts_with("upload-pack v0 gen 1\n"), "{body}");
    assert!(
        body.ends_with(&round),
        "the round reached the mirror whole: {body}"
    );

    // v0 is checked like v2: anonymous on a closed registry is challenged.
    let resp = call_service(
        &app,
        TestRequest::get()
            .uri("/proxy/gh/rbenv/ruby-build/info/refs?service=git-upload-pack")
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 401);
    assert_eq!(mirror.refresh_calls(), 0);
}

/// A shallow fetch (`deepen 1`) is not refused at the route: it reaches the
/// mirror as sent, in both protocol versions.
#[actix_web::test]
async fn a_shallow_request_reaches_the_mirror_whole() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let app = gh(&open(), &mirror).await;
    let v2 =
        format!("0012command=fetch\n0001000eofs-delta\n0032want {B}\n000ddeepen 1\n0009done\n0000");
    let resp = call_service(
        &app,
        upload_pack("rbenv/ruby-build", v2.clone().into_bytes()).to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = text(resp).await;
    assert!(body.starts_with("upload-pack v2 gen 1\n"), "{body}");
    assert!(body.ends_with(&v2), "{body}");

    let v0 = format!("0032want {B} multi_ack_detailed\n000ddeepen 1\n0000");
    let resp = call_service(
        &app,
        TestRequest::post()
            .uri("/proxy/gh/rbenv/ruby-build/git-upload-pack")
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .set_payload(v0.clone())
            .to_request(),
    )
    .await;
    let body = text(resp).await;
    assert!(body.starts_with("upload-pack v0 gen 1\n"), "{body}");
    assert!(body.ends_with(&v0), "{body}");
}

#[actix_web::test]
async fn push_is_refused_as_text_on_both_receive_pack_routes() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = gh(&open(), &mirror).await;
    for req in [
        TestRequest::get().uri("/proxy/gh/rbenv/ruby-build/info/refs?service=git-receive-pack"),
        TestRequest::post()
            .uri("/proxy/gh/rbenv/ruby-build/git-receive-pack")
            .set_payload("0000"),
    ] {
        let resp = call_service(&app, req.to_request()).await;
        assert_eq!(resp.status(), 403);
        assert!(header(&resp, "content-type").starts_with("text/plain"));
        assert_eq!(
            text(resp).await,
            "pushing is not served by this instance (read-only mirror)\n"
        );
    }
}

#[actix_web::test]
async fn dumb_http_and_a_serviceless_info_refs_stay_the_registry_s_404() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let app = gh(&open(), &mirror).await;
    for uri in [
        "/proxy/gh/rbenv/ruby-build/HEAD",
        "/proxy/gh/rbenv/ruby-build/objects/info/packs",
        "/proxy/gh/rbenv/ruby-build/info/refs",
        "/proxy/gh/rbenv/ruby-build/info/refs?service=git-upload-archive",
    ] {
        let resp = call_service(&app, TestRequest::get().uri(uri).to_request()).await;
        assert_eq!(resp.status(), 404, "{uri}");
    }
}

#[actix_web::test]
async fn with_git_off_a_git_path_is_no_route_s_404() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = lab("gh", "github", &open(), None, Arc::clone(&mirror)).await;
    for req in [
        info_refs("rbenv/ruby-build", None),
        upload_pack("rbenv/ruby-build", b"0000".to_vec()),
        TestRequest::post().uri("/proxy/gh/rbenv/ruby-build/git-receive-pack"),
    ] {
        let resp = call_service(&app, req.to_request()).await;
        assert_eq!(resp.status(), 404);
        assert!(text(resp).await.contains("registry 'gh' has no route for"));
    }
    assert_eq!(mirror.refresh_calls(), 0);
}

// ── the order of checks ────────────────────────────────────────────────────

#[actix_web::test]
async fn anonymous_is_challenged_and_a_non_reader_refused_before_the_allowlist() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = gh(&closed(), &mirror).await;
    // Outside `repos` too: step 2 comes first, so the allowlist is not told.
    for path in ["rbenv/ruby-build", "other/repo"] {
        let resp = call_service(&app, info_refs(path, None).to_request()).await;
        assert_eq!(resp.status(), 401, "{path}");
        assert!(header(&resp, "www-authenticate").starts_with("Basic"));
        let resp = call_service(&app, info_refs(path, Some(USER_TOKEN)).to_request()).await;
        assert_eq!(resp.status(), 403, "{path}");
    }
    assert_eq!(mirror.refresh_calls(), 0);
}

#[actix_web::test]
async fn git_s_basic_credential_reaches_the_providers() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let app = gh(&closed(), &mirror).await;
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("token:{ADMIN_TOKEN}"));
    let resp = call_service(
        &app,
        info_refs("rbenv/ruby-build", None)
            .insert_header(("Authorization", format!("Basic {basic}")))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn outside_repos_is_an_err_and_the_mirror_is_never_fetched() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = gh(&open(), &mirror).await;
    for req in [
        info_refs("rbenv/ruby-build-extras", None),
        upload_pack("rbenv/ruby-build-extras", b"0000".to_vec()),
    ] {
        let resp = call_service(&app, req.to_request()).await;
        assert_eq!(resp.status(), 200);
        let body = text(resp).await;
        assert!(
            body.contains(
                "ERR repository allowlist: 'rbenv/ruby-build-extras' is not listed for registry \
                 'gh'; ask an administrator to add it to [registries.git].repos"
            ),
            "{body}"
        );
    }
    assert_eq!(mirror.refresh_calls(), 0);
}

/// §14 q16: a namespace grant reaches the repositories under it, and no other.
#[actix_web::test]
async fn a_namespace_grant_that_does_not_cover_the_repository_is_refused() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    held(&mirror, "pyenv/pyenv", 1, B);
    let parts = local_registry_app_parts("gh", "github", RegistryMode::Proxy, None);
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        hot.grants.insert("gh".to_owned(), Arc::new(rbenv_only()));
        hot.git.insert("gh".to_owned(), facet(&mirror));
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let ok = call_service(
        &app,
        info_refs("rbenv/ruby-build", Some(USER_TOKEN)).to_request(),
    )
    .await;
    assert_eq!(ok.status(), 200);
    let refused = call_service(
        &app,
        info_refs("pyenv/pyenv", Some(USER_TOKEN)).to_request(),
    )
    .await;
    assert_eq!(refused.status(), 403);
}

/// §14 q17: one repository whatever the case of the URL, and the grant is
/// judged on the lowercased name.
#[actix_web::test]
async fn a_mixed_case_path_is_the_lowercased_mirror() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let parts = local_registry_app_parts("gh", "github", RegistryMode::Proxy, None);
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        hot.grants.insert("gh".to_owned(), Arc::new(rbenv_only()));
        hot.git.insert("gh".to_owned(), facet(&mirror));
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let resp = call_service(
        &app,
        info_refs("RBenv/Ruby-Build", Some(USER_TOKEN)).to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(text(resp).await.contains(&format!("{B} refs/heads/main")));
    assert_eq!(
        mirror.refresh_calls(),
        0,
        "the held lowercased mirror answered"
    );
}

fn rbenv_only() -> RegistryGrants {
    RegistryGrants {
        kind: RegistryKind::Github,
        registry: Node::new(Tier::Registry, "registry:gh", None),
        namespaces: vec![(
            "rbenv".to_owned(),
            Node::new(
                Tier::Namespace,
                "namespace:rbenv",
                Some(GrantMap::new().grant(
                    SubjectMatcher::Anyone,
                    vec![Action::ReleasesRead, Action::SourceRead],
                )),
            ),
        )],
    }
}

fn facet(mirror: &Arc<InMemoryGitMirror>) -> Arc<GitFacet> {
    Arc::new(GitFacet {
        kind: RegistryKind::Github,
        mirror: Arc::clone(mirror) as Arc<dyn batlehub_core::ports::GitMirror>,
        repos: vec!["rbenv/ruby-build".into(), "pyenv/pyenv".into()],
        refs: vec!["refs/heads/*".into(), "refs/tags/*".into()],
        max_repo_bytes: 1 << 20,
        remote: "https://github.com".into(),
    })
}

#[actix_web::test]
async fn gitlab_s_dash_path_is_never_read_as_a_repository() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = lab(
        "gl",
        "gitlab",
        &open(),
        Some(&["group/*"]),
        Arc::clone(&mirror),
    )
    .await;
    let resp = call_service(
        &app,
        TestRequest::post()
            .uri("/proxy/gl/group/-/raw/git-upload-pack")
            .set_payload("0000")
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 404);
    assert!(text(resp).await.contains("has no route"));
    // The raw route keeps its path even when it ends in `info/refs`.
    let resp = call_service(
        &app,
        TestRequest::get()
            .uri("/proxy/gl/group/proj/-/raw/main/info/refs?service=git-upload-pack")
            .to_request(),
    )
    .await;
    assert_ne!(header(&resp, "content-type"), ADV);
    assert_eq!(mirror.refresh_calls(), 0);
}

// ── freshness ──────────────────────────────────────────────────────────────

/// §14 q18: a client that read the advertisement just before a refresh may
/// still want the tip it saw.
#[actix_web::test]
async fn the_previous_generation_s_tips_reach_the_want_check() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, A);
    held(&mirror, "rbenv/ruby-build", 2, B);
    let app = gh(&open(), &mirror).await;
    let resp = call_service(
        &app,
        upload_pack("rbenv/ruby-build", b"0012command=fetch\n0000".to_vec()).to_request(),
    )
    .await;
    let body = text(resp).await;
    assert!(body.starts_with("upload-pack v2 gen 2\n"), "{body}");
    assert!(body.contains(&format!("{B} refs/heads/main")), "{body}");
    assert!(body.contains(&format!("previous {A}")), "{body}");
}

/// §14 q19: a first clone waits on the refresh a bounded time, then tells
/// the client to retry; the refresh keeps running.
#[actix_web::test]
async fn a_waiter_with_no_snapshot_answers_being_fetched_after_its_bound() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    mirror.on_refresh(Err(GitMirrorError::RefreshRunning));
    let app = gh(&open(), &mirror).await;
    let resp = call_service(&app, info_refs("rbenv/ruby-build", None).to_request()).await;
    assert_eq!(resp.status(), 200);
    let body = text(resp).await;
    assert!(
        body.contains("ERR mirror of rbenv/ruby-build is being fetched, retry"),
        "{body}"
    );
    assert!(mirror.refresh_calls() >= 1);
}

#[actix_web::test]
async fn a_cold_mirror_is_fetched_then_served() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    mirror.on_refresh(Ok(GitRefreshOutcome::Updated(snapshot(
        RegistryKind::Github,
        "gh",
        "pyenv/pyenv",
        1,
        B,
    ))));
    let app = gh(&open(), &mirror).await;
    let resp = call_service(&app, info_refs("pyenv/pyenv", None).to_request()).await;
    assert!(text(resp).await.starts_with("info/refs v2 gen 1\n"));
    assert_eq!(mirror.refresh_calls(), 1);
}

#[actix_web::test]
async fn an_unreachable_upstream_with_nothing_held_is_a_fixed_err() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = gh(&open(), &mirror).await;
    let body = text(call_service(&app, info_refs("pyenv/pyenv", None).to_request()).await).await;
    assert!(
        body.contains("ERR upstream unreachable and no mirror of pyenv/pyenv is held"),
        "{body}"
    );
}

// ── RegistryInfo (§14 q20) ─────────────────────────────────────────────────

#[actix_web::test]
async fn registry_info_shows_git_and_only_the_repos_the_caller_reaches() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let parts = local_registry_app_parts("gh", "github", RegistryMode::Proxy, None);
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        let mut grants = rbenv_only();
        // The user reads releases registry-wide (so the registry is listed)
        // and clones only under `rbenv`.
        grants.registry = Node::new(
            Tier::Registry,
            "registry:gh",
            Some(
                GrantMap::new()
                    .grant(SubjectMatcher::Anyone, vec![Action::ReleasesRead])
                    .grant(SubjectMatcher::Role(Role::Admin), vec![Action::SourceRead]),
            ),
        );
        hot.grants.insert("gh".to_owned(), Arc::new(grants));
        hot.git.insert("gh".to_owned(), facet(&mirror));
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let git_of = |v: serde_json::Value| {
        v.as_array()
            .and_then(|a| a.iter().find(|r| r["name"] == "gh"))
            .map(|r| r["git"].clone())
            .unwrap()
    };
    let as_user = call_service(
        &app,
        TestRequest::get()
            .uri("/api/v1/registries")
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .to_request(),
    )
    .await;
    let user: serde_json::Value = actix_web::test::read_body_json(as_user).await;
    assert_eq!(
        git_of(user),
        serde_json::json!({"enabled": true, "repos": ["rbenv/ruby-build"], "remote": "https://github.com"})
    );
    let admin = get_json(&app, "/api/v1/registries").await;
    assert_eq!(
        git_of(admin),
        serde_json::json!({
            "enabled": true,
            "repos": ["rbenv/ruby-build", "pyenv/pyenv"],
            "remote": "https://github.com"
        })
    );
}

#[actix_web::test]
async fn a_caller_who_clones_nothing_sees_enabled_alone() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = gh(&closed(), &mirror).await;
    let resp = call_service(
        &app,
        TestRequest::get()
            .uri("/api/v1/registries")
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .to_request(),
    )
    .await;
    let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
    let gh = v
        .as_array()
        .and_then(|a| a.iter().find(|r| r["name"] == "gh"))
        .cloned()
        .unwrap();
    assert_eq!(gh["git"], serde_json::json!({"enabled": true}));
}

// ── request bodies (§6.5) ──────────────────────────────────────────────────

const MIB: usize = 1024 * 1024;

fn gzip(data: &[u8], level: u32) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level));
    gz.write_all(data).unwrap();
    gz.finish().unwrap()
}

/// Bytes gzip cannot shrink.
fn noise(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

async fn post_status<S: TestService>(app: &S, body: Vec<u8>, encoding: Option<&str>) -> u16 {
    let mut req = upload_pack("rbenv/ruby-build", body);
    if let Some(e) = encoding {
        req = req.insert_header(("Content-Encoding", e));
    }
    call_service(app, req.to_request()).await.status().as_u16()
}

#[actix_web::test]
async fn bodies_are_bounded_plain_and_gzip_and_deflate_is_refused() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let app = gh(&open(), &mirror).await;

    assert_eq!(post_status(&app, vec![b'0'; 16 * MIB], None).await, 200);
    assert_eq!(post_status(&app, vec![b'0'; 16 * MIB + 1], None).await, 413);

    // Decompressed: at the 16 MiB bound, and one byte past it.
    assert_eq!(
        post_status(&app, gzip(&vec![b'0'; 16 * MIB], 9), Some("gzip")).await,
        200
    );
    assert_eq!(
        post_status(&app, gzip(&vec![b'0'; 16 * MIB + 1], 9), Some("gzip")).await,
        413
    );

    // Compressed: the largest stored gzip within 1 MiB, and one past it.
    let mut n = MIB;
    let at = loop {
        let z = gzip(&noise(n), 0);
        if z.len() <= MIB {
            break z;
        }
        n -= z.len() - MIB;
    };
    assert!(MIB - at.len() < 64, "close to the bound: {}", at.len());
    assert_eq!(post_status(&app, at, Some("gzip")).await, 200);
    assert_eq!(
        post_status(&app, gzip(&noise(MIB), 0), Some("gzip")).await,
        413
    );

    assert_eq!(
        post_status(&app, b"0000".to_vec(), Some("deflate")).await,
        415
    );
    assert_eq!(
        post_status(&app, b"not gzip".to_vec(), Some("gzip")).await,
        400
    );
}

// ── phase 4: policy on the advertisement ────────────────────────────────────

const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// `gh` open to everyone, its chain the fixture's block list plus `rules` —
/// `forge_ref` among them, as `build_policy` gives every forge registry — and
/// `v1` (at `A`) of `rbenv/ruby-build` blocked by an administrator when
/// `block_v1`.
async fn policed(
    mirror: &Arc<InMemoryGitMirror>,
    block_v1: bool,
    rules: Vec<Box<dyn batlehub_core::rules::Rule>>,
    edit: impl FnOnce(&mut batlehub_core::services::hot_config::HotConfig),
) -> impl TestService {
    let parts = lab_parts(
        "gh",
        "github",
        &open(),
        Some(&["rbenv/ruby-build"]),
        Arc::clone(mirror),
    )
    .await;
    let repo = Arc::clone(&parts.proxy_svc.repo);
    if block_v1 {
        repo.set_status(
            &batlehub_core::entities::PackageId::new("gh", "rbenv/ruby-build", "v1"),
            batlehub_core::entities::PackageStatus::Blocked {
                reason: "blocked: v1 is compromised".into(),
                blocked_by: "admin".into(),
                blocked_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
    }
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        let mut chain: Vec<Box<dyn batlehub_core::rules::Rule>> = vec![
            Box::new(batlehub_core::rules::BlockListRule::new(repo)),
            Box::new(batlehub_core::rules::ForgeRefRule::new(Default::default())),
        ];
        chain.extend(rules);
        hot.policies.insert(
            "gh".into(),
            Arc::new(batlehub_core::services::hot_config::RegistryPolicy {
                metadata_ttl: None,
                rules: chain,
                firewall_only: false,
                serve_stale_metadata: true,
                artifact_ttl: None,
            }),
        );
        edit(&mut hot);
    }
    build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await
}

fn v0_info_refs(path: &str) -> TestRequest {
    TestRequest::get().uri(&format!(
        "/proxy/gh/{path}/info/refs?service=git-upload-pack"
    ))
}

fn v0_upload_pack(path: &str, body: String) -> TestRequest {
    TestRequest::post()
        .uri(&format!("/proxy/gh/{path}/git-upload-pack"))
        .set_payload(body)
}

/// §4.2, §6.9 case 14: a tag on the admin block list leaves both
/// advertisements, and a `POST` wanting its SHA reaches the mirror with a ref
/// view that does not hold it — current generation and previous alike — so
/// the want check (`git-serve`) answers `ERR not our ref`.
#[actix_web::test]
async fn a_blocked_tag_is_neither_advertised_nor_wantable() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    held(&mirror, "rbenv/ruby-build", 2, B);
    let app = policed(&mirror, true, Vec::new(), |_| {}).await;
    let blocked = format!("{A} refs/tags/v1");

    for req in [
        info_refs("rbenv/ruby-build", None),
        v0_info_refs("rbenv/ruby-build"),
    ] {
        let body = text(call_service(&app, req.to_request()).await).await;
        assert!(body.contains(&format!("{B} refs/heads/main")), "{body}");
        assert!(!body.contains(&blocked), "{body}");
    }

    let v2 = format!("0012command=fetch\n0001000eofs-delta\n0032want {A}\n0009done\n0000");
    let v0 = format!("0032want {A} multi_ack_detailed\n00000009done\n");
    for req in [
        upload_pack("rbenv/ruby-build", v2.into_bytes()),
        v0_upload_pack("rbenv/ruby-build", v0),
    ] {
        let body = text(call_service(&app, req.to_request()).await).await;
        assert!(body.starts_with("upload-pack "), "{body}");
        assert!(!body.contains(&blocked), "{body}");
        assert!(!body.contains(&format!("previous {A}")), "{body}");
        assert!(body.contains(&format!("previous {B}")), "{body}");
    }
}

/// §14 q4, phase 6: a commit an RFC 0018 verdict holds, keyed as the tarball
/// route keys it (the commit, the repository as the client spelled it). Its
/// tag leaves the v2 (`ls-refs`) and v0 advertisements, a `want` of it is an
/// `ERR` naming the verdict in both protocols, and the clean tip is served.
#[actix_web::test]
async fn a_commit_a_verdict_holds_is_neither_advertised_nor_fetched() {
    use batlehub_core::ports::VerdictRepository;
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let verdicts = batlehub_adapters::in_memory::InMemoryVerdictRepository::new();
    verdicts
        .upsert(&batlehub_core::entities::Verdict {
            package: batlehub_core::entities::PackageId::new("gh", "RBenv/Ruby-Build", A),
            state: batlehub_core::entities::VerdictState::Quarantined,
            reason_codes: vec![batlehub_core::entities::ReasonCode::ScanPending],
            findings: Vec::new(),
            policy_ref: "gh/default".into(),
            available_at: None,
            evaluated_at: chrono::Utc::now(),
            last_scanned_at: None,
            scanners_done: Vec::new(),
        })
        .await
        .unwrap();
    let app = policed(&mirror, false, Vec::new(), |hot| {
        hot.security.insert(
            "gh".into(),
            batlehub_core::entities::SecurityPolicy::defaults_for("gh"),
        );
        hot.verdicts = Some(verdicts);
    })
    .await;
    let tag = format!("{A} refs/tags/v1");

    let ls_refs = "0014command=ls-refs\n00010000".as_bytes().to_vec();
    for req in [
        upload_pack("rbenv/ruby-build", ls_refs),
        v0_info_refs("rbenv/ruby-build"),
    ] {
        let resp = call_service(&app, req.to_request()).await;
        assert_eq!(resp.status(), 200);
        let body = text(resp).await;
        assert!(body.contains(&format!("{B} refs/heads/main")), "{body}");
        assert!(!body.contains(&tag), "{body}");
    }

    let held_err = format!("ERR gh/RBenv/Ruby-Build@{A} is quarantined (SCAN_PENDING)");
    let v2 = |want: &str| {
        format!("0012command=fetch\n0001000eofs-delta\n0032want {want}\n0009done\n0000")
    };
    let v0 = format!("0032want {A} multi_ack_detailed\n00000009done\n");
    for req in [
        upload_pack("rbenv/ruby-build", v2(A).into_bytes()),
        v0_upload_pack("rbenv/ruby-build", v0),
    ] {
        let resp = call_service(&app, req.to_request()).await;
        assert_eq!(resp.status(), 200, "a refusal is a protocol ERR");
        let body = text(resp).await;
        assert!(body.contains(&held_err), "{body}");
    }

    let body = text(
        call_service(
            &app,
            upload_pack("rbenv/ruby-build", v2(B).into_bytes()).to_request(),
        )
        .await,
    )
    .await;
    assert!(body.starts_with("upload-pack v2 gen 1\n"), "{body}");
}

/// An age-gated tag (`release_age_gate`, on the tag's date) is absent until
/// it is old enough, then listed; the branch is never age-gated.
#[actix_web::test]
async fn an_age_gated_tag_appears_once_it_is_old_enough() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let mut s = snapshot(RegistryKind::Github, "gh", "rbenv/ruby-build", 1, B);
    for r in &mut s.refs {
        r.date = Some(chrono::Utc::now());
    }
    mirror.put(s);
    let gate = batlehub_core::rules::ReleaseAgeGateRule::new(Duration::from_secs(3), Vec::new());
    let app = policed(&mirror, false, vec![Box::new(gate)], |_| {}).await;
    let tag = format!("{A} refs/tags/v1");

    let body =
        text(call_service(&app, info_refs("rbenv/ruby-build", None).to_request()).await).await;
    assert!(body.contains(&format!("{B} refs/heads/main")), "{body}");
    assert!(!body.contains(&tag), "too young: {body}");

    tokio::time::sleep(Duration::from_millis(3200)).await;
    let body =
        text(call_service(&app, info_refs("rbenv/ruby-build", None).to_request()).await).await;
    assert!(body.contains(&tag), "old enough: {body}");
}

/// RFC 0019's `tag_moved = "deny"` (the default): a tag the ref table saw at
/// another commit is withheld from both advertisements, and the move stays
/// recorded in the table.
#[actix_web::test]
async fn a_moved_tag_is_withheld_under_deny_and_recorded() {
    use batlehub_core::ports::{RefResolutionRepository, StoredRefResolution};
    let mirror = Arc::new(InMemoryGitMirror::new());
    held(&mirror, "rbenv/ruby-build", 1, B);
    let table = batlehub_adapters::in_memory::InMemoryRefResolutionRepository::new();
    table
        .upsert(
            "gh",
            "rbenv/ruby-build",
            "v1",
            &StoredRefResolution {
                kind: batlehub_core::entities::RefKind::Tag,
                sha: C.into(),
                resolved_at: chrono::Utc::now(),
                previous: None,
            },
        )
        .await
        .unwrap();
    let store: Arc<dyn RefResolutionRepository> = table.clone();
    let app = policed(&mirror, false, Vec::new(), |hot| {
        hot.ref_resolutions = Some(store);
    })
    .await;
    for req in [
        info_refs("rbenv/ruby-build", None),
        v0_info_refs("rbenv/ruby-build"),
    ] {
        let body = text(call_service(&app, req.to_request()).await).await;
        assert!(body.contains(&format!("{B} refs/heads/main")), "{body}");
        assert!(!body.contains("refs/tags/v1"), "{body}");
    }
    let row = table
        .get("gh", "rbenv/ruby-build", "v1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((row.sha.as_str(), row.previous.as_deref()), (A, Some(C)));
}

// ── §14 q19: the admin warm path ────────────────────────────────────────────

fn warm(registry: &str, token: &str, repos: Option<&[&str]>) -> TestRequest {
    let req = TestRequest::post()
        .uri(&format!("/api/v1/admin/registries/{registry}/git/warm"))
        .insert_header(("Authorization", bearer(token)));
    match repos {
        Some(r) => req.set_json(serde_json::json!({ "repos": r })),
        None => req,
    }
}

/// Poll the job until it ends.
async fn finished<S: TestService>(app: &S, id: &str) -> serde_json::Value {
    for _ in 0..100 {
        let v = get_json(app, &format!("/api/v1/admin/registries/gh/git/warm/{id}")).await;
        if !v["finished_at"].is_null() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the warm job never finished");
}

#[actix_web::test]
async fn the_warm_route_answers_202_runs_the_job_and_skips_the_globs() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    mirror.on_refresh(Ok(GitRefreshOutcome::Updated(snapshot(
        RegistryKind::Github,
        "gh",
        "rbenv/ruby-build",
        1,
        B,
    ))));
    let app = gh(&closed(), &mirror).await;
    let resp = call_service(&app, warm("gh", ADMIN_TOKEN, None).to_request()).await;
    assert_eq!(resp.status(), 202);
    let job: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(job["registry"], "gh");
    assert_eq!(job["items"][0]["repo"], "rbenv/ruby-build");
    assert_eq!(job["items"][1]["repo"], "pyenv/*");
    assert_eq!(job["items"][1]["result"], "skipped");
    assert!(
        job["items"][1]["detail"]
            .as_str()
            .is_some_and(|d| d.starts_with("glob:")),
        "{job}"
    );

    let done = finished(&app, job["id"].as_str().unwrap()).await;
    assert_eq!(done["items"][0]["result"], "updated", "{done}");
    assert_eq!(mirror.refresh_calls(), 1);

    // Within branch_ttl_secs: fresh, not fetched again.
    let resp = call_service(
        &app,
        warm("gh", ADMIN_TOKEN, Some(&["RBenv/Ruby-Build.git"])).to_request(),
    )
    .await;
    assert_eq!(resp.status(), 202);
    let job: serde_json::Value = actix_web::test::read_body_json(resp).await;
    let done = finished(&app, job["id"].as_str().unwrap()).await;
    assert_eq!(done["items"][0]["repo"], "rbenv/ruby-build");
    assert_eq!(done["items"][0]["result"], "fresh", "{done}");
    assert_eq!(mirror.refresh_calls(), 1);
}

#[actix_web::test]
async fn a_failed_warm_is_reported_with_a_fixed_text() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    mirror.on_refresh(Err(GitMirrorError::TooLarge));
    let app = gh(&closed(), &mirror).await;
    let resp = call_service(
        &app,
        warm("gh", ADMIN_TOKEN, Some(&["pyenv/pyenv"])).to_request(),
    )
    .await;
    let job: serde_json::Value = actix_web::test::read_body_json(resp).await;
    let done = finished(&app, job["id"].as_str().unwrap()).await;
    assert_eq!(done["items"][0]["result"], "too_large", "{done}");
    assert_eq!(
        done["items"][0]["detail"],
        "pyenv/pyenv exceeds max_repo_bytes for registry 'gh'"
    );
}

#[actix_web::test]
async fn the_warm_route_refuses_an_unlisted_repository_a_registry_without_git_and_a_non_admin() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = gh(&closed(), &mirror).await;
    let resp = call_service(
        &app,
        warm("gh", ADMIN_TOKEN, Some(&["torvalds/linux"])).to_request(),
    )
    .await;
    assert_eq!(resp.status(), 400);
    assert!(text(resp)
        .await
        .contains("'torvalds/linux' is not listed in [registries.git].repos of 'gh'"),);
    let resp = call_service(&app, warm("nope", ADMIN_TOKEN, None).to_request()).await;
    assert_eq!(resp.status(), 404);
    let resp = call_service(&app, warm("gh", USER_TOKEN, None).to_request()).await;
    assert_eq!(resp.status(), 403);
    let resp = call_service(
        &app,
        TestRequest::get()
            .uri("/api/v1/admin/registries/gh/git/warm/unknown")
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 404);
    assert_eq!(mirror.refresh_calls(), 0, "nothing was fetched");
}

#[actix_web::test]
async fn a_registry_without_git_has_no_warm_route() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = lab("gh", "github", &closed(), None, mirror).await;
    let resp = call_service(&app, warm("gh", ADMIN_TOKEN, None).to_request()).await;
    assert_eq!(resp.status(), 404);
    assert!(text(resp).await.contains("has no [git] facet"));
}

// ── §4.4: the console's mirror line and `git.too-large` ─────────────────────

fn status(registry: &str, token: &str) -> TestRequest {
    TestRequest::get()
        .uri(&format!("/api/v1/admin/registries/{registry}/git"))
        .insert_header(("Authorization", bearer(token)))
}

fn with_pack(mut s: GitSnapshot, pack_bytes: u64, index_bytes: u64) -> GitSnapshot {
    s.packs = vec![batlehub_core::entities::GitPack {
        checksum: GitOid::parse(B).unwrap(),
        pack_bytes,
        index_bytes,
    }];
    s
}

async fn warmed<S: TestService>(app: &S, repo: &str) {
    let resp = call_service(app, warm("gh", ADMIN_TOKEN, Some(&[repo])).to_request()).await;
    let job: serde_json::Value = actix_web::test::read_body_json(resp).await;
    let done = finished(app, job["id"].as_str().unwrap()).await;
    assert_eq!(done["items"][0]["result"], "too_large", "{done}");
}

#[actix_web::test]
async fn the_mirror_line_counts_entries_snapshots_and_the_too_large() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let snap = |path| snapshot(RegistryKind::Github, "gh", path, 1, A);
    mirror.put(with_pack(snap("rbenv/ruby-build"), 1000, 100));
    // Held, older than the TTL, then refused as too large: served stale.
    let mut old = with_pack(snap("pyenv/pyenv"), 5000, 0);
    old.fetched_at = chrono::Utc::now() - chrono::Duration::days(2);
    mirror.put(old);
    mirror.on_refresh(Err(GitMirrorError::TooLarge));
    let app = gh(&closed(), &mirror).await;
    warmed(&app, "pyenv/pyenv").await;
    // A glob's repository refused at its first fetch: nothing held.
    warmed(&app, "pyenv/pyenv-virtualenv").await;

    let resp = call_service(&app, status("gh", ADMIN_TOKEN).to_request()).await;
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(v["registry"], "gh");
    assert_eq!(v["entries"], 2, "{v}");
    assert_eq!(v["mirrored"], 2, "{v}");
    assert_eq!(v["bytes"], 6100, "{v}");
    assert!(v["refreshed_at"].is_string(), "{v}");
    assert_eq!(v["too_large"][0]["repo"], "pyenv/pyenv", "{v}");
    assert!(v["too_large"][0]["served_from"].is_string(), "{v}");
    assert_eq!(v["too_large"][1]["repo"], "pyenv/pyenv-virtualenv", "{v}");
    assert!(v["too_large"][1].get("served_from").is_none(), "{v}");
    assert_eq!(v["too_large"].as_array().map(Vec::len), Some(2), "{v}");
}

#[actix_web::test]
async fn the_mirror_line_hides_what_the_caller_cannot_clone() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let snap = |path| snapshot(RegistryKind::Github, "gh", path, 1, A);
    mirror.put(with_pack(snap("rbenv/ruby-build"), 10, 0));
    mirror.put(with_pack(snap("pyenv/pyenv"), 20, 0));
    // A head no `repos` entry lists any more: counted for nobody.
    mirror.put(with_pack(snap("gone/away"), 40, 0));
    let parts = local_registry_app_parts("gh", "github", RegistryMode::Proxy, None);
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        let mut grants = rbenv_only();
        // Everyone reads the registry's state; only the admin clones outside `rbenv`.
        grants.registry = Node::new(
            Tier::Registry,
            "registry:gh",
            Some(
                GrantMap::new()
                    .grant(
                        SubjectMatcher::Anyone,
                        vec![Action::ReleasesRead, Action::SystemRead],
                    )
                    .grant(SubjectMatcher::Role(Role::Admin), vec![Action::SourceRead]),
            ),
        );
        hot.grants.insert("gh".to_owned(), Arc::new(grants));
        hot.git.insert("gh".to_owned(), facet(&mirror));
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let line = |v: &serde_json::Value| {
        (
            v["entries"].clone(),
            v["mirrored"].clone(),
            v["bytes"].clone(),
        )
    };
    let resp = call_service(&app, status("gh", USER_TOKEN).to_request()).await;
    assert_eq!(resp.status(), 200);
    let user: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(line(&user), (1.into(), 1.into(), 10.into()), "{user}");
    let resp = call_service(&app, status("gh", ADMIN_TOKEN).to_request()).await;
    let admin: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(line(&admin), (2.into(), 2.into(), 30.into()), "{admin}");
}

/// `[git]` off is the registry's `404`, as on the warm route: the console
/// draws no line from it.
#[actix_web::test]
async fn the_mirror_line_is_404_with_git_off_and_403_without_system_read() {
    let mirror = Arc::new(InMemoryGitMirror::new());
    let app = lab("gh", "github", &closed(), None, Arc::clone(&mirror)).await;
    let resp = call_service(&app, status("gh", ADMIN_TOKEN).to_request()).await;
    assert_eq!(resp.status(), 404);
    assert!(text(resp).await.contains("has no [git] facet"));
    let app = gh(&closed(), &mirror).await;
    let resp = call_service(&app, status("gh", USER_TOKEN).to_request()).await;
    assert_eq!(resp.status(), 403);
    let resp = call_service(&app, status("nope", ADMIN_TOKEN).to_request()).await;
    assert_eq!(resp.status(), 404);
}
