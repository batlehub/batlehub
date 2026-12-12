use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;

use super::*;
use crate::entities::GitRef;
use crate::ports::GitRefreshOutcome;
use crate::services::hot_config::{new_hot_lock, HotConfig};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Default)]
struct Fake {
    head: Mutex<Option<GitSnapshot>>,
    /// What `snapshot_at` answers, whatever the generation asked.
    prev: Mutex<Option<GitSnapshot>>,
    refresh: Mutex<Option<Result<GitRefreshOutcome, GitMirrorError>>>,
    calls: AtomicUsize,
    /// The last ref view `upload_pack` was handed.
    seen: Mutex<Option<GitRefView>>,
}

#[async_trait]
impl GitMirror for Fake {
    async fn snapshot(&self, _: &GitRepo) -> Result<Option<GitSnapshot>, GitMirrorError> {
        Ok(self.head.lock().unwrap().clone())
    }
    async fn snapshot_at(
        &self,
        _: &GitRepo,
        _: u64,
    ) -> Result<Option<GitSnapshot>, GitMirrorError> {
        Ok(self.prev.lock().unwrap().clone())
    }
    async fn refresh(
        &self,
        _: &GitRepo,
        _: &GitRefreshPolicy,
    ) -> Result<GitRefreshOutcome, GitMirrorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.refresh
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(Err(GitMirrorError::Upstream))
    }
    async fn upload_pack(
        &self,
        _: &GitSnapshot,
        refs: &GitRefView,
        request: GitRequest,
    ) -> Result<ByteStream, GitMirrorError> {
        *self.seen.lock().unwrap() = Some(refs.clone());
        if let GitRequest::UploadPack { body, .. } = &request {
            let body = String::from_utf8_lossy(body);
            if let Some(h) = refs
                .withheld
                .iter()
                .find(|h| body.contains(&format!("want {h}")))
            {
                return Err(GitMirrorError::Withheld(h.clone()));
            }
        }
        let names: Vec<String> = refs.advertised.iter().map(|r| r.name.clone()).collect();
        let chunk: Result<Bytes, CoreError> = Ok(Bytes::from(names.join(",")));
        Ok(Box::pin(futures::stream::iter([chunk])))
    }
    async fn export(
        &self,
        _: &str,
        _: RegistryKind,
    ) -> Result<crate::ports::GitObjectStream, GitMirrorError> {
        Ok(Box::pin(futures::stream::empty()))
    }
    async fn import(
        &self,
        _: &GitRepo,
        _: u64,
        _: Vec<crate::ports::GitObject>,
    ) -> Result<GitSnapshot, GitMirrorError> {
        Err(GitMirrorError::Upstream)
    }
}

fn snapshot(age: chrono::Duration) -> GitSnapshot {
    let r = |name: &str, sha: &str| GitRef {
        name: name.into(),
        target: GitOid::parse(sha).unwrap(),
        peeled: None,
        date: None,
    };
    GitSnapshot {
        repo: GitRepo::parse(RegistryKind::Github, "gh", "o/r").unwrap(),
        generation: 1,
        previous: None,
        fetched_at: chrono::Utc::now() - age,
        head: Some("refs/heads/main".into()),
        refs: vec![r("refs/heads/main", A), r("refs/tags/v1", B)],
        packs: Vec::new(),
    }
}

fn service(fake: Arc<Fake>, refs: &[&str]) -> GitService {
    let mut hot = HotConfig {
        git_refreshes: Arc::new(GitRefreshes::with_waits(
            Duration::from_millis(50),
            Duration::from_millis(80),
        )),
        ..Default::default()
    };
    hot.git.insert(
        "gh".into(),
        Arc::new(GitFacet {
            kind: RegistryKind::Github,
            mirror: fake,
            repos: vec!["o/*".into()],
            refs: refs.iter().map(|s| (*s).to_owned()).collect(),
            max_repo_bytes: 1 << 20,
            remote: "https://github.com".into(),
        }),
    );
    GitService::new(new_hot_lock(hot))
}

async fn text(s: ByteStream) -> String {
    let bytes: Vec<u8> = s.map(|c| c.unwrap().to_vec()).concat().await;
    String::from_utf8(bytes).unwrap()
}

fn anyone() -> Identity {
    Identity::anonymous()
}

#[test]
fn repository_globs_match_by_segment() {
    assert!(repo_matches("o/r", "o/r"));
    assert!(repo_matches("O/*", "o/anything"));
    assert!(
        repo_matches("group/*", "group/sub/repo"),
        "raw's nested meaning"
    );
    assert!(repo_matches("*/*", "a/b"));
    assert!(!repo_matches("o/r", "o/r-extras"));
    assert!(!repo_matches("o/r", "o/r/x"));
    assert!(!repo_matches("group/sub/*", "group/other/repo"));
    assert!(!repo_matches("o/*", "o"));
}

#[tokio::test]
async fn the_advertisement_holds_only_configured_refs_with_head_first() {
    let fake = Arc::new(Fake::default());
    *fake.head.lock().unwrap() = Some(snapshot(chrono::Duration::zero()));
    let svc = service(Arc::clone(&fake), &["refs/heads/*"]);
    let out = svc
        .fetch(&anyone(), "gh", "O/R.git", GitProtocol::V2, Bytes::new())
        .await
        .unwrap();
    assert_eq!(text(out).await, "HEAD,refs/heads/main");
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0, "fresh: no refresh");
}

