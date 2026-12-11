//! The import's order of refusals against a counting fake forge: every
//! refusal of §4.3 steps 1–2 leaves the forge with zero calls (T4–T6), and
//! the ref and tarball rules hold once it is asked (T7, the caps, the
//! deadline). The real archiver's rules are `crates/web/tests/caffeine.rs`'.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;

use super::*;
use crate::entities::{
    GrantMap, Node, PackageMetadata, RegistryGrants, Role, SubjectMatcher, Tier,
};
use crate::ports::{
    DocumentKind, FetchedArtifact, ForgeCommit, ForgeRegistry, PackError, PackMeta, RepackedPack,
    ResolvedTarget, VersionDocument,
};
use crate::rules::package_allowlist::{Allowlist, AllowlistEntrySpec, PackageAllowlistRule};
use crate::services::hot_config::{new_hot_lock, HotConfig, RegistryPolicy};
use crate::services::local_registry::test_support::{InMemBackend, NoopStorage};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// A forge whose tarball of a commit is `name:version:commit`, counting
/// every call it is asked.
struct FakeForge {
    kind: &'static str,
    tags: Mutex<HashMap<String, String>>,
    branches: HashMap<String, String>,
    calls: AtomicUsize,
    tarballs: AtomicUsize,
    /// The pack each commit holds, `name:version`.
    packs: HashMap<String, String>,
    stall: bool,
    down: bool,
}