#[tokio::test]
async fn a_head_naming_a_branch_the_snapshot_lacks_is_unborn() {
    let fake = Arc::new(Fake::default());
    let mut s = snapshot(chrono::Duration::zero());
    s.head = Some("refs/heads/trunk".into());
    *fake.head.lock().unwrap() = Some(s);
    let svc = service(Arc::clone(&fake), &["refs/heads/*"]);
    let out = svc
        .fetch(&anyone(), "gh", "o/r", GitProtocol::V2, Bytes::new())
        .await
        .unwrap();
    assert_eq!(text(out).await, "HEAD,refs/heads/main");
    let seen = fake.seen.lock().unwrap().clone().unwrap();
    assert_eq!(seen.advertised[0].target, GitOid::null());
    assert_eq!(
        seen.advertised[0].symref_target.as_deref(),
        Some("refs/heads/trunk")
    );
}

#[tokio::test]
async fn outside_the_allowlist_is_an_err_and_never_a_refresh() {
    let fake = Arc::new(Fake::default());
    let svc = service(Arc::clone(&fake), &["refs/heads/*"]);
    let out = svc
        .advertise(&anyone(), "gh", "x/r", GitProtocol::V2)
        .await
        .unwrap();
    assert!(text(out).await.contains("ERR repository allowlist: 'x/r'"));
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_stale_mirror_is_served_when_the_refresh_fails() {
    let fake = Arc::new(Fake::default());
    *fake.head.lock().unwrap() = Some(snapshot(chrono::Duration::hours(1)));
    let svc = service(Arc::clone(&fake), &["refs/tags/*"]);
    let out = svc
        .fetch(&anyone(), "gh", "o/r", GitProtocol::V2, Bytes::new())
        .await
        .unwrap();
    assert_eq!(
        text(out).await,
        "refs/tags/v1",
        "HEAD names an unadvertised ref"
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_cold_waiter_gives_up_with_being_fetched() {
    let fake = Arc::new(Fake::default());
    *fake.refresh.lock().unwrap() = Some(Err(GitMirrorError::RefreshRunning));
    let svc = service(Arc::clone(&fake), &["refs/heads/*"]);
    let out = svc
        .advertise(&anyone(), "gh", "o/r", GitProtocol::V2)
        .await
        .unwrap();
    assert!(text(out)
        .await
        .contains("ERR mirror of o/r is being fetched, retry"));
}

#[tokio::test]
async fn no_facet_and_a_bad_path_are_not_served() {
    let svc = service(Arc::new(Fake::default()), &["refs/heads/*"]);
    for (registry, path) in [("other", "o/r"), ("gh", "o/r/x"), ("gh", "o/..")] {
        assert!(matches!(
            svc.advertise(&anyone(), registry, path, GitProtocol::V2)
                .await,
            Err(GitError::NotServed)
        ));
    }
}

#[tokio::test]
async fn a_rate_limited_first_fetch_is_a_fixed_err() {
    let fake = Arc::new(Fake::default());
    *fake.refresh.lock().unwrap() = Some(Err(GitMirrorError::RateLimited));
    let svc = service(Arc::clone(&fake), &["refs/heads/*"]);
    let out = svc
        .advertise(&anyone(), "gh", "o/new", GitProtocol::V2)
        .await
        .unwrap();
    assert!(text(out)
        .await
        .contains("ERR new mirrors for registry 'gh' are rate-limited, retry later"));
}

// ── phase 4: policy on the advertisement ─────────────────────────────────────

const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

#[derive(Default)]
struct RefTable(Mutex<std::collections::HashMap<String, StoredRefResolution>>);

#[async_trait]
impl RefResolutionRepository for RefTable {
    async fn get(
        &self,
        _: &str,
        _: &str,
        git_ref: &str,
    ) -> Result<Option<StoredRefResolution>, CoreError> {
        Ok(self.0.lock().unwrap().get(git_ref).cloned())
    }
    async fn upsert(
        &self,
        _: &str,
        _: &str,
        git_ref: &str,
        resolution: &StoredRefResolution,
    ) -> Result<(), CoreError> {
        self.0
            .lock()
            .unwrap()
            .insert(git_ref.to_owned(), resolution.clone());
        Ok(())
    }
}

/// `main` at A, `v1` (lightweight, at B) dated `v1_age` ago, `v2` annotated
/// (tag object C peeling to A) dated a year ago.
fn tagged(v1_age: chrono::Duration) -> GitSnapshot {
    let mut s = snapshot(chrono::Duration::zero());
    let now = chrono::Utc::now();
    s.refs = vec![
        GitRef {
            name: "refs/heads/main".into(),
            target: GitOid::parse(A).unwrap(),
            peeled: None,
            date: Some(now),
        },
        GitRef {
            name: "refs/tags/v1".into(),
            target: GitOid::parse(B).unwrap(),
            peeled: None,
            date: Some(now - v1_age),
        },
        GitRef {
            name: "refs/tags/v2".into(),
            target: GitOid::parse(C).unwrap(),
            peeled: Some(GitOid::parse(A).unwrap()),
            date: Some(now - chrono::Duration::days(365)),
        },
    ];
    s
}

async fn policed(
    snapshot: GitSnapshot,
    rules: Vec<Box<dyn crate::rules::Rule>>,
    refs: crate::entities::ForgeRefsPolicy,
    table: Option<Arc<RefTable>>,
) -> String {
    let fake = Arc::new(Fake::default());
    *fake.head.lock().unwrap() = Some(snapshot);
    let svc = service(fake, &["refs/heads/*", "refs/tags/*"]);
    {
        let mut hot = svc.hot.write().await;
        hot.policies.insert(
            "gh".into(),
            Arc::new(RegistryPolicy {
                metadata_ttl: None,
                rules,
                firewall_only: false,
                serve_stale_metadata: true,
                artifact_ttl: None,
            }),
        );
        hot.forge_refs.insert("gh".into(), refs);
        hot.ref_resolutions = table.map(|t| t as Arc<dyn RefResolutionRepository>);
    }
    let out = svc
        .fetch(&anyone(), "gh", "o/r", GitProtocol::V2, Bytes::new())
        .await
        .unwrap();
    text(out).await
}

fn warn_moves() -> crate::entities::ForgeRefsPolicy {
    crate::entities::ForgeRefsPolicy {
        tag_moved: RefAction::Warn,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_tag_the_chain_blocks_leaves_the_advertisement() {
    let gate = crate::rules::VersionGateRule::new(&[], &["v2".to_owned()], Vec::new());
    let out = policed(
        tagged(chrono::Duration::days(30)),
        vec![Box::new(gate)],
        warn_moves(),
        None,
    )
    .await;
    assert_eq!(out, "HEAD,refs/heads/main,refs/tags/v1");
}

#[tokio::test]
async fn an_age_gated_tag_is_absent_until_its_age() {
    let gate = || {
        Box::new(crate::rules::ReleaseAgeGateRule::new(
            Duration::from_secs(3600),
            Vec::new(),
        )) as Box<dyn crate::rules::Rule>
    };
    let young = policed(
        tagged(chrono::Duration::minutes(5)),
        vec![gate()],
        warn_moves(),
        None,
    )
    .await;
    assert_eq!(
        young, "HEAD,refs/heads/main,refs/tags/v2",
        "the branch is not age-gated"
    );
    let old = policed(
        tagged(chrono::Duration::hours(2)),
        vec![gate()],
        warn_moves(),
        None,
    )
    .await;
    assert_eq!(old, "HEAD,refs/heads/main,refs/tags/v1,refs/tags/v2");
}

#[tokio::test]
async fn mutable_refs_deny_withholds_every_branch_and_head() {
    let refs = crate::entities::ForgeRefsPolicy {
        mutable_refs: RefAction::Deny,
        tag_moved: RefAction::Warn,
        ..Default::default()
    };
    let out = policed(tagged(chrono::Duration::days(30)), Vec::new(), refs, None).await;
    assert_eq!(out, "refs/tags/v1,refs/tags/v2");
}

#[tokio::test]
async fn a_moved_tag_is_recorded_and_withheld_under_deny() {
    let table = Arc::new(RefTable::default());
    let seen = |sha: &str| StoredRefResolution {
        kind: RefKind::Tag,
        sha: sha.to_owned(),
        resolved_at: chrono::Utc::now(),
        previous: None,
    };
    // `v1` was first seen at C; the mirror now holds it at B.
    table.0.lock().unwrap().insert("v1".into(), seen(C));
    let forge_ref = || {
        Box::new(crate::rules::ForgeRefRule::new(Default::default())) as Box<dyn crate::rules::Rule>
    };
    let out = policed(
        tagged(chrono::Duration::days(30)),
        vec![forge_ref()],
        Default::default(),
        Some(Arc::clone(&table)),
    )
    .await;
    assert_eq!(out, "HEAD,refs/heads/main,refs/tags/v2", "tag_moved = deny");
    let v1 = table.0.lock().unwrap().get("v1").cloned().unwrap();
    assert_eq!((v1.sha.as_str(), v1.previous.as_deref()), (B, Some(C)));
    // `v2` first seen: recorded at its peeled commit, trusted.
    let v2 = table.0.lock().unwrap().get("v2").cloned().unwrap();
    assert_eq!((v2.sha.as_str(), v2.previous), (A, None));

    // The move stays recorded on the next request, and `warn` serves it.
    let rule = crate::rules::ForgeRefRule::new(warn_moves());
    let out = policed(
        tagged(chrono::Duration::days(30)),
        vec![Box::new(rule)],
        warn_moves(),
        Some(Arc::clone(&table)),
    )
    .await;
    assert_eq!(out, "HEAD,refs/heads/main,refs/tags/v1,refs/tags/v2");
    let v1 = table.0.lock().unwrap().get("v1").cloned().unwrap();
    assert_eq!(v1.previous.as_deref(), Some(C), "the move is not forgotten");
}

// ── the cost of a request does not grow with the number of tags ──────────────

#[derive(Default)]
struct Counts {
    get: AtomicUsize,
    get_many: AtomicUsize,
    upsert: AtomicUsize,
    upsert_many: AtomicUsize,
    covering_block: AtomicUsize,
    covering_blocks: AtomicUsize,
}

impl Counts {
    fn read(&self) -> [usize; 6] {
        [
            &self.get,
            &self.get_many,
            &self.upsert,
            &self.upsert_many,
            &self.covering_block,
            &self.covering_blocks,
        ]
        .map(|c| c.load(Ordering::SeqCst))
    }
}

struct CountingTable(Arc<Counts>, RefTable);

#[async_trait]
impl RefResolutionRepository for CountingTable {
    async fn get(
        &self,
        r: &str,
        o: &str,
        git_ref: &str,
    ) -> Result<Option<StoredRefResolution>, CoreError> {
        self.0.get.fetch_add(1, Ordering::SeqCst);
        self.1.get(r, o, git_ref).await
    }
    async fn get_many(
        &self,
        _: &str,
        _: &str,
        git_refs: &[String],
    ) -> Result<std::collections::HashMap<String, StoredRefResolution>, CoreError> {
        self.0.get_many.fetch_add(1, Ordering::SeqCst);
        let rows = self.1 .0.lock().unwrap();
        Ok(git_refs
            .iter()
            .filter_map(|r| Some((r.clone(), rows.get(r)?.clone())))
            .collect())
    }
    async fn upsert(
        &self,
        r: &str,
        o: &str,
        git_ref: &str,
        resolution: &StoredRefResolution,
    ) -> Result<(), CoreError> {
        self.0.upsert.fetch_add(1, Ordering::SeqCst);
        self.1.upsert(r, o, git_ref, resolution).await
    }
    async fn upsert_many(
        &self,
        _: &str,
        _: &str,
        rows: &[(String, StoredRefResolution)],
    ) -> Result<(), CoreError> {
        self.0.upsert_many.fetch_add(1, Ordering::SeqCst);
        let mut table = self.1 .0.lock().unwrap();
        for (r, v) in rows {
            table.insert(r.clone(), v.clone());
        }
        Ok(())
    }
}

/// Blocks version `blocked` of every package.
struct CountingBlocks(Arc<Counts>, &'static str);

#[async_trait]
impl crate::ports::PackageRepository for CountingBlocks {
    async fn record_access(&self, _: crate::entities::AccessEvent) -> Result<(), CoreError> {
        Ok(())
    }
    async fn get_status(&self, _: &PackageId) -> Result<crate::entities::PackageStatus, CoreError> {
        Ok(crate::entities::PackageStatus::Available)
    }
    async fn covering_block(&self, pkg: &PackageId) -> Result<Option<String>, CoreError> {
        self.0.covering_block.fetch_add(1, Ordering::SeqCst);
        Ok((pkg.version == self.1).then(|| "blocked by an admin".to_owned()))
    }
    async fn covering_blocks(&self, pkgs: &[PackageId]) -> Result<Vec<Option<String>>, CoreError> {
        self.0.covering_blocks.fetch_add(1, Ordering::SeqCst);
        Ok(pkgs
            .iter()
            .map(|p| (p.version == self.1).then(|| "blocked by an admin".to_owned()))
            .collect())
    }
    async fn set_status(
        &self,
        _: &PackageId,
        _: crate::entities::PackageStatus,
    ) -> Result<(), CoreError> {
        Ok(())
    }
    async fn list_packages(
        &self,
        _: crate::entities::PackageFilter,
    ) -> Result<Vec<crate::entities::PackageSummary>, CoreError> {
        Ok(vec![])
    }
    async fn count_packages(&self, _: crate::entities::PackageFilter) -> Result<u64, CoreError> {
        Ok(0)
    }
    async fn list_events(
        &self,
        _: crate::entities::EventFilter,
    ) -> Result<Vec<crate::entities::AccessEvent>, CoreError> {
        Ok(vec![])
    }
    async fn count_events(&self, _: crate::entities::EventFilter) -> Result<u64, CoreError> {
        Ok(0)
    }
    async fn delete_package(&self, _: &PackageId) -> Result<bool, CoreError> {
        Ok(false)
    }
}

/// `n` tags `t0`… at B in generation 2, the generation before holding them
/// at A, and `main`.
fn many_tags(n: usize, generation: u64) -> GitSnapshot {
    let mut s = snapshot(chrono::Duration::zero());
    s.generation = generation;
    s.previous = generation.checked_sub(1);
    let at = if generation == 2 { B } else { A };
    s.refs = std::iter::once(GitRef {
        name: "refs/heads/main".into(),
        target: GitOid::parse(A).unwrap(),
        peeled: None,
        date: None,
    })
    .chain((0..n).map(|i| GitRef {
        name: format!("refs/tags/t{i}"),
        target: GitOid::parse(at).unwrap(),
        peeled: None,
        date: Some(chrono::Utc::now() - chrono::Duration::days(30)),
    }))
    .collect();
    s
}

/// The store calls of two requests against `n` tags, and the second
/// request's advertisement.
async fn two_requests(n: usize) -> ([usize; 6], [usize; 6], String) {
    let counts = Arc::new(Counts::default());
    let fake = Arc::new(Fake::default());
    *fake.head.lock().unwrap() = Some(many_tags(n, 2));
    *fake.prev.lock().unwrap() = Some(many_tags(n, 1));
    let svc = service(fake, &["refs/heads/*", "refs/tags/*"]);
    {
        let mut hot = svc.hot.write().await;
        let blocks = Arc::new(CountingBlocks(Arc::clone(&counts), "t1"));
        hot.policies.insert(
            "gh".into(),
            Arc::new(RegistryPolicy {
                metadata_ttl: None,
                rules: vec![
                    Box::new(crate::rules::BlockListRule::new(blocks)),
                    Box::new(crate::rules::ForgeRefRule::new(warn_moves())),
                ],
                firewall_only: false,
                serve_stale_metadata: true,
                artifact_ttl: None,
            }),
        );
        hot.forge_refs.insert("gh".into(), warn_moves());
        hot.ref_resolutions = Some(Arc::new(CountingTable(
            Arc::clone(&counts),
            RefTable::default(),
        )));
    }
    let who = anyone();
    let request = || svc.fetch(&who, "gh", "o/r", GitProtocol::V2, Bytes::new());
    text(request().await.unwrap()).await;
    let first = counts.read();
    let out = text(request().await.unwrap()).await;
    (first, counts.read(), out)
}

#[tokio::test]
async fn a_request_reads_each_store_once_whatever_the_number_of_tags() {
    // [get, get_many, upsert, upsert_many, covering_block, covering_blocks]
    for n in [3, 300] {
        let (first, second, out) = two_requests(n).await;
        assert_eq!(first, [0, 1, 0, 1, 0, 1], "{n} tags, first request");
        assert_eq!(
            second,
            [0, 2, 0, 1, 0, 2],
            "{n} tags: the generation is recorded once"
        );
        assert!(out.contains("refs/tags/t0,refs/tags/t2"), "{out}");
        assert!(
            !out.contains("refs/tags/t1,"),
            "the blocked tag is withheld"
        );
    }
}

// ── the opt-in per-version gates are batched too ─────────────────────────────

/// Calls per store method, by name.
#[derive(Default)]
struct Calls(Mutex<std::collections::HashMap<&'static str, usize>>);

impl Calls {
    fn hit(&self, what: &'static str) {
        *self.0.lock().unwrap().entry(what).or_default() += 1;
    }
    fn of(&self, what: &str) -> usize {
        self.0.lock().unwrap().get(what).copied().unwrap_or(0)
    }
}

/// A critical finding on `t1`, nothing elsewhere.
struct CountingVulns(Arc<Calls>);

#[async_trait]
impl crate::ports::VulnerabilityRepository for CountingVulns {
    async fn replace_findings_for_artifact(
        &self,
        _: &str,
        _: Vec<crate::entities::ArtifactVulnerability>,
    ) -> Result<(), CoreError> {
        Ok(())
    }
    async fn list_for_coordinate(
        &self,
        r: &str,
        n: &str,
        v: &str,
    ) -> Result<Vec<crate::entities::ArtifactVulnerability>, CoreError> {
        self.0.hit("list_for_coordinate");
        Ok(finding(r, n, v).into_iter().collect())
    }
    async fn list_for_coordinates(
        &self,
        coordinates: &[PackageId],
    ) -> Result<Vec<(PackageId, Vec<crate::entities::ArtifactVulnerability>)>, CoreError> {
        self.0.hit("list_for_coordinates");
        Ok(coordinates
            .iter()
            .filter_map(|p| Some((p.clone(), vec![finding(&p.registry, &p.name, &p.version)?])))
            .collect())
    }
}

fn finding(r: &str, n: &str, v: &str) -> Option<crate::entities::ArtifactVulnerability> {
    (v == "t1").then(|| crate::entities::ArtifactVulnerability {
        id: uuid::Uuid::new_v4(),
        artifact_key: format!("artifact:{r}/{n}/{v}"),
        registry: r.into(),
        package_name: n.into(),
        version: v.into(),
        osv_id: "GHSA-test".into(),
        severity: crate::entities::Severity::Critical,
        summary: String::new(),
        fixed_version: None,
        purl: String::new(),
        detected_at: chrono::Utc::now(),
    })
}

/// `GPL-3.0` on `t2`, `MIT` elsewhere.
struct CountingSboms(Arc<Calls>);

fn license_of(v: &str) -> &'static str {
    if v == "t2" {
        "GPL-3.0"
    } else {
        "MIT"
    }
}

#[async_trait]
impl crate::ports::SbomRepository for CountingSboms {
    async fn upsert_sbom(&self, _: crate::entities::ArtifactSbom) -> Result<(), CoreError> {
        Ok(())
    }
    async fn get_sbom(
        &self,
        _: &str,
        _: &crate::entities::SbomFormat,
    ) -> Result<Option<crate::entities::ArtifactSbom>, CoreError> {
        Ok(None)
    }
    async fn get_sbom_by_coordinates(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &crate::entities::SbomFormat,
    ) -> Result<Option<crate::entities::ArtifactSbom>, CoreError> {
        Ok(None)
    }
    async fn sbom_facts_for_versions(
        &self,
        _: &str,
        _: &str,
        versions: &[String],
    ) -> Result<std::collections::HashMap<String, crate::ports::SbomFacts>, CoreError> {
        self.0.hit("sbom_facts_for_versions");
        Ok(versions
            .iter()
            .map(|v| {
                let facts = crate::ports::SbomFacts {
                    license: Some(license_of(v).into()),
                    formats: Vec::new(),
                };
                (v.clone(), facts)
            })
            .collect())
    }
    async fn get_license_for_coordinate(
        &self,
        _: &str,
        _: &str,
        v: &str,
    ) -> Result<Option<String>, CoreError> {
        self.0.hit("get_license_for_coordinate");
        Ok(Some(license_of(v).into()))
    }
    async fn list_sboms_for_export(
        &self,
        _: Option<&str>,
        _: Option<chrono::DateTime<chrono::Utc>>,
        _: Option<chrono::DateTime<chrono::Utc>>,
        _: u64,
        _: u64,
    ) -> Result<Vec<crate::entities::ArtifactSbom>, CoreError> {
        Ok(Vec::new())
    }
}

/// An exemption of `t1` from `cve_gate`.
struct CountingPolicies(Arc<Calls>);

fn exemption_of(package: &str, v: &str) -> Vec<crate::ports::StoredPolicy> {
    if v != "t1" {
        return Vec::new();
    }
    let mut row = crate::ports::StoredPolicy::new(
        "gh",
        crate::ports::NodeKind::Version,
        crate::ports::version_node_key(package, v),
    );
    row.rules = vec![crate::entities::RuleOverride {
        gate: "cve_gate".into(),
        settings: serde_json::json!({
            "exempt": true,
            "gate": "cve_gate",
            "exempt_until": chrono::Utc::now() + chrono::Duration::days(7),
            "reason": "accepted risk",
        }),
    }];
    vec![row]
}

#[async_trait]
impl crate::ports::PolicyRepository for CountingPolicies {
    async fn policy_for(
        &self,
        _: &str,
        package: &str,
        version: Option<&str>,
    ) -> Result<Vec<crate::ports::StoredPolicy>, CoreError> {
        self.0.hit("policy_for");
        Ok(exemption_of(package, version.unwrap_or_default()))
    }
    async fn policy_for_versions(
        &self,
        _: &str,
        package: &str,
        versions: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<crate::ports::StoredPolicy>>, CoreError> {
        self.0.hit("policy_for_versions");
        Ok(versions
            .iter()
            .map(|v| (v.clone(), exemption_of(package, v)))
            .filter(|(_, rows)| !rows.is_empty())
            .collect())
    }
    async fn put_policy(&self, _: crate::ports::StoredPolicy) -> Result<(), CoreError> {
        Ok(())
    }
    async fn delete_policy(
        &self,
        _: &str,
        _: crate::ports::NodeKind,
        _: &str,
    ) -> Result<(), CoreError> {
        Ok(())
    }
    async fn policy_on_node(
        &self,
        _: &str,
        _: crate::ports::NodeKind,
        _: &str,
    ) -> Result<Option<crate::ports::StoredPolicy>, CoreError> {
        Ok(None)
    }
    async fn exemptions_in_registry(
        &self,
        _: &str,
    ) -> Result<Vec<crate::ports::StoredPolicy>, CoreError> {
        Ok(Vec::new())
    }
    async fn delete_package_policy(&self, _: &str, _: &str) -> Result<(), CoreError> {
        Ok(())
    }
}

/// One request against `n` tags under `cve_gate` and `license_gate`, an
/// exemption store beside them: the calls, and the advertisement.
async fn gated(n: usize) -> (Arc<Calls>, String) {
    let calls = Arc::new(Calls::default());
    let fake = Arc::new(Fake::default());
    *fake.head.lock().unwrap() = Some(many_tags(n, 2));
    *fake.prev.lock().unwrap() = Some(many_tags(n, 1));
    let svc = service(fake, &["refs/heads/*", "refs/tags/*"]);
    {
        let mut hot = svc.hot.write().await;
        hot.policies.insert(
            "gh".into(),
            Arc::new(RegistryPolicy {
                metadata_ttl: None,
                rules: vec![
                    Box::new(crate::rules::CveGateRule::new(
                        Arc::new(CountingVulns(Arc::clone(&calls))),
                        crate::entities::Severity::High,
                        Vec::new(),
                        true,
                    )),
                    Box::new(crate::rules::LicenseGateRule::new(
                        Arc::new(CountingSboms(Arc::clone(&calls))),
                        Vec::new(),
                        vec!["GPL-3.0".into()],
                        true,
                        Vec::new(),
                        true,
                    )),
                ],
                firewall_only: false,
                serve_stale_metadata: true,
                artifact_ttl: None,
            }),
        );
        hot.policy_repo = Some(Arc::new(CountingPolicies(Arc::clone(&calls))));
    }
    let out = text(
        svc.fetch(&anyone(), "gh", "o/r", GitProtocol::V2, Bytes::new())
            .await
            .unwrap(),
    )
    .await;
    (calls, out)
}

#[tokio::test]
async fn the_cve_licence_and_exemption_reads_are_one_each_whatever_the_number_of_tags() {
    for n in [3, 300] {
        let (calls, out) = gated(n).await;
        for (batched, per_tag) in [
            ("list_for_coordinates", "list_for_coordinate"),
            ("sbom_facts_for_versions", "get_license_for_coordinate"),
            ("policy_for_versions", "policy_for"),
        ] {
            assert_eq!(calls.of(batched), 1, "{n} tags: {batched}");
            assert_eq!(calls.of(per_tag), 0, "{n} tags: {per_tag}");
        }
        // Each tag judged as its own read would: t1's finding is exempted,
        // t2's licence refused.
        assert!(out.contains("refs/tags/t0,refs/tags/t1"), "{out}");
        assert!(!out.split(',').any(|r| r == "refs/tags/t2"), "{out}");
    }
}

#[tokio::test]
async fn the_verdict_gate_reads_the_tags_verdicts_once() {
    for n in [3, 300] {
        let store = Arc::new(Verdicts::default());
        let fake = Arc::new(Fake::default());
        *fake.head.lock().unwrap() = Some(many_tags(n, 2));
        let svc = service(fake, &["refs/heads/*", "refs/tags/*"]);
        {
            let mut hot = svc.hot.write().await;
            let verdicts = crate::services::verdict::VerdictService::new(
                Arc::clone(&store) as Arc<dyn crate::ports::VerdictRepository>,
                Arc::new(NoQueue),
            );
            hot.policies.insert(
                "gh".into(),
                Arc::new(RegistryPolicy {
                    metadata_ttl: None,
                    rules: vec![Box::new(crate::rules::VerdictGateRule::new(
                        Arc::new(verdicts),
                        crate::entities::SecurityPolicy::defaults_for("gh"),
                        None,
                    ))],
                    firewall_only: false,
                    serve_stale_metadata: true,
                    artifact_ttl: None,
                }),
            );
        }
        let out = text(
            svc.fetch(&anyone(), "gh", "o/r", GitProtocol::V2, Bytes::new())
                .await
                .unwrap(),
        )
        .await;
        // Thirty days old: past `mature_age`, served unscanned.
        assert!(out.contains("refs/tags/t0,refs/tags/t1"), "{out}");
        assert_eq!(store.gets.load(Ordering::SeqCst), 0, "{n} tags");
        assert_eq!(store.batch_gets.load(Ordering::SeqCst), 1, "{n} tags");
        assert!(store.rows.lock().unwrap().is_empty(), "nothing written");
    }
}

/// An advertisement queues nothing.
struct NoQueue;

#[async_trait]
impl crate::ports::ScanQueue for NoQueue {
    async fn try_lead(&self, _: i64) -> Result<bool, CoreError> {
        Ok(true)
    }
    async fn enqueue(
        &self,
        _: &PackageId,
        _: Option<chrono::DateTime<chrono::Utc>>,
        _: crate::entities::ScanTrigger,
    ) -> Result<bool, CoreError> {
        unreachable!("an advertisement queues no scan")
    }
    async fn lease(
        &self,
        _: &str,
        _: &[String],
        _: u32,
        _: u64,
        _: u32,
    ) -> Result<Vec<crate::entities::ScanJob>, CoreError> {
        Ok(vec![])
    }
    async fn heartbeat(&self, _: uuid::Uuid, _: u64) -> Result<(), CoreError> {
        Ok(())
    }
    async fn complete(&self, _: uuid::Uuid, _: Option<&str>) -> Result<(), CoreError> {
        Ok(())
    }
    async fn fail(&self, _: uuid::Uuid, _: &str, _: &str) -> Result<(), CoreError> {
        Ok(())
    }
    async fn exhausted(&self, _: u32, _: u32) -> Result<Vec<crate::entities::ScanJob>, CoreError> {
        Ok(vec![])
    }
    async fn queued(&self) -> Result<Vec<crate::ports::QueuedCount>, CoreError> {
        Ok(vec![])
    }
}

// ── §14 q4: a commit a verdict holds ──────────────────────────────────────────

/// Verdicts by coordinate, counting the per-repository reads.
#[derive(Default)]
struct Verdicts {
    rows: Mutex<Vec<crate::entities::Verdict>>,
    reads: AtomicUsize,
    broken: bool,
    gets: AtomicUsize,
    batch_gets: AtomicUsize,
}

#[async_trait]
impl crate::ports::VerdictRepository for Verdicts {
    async fn upsert(&self, v: &crate::entities::Verdict) -> Result<(), CoreError> {
        self.rows.lock().unwrap().push(v.clone());
        Ok(())
    }
    async fn get(&self, _: &PackageId) -> Result<Option<crate::entities::Verdict>, CoreError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
    async fn get_many_with_findings(
        &self,
        coords: &[PackageId],
    ) -> Result<Vec<Option<crate::entities::Verdict>>, CoreError> {
        self.batch_gets.fetch_add(1, Ordering::SeqCst);
        Ok(vec![None; coords.len()])
    }
    async fn list_for_package(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Vec<crate::entities::Verdict>, CoreError> {
        unreachable!("git reads verdicts without case")
    }
    async fn list_for_package_any_case(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Vec<crate::entities::Verdict>, CoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.broken {
            return Err(CoreError::Database("down".into()));
        }
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|v| {
                v.package.registry == registry && v.package.name.eq_ignore_ascii_case(package)
            })
            .cloned()
            .collect())
    }
    async fn list_by_state(
        &self,
        _: &str,
        _: VerdictState,
        _: u64,
    ) -> Result<Vec<crate::entities::Verdict>, CoreError> {
        Ok(Vec::new())
    }
    async fn list_due_for_rescan(
        &self,
        _: &str,
        _: chrono::DateTime<chrono::Utc>,
        _: u64,
    ) -> Result<Vec<PackageId>, CoreError> {
        Ok(Vec::new())
    }
}

fn verdict(
    name: &str,
    commit: &str,
    state: VerdictState,
    codes: Vec<ReasonCode>,
    available_at: Option<chrono::DateTime<chrono::Utc>>,
) -> crate::entities::Verdict {
    crate::entities::Verdict {
        package: PackageId::new("gh", name, commit),
        state,
        reason_codes: codes,
        findings: Vec::new(),
        policy_ref: "gh/default".into(),
        available_at,
        evaluated_at: chrono::Utc::now(),
        last_scanned_at: None,
        scanners_done: Vec::new(),
    }
}

/// `tagged`'s repository on a `[security]` registry, its verdicts in `store`.
async fn secured(store: Arc<Verdicts>) -> GitService {
    let fake = Arc::new(Fake::default());
    *fake.head.lock().unwrap() = Some(tagged(chrono::Duration::days(365)));
    let svc = service(fake, &["refs/heads/*", "refs/tags/*"]);
    {
        let mut hot = svc.hot.write().await;
        hot.security.insert(
            "gh".into(),
            crate::entities::SecurityPolicy::defaults_for("gh"),
        );
        hot.verdicts = Some(store as Arc<dyn crate::ports::VerdictRepository>);
    }
    svc
}

fn fetch_body(want: &str) -> Bytes {
    Bytes::from(format!(
        "0012command=fetch\n00010032want {want}\n0009done\n0000"
    ))
}

async fn served(svc: &GitService, protocol: GitProtocol, body: Bytes) -> String {
    let out = svc
        .fetch(&anyone(), "gh", "o/r", protocol, body)
        .await
        .unwrap();
    text(out).await
}

#[tokio::test]
async fn a_held_commit_withholds_its_tag_and_refuses_its_want() {
    let store = Arc::new(Verdicts::default());
    // Keyed as the tarball route keys it: the repository as the client spelled
    // it, the commit as the version (RFC 0019 §4.2).
    store.rows.lock().unwrap().push(verdict(
        "O/R",
        B,
        VerdictState::Quarantined,
        vec![ReasonCode::ScanPending],
        None,
    ));
    let svc = secured(Arc::clone(&store)).await;

    let listed = served(&svc, GitProtocol::V2, Bytes::new()).await;
    assert_eq!(listed, "HEAD,refs/heads/main,refs/tags/v2", "v1 names B");

    let refused = served(&svc, GitProtocol::V2, fetch_body(B)).await;
    assert!(
        refused.contains(&format!("ERR gh/O/R@{B} is quarantined (SCAN_PENDING)")),
        "{refused}"
    );
    let v0 = served(&svc, GitProtocol::V0, fetch_body(B)).await;
    assert!(v0.contains("ERR gh/O/R@"), "{v0}");

    let fetched = served(&svc, GitProtocol::V2, fetch_body(A)).await;
    assert!(
        !fetched.contains("ERR"),
        "a clean want is served: {fetched}"
    );
    assert_eq!(
        store.reads.load(Ordering::SeqCst),
        4,
        "one read of the repository's verdicts per request"
    );
}

#[tokio::test]
async fn the_v2_advertisement_and_a_registry_without_security_read_no_verdict() {
    let store = Arc::new(Verdicts::default());
    let svc = secured(Arc::clone(&store)).await;
    let advertised = svc.advertise(&anyone(), "gh", "o/r", GitProtocol::V2).await;
    text(advertised.unwrap()).await;
    assert_eq!(
        store.reads.load(Ordering::SeqCst),
        0,
        "v2 info/refs lists no ref"
    );

    svc.hot.write().await.security.clear();
    served(&svc, GitProtocol::V2, fetch_body(B)).await;
    assert_eq!(
        store.reads.load(Ordering::SeqCst),
        0,
        "no [security], no read"
    );
}

#[tokio::test]
async fn an_unreadable_verdict_store_refuses_the_request() {
    let store = Arc::new(Verdicts {
        broken: true,
        ..Default::default()
    });
    let svc = secured(store).await;
    let out = served(&svc, GitProtocol::V2, fetch_body(A)).await;
    assert!(
        out.contains("ERR o/r cannot be served: the verdict store is unavailable"),
        "{out}"
    );
}

#[test]
fn only_a_lapsed_age_hold_stops_holding() {
    let now = chrono::Utc::now();
    let past = Some(now - chrono::Duration::hours(1));
    let future = Some(now + chrono::Duration::hours(1));
    let age = || vec![ReasonCode::MinAgeNotMet];
    let q = VerdictState::Quarantined;
    assert!(!holds(&verdict("o/r", A, q, age(), past), now));
    assert!(holds(&verdict("o/r", A, q, age(), future), now));
    assert!(holds(
        &verdict(
            "o/r",
            A,
            q,
            vec![ReasonCode::MinAgeNotMet, ReasonCode::ScanPending],
            past
        ),
        now
    ));
    assert!(holds(&verdict("o/r", A, q, Vec::new(), past), now));
    assert!(holds(
        &verdict("o/r", A, VerdictState::Denied, Vec::new(), None),
        now
    ));
    assert!(!holds(
        &verdict("o/r", A, VerdictState::Allowed, Vec::new(), None),
        now
    ));
    assert!(!holds(
        &verdict("o/r", A, VerdictState::Warned, age(), None),
        now
    ));
}