impl FakeForge {
    fn new(kind: &'static str) -> Self {
        Self {
            kind,
            tags: Mutex::new(HashMap::from([("v2.1.0".to_owned(), A.to_owned())])),
            branches: HashMap::from([("main".to_owned(), B.to_owned())]),
            calls: AtomicUsize::new(0),
            tarballs: AtomicUsize::new(0),
            packs: HashMap::from([
                (A.to_owned(), "notify:2.1.0".to_owned()),
                (B.to_owned(), "notify:2.1.0:other".to_owned()),
            ]),
            stall: false,
            down: false,
        }
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ForgeRegistry for FakeForge {
    async fn resolve_ref(&self, _: &str, git_ref: &str) -> Result<ResolvedTarget, CoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.stall {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        if self.down {
            return Err(CoreError::Registry("HTTP 503 from the forge".into()));
        }
        let target = |kind, sha: &String| ResolvedTarget {
            kind,
            sha: sha.clone(),
            object_date: None,
            publisher: None,
        };
        if let Some(sha) = self.tags.lock().unwrap().get(git_ref) {
            return Ok(target(RefKind::Tag, sha));
        }
        match self.branches.get(git_ref) {
            Some(sha) => Ok(target(RefKind::Branch, sha)),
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
    async fn has_branch(&self, _: &str, name: &str) -> Result<bool, CoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.branches.contains_key(name))
    }
    fn repo_web_url(&self, owner_repo: &str) -> Option<String> {
        Some(format!("https://forge.example/{owner_repo}"))
    }
}

#[async_trait]
impl RegistryClient for FakeForge {
    fn registry_type(&self) -> &str {
        self.kind
    }
    fn forge(&self) -> Option<&dyn ForgeRegistry> {
        Some(self)
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        Ok(PackageMetadata::minimal(
            pkg.clone(),
            serde_json::Value::Null,
        ))
    }
    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.tarballs.fetch_add(1, Ordering::SeqCst);
        let expected = match self.kind {
            "gitlab" => "source/tar.gz".to_owned(),
            _ => format!("tarball/{}", pkg.version),
        };
        assert_eq!(pkg.artifact.as_deref(), Some(expected.as_str()));
        let body = self.packs.get(&pkg.version).cloned().unwrap_or_default();
        // Two chunks, so the cap is counted across them.
        let (a, b) = body.split_at(body.len() / 2);
        let chunks = vec![
            Ok(Bytes::copy_from_slice(a.as_bytes())),
            Ok(Bytes::copy_from_slice(b.as_bytes())),
        ];
        Ok(FetchedArtifact {
            stream: Box::pin(futures::stream::iter(chunks)),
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

/// The caffeine registry itself: only its kind is read.
struct Caffeine;

#[async_trait]
impl RegistryClient for Caffeine {
    fn registry_type(&self) -> &str {
        "caffeine"
    }
    async fn resolve_metadata(&self, _: &PackageId) -> Result<PackageMetadata, CoreError> {
        Err(CoreError::NotSupported("local".into()))
    }
    async fn fetch_artifact(&self, _: &PackageId) -> Result<FetchedArtifact, CoreError> {
        Err(CoreError::NotSupported("local".into()))
    }
    async fn fetch_version_document(
        &self,
        _: &str,
        _: DocumentKind,
    ) -> Result<VersionDocument, CoreError> {
        Err(CoreError::NotSupported("local".into()))
    }
}

/// Reads `name:version[:…]` as the pack; the archive is the tarball itself.
struct FakeArchiver;

fn meta(name: &str, version: &str) -> PackMeta {
    PackMeta {
        name: name.to_owned(),
        version: version.to_owned(),
        description: None,
        keywords: Vec::new(),
        requires: BTreeMap::new(),
        readme: None,
    }
}

impl PackArchiver for FakeArchiver {
    fn validate(&self, archive: &[u8], name: &str, version: &str) -> Result<PackMeta, PackError> {
        let text = String::from_utf8_lossy(archive);
        assert!(text.starts_with(&format!("{name}:{version}")), "{text}");
        Ok(meta(name, version))
    }
    fn repack(
        &self,
        src: &[u8],
        subdir: Option<&str>,
        name: &str,
    ) -> Result<RepackedPack, PackError> {
        let text = String::from_utf8_lossy(src);
        let mut parts = text.split(':');
        let (found, version) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if found != name {
            return Err(PackError::NameMismatch {
                found: found.to_owned(),
                expected: name.to_owned(),
                subdir: subdir.map(str::to_owned),
            });
        }
        Ok(RepackedPack {
            archive: src.to_vec(),
            meta: meta(found, version),
        })
    }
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

fn alice() -> Identity {
    Identity {
        user_id: Some("alice".into()),
        role: Role::User,
        auth_provider: None,
        groups: vec![],
    }
}

fn request(repo: &str, git_ref: &str) -> CaffeineImportRequest {
    CaffeineImportRequest {
        from: "github".into(),
        repo: repo.into(),
        git_ref: git_ref.into(),
        subdir: None,
        name: "notify".into(),
    }
}

struct Fixture {
    svc: CaffeineImportService,
    forge: Arc<FakeForge>,
    backend: Arc<InMemBackend>,
}

fn fixture_with(forge: FakeForge, publish: bool, source_read: bool) -> Fixture {
    let forge = Arc::new(forge);
    let backend = InMemBackend::arc();
    let mut hot = HotConfig::default();
    hot.registries.insert(
        "github".into(),
        Arc::clone(&forge) as Arc<dyn RegistryClient>,
    );
    hot.registries.insert("packs".into(), Arc::new(Caffeine));
    hot.caffeine_imports.insert(
        "packs".into(),
        CaffeineImportConfig {
            import_from: vec!["github".into()],
            import_repos: vec!["acme/*".into()],
        },
    );
    let verbs: &[Action] = if publish {
        &[
            Action::ReleasesPublish,
            Action::ReleasesList,
            Action::ReleasesRead,
        ]
    } else {
        &[Action::ReleasesList]
    };
    hot.grants.insert(
        "packs".into(),
        anyone(RegistryKind::Caffeine, "packs", verbs),
    );
    let source: &[Action] = if source_read {
        &[Action::SourceRead]
    } else {
        &[Action::ReleasesRead]
    };
    hot.grants.insert(
        "github".into(),
        anyone(RegistryKind::Github, "github", source),
    );
    let local = Arc::new(LocalRegistryService {
        backend: Arc::clone(&backend) as Arc<dyn crate::ports::LocalRegistryBackend>,
        storage: Arc::new(NoopStorage),
        hot: new_hot_lock(hot),
        quota: None,
        ownership: None,
        team_namespace: None,
        sbom: None,
        explore_cache: None,
        package_repo: None,
        readme: None,
    });
    Fixture {
        svc: CaffeineImportService::new(
            local,
            Arc::new(FakeArchiver),
            CaffeineImportSlots(Arc::new(Semaphore::new(IMPORT_SLOTS))),
        ),
        forge,
        backend,
    }
}

fn fixture() -> Fixture {
    fixture_with(FakeForge::new("github"), true, true)
}

fn message(e: CaffeineImportError) -> (u16, String) {
    let status = match &e {
        CaffeineImportError::Busy => 429,
        CaffeineImportError::Timeout(_) => 504,
        CaffeineImportError::Core(c) => match c {
            CoreError::NotFound(_) => 404,
            CoreError::AccessDenied(_) => 403,
            CoreError::InvalidInput(_) => 400,
            CoreError::Conflict(_) => 409,
            CoreError::PayloadTooLarge(_) => 413,
            CoreError::Registry(_) => 502,
            _ => 500,
        },
    };
    let text = match e {
        CaffeineImportError::Core(
            CoreError::NotFound(m)
            | CoreError::InvalidInput(m)
            | CoreError::Conflict(m)
            | CoreError::PayloadTooLarge(m)
            | CoreError::Registry(m),
        ) => m,
        CaffeineImportError::Core(CoreError::AccessDenied(d)) => d.message,
        other => other.to_string(),
    };
    (status, text)
}

async fn refused(f: &Fixture, req: CaffeineImportRequest) -> (u16, String) {
    let e = f
        .svc
        .import("packs", &req, &alice())
        .await
        .expect_err("refused");
    message(e)
}

// ── T4, T5: the request's shape and the lists, nothing sent ───────────────

#[tokio::test]
async fn a_forge_not_in_import_from_is_404_and_nothing_is_sent() {
    let f = fixture();
    let mut req = request("acme/notify", "v2.1.0");
    req.from = "gitlab".into();
    assert_eq!(
        refused(&f, req).await,
        (
            404,
            r#"caffeine-packs does not import from gitlab (import_from = ["github"])"#
                .replace("caffeine-packs", "packs")
        )
    );
    assert_eq!(f.forge.calls(), 0);
}

#[tokio::test]
async fn a_repo_outside_import_repos_is_404_and_nothing_is_sent() {
    let f = fixture();
    assert_eq!(
        refused(&f, request("evil/thing", "v1")).await,
        (
            404,
            r#"packs does not import from github:evil/thing (import_repos = ["acme/*"])"#
                .to_owned()
        )
    );
    assert_eq!(f.forge.calls(), 0);
}

#[tokio::test]
async fn extra_repo_segments_are_400_even_under_a_matching_pattern() {
    let f = fixture();
    for repo in [
        "acme/notify/contents/x",
        "acme",
        "acme/..",
        "acme/no%2f",
        "/acme/x",
    ] {
        let (status, msg) = refused(&f, request(repo, "v2.1.0")).await;
        assert_eq!(status, 400, "{repo}: {msg}");
    }
    assert_eq!(f.forge.calls(), 0);
}

#[tokio::test]
async fn a_gitlab_group_path_is_a_repo_but_acme_star_stays_one_level() {
    assert!(check_repo(Some(RegistryKind::Gitlab), "acme/tools/notify").is_ok());
    assert!(check_repo(Some(RegistryKind::Github), "acme/tools/notify").is_err());
    assert!(repo_matches("acme/*", "acme/notify"));
    assert!(!repo_matches("acme/*", "acme/tools/notify"));
    assert!(repo_matches("acme/*/*", "acme/tools/notify"));
    assert!(!repo_matches("acme/*", "evil/notify"));
}

#[tokio::test]
async fn an_unsafe_ref_or_subdir_is_400_and_nothing_is_sent() {
    let f = fixture();
    let (status, _) = refused(&f, request("acme/notify", "../../x")).await;
    assert_eq!(status, 400);
    for subdir in ["../x", "packs/../../x", "/abs", "a//b", "%2e%2e/x"] {
        let mut req = request("acme/notify", "v2.1.0");
        req.subdir = Some(subdir.into());
        let (status, msg) = refused(&f, req).await;
        assert_eq!(status, 400, "{subdir}: {msg}");
    }
    assert_eq!(f.forge.calls(), 0);
}

#[tokio::test]
async fn no_import_configured_is_404() {
    let f = fixture();
    let e = f
        .svc
        .import("elsewhere", &request("acme/notify", "v2.1.0"), &alice())
        .await
        .expect_err("not configured");
    assert_eq!(message(e).0, 404);
    assert_eq!(f.forge.calls(), 0);
}

// ── T6, T5: rights before any forge request ────────────────────────────────

#[tokio::test]
async fn no_publish_grant_is_403_with_the_mock_message_and_nothing_is_sent() {
    let f = fixture_with(FakeForge::new("github"), false, true);
    assert_eq!(
        refused(&f, request("acme/notify", "v2.1.0")).await,
        (
            403,
            "releases:publish on notify is required; nothing was fetched from github".to_owned()
        )
    );
    assert_eq!(f.forge.calls(), 0);
}

#[tokio::test]
async fn an_anonymous_caller_is_refused_before_the_forge() {
    let f = fixture();
    let e = f
        .svc
        .import(
            "packs",
            &request("acme/notify", "v2.1.0"),
            &Identity::anonymous(),
        )
        .await
        .expect_err("anonymous");
    assert_eq!(message(e).0, 403);
    assert_eq!(f.forge.calls(), 0);
}

#[tokio::test]
async fn no_source_read_in_the_forge_registry_is_403_and_nothing_is_sent() {
    let f = fixture_with(FakeForge::new("github"), true, false);
    assert_eq!(
        refused(&f, request("acme/notify", "v2.1.0")).await,
        (
            403,
            "source:read on acme/notify in github is required; nothing was fetched from github"
                .to_owned()
        )
    );
    assert_eq!(f.forge.calls(), 0);
}

#[tokio::test]
async fn the_forge_registrys_allowlist_refuses_before_the_forge() {
    let f = fixture();
    let list = Allowlist::new(
        RegistryKind::Github,
        &[AllowlistEntrySpec {
            name: "acme/other".into(),
            versions: None,
        }],
        vec![],
    );
    f.svc.local.hot.write().await.policies.insert(
        "github".into(),
        Arc::new(RegistryPolicy {
            metadata_ttl: None,
            rules: vec![Box::new(PackageAllowlistRule::new(Arc::new(list)))],
            firewall_only: false,
            serve_stale_metadata: false,
            artifact_ttl: None,
        }),
    );
    let (status, msg) = refused(&f, request("acme/notify", "v2.1.0")).await;
    assert_eq!(status, 403, "{msg}");
    assert!(msg.ends_with("nothing was fetched from github"), "{msg}");
    assert_eq!(f.forge.calls(), 0);
}

// ── T7: refs ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_bare_sha_is_400_and_nothing_is_sent() {
    let f = fixture();
    let (status, msg) = refused(&f, request("acme/notify", A)).await;
    assert_eq!(status, 400, "{msg}");
    assert_eq!(f.forge.calls(), 0);
}

#[tokio::test]
async fn a_name_both_tag_and_branch_is_400_and_no_tarball_is_fetched() {
    let mut forge = FakeForge::new("github");
    forge.branches.insert("v2.1.0".into(), B.into());
    let f = fixture_with(forge, true, true);
    let (status, msg) = refused(&f, request("acme/notify", "v2.1.0")).await;
    assert_eq!(status, 400, "{msg}");
    assert!(msg.contains("both a tag and a branch"), "{msg}");
    assert_eq!(f.forge.tarballs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_unknown_ref_is_404_with_the_mock_message() {
    let f = fixture();
    assert_eq!(
        refused(&f, request("acme/notify", "v9")).await,
        (
            404,
            "github: acme/notify has no tag or branch 'v9'".to_owned()
        )
    );
}

// ── the import itself ─────────────────────────────────────────────────────

#[tokio::test]
async fn an_import_publishes_as_the_caller_with_provenance() {
    let f = fixture();
    let req = request("acme/notify", "v2.1.0");
    let first = f
        .svc
        .import("packs", &req, &alice())
        .await
        .expect("imported");
    assert!(first.created);
    assert_eq!(
        (first.version.as_str(), first.commit.as_str()),
        ("2.1.0", A)
    );
    let stored = f.backend.versions.lock().unwrap()[0].clone();
    assert_eq!(stored.published_by.as_deref(), Some("alice"));
    assert_eq!(
        stored.index_metadata["provenance"],
        serde_json::json!({
            "kind": "import", "from": "github", "url": "https://forge.example/acme/notify",
            "ref": "v2.1.0", "commit": A, "subdir": null,
        })
    );
    // The repeat (200) and the moved tag (409) need the row store's
    // uniqueness, which this backend does not keep: `crates/web/tests/caffeine.rs`.
}

#[tokio::test]
async fn a_name_that_is_not_the_packs_is_400_with_the_mock_message() {
    let f = fixture();
    let mut req = request("acme/notify", "main");
    req.name = "notifier".into();
    req.subdir = Some("packs/notify".into());
    assert_eq!(
        refused(&f, req).await,
        (
            400,
            "pack.yaml in packs/notify is named 'notify', not 'notifier'".to_owned()
        )
    );
    assert!(f.backend.versions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn gitlab_fetches_the_archive_of_the_commit() {
    let f = fixture_with(FakeForge::new("gitlab"), true, true);
    f.svc.local.hot.write().await.caffeine_imports.insert(
        "packs".into(),
        CaffeineImportConfig {
            import_from: vec!["github".into()],
            import_repos: vec!["acme/*/*".into()],
        },
    );
    // The fake asserts `source/tar.gz` on the commit as its version.
    let done = f
        .svc
        .import("packs", &request("acme/tools/notify", "v2.1.0"), &alice())
        .await
        .expect("imported");
    assert_eq!(done.commit, A);
}

// ── T3: bounded ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_tarball_above_the_cap_is_413_and_nothing_is_stored() {
    let mut f = fixture();
    f.svc.fetch_cap = 4;
    let (status, msg) = refused(&f, request("acme/notify", "v2.1.0")).await;
    assert_eq!(status, 413, "{msg}");
    assert!(msg.ends_with("nothing was stored"), "{msg}");
    assert!(f.backend.versions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_slow_forge_is_504_and_nothing_is_stored() {
    let mut forge = FakeForge::new("github");
    forge.stall = true;
    let mut f = fixture_with(forge, true, true);
    f.svc.deadline = Duration::from_millis(50);
    let (status, msg) = refused(&f, request("acme/notify", "v2.1.0")).await;
    assert_eq!(status, 504, "{msg}");
    assert!(f.backend.versions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failing_forge_is_502_with_the_mock_message() {
    let mut forge = FakeForge::new("github");
    forge.down = true;
    let f = fixture_with(forge, true, true);
    assert_eq!(
        refused(&f, request("acme/notify", "v2.1.0")).await,
        (
            502,
            "github did not answer (502); nothing was stored".to_owned()
        )
    );
}

#[tokio::test]
async fn no_free_slot_is_429_after_the_rights_and_before_the_forge() {
    let mut f = fixture();
    f.svc.slots = Arc::new(Semaphore::new(0));
    assert_eq!(refused(&f, request("acme/notify", "v2.1.0")).await.0, 429);
    assert_eq!(f.forge.calls(), 0);
    // A caller with no right still reads the 403, not the 429.
    let mut g = fixture_with(FakeForge::new("github"), false, true);
    g.svc.slots = Arc::new(Semaphore::new(0));
    assert_eq!(refused(&g, request("acme/notify", "v2.1.0")).await.0, 403);
}
