//! RFC 0018 phase 1 end to end, in process: a registry behind `[security]`
//! refuses an unscanned version, a worker scans it, the next request serves
//! it; a young version is held by age with a clock; a finding at the
//! threshold denies in `block` mode and serves in `warn` mode; a version past
//! `mature_age_secs` is served while its scan is pending; and a registry
//! without the section is untouched.
//!
//! The scanner is a fake keyed by version, so the test decides what "OSV"
//! says. Everything else — the queue, the verdict store, the gate, the worker
//! loop — is the real thing over in-memory stores.

use crate::common;
#[allow(unused_imports)]
use common::*;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use actix_web::test::call_service;
use async_trait::async_trait;
use batlehub_adapters::in_memory::{
    InMemoryScanQueue, InMemoryVerdictRepository, InMemoryWorkerRegistry,
};
use batlehub_config::schema::RegistryMode;
use batlehub_core::{
    entities::{
        Finding, FindingKind, PackageId, PackageMetadata, ReasonCode, RegistryKind, ScanTrigger,
        SecurityMode, SecurityPolicy, Severity, VerdictState,
    },
    ports::{
        ArtifactScanner, DocumentKind, FetchedArtifact, NotificationSink, PackageRepository,
        RegistryClient, ScanInput, ScanQueue, ScannerError, VerdictRepository, VersionDocument,
    },
    rules::VerdictGateRule,
    services::{BlockListScanner, RegistryPolicy, ScanWorker, VerdictService, WorkerConfig},
};
use chrono::Utc;

const REG: &str = "npm-sec";

/// A registry whose versions are dated as the test says.
struct DatedRegistry {
    inner: Arc<FixedRegistry>,
    /// version → age in seconds (`None` = undated).
    ages: HashMap<&'static str, Option<i64>>,
}

#[async_trait]
impl RegistryClient for DatedRegistry {
    fn registry_type(&self) -> &str {
        "npm"
    }
    async fn resolve_metadata(
        &self,
        pkg: &PackageId,
    ) -> Result<PackageMetadata, batlehub_core::error::CoreError> {
        let mut m = self.inner.resolve_metadata(pkg).await?;
        m.published_at = match self.ages.get(pkg.version.as_str()) {
            Some(Some(secs)) => Some(Utc::now() - chrono::Duration::seconds(*secs)),
            Some(None) => None,
            None => m.published_at,
        };
        Ok(m)
    }
    async fn fetch_artifact(
        &self,
        pkg: &PackageId,
    ) -> Result<FetchedArtifact, batlehub_core::error::CoreError> {
        self.inner.fetch_artifact(pkg).await
    }
    async fn fetch_version_document(
        &self,
        package: &str,
        kind: DocumentKind,
    ) -> Result<VersionDocument, batlehub_core::error::CoreError> {
        self.inner.fetch_version_document(package, kind).await
    }
}

/// "OSV", as the test scripts it: findings per version, and a switch to
/// make it fail.
struct FakeOsv {
    findings: Mutex<HashMap<String, Vec<Finding>>>,
    fail: Mutex<bool>,
    scans: AtomicUsize,
    /// Scans that arrived with the artifact bytes (phase 3): the worker
    /// fetched them because this scanner says it reads them.
    with_bytes: AtomicUsize,
    /// RFC 0041 decision 44: this fake declares itself an advisory database,
    /// and can answer a 429 or hold its breaker open.
    advisory_db: std::sync::atomic::AtomicBool,
    rate_limited: Mutex<bool>,
    open_for: Mutex<Option<Duration>>,
    /// Off: this fake does not cover the registry's kind, as osv does not
    /// cover deb or terraform.
    uncovered: std::sync::atomic::AtomicBool,
    /// On: every artifact is one this scanner cannot read.
    unsupported: std::sync::atomic::AtomicBool,
}

impl FakeOsv {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            findings: Mutex::new(HashMap::new()),
            fail: Mutex::new(false),
            scans: AtomicUsize::new(0),
            with_bytes: AtomicUsize::new(0),
            advisory_db: std::sync::atomic::AtomicBool::new(false),
            rate_limited: Mutex::new(false),
            open_for: Mutex::new(None),
            uncovered: std::sync::atomic::AtomicBool::new(false),
            unsupported: std::sync::atomic::AtomicBool::new(false),
        })
    }
    fn vuln(&self, version: &str, severity: Severity) {
        self.findings.lock().unwrap().insert(
            version.to_owned(),
            vec![Finding::new(
                "osv",
                FindingKind::Vulnerability,
                ReasonCode::Vulnerability,
                severity,
                "GHSA-test",
            )
            .with_reference("GHSA-test")],
        );
    }
    /// The shape an older worker stored for a `MAL-` record (RFC 0041 §17
    /// M1): an unrated vulnerability whose reference is the `MAL-` id.
    fn unrated_mal(&self, version: &str) {
        self.findings.lock().unwrap().insert(
            version.to_owned(),
            vec![Finding::new(
                "osv",
                FindingKind::Vulnerability,
                ReasonCode::Vulnerability,
                Severity::Unknown,
                "MAL-2023-1000",
            )
            .with_reference("MAL-2023-1000")],
        );
    }
}

#[async_trait]
impl ArtifactScanner for FakeOsv {
    fn name(&self) -> &str {
        "osv"
    }
    fn supports(&self, _: RegistryKind) -> bool {
        !self.uncovered.load(Ordering::SeqCst)
    }
    fn needs_artifact(&self) -> bool {
        true
    }
    fn is_advisory_db(&self) -> bool {
        self.advisory_db.load(Ordering::SeqCst)
    }
    fn unavailable_for(&self) -> Option<Duration> {
        *self.open_for.lock().unwrap()
    }
    async fn scan(&self, input: &ScanInput) -> Result<Vec<Finding>, ScannerError> {
        self.scans.fetch_add(1, Ordering::SeqCst);
        if *self.rate_limited.lock().unwrap() {
            return Err(ScannerError::RateLimited {
                retry_after: Some(Duration::from_secs(30)),
            });
        }
        if input
            .artifact
            .as_ref()
            .is_some_and(|b| b.starts_with(b"artifact:npm:"))
        {
            self.with_bytes.fetch_add(1, Ordering::SeqCst);
        }
        if *self.fail.lock().unwrap() {
            return Err(ScannerError::Upstream("osv down".into()));
        }
        if self.unsupported.load(Ordering::SeqCst) {
            return Err(ScannerError::Unsupported("not this artifact".into()));
        }
        Ok(self
            .findings
            .lock()
            .unwrap()
            .get(&input.package.id.version)
            .cloned()
            .unwrap_or_default())
    }
}

/// An enricher (`mlab`'s shape) that answers or fails on demand.
#[derive(Default)]
struct FakeEnricher {
    fail: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl batlehub_core::ports::FindingEnricher for FakeEnricher {
    fn name(&self) -> &str {
        "mlab"
    }
    async fn enrich(&self, _: &mut Vec<Finding>) -> Result<(), ScannerError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(ScannerError::Upstream("mlab down".into()));
        }
        Ok(())
    }
}

/// Every event the worker emitted (RFC 0018 phase 4).
#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<batlehub_core::entities::NotificationEvent>>,
}

impl RecordingSink {
    fn of(
        &self,
        kind: batlehub_core::entities::NotificationEventType,
    ) -> Vec<batlehub_core::entities::NotificationEvent> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.event_type == kind)
            .cloned()
            .collect()
    }
}

impl NotificationSink for RecordingSink {
    fn emit(&self, event: batlehub_core::entities::NotificationEvent) {
        self.events.lock().unwrap().push(event);
    }
}

struct Lab {
    osv: Arc<FakeOsv>,
    /// Wired as `mlab`, run only where a profile names it.
    mlab: Arc<FakeEnricher>,
    queue: Arc<InMemoryScanQueue>,
    verdicts: Arc<InMemoryVerdictRepository>,
    worker: Arc<ScanWorker>,
    /// The hot config the app reads, so a test can do what a reload does.
    hot: batlehub_core::services::HotConfigLock,
    sink: Arc<RecordingSink>,
}

fn policy(mode: SecurityMode, key: &str) -> SecurityPolicy {
    let mut p = SecurityPolicy::defaults_for(REG);
    p.scanners = vec![key.to_owned()];
    p.required_scanners = vec![key.to_owned()];
    p.mode = mode;
    p.min_age = Duration::from_secs(3600);
    p.mature_age = Duration::from_secs(86_400);
    p
}

/// The app: `REG` behind `[security]` with the policy given, over in-memory
/// verdict and queue stores, and a worker over the same stores.
async fn lab(
    mode: SecurityMode,
    ages: HashMap<&'static str, Option<i64>>,
) -> (impl TestService, Lab) {
    lab_keyed(mode, ages, "osv").await
}

/// [`lab`] with the fake OSV under the config key `key`, as
/// `[scanners.<key>] type = "osv"` would name it.
async fn lab_keyed(
    mode: SecurityMode,
    ages: HashMap<&'static str, Option<i64>>,
    key: &str,
) -> (impl TestService, Lab) {
    let parts = local_registry_app_parts(REG, "npm", RegistryMode::Proxy, None);
    let osv = FakeOsv::new();
    let queue = InMemoryScanQueue::new();
    let verdicts = InMemoryVerdictRepository::new();
    let service = Arc::new(VerdictService::new(
        Arc::clone(&verdicts) as Arc<dyn VerdictRepository>,
        Arc::clone(&queue) as Arc<dyn ScanQueue>,
    ));
    let sec = policy(mode, key);
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        hot.registries.insert(
            REG.to_owned(),
            Arc::new(DatedRegistry {
                inner: FixedRegistry::new("npm"),
                ages,
            }) as Arc<dyn RegistryClient>,
        );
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
        // `build_internal_scanners` puts `block_list` first on every
        // `[security]` registry, so the lab does too: without it a rescan
        // re-derives the verdict from the other scanners alone and drops an
        // administrator's block, which is the production shape's whole point.
        hot.internal_scanners.insert(
            REG.to_owned(),
            vec![Arc::new(BlockListScanner {
                repo: Arc::clone(&parts.proxy_svc.repo),
            }) as Arc<dyn ArtifactScanner>],
        );
        // Anonymous may read the tarball here — the public-mirror case of
        // §4.2 — so it is the one caller with the bytes and without
        // `quarantine:read`: a held version must answer it a plain 404.
        let mut perms = rbac_policy_perms();
        perms
            .roles
            .entry(batlehub_core::entities::Role::Anonymous)
            .or_default()
            .push("source:read".to_owned());
        // `gates:exempt` is held by nobody by default (RFC 0015 §10); the
        // rescan endpoint reads it, so the admin gets it here and the user
        // does not — which is the pair the rescan test measures.
        use batlehub_core::entities::{Action, Role, SubjectMatcher};
        let mut grants = fixture_grants(REG, "npm", &RegistryMode::Proxy, &perms);
        let node = grants.registry.grants.take().unwrap_or_default();
        grants.registry.grants =
            Some(node.grant(SubjectMatcher::Role(Role::Admin), [Action::GatesExempt]));
        hot.grants.insert(REG.to_owned(), Arc::new(grants));
    }
    let mut scanners: HashMap<String, Arc<dyn ArtifactScanner>> = HashMap::new();
    scanners.insert(
        key.into(),
        batlehub_core::services::NamedScanner::wrap(
            key,
            Arc::clone(&osv) as Arc<dyn ArtifactScanner>,
        ),
    );
    let sink = Arc::new(RecordingSink::default());
    let mlab = Arc::new(FakeEnricher::default());
    let worker = Arc::new(ScanWorker {
        config: WorkerConfig {
            worker_id: "test-worker".into(),
            max_concurrent: 4,
            registries: vec![],
            job_timeout: Duration::from_secs(5),
            max_attempts: 2,
            idle_poll: Duration::from_millis(10),
        },
        queue: Arc::clone(&queue) as Arc<dyn ScanQueue>,
        verdicts: service,
        workers: Some(InMemoryWorkerRegistry::new()),
        sboms: None,
        hot: parts.proxy_svc.hot.clone(),
        scanners,
        enrichers: HashMap::from([(
            "mlab".to_owned(),
            Arc::clone(&mlab) as Arc<dyn batlehub_core::ports::FindingEnricher>,
        )]),
        storage: Some(Arc::clone(&parts.proxy_svc.storage)),
        scan_max_bytes: 64 * 1024 * 1024,
        notifier: Some(Arc::clone(&sink) as Arc<dyn NotificationSink>),
        events: Some(Arc::clone(&parts.proxy_svc.repo) as Arc<dyn PackageRepository>),
        status_writes: Default::default(),
    });
    let hot = parts.proxy_svc.hot.clone();
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    (
        app,
        Lab {
            osv,
            mlab,
            queue,
            verdicts,
            worker,
            hot,
            sink,
        },
    )
}

fn tarball(version: &str) -> String {
    format!("/proxy/{REG}/pkg/{version}/tarball")
}

async fn status<S: TestService>(app: &S, uri: &str) -> (u16, String) {
    let resp = call_service(app, admin_get(uri)).await;
    let status = resp.status().as_u16();
    let body = actix_web::test::read_body(resp).await;
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn old() -> HashMap<&'static str, Option<i64>> {
    // Every fixture version is two hours old: past min_age, under mature_age.
    HashMap::from([
        ("1.0.0", Some(7200)),
        ("1.1.0", Some(7200)),
        ("2.0.0-beta.1", Some(7200)),
    ])
}

// ── the invariant: never streamed without a served verdict ───────────────────

#[actix_web::test]
async fn first_request_is_held_pending_then_served_after_the_worker_scans() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;

    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    assert!(body.contains("SCAN_PENDING"), "{body}");
    assert!(body.contains("batlehub-cli why"), "{body}");
    assert_eq!(lab.queue.open_jobs().await.len(), 1, "one FirstSeen job");
    assert_eq!(
        lab.queue.open_jobs().await[0].trigger,
        ScanTrigger::FirstSeen
    );

    // A second request while pending: still held, nothing re-queued.
    let (code, _) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403);
    assert_eq!(lab.queue.open_jobs().await.len(), 1);

    let report = lab.worker.run_once().await.unwrap();
    assert_eq!((report.leased, report.completed), (1, 1));
    assert_eq!(lab.osv.scans.load(Ordering::SeqCst), 1);
    // Phase 3: a scanner that reads bytes was handed the artifact — fetched
    // from upstream by the worker, since the refused request cached nothing.
    assert_eq!(lab.osv.with_bytes.load(Ordering::SeqCst), 1);
    assert!(lab.queue.open_jobs().await.is_empty(), "the job closed");

    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200, "{body}");
    let stored = lab
        .verdicts
        .get(&PackageId::new(REG, "pkg", "1.1.0"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, VerdictState::Allowed);
    // `block_list` beside `osv`: the internal scanner every `[security]`
    // registry runs, which is what carries an administrator's block into the
    // verdict the download gate reads.
    assert_eq!(stored.scanners_done, vec!["block_list", "osv"]);
}

/// An operator's block reaches the download gate on a `[security]` registry.
///
/// The regression this guards: `BlockListRule` is not in such a registry's
/// chain — `VerdictGateRule` is, and it reads only the stored verdict — so a
/// block that wrote just the status row left an already-`allowed` version
/// downloading with `200` to every client, indefinitely on a registry with no
/// `[rescan]` interval. The block still hid the version from listings, so the
/// API and the audit log both said it had worked.
#[actix_web::test]
async fn an_admin_block_denies_the_download_of_an_already_allowed_version() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let pkg = PackageId::new(REG, "pkg", "1.1.0");

    // Reach a served verdict the honest way: held pending, scanned, then 200.
    let (code, _) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403);
    lab.worker.run_once().await.unwrap();
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        lab.verdicts.get(&pkg).await.unwrap().unwrap().state,
        VerdictState::Allowed
    );

    // The operator blocks it, through the endpoint they would really use.
    block_version(&app, REG, "pkg", "1.1.0").await;

    // The download is refused now, not after some later scan.
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "a blocked version must not stream: {body}");
    assert!(body.contains("BLOCK_LIST"), "{body}");

    let stored = lab.verdicts.get(&pkg).await.unwrap().unwrap();
    assert_eq!(stored.state, VerdictState::Denied);
    assert!(
        stored
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::BlockList),
        "the block is a finding on the verdict: {:?}",
        stored.findings
    );

    // And a rescan is queued, so the scanner re-derives the same denial and
    // the durable path stays the worker's.
    let jobs = lab.queue.open_jobs().await;
    assert_eq!(jobs.len(), 1, "one rescan queued: {jobs:?}");
    assert_eq!(jobs[0].trigger, ScanTrigger::Webhook);
}

/// The block is re-derived by the scanner, not just written once by the admin
/// call — so the two writers agree and a rescan does not lift the block.
#[actix_web::test]
async fn the_scanner_re_derives_an_admin_block_on_the_next_scan() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let pkg = PackageId::new(REG, "pkg", "1.1.0");

    let (_, _) = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    assert_eq!(status(&app, &tarball("1.1.0")).await.0, 200);

    block_version(&app, REG, "pkg", "1.1.0").await;
    // Run the queued rescan: the block must survive it.
    lab.worker.run_once().await.unwrap();

    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "the rescan must not lift the block: {body}");
    let stored = lab.verdicts.get(&pkg).await.unwrap().unwrap();
    assert_eq!(stored.state, VerdictState::Denied);
    // Exactly one block finding: the admin call's and the scanner's are the
    // same finding, replaced rather than accumulated.
    assert_eq!(
        stored
            .findings
            .iter()
            .filter(|f| f.kind == FindingKind::BlockList)
            .count(),
        1,
        "{:?}",
        stored.findings
    );
}

/// A block naming one *file* of a version is not a block on the version.
///
/// `BlockListRule` documents the asymmetry — a version-level block covers
/// every file of the version, a per-file block leaves the others alone — and a
/// `[security]` registry's gate has no per-file granularity at all: verdicts
/// are keyed by the coordinate. So the version's verdict must be left exactly
/// as it was. Propagating a per-file block would hand `BlockListScanner` the
/// per-file status row on the queued rescan, and `record_scan` files findings
/// under the coordinate — turning one blocked file into a denial of the whole
/// release.
#[actix_web::test]
async fn a_per_artifact_block_leaves_the_versions_verdict_alone() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let pkg = PackageId::new(REG, "pkg", "1.1.0");

    let (_, _) = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    assert_eq!(status(&app, &tarball("1.1.0")).await.0, 200);
    let before = lab.verdicts.get(&pkg).await.unwrap().unwrap();
    assert!(lab.queue.open_jobs().await.is_empty(), "the scan drained");

    // The same admin endpoint, naming a single file of the version.
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/admin/packages/block")
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({
            "registry": REG,
            "name": "pkg",
            "version": "1.1.0",
            "artifact": "pkg-1.1.0.tgz",
            "reason": "one bad file",
        }))
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;
    assert!(resp.status().is_success(), "{}", resp.status());

    let after = lab.verdicts.get(&pkg).await.unwrap().unwrap();
    assert_eq!(after.state, before.state, "the version's verdict moved");
    assert!(
        after
            .findings
            .iter()
            .all(|f| f.kind != FindingKind::BlockList),
        "a per-file block became a finding on the version: {:?}",
        after.findings
    );
    assert!(
        lab.queue.open_jobs().await.is_empty(),
        "a per-file block must not queue a rescan of the coordinate"
    );
}

#[actix_web::test]
async fn a_young_version_is_held_by_age_even_after_a_clean_scan() {
    let (app, lab) = lab(SecurityMode::Block, HashMap::from([("1.1.0", Some(60))])).await;
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403);
    assert!(body.contains("MIN_AGE_NOT_MET"), "{body}");
    assert!(
        body.contains("available "),
        "a time-bound hold names when it lifts: {body}"
    );
    lab.worker.run_once().await.unwrap();
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "clean but young: {body}");
    assert!(
        body.contains("MIN_AGE_NOT_MET") && !body.contains("SCAN_PENDING"),
        "{body}"
    );
}

#[actix_web::test]
async fn a_finding_at_the_threshold_denies_in_block_mode() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.vuln("1.1.0", Severity::High);
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    assert!(body.contains("is denied (VULNERABILITY)"), "{body}");
    // Every file of the release shares the verdict.
    let (code, _) = status(&app, &format!("/proxy/{REG}/pkg/1.1.0")).await;
    assert_eq!(code, 403);
    // A finding under the threshold is recorded and does not deny.
    lab.osv.vuln("1.0.0", Severity::Low);
    status(&app, &tarball("1.0.0")).await;
    lab.worker.run_once().await.unwrap();
    let (code, _) = status(&app, &tarball("1.0.0")).await;
    assert_eq!(code, 200);
}

#[actix_web::test]
async fn the_same_finding_serves_in_warn_mode() {
    let (app, lab) = lab(SecurityMode::Warn, old()).await;
    lab.osv.vuln("1.1.0", Severity::Critical);
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let (code, _) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200);
    let stored = lab
        .verdicts
        .get(&PackageId::new(REG, "pkg", "1.1.0"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, VerdictState::Warned);
    assert_eq!(stored.reason_codes, vec![ReasonCode::Vulnerability]);
}

/// RFC 0041 decisions 18 and 36: a finding citing a `MAL-` record is
/// `KNOWN_MALICIOUS`, refused under `mode = "warn"` too, with npm's error
/// shape and the reason in the header.
#[actix_web::test]
async fn a_mal_finding_is_refused_as_known_malicious_even_in_warn_mode() {
    let (app, lab) = lab(SecurityMode::Warn, old()).await;
    lab.osv.unrated_mal("1.1.0");
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let resp = get_as(&app, &tarball("1.1.0"), Some(USER_TOKEN)).await;
    assert_eq!(resp.status(), 403);
    assert_eq!(header(&resp, HEADER_VERDICT), Some("denied"));
    assert_eq!(header(&resp, HEADER_REASON), Some("KNOWN_MALICIOUS"));
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert!(
        body["error"].as_str().unwrap().contains("KNOWN_MALICIOUS"),
        "{body}"
    );
}

/// An unrated advisory is judged `high` by default: refused in `block` mode.
#[actix_web::test]
async fn an_unrated_finding_is_denied_under_the_default_unknown_severity() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.vuln("1.1.0", Severity::Unknown);
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    let stored = lab
        .verdicts
        .get(&PackageId::new(REG, "pkg", "1.1.0"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.findings[0].severity,
        Severity::Unknown,
        "what the scanner said"
    );
    // `judged_as` is never stored: every reader re-judges, the stored-row
    // fallback of the verdict endpoint and the admin listing included.
    let resp = get_as(
        &app,
        &format!("/api/v1/verdicts/{REG}/pkg/1.1.0"),
        Some(ADMIN_TOKEN),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(body["findings"][0]["severity"], "unknown", "{body}");
    assert_eq!(body["findings"][0]["judged_as"], "high", "{body}");
    let resp = get_as(
        &app,
        &format!("/api/v1/admin/verdicts?registry={REG}&state=denied"),
        Some(ADMIN_TOKEN),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(
        body["items"][0]["findings"][0]["judged_as"], "high",
        "{body}"
    );
}

/// The fallback that answers with the stored row (no metadata at hand) shows
/// the judgement too: what the real `batlehub-cli why` found missing.
#[test]
fn a_stored_row_is_re_judged_for_its_reader() {
    let mut policy = SecurityPolicy::defaults_for(REG);
    let stored = batlehub_core::entities::Finding::new(
        "osv",
        FindingKind::Vulnerability,
        ReasonCode::Vulnerability,
        Severity::Unknown,
        "GO-2099-0001",
    );
    let v = batlehub_core::entities::Verdict {
        package: PackageId::new(REG, "pkg", "1.1.0"),
        state: VerdictState::Denied,
        reason_codes: vec![ReasonCode::Vulnerability],
        findings: vec![stored],
        policy_ref: format!("{REG}/default"),
        available_at: None,
        evaluated_at: chrono::Utc::now(),
        last_scanned_at: None,
        scanners_done: vec!["osv".into()],
    };
    let seen = batlehub_core::services::verdict::with_judgement(v.clone(), &policy);
    assert_eq!(seen.findings[0].judged_as, Some(Severity::High));
    assert_eq!(
        seen.state,
        VerdictState::Denied,
        "the state is the stored one"
    );
    policy.unknown_severity = Severity::Unknown;
    let seen = batlehub_core::services::verdict::with_judgement(v, &policy);
    assert_eq!(seen.findings[0].judged_as, None);
}

/// A version older than `mature_age_secs` is served `warned` while nobody
/// has looked at it, and the scan still runs behind the request.
#[actix_web::test]
async fn a_mature_version_is_served_unscanned_and_scanned_behind_the_request() {
    let (app, lab) = lab(
        SecurityMode::Block,
        HashMap::from([("1.1.0", Some(30 * 86_400))]),
    )
    .await;
    let (code, _) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200);
    let stored = lab
        .verdicts
        .get(&PackageId::new(REG, "pkg", "1.1.0"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, VerdictState::Warned);
    assert_eq!(stored.reason_codes, vec![ReasonCode::ScanPending]);
    assert_eq!(lab.queue.open_jobs().await.len(), 1);

    // The scan lands with a finding: served-unscanned ends, the finding denies.
    lab.osv.vuln("1.1.0", Severity::Critical);
    lab.worker.run_once().await.unwrap();
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
}

/// A scanner that cannot answer is a hold, not a clean scan — and once its
/// attempts are spent the verdict says `SCANNER_ERROR` rather than pending
/// forever.
#[actix_web::test]
async fn a_failing_scanner_holds_and_exhausted_attempts_become_scanner_error() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    *lab.osv.fail.lock().unwrap() = true;
    status(&app, &tarball("1.1.0")).await;

    let r = lab.worker.run_once().await.unwrap();
    assert_eq!(
        (r.leased, r.completed),
        (1, 1),
        "an error is an answer the worker records"
    );
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    assert!(body.contains("SCANNER_ERROR"), "{body}");
    // The scanner that errored is not counted as done: the hold is both.
    assert!(body.contains("SCAN_PENDING"), "{body}");

    // OSV recovers, a rescan is queued by the next read? No — phase 4. The
    // next job for this version comes from the queue being asked again.
    *lab.osv.fail.lock().unwrap() = false;
    lab.queue
        .enqueue(
            &PackageId::new(REG, "pkg", "1.1.0"),
            None,
            ScanTrigger::Rescan,
        )
        .await
        .unwrap();
    lab.worker.run_once().await.unwrap();
    let (code, _) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200);
}

/// The undated case: held open-ended by default, with no clock.
use batlehub_core::ports::ScannerStatusRepository as _;

/// A `scanner_status` store that refuses every write while `down`.
struct FlakyStatus {
    down: std::sync::atomic::AtomicBool,
    calls: std::sync::atomic::AtomicUsize,
    rows: Arc<batlehub_adapters::in_memory::InMemoryScannerStatus>,
}

#[async_trait::async_trait]
impl batlehub_core::ports::ScannerStatusRepository for FlakyStatus {
    async fn record(
        &self,
        s: &batlehub_core::ports::ScannerStatus,
    ) -> Result<(), batlehub_core::error::CoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            return Err(batlehub_core::error::CoreError::Database("down".into()));
        }
        self.rows.record(s).await
    }
    async fn list(
        &self,
    ) -> Result<Vec<batlehub_core::ports::ScannerStatus>, batlehub_core::error::CoreError> {
        self.rows.list().await
    }
}

/// RFC 0050 §6.1's throttle: a status write that failed is not remembered
/// as written, so the next outcome of the same scanner retries it at once.
#[actix_web::test]
async fn a_failed_status_write_is_retried_by_the_next_outcome() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let status_repo = Arc::new(FlakyStatus {
        down: std::sync::atomic::AtomicBool::new(true),
        calls: Default::default(),
        rows: batlehub_adapters::in_memory::InMemoryScannerStatus::new(),
    });
    lab.hot.write().await.scanner_status =
        Some(Arc::clone(&status_repo) as Arc<dyn batlehub_core::ports::ScannerStatusRepository>);
    // One status write per scanner per round: `block_list` and `osv`.
    const WRITES_PER_ROUND: usize = 2;
    for version in ["1.0.0", "1.1.0"] {
        let before = status_repo.calls.load(Ordering::SeqCst);
        status(&app, &tarball(version)).await;
        lab.worker.run_once().await.unwrap();
        // Every write of this round has landed (and failed) before the store
        // comes back. The writes are spawned, so poll for them; on this
        // single-threaded runtime a write that has counted has also dropped
        // its throttle mark, in the same poll.
        let mut landed = false;
        for _ in 0..200 {
            if status_repo.calls.load(Ordering::SeqCst) >= before + WRITES_PER_ROUND {
                landed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(landed, "round {version}: its status writes never landed");
        status_repo.down.store(false, Ordering::SeqCst);
    }
    for _ in 0..100 {
        if !status_repo.rows.list().await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rows = status_repo.rows.list().await.unwrap();
    let osv = rows.iter().find(|r| r.scanner == "osv");
    assert!(
        osv.is_some_and(|r| r.last_ok_at.is_some()),
        "the second outcome wrote the row: {rows:?}"
    );
}

#[actix_web::test]
async fn an_undated_version_is_held_open_ended() {
    let (app, lab) = lab(SecurityMode::Block, HashMap::from([("1.1.0", None)])).await;
    lab.worker.run_once().await.unwrap();
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    assert!(body.contains("TIMESTAMP_MISSING"), "{body}");
    assert!(!body.contains("available "), "no clock to wait on: {body}");
}

/// A required scanner that does not cover the kind counts as answered: it
/// used to leave every version `SCAN_PENDING` for good (gate_levels.sh on
/// deb, terraform, the marketplaces…), `mode = "warn"` included.
#[actix_web::test]
async fn a_required_scanner_that_does_not_cover_the_kind_does_not_hold_for_good() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.uncovered.store(true, Ordering::SeqCst);

    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    assert!(body.contains("SCAN_PENDING"), "{body}");
    lab.worker.run_once().await.unwrap();

    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(lab.osv.scans.load(Ordering::SeqCst), 0, "never run");
    let stored = lab
        .verdicts
        .get(&PackageId::new(REG, "pkg", "1.1.0"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.scanners_done, vec!["block_list", "osv"]);
}

#[actix_web::test]
async fn a_registry_without_the_section_is_untouched() {
    let app = proxy_registry_app("npm-plain", "npm").await;
    let resp = call_service(&app, admin_get("/proxy/npm-plain/pkg/1.1.0/tarball")).await;
    assert_eq!(resp.status(), 200);
}

// ── phase 2: the verdict on the wire ─────────────────────────────────────────

use actix_web::test::TestRequest;
use batlehub_web::handlers::security::{
    HEADER_AVAILABLE_AT, HEADER_DETAILS, HEADER_REASON, HEADER_VERDICT,
};

async fn get_as<S: TestService>(
    app: &S,
    uri: &str,
    token: Option<&str>,
) -> actix_web::dev::ServiceResponse {
    let mut req = TestRequest::get().uri(uri);
    if let Some(t) = token {
        req = req.insert_header(("Authorization", bearer(t)));
    }
    call_service(app, req.to_request()).await
}

fn header<'a>(resp: &'a actix_web::dev::ServiceResponse, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

/// A hold answers in the registry's own error shape with the verdict in
/// headers for a caller with `quarantine:read`, and as the registry's own
/// not-found — nothing in the headers — for one without (§4.2).
#[actix_web::test]
async fn a_hold_is_npms_error_shape_with_headers_and_a_404_for_anonymous() {
    let (app, _lab) = lab(SecurityMode::Block, old()).await;

    let resp = get_as(&app, &tarball("1.1.0"), Some(USER_TOKEN)).await;
    assert_eq!(resp.status(), 403);
    assert!(header(&resp, "content-type")
        .unwrap()
        .starts_with("application/json"));
    assert_eq!(header(&resp, HEADER_VERDICT), Some("quarantined"));
    assert_eq!(header(&resp, HEADER_REASON), Some("SCAN_PENDING"));
    assert!(header(&resp, HEADER_DETAILS)
        .unwrap()
        .contains("batlehub-cli why"));
    assert!(
        header(&resp, "retry-after").is_none(),
        "a pending scan names no clock"
    );
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert!(
        body["error"].as_str().unwrap().contains("SCAN_PENDING"),
        "{body}"
    );

    let resp = get_as(&app, &tarball("1.1.0"), None).await;
    let code = resp.status();
    assert!(header(&resp, HEADER_VERDICT).is_none(), "nothing leaks");
    let body = actix_web::test::read_body(resp).await;
    let body = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(code, 404, "anonymous holds neither permission: {body}");
    assert!(body.contains("not found"), "{body}");
}

#[actix_web::test]
async fn a_time_bound_hold_carries_retry_after_and_available_at() {
    let (app, lab) = lab(SecurityMode::Block, HashMap::from([("1.1.0", Some(60))])).await;
    lab.worker.run_once().await.ok();
    let _ = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();

    let resp = get_as(&app, &tarball("1.1.0"), Some(ADMIN_TOKEN)).await;
    assert_eq!(resp.status(), 403);
    assert_eq!(header(&resp, HEADER_REASON), Some("MIN_AGE_NOT_MET"));
    assert!(header(&resp, HEADER_AVAILABLE_AT).is_some());
    let retry: u64 = header(&resp, "retry-after").unwrap().parse().unwrap();
    assert!((3400..=3600).contains(&retry), "{retry}");
}

/// The same finding that denies in `block` serves in `warn` — with the
/// verdict on the response, so a pipeline can log what it pulled under.
#[actix_web::test]
async fn a_warned_artifact_is_served_with_the_verdict_headers() {
    let (app, lab) = lab(SecurityMode::Warn, old()).await;
    lab.osv.vuln("1.1.0", Severity::Critical);
    let _ = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();

    let resp = get_as(&app, &tarball("1.1.0"), Some(USER_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, HEADER_VERDICT), Some("warned"));
    assert_eq!(header(&resp, HEADER_REASON), Some("VULNERABILITY"));
    assert!(header(&resp, "retry-after").is_none());
}

/// A held version leaves the packument by the same mechanism as a block
/// (§4.2 *Listings*), and comes back when the verdict serves.
#[actix_web::test]
async fn a_held_version_is_hidden_from_the_listing_until_it_serves() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let packument = format!("/proxy/{REG}/pkg");

    let before = get_json(&app, &packument).await;
    assert!(before["versions"].get("1.1.0").is_some(), "{before}");

    let _ = status(&app, &tarball("1.1.0")).await;
    let held = get_json(&app, &packument).await;
    assert!(
        held["versions"].get("1.1.0").is_none(),
        "SCAN_PENDING hides the version: {held}"
    );
    assert!(held["versions"].get("1.0.0").is_some());
    assert_ne!(held["dist-tags"]["latest"], "1.1.0", "latest is repaired");

    lab.worker.run_once().await.unwrap();
    let after = get_json(&app, &packument).await;
    assert!(after["versions"].get("1.1.0").is_some(), "{after}");
}

/// A `denied` judged under `block` must not keep hiding its version once the
/// registry is flipped to `warn` (the listing reads stored rows; the artifact
/// path re-judges — and a hidden version never reaches the artifact path
/// from a fresh resolve). Found by `tests/heavy/quarantine.sh` step 5: after
/// the flip, `npm install` answered ETARGET indefinitely.
#[actix_web::test]
async fn a_denied_version_is_listed_again_when_the_registry_flips_to_warn() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.vuln("1.1.0", Severity::Critical);
    let packument = format!("/proxy/{REG}/pkg");

    let _ = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let (code, _) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "denied under block");
    let held = get_json(&app, &packument).await;
    assert!(held["versions"].get("1.1.0").is_none(), "{held}");

    // What a config reload does to the registry's profile.
    {
        let mut hot = lab.hot.write().await;
        hot.security.get_mut(REG).unwrap().mode = SecurityMode::Warn;
    }
    let after = get_json(&app, &packument).await;
    assert!(
        after["versions"].get("1.1.0").is_some(),
        "a stale denied must be listed under warn, or no fresh resolve ever reaches the gate that would serve it: {after}"
    );

    // An always-denied code is not the mode's to lift.
    lab.osv.findings.lock().unwrap().insert(
        "1.0.0".into(),
        vec![Finding::new(
            "flags",
            FindingKind::SocVerdict,
            ReasonCode::SocVerdict,
            Severity::Critical,
            "pushed hard block",
        )],
    );
    let _ = status(&app, &tarball("1.0.0")).await;
    lab.worker.run_once().await.unwrap();
    let after = get_json(&app, &packument).await;
    assert!(
        after["versions"].get("1.0.0").is_none(),
        "SOC_VERDICT denies in both modes and stays hidden: {after}"
    );
}

// ── phase 4: the rescan and the flip (RFC 0018 decision 23) ──────────────────

/// A version served yesterday is refused today after a rescan finding, and
/// the admin alert names who pulled it — exactly the identities in the
/// access log inside the window, none outside — with the same list the
/// `pullers` endpoint answers, as JSON and as CSV.
#[actix_web::test]
async fn a_rescan_finding_flips_a_served_version_and_the_alert_names_the_pullers() {
    use batlehub_core::entities::NotificationEventType;
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let pkg = PackageId::new(REG, "pkg", "1.1.0");
    // A one-second window, so "outside the window" is a second of waiting
    // rather than a clock the test cannot move.
    lab.hot
        .write()
        .await
        .security
        .get_mut(REG)
        .unwrap()
        .pullers_window = Duration::from_secs(1);

    // Scanned clean and served.
    let _ = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    // The admin pulls it, then time passes, then the user pulls it.
    assert_eq!(
        get_as(&app, &tarball("1.1.0"), Some(ADMIN_TOKEN))
            .await
            .status(),
        200
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        get_as(&app, &tarball("1.1.0"), Some(USER_TOKEN))
            .await
            .status(),
        200
    );
    assert!(lab
        .sink
        .of(NotificationEventType::VerdictChanged)
        .is_empty());

    // The database learns something; the rescan is queued as the scheduler
    // would queue it, with the version's date.
    lab.osv.vuln("1.1.0", Severity::Critical);
    assert!(lab
        .queue
        .enqueue(
            &pkg,
            Some(Utc::now() - chrono::Duration::hours(2)),
            ScanTrigger::Rescan
        )
        .await
        .unwrap());
    let report = lab.worker.run_once().await.unwrap();
    assert_eq!((report.leased, report.completed), (1, 1));

    // Refused now — the download gate, in npm's own shape.
    let resp = get_as(&app, &tarball("1.1.0"), Some(USER_TOKEN)).await;
    assert_eq!(resp.status(), 403);
    assert_eq!(header(&resp, HEADER_VERDICT), Some("denied"));

    // One alert, with the user inside the window and not the admin
    // outside it.
    let alerts = lab.sink.of(NotificationEventType::VerdictChanged);
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let alert = &alerts[0];
    assert_eq!(alert.package_name, "pkg");
    assert_eq!(alert.version.as_deref(), Some("1.1.0"));
    assert_eq!(alert.actor, "system:security-worker");
    let m = &alert.metadata;
    assert_eq!(m["from"], "allowed");
    assert_eq!(m["to"], "denied");
    assert_eq!(m["trigger"], "rescan");
    assert_eq!(m["pullers_known"], true);
    assert_eq!(
        m["pullers_window_days"], 0,
        "a one-second window rounds to no whole day"
    );
    assert!(m["reason_codes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c == "VULNERABILITY"));
    assert_eq!(m["findings"][0]["reference"], "GHSA-test");
    let pullers = m["pullers"].as_array().unwrap();
    assert_eq!(
        pullers.len(),
        1,
        "only the pull inside the window: {pullers:?}"
    );
    let who = pullers[0]["identity"].as_str().unwrap().to_owned();
    assert_eq!(pullers[0]["role"], "user");
    assert_eq!(pullers[0]["count"], 1);

    // The endpoint answers the same list from the same query…
    let uri = format!("/api/v1/verdicts/{REG}/pkg/1.1.0/pullers?since=1s");
    let resp = get_as(&app, &uri, Some(ADMIN_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    let listed = body["pullers"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{body}");
    assert_eq!(listed[0]["identity"], who);
    // …a wider window has both…
    let resp = get_as(
        &app,
        &format!("/api/v1/verdicts/{REG}/pkg/1.1.0/pullers?since=1h"),
        Some(ADMIN_TOKEN),
    )
    .await;
    let wide: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(wide["pullers"].as_array().unwrap().len(), 2, "{wide}");
    // …the CSV agrees with the JSON…
    let resp = get_as(&app, &format!("{uri}&format=csv"), Some(ADMIN_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    assert!(header(&resp, "content-type")
        .unwrap()
        .starts_with("text/csv"));
    let csv = String::from_utf8(actix_web::test::read_body(resp).await.to_vec()).unwrap();
    let mut lines = csv.lines();
    assert_eq!(
        lines.next(),
        Some("identity,role,first_pull,last_pull,count")
    );
    let row = lines.next().unwrap();
    assert!(row.starts_with(&format!("{who},user,")), "{csv}");
    assert!(row.ends_with(",1"), "{csv}");
    assert!(lines.next().is_none());
    // …and a non-admin is refused it, and an unparseable window is a 400.
    assert_eq!(get_as(&app, &uri, Some(USER_TOKEN)).await.status(), 403);
    assert_eq!(get_as(&app, &uri, None).await.status(), 403);
    assert_eq!(
        get_as(
            &app,
            &format!("/api/v1/verdicts/{REG}/pkg/1.1.0/pullers?since=yesterday"),
            Some(ADMIN_TOKEN)
        )
        .await
        .status(),
        400
    );

    // Denied stays denied on the next rescan: no second alert.
    lab.queue
        .enqueue(
            &pkg,
            Some(Utc::now() - chrono::Duration::hours(2)),
            ScanTrigger::Rescan,
        )
        .await
        .unwrap();
    lab.worker.run_once().await.unwrap();
    assert_eq!(lab.sink.of(NotificationEventType::VerdictChanged).len(), 1);
}

/// A hold that lifts announces itself to the ones refused during it — the
/// first-contact requester — and to nobody when nobody was.
#[actix_web::test]
async fn a_lifted_hold_is_announced_to_the_identities_that_were_refused() {
    use batlehub_core::entities::NotificationEventType;
    let (app, lab) = lab(SecurityMode::Block, old()).await;

    // The user meets the hold; the worker clears it.
    assert_eq!(
        get_as(&app, &tarball("1.1.0"), Some(USER_TOKEN))
            .await
            .status(),
        403
    );
    lab.worker.run_once().await.unwrap();
    let released = lab.sink.of(NotificationEventType::ArtifactReleased);
    assert_eq!(released.len(), 1, "{released:?}");
    let m = &released[0].metadata;
    assert_eq!(m["from"], "quarantined");
    assert_eq!(m["to"], "allowed");
    let recipients = m["recipients"].as_array().unwrap();
    assert_eq!(recipients.len(), 1, "{recipients:?}");
    assert_eq!(recipients[0]["role"], "user");
    assert!(lab
        .sink
        .of(NotificationEventType::VerdictChanged)
        .is_empty());
}

// ── phase 5: the admin listing, bulk rescan and backfill ─────────────────────

#[actix_web::test]
async fn the_admin_listing_lists_by_state_and_bulk_rescan_queues_each() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.vuln("1.1.0", Severity::Critical);
    let _ = status(&app, &tarball("1.0.0")).await;
    let _ = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();

    let uri = format!("/api/v1/admin/verdicts?registry={REG}");
    let resp = get_as(&app, &uri, Some(ADMIN_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{body}");
    assert_eq!(items[0]["state"], "denied", "denied first: {body}");
    assert_eq!(items[1]["state"], "allowed");
    assert!(items[0]["findings"]
        .as_array()
        .is_some_and(|f| !f.is_empty()));

    let resp = get_as(&app, &format!("{uri}&state=denied"), Some(ADMIN_TOKEN)).await;
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        get_as(&app, &format!("{uri}&state=bogus"), Some(ADMIN_TOKEN))
            .await
            .status(),
        400
    );
    assert_eq!(get_as(&app, &uri, Some(USER_TOKEN)).await.status(), 403);
    assert_eq!(
        get_as(
            &app,
            "/api/v1/admin/verdicts?registry=nowhere",
            Some(ADMIN_TOKEN)
        )
        .await
        .status(),
        404
    );

    // Bulk rescan of the denied state: one job, at Rescan priority.
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/admin/verdicts/rescan")
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({ "registry": REG, "state": "denied" }))
        .to_request();
    let resp = call_service(&app, req).await;
    assert_eq!(resp.status(), 202);
    let out: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(out["considered"], 1);
    assert_eq!(out["queued"], 1);
    assert_eq!(out["trigger"], "rescan");
    let jobs = lab.queue.open_jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].trigger, ScanTrigger::Rescan);
    assert_eq!(jobs[0].package.version, "1.1.0");

    // Backfill: nothing cached in this app's inventory, so nothing queued —
    // and it says so rather than failing.
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/admin/verdicts/backfill")
        .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
        .set_json(serde_json::json!({ "registry": REG }))
        .to_request();
    let resp = call_service(&app, req).await;
    assert_eq!(resp.status(), 202);
    let out: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(out["trigger"], "backfill");
    assert_eq!(out["queued"], 0);
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/admin/verdicts/backfill")
        .insert_header(("Authorization", bearer(USER_TOKEN)))
        .set_json(serde_json::json!({ "registry": REG }))
        .to_request();
    assert_eq!(call_service(&app, req).await.status(), 403);
}

/// RFC 0042 §5.2: the summary counts per state and names recent holds,
/// without their findings; registry-tier `quarantine:read` does not reach it.
#[actix_web::test]
async fn the_summary_counts_by_state_and_names_recent_holds() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.vuln("1.1.0", Severity::Critical);
    let _ = status(&app, &tarball("1.0.0")).await;
    let _ = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();

    let uri = "/api/v1/admin/verdicts/summary";
    assert_eq!(get_as(&app, uri, Some(USER_TOKEN)).await.status(), 403);
    let resp = get_as(&app, uri, Some(ADMIN_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    let reg = &body["registries"][0];
    assert_eq!(reg["registry"], REG, "{body}");
    assert_eq!(reg["counts"]["denied"], 1, "{body}");
    assert_eq!(reg["counts"]["allowed"], 1, "{body}");
    assert_eq!(reg["recent"][0]["version"], "1.1.0", "{body}");
    assert!(reg["recent"][0].get("findings").is_none(), "{body}");
    assert!(!reg["recent"][0]["reason_codes"]
        .as_array()
        .unwrap()
        .is_empty());
}

/// RFC 0042 §4.2: the listing follows `quarantine:read` at the instance tier,
/// withholds findings without `findings:read`, and the bulk operations follow
/// `scans:run` rather than `system:write`.
#[actix_web::test]
async fn a_delegated_reader_lists_without_findings_and_cannot_rescan() {
    use batlehub_core::entities::{Action, GrantMap, Role, SubjectMatcher};
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.vuln("1.1.0", Severity::Critical);
    let _ = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let uri = format!("/api/v1/admin/verdicts?registry={REG}");

    // Registry-tier `quarantine:read`, every user's default, is not enough.
    assert_eq!(get_as(&app, &uri, Some(USER_TOKEN)).await.status(), 403);

    let delegate = |actions: Vec<Action>| {
        Some(Arc::new(
            batlehub_core::services::authz::translate::instance_node(Some(
                &GrantMap::new().grant(SubjectMatcher::Role(Role::User), actions),
            )),
        ))
    };
    lab.hot.write().await.instance = delegate(vec![Action::QuarantineRead]);
    let resp = get_as(&app, &uri, Some(USER_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(body["items"][0]["state"], "denied", "{body}");
    assert_eq!(
        body["items"][0]["findings"],
        serde_json::json!([]),
        "{body}"
    );

    lab.hot.write().await.instance = delegate(vec![Action::QuarantineRead, Action::FindingsRead]);
    let body: serde_json::Value =
        actix_web::test::read_body_json(get_as(&app, &uri, Some(USER_TOKEN)).await).await;
    assert!(body["items"][0]["findings"]
        .as_array()
        .is_some_and(|f| !f.is_empty()));

    lab.hot.write().await.instance = delegate(vec![Action::SystemWrite]);
    let rescan = |token: &'static str| {
        actix_web::test::TestRequest::post()
            .uri("/api/v1/admin/verdicts/rescan")
            .insert_header(("Authorization", bearer(token)))
            .set_json(serde_json::json!({ "registry": REG }))
            .to_request()
    };
    let resp = call_service(&app, rescan(USER_TOKEN)).await;
    assert_eq!(resp.status(), 403, "system:write no longer reaches it");
    let body = String::from_utf8(actix_web::test::read_body(resp).await.to_vec()).unwrap();
    assert!(body.contains("scans:run"), "{body}");

    lab.hot.write().await.instance = delegate(vec![Action::ScansRun]);
    assert_eq!(call_service(&app, rescan(USER_TOKEN)).await.status(), 202);
}

/// `GET /api/v1/verdicts/…`: the verdict for `quarantine:read`, findings
/// for `findings:read`, `404` for nobody else and for a version never seen.
#[actix_web::test]
async fn the_verdict_endpoint_answers_by_permission() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.vuln("1.1.0", Severity::Critical);
    let uri = format!("/api/v1/verdicts/{REG}/pkg/1.1.0");

    let resp = get_as(&app, &uri, Some(ADMIN_TOKEN)).await;
    assert_eq!(resp.status(), 404, "never seen");

    let _ = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();

    let resp = get_as(&app, &uri, Some(ADMIN_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(body["state"], "denied", "{body}");
    assert_eq!(body["findings_withheld"], false);
    assert_eq!(body["findings"][0]["summary"], "GHSA-test");

    let resp = get_as(&app, &uri, Some(USER_TOKEN)).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(body["findings_withheld"], true);
    assert!(body["findings"].as_array().unwrap().is_empty());

    let resp = get_as(&app, &uri, None).await;
    assert_eq!(resp.status(), 404, "anonymous cannot enumerate holds");
}

#[actix_web::test]
async fn a_rescan_needs_gates_exempt_and_queues_one_job() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let _ = status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    assert!(lab.queue.open_jobs().await.is_empty());
    let uri = format!("/api/v1/verdicts/{REG}/pkg/1.1.0/rescan");

    let resp = call_service(
        &app,
        TestRequest::post()
            .uri(&uri)
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 403);

    let resp = call_service(
        &app,
        TestRequest::post()
            .uri(&uri)
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .to_request(),
    )
    .await;
    let code = resp.status();
    let body = actix_web::test::read_body(resp).await;
    let body = String::from_utf8_lossy(&body).into_owned();
    assert_eq!(code, 202, "{body}");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["queued"], true);
    let jobs = lab.queue.open_jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].trigger, ScanTrigger::Rescan);
}

// ── RFC 0002 (recast): a pushed flag on a `[security]` registry ──────────────

/// A `hard_block` pushed for a version this instance already judged denies it
/// at once — no worker in the loop — and the rescan that follows re-derives
/// the same denial from the `flags` scanner; a revoke lifts it on the next
/// rescan. The push goes through `FlagService` directly: the endpoint's
/// signature check is measured in `flags.rs`, and what is measured here is
/// what a flag does to a verdict.
#[actix_web::test]
async fn a_pushed_hard_block_denies_a_judged_version_and_a_revoke_lifts_it() {
    use batlehub_adapters::in_memory::InMemoryAdvisoryRepository;
    use batlehub_core::entities::{FlagEffect, FlagKind, FlagPush};
    use batlehub_core::ports::AdvisoryRepository;
    use batlehub_core::services::{FlagService, FlagSourceLimits, FlagsScanner};

    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let advisories: Arc<dyn AdvisoryRepository> = Arc::new(InMemoryAdvisoryRepository::new());
    {
        let mut hot = lab.worker.hot.write().await;
        hot.internal_scanners.insert(
            REG.to_owned(),
            vec![Arc::new(FlagsScanner {
                repo: Arc::clone(&advisories),
            }) as Arc<dyn ArtifactScanner>],
        );
    }
    let flags = FlagService::new(Arc::clone(&advisories), lab.worker.hot.clone());
    let soc = FlagSourceLimits {
        name: "soc".into(),
        max_effect: FlagEffect::HardBlock,
        registries: vec![],
        max_flags_per_minute: 0,
    };
    let push = |effect: FlagEffect| FlagPush {
        external_id: "CASE-42".into(),
        registry: REG.into(),
        package_name: "pkg".into(),
        version: Some("1.1.0".into()),
        version_range: None,
        kind: FlagKind::Malware,
        effect,
        severity: None,
        summary: "credential stealer".into(),
        url: None,
        expires_at: None,
    };

    // Judged clean and served.
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let (code, _) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200);

    // The SOC's word: denied before any worker runs, and a rescan queued.
    let out = flags
        .push(&soc, vec![push(FlagEffect::HardBlock)], Utc::now())
        .await
        .unwrap();
    assert_eq!(out.accepted, 1, "{out:?}");
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    assert!(body.contains("SOC_VERDICT"), "{body}");
    assert_eq!(lab.queue.open_jobs().await.len(), 1, "one Webhook rescan");
    assert_eq!(lab.queue.open_jobs().await[0].trigger, ScanTrigger::Webhook);

    // The rescan agrees: the `flags` scanner re-emits the finding.
    lab.worker.run_once().await.unwrap();
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    let stored = lab
        .verdicts
        .get(&PackageId::new(REG, "pkg", "1.1.0"))
        .await
        .unwrap()
        .unwrap();
    let from_flags: Vec<_> = stored
        .findings
        .iter()
        .filter(|f| f.scanner == "flags")
        .collect();
    assert_eq!(
        from_flags.len(),
        1,
        "no duplicate across rescans: {stored:?}"
    );
    assert_eq!(from_flags[0].reference.as_deref(), Some("soc:CASE-42"));

    // Revoked: the rescan drops the finding and the version is served again.
    assert!(flags.revoke("soc", "CASE-42", Utc::now()).await.unwrap());
    assert_eq!(lab.queue.open_jobs().await.len(), 1);
    lab.worker.run_once().await.unwrap();
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200, "{body}");

    // A `warn` flag on every version is recorded, and the version stays served.
    let mut warn = push(FlagEffect::Warn);
    warn.external_id = "NOTE-1".into();
    warn.version = None;
    warn.version_range = Some("*".into());
    flags.push(&soc, vec![warn], Utc::now()).await.unwrap();
    lab.worker.run_once().await.unwrap();
    let (code, _) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200);
    let stored = lab
        .verdicts
        .get(&PackageId::new(REG, "pkg", "1.1.0"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        stored
            .findings
            .iter()
            .any(|f| f.reference.as_deref() == Some("soc:NOTE-1")),
        "{stored:?}"
    );
}

// ── RFC 0040 §6.1: the pullability answer agrees, and writes nothing ────────

async fn pullability<S: TestService>(app: &S, version: &str) -> serde_json::Value {
    let resp = call_service(
        app,
        admin_get(&format!(
            "/api/v1/packages/access?registry={REG}&name=pkg&version={version}"
        )),
    )
    .await;
    assert_eq!(resp.status(), 200);
    actix_web::test::read_body_json(resp).await
}

fn verdict_cause(answer: &serde_json::Value) -> serde_json::Value {
    answer["causes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "verdict")
        .cloned()
        .unwrap_or_else(|| panic!("no verdict cause: {answer}"))
}

/// T2b: `why` on a version the gate has never seen says it waits on a scan,
/// and queues nothing and persists nothing — the download is what does that.
#[actix_web::test]
async fn why_on_a_first_sight_version_waits_and_queues_nothing() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let answer = pullability(&app, "1.1.0").await;
    assert_eq!(answer["headline"], "waiting", "{answer}");
    let verdict = verdict_cause(&answer);
    assert_eq!(verdict["state"], "wait");
    assert_eq!(verdict["reason_code"], "SCAN_PENDING");
    assert!(lab.queue.open_jobs().await.is_empty(), "why queued a scan");

    // The download agrees — refused for now — and it is the one that queues.
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    assert!(body.contains("SCAN_PENDING"), "{body}");
    assert_eq!(lab.queue.open_jobs().await.len(), 1);

    // Decision 39 / T3: the refusal is in the caller's own history with its
    // code, and without the free-text reason or the network facts.
    let resp = call_service(&app, admin_get("/api/v1/me/downloads?outcome=denied")).await;
    assert_eq!(resp.status(), 200);
    let rows: serde_json::Value = actix_web::test::read_body_json(resp).await;
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["version"] == "1.1.0")
        .unwrap_or_else(|| panic!("the refusal is not listed: {rows}"));
    assert_eq!(row["reason_code"], "SCAN_PENDING", "{rows}");
    for leak in ["deny_reason", "ip_address", "user_agent"] {
        assert!(row.get(leak).is_none(), "{leak} in {row}");
    }
}

/// A young version, scanned clean: both say the release-age hold, with the
/// same code, and `why` names when it lifts.
#[actix_web::test]
async fn why_and_the_download_name_the_same_age_hold() {
    let (app, lab) = lab(SecurityMode::Block, HashMap::from([("1.1.0", Some(60))])).await;
    let (code, _) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403);
    lab.worker.run_once().await.unwrap();

    let answer = pullability(&app, "1.1.0").await;
    let verdict = verdict_cause(&answer);
    assert_eq!(answer["headline"], "waiting", "{answer}");
    assert_eq!(verdict["reason_code"], "MIN_AGE_NOT_MET", "{answer}");
    assert!(answer["until"].is_string(), "a clock lifts it: {answer}");
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403);
    assert!(body.contains("MIN_AGE_NOT_MET"), "{body}");
}

// ── RFC 0041 decision 44: an advisory database's outage defers ───────────────

/// A scanner that counts its runs and says what the test tells it to.
struct Probe {
    scans: AtomicUsize,
    finding: Mutex<Option<Finding>>,
}

#[async_trait]
impl ArtifactScanner for Probe {
    fn name(&self) -> &str {
        "probe"
    }
    fn supports(&self, _: RegistryKind) -> bool {
        true
    }
    async fn scan(&self, _: &ScanInput) -> Result<Vec<Finding>, ScannerError> {
        self.scans.fetch_add(1, Ordering::SeqCst);
        Ok(self.finding.lock().unwrap().iter().cloned().collect())
    }
}

/// The probe, as an internal scanner of `REG` (behind `block_list`).
async fn add_probe(lab: &Lab) -> Arc<Probe> {
    let probe = Arc::new(Probe {
        scans: AtomicUsize::new(0),
        finding: Mutex::new(None),
    });
    lab.hot
        .write()
        .await
        .internal_scanners
        .get_mut(REG)
        .unwrap()
        .push(Arc::clone(&probe) as Arc<dyn ArtifactScanner>);
    probe
}

#[derive(Default)]
struct ByteProbe {
    seen: Mutex<Option<bytes::Bytes>>,
}

#[async_trait]
impl ArtifactScanner for ByteProbe {
    fn name(&self) -> &str {
        "byte-probe"
    }
    fn supports(&self, _: RegistryKind) -> bool {
        true
    }
    fn needs_artifact(&self) -> bool {
        true
    }
    async fn scan(&self, input: &ScanInput) -> Result<Vec<Finding>, ScannerError> {
        *self.seen.lock().unwrap() = input.artifact.clone();
        Ok(vec![])
    }
}

#[actix_web::test]
async fn the_worker_scans_the_bytes_of_a_local_publish_before_the_upstreams() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let probe = Arc::new(ByteProbe::default());
    lab.hot
        .write()
        .await
        .internal_scanners
        .get_mut(REG)
        .unwrap()
        .push(Arc::clone(&probe) as Arc<dyn ArtifactScanner>);
    lab.worker
        .storage
        .as_ref()
        .unwrap()
        .store(
            &batlehub_core::services::local_registry::artifact_storage_key(REG, "pkg", "1.1.0"),
            bytes::Bytes::from_static(b"locally published bytes"),
            batlehub_core::ports::StorageMeta::default(),
        )
        .await
        .unwrap();
    status(&app, &tarball("1.1.0")).await;

    lab.worker.run_once().await.unwrap();

    assert_eq!(
        probe.seen.lock().unwrap().as_deref(),
        Some(&b"locally published bytes"[..])
    );
}

fn coord(version: &str) -> PackageId {
    PackageId::new(REG, "pkg", version)
}

/// Two days old: past `mature_age_secs`, so only a hold the maturity bypass
/// may not lift keeps it out.
fn mature() -> HashMap<&'static str, Option<i64>> {
    HashMap::from([("1.1.0", Some(172_800))])
}

#[actix_web::test]
async fn an_osv_rate_limit_defers_a_first_seen_job_before_any_other_scanner_runs() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.advisory_db.store(true, Ordering::SeqCst);
    *lab.osv.rate_limited.lock().unwrap() = true;
    let probe = add_probe(&lab).await;
    status(&app, &tarball("1.1.0")).await;

    let r = lab.worker.run_once().await.unwrap();
    assert_eq!((r.leased, r.deferred, r.completed), (1, 1, 0), "{r:?}");
    assert_eq!(
        probe.scans.load(Ordering::SeqCst),
        0,
        "OSV runs first and stops the job"
    );
    let jobs = lab.queue.open_jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].attempts, 0, "the attempt is given back");
    assert!(jobs[0].leased_until.is_some_and(|u| u > Utc::now()));
    assert!(jobs[0].deferred_since.is_some());
    // Not leased again before its not-before.
    assert_eq!(lab.worker.run_once().await.unwrap().leased, 0);
    // And the version stays held by its first-sight hold.
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    assert!(
        body.contains("SCAN_PENDING") && !body.contains("SCANNER_ERROR"),
        "{body}"
    );
}

/// After 24 hours a first-seen job records the database's error, and the
/// maturity bypass does not serve it — whatever key the scanner has.
#[actix_web::test]
async fn after_the_budget_a_first_seen_job_records_an_error_maturity_does_not_lift() {
    for key in ["osv", "osv-mirror"] {
        let (app, lab) = lab_keyed(SecurityMode::Block, mature(), key).await;
        lab.osv.advisory_db.store(true, Ordering::SeqCst);
        *lab.osv.rate_limited.lock().unwrap() = true;
        let (code, _) = status(&app, &tarball("1.1.0")).await;
        assert_eq!(code, 200, "{key}: a mature version is served while pending");

        lab.worker.run_once().await.unwrap();
        let job = lab.queue.open_jobs().await.remove(0);
        lab.queue
            .backdate_deferral(job.id, Utc::now() - chrono::Duration::hours(25))
            .await;
        let r = lab.worker.run_once().await.unwrap();
        assert_eq!((r.completed, r.deferred), (1, 0), "{key}: {r:?}");
        let v = lab.verdicts.get(&coord("1.1.0")).await.unwrap().unwrap();
        assert!(
            v.findings
                .iter()
                .any(|f| f.kind == FindingKind::AdvisoryDbError
                    && f.code == ReasonCode::ScannerError
                    && f.scanner == key),
            "{key}: {v:?}"
        );
        let (code, body) = status(&app, &tarball("1.1.0")).await;
        assert_eq!(code, 403, "{key}: not lifted by maturity: {body}");
        assert!(body.contains("SCANNER_ERROR"), "{body}");
    }
}

/// A rescan out of budget is judged by the other scanners, OSV's stored
/// findings carried, and no `SCANNER_ERROR` added.
#[actix_web::test]
async fn after_the_budget_a_rescan_records_a_new_finding_and_keeps_osvs() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.advisory_db.store(true, Ordering::SeqCst);
    lab.osv.vuln("1.1.0", Severity::Low);
    let probe = add_probe(&lab).await;
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    assert_eq!(status(&app, &tarball("1.1.0")).await.0, 200);

    *lab.osv.rate_limited.lock().unwrap() = true;
    *probe.finding.lock().unwrap() = Some(Finding::new(
        "probe",
        FindingKind::MalwareSignal,
        ReasonCode::MalwareSignal,
        Severity::Critical,
        "yara: a new rule matched",
    ));
    lab.queue
        .enqueue(&coord("1.1.0"), None, ScanTrigger::Rescan)
        .await
        .unwrap();
    lab.worker.run_once().await.unwrap();
    let job = lab.queue.open_jobs().await.remove(0);
    // An outage longer than max_attempts passes leaves the verdict alone.
    for _ in 0..3 {
        lab.queue
            .backdate_deferral(job.id, Utc::now() - chrono::Duration::hours(1))
            .await;
        let r = lab.worker.run_once().await.unwrap();
        assert_eq!(r.deferred, 1, "{r:?}");
    }
    assert_eq!(
        status(&app, &tarball("1.1.0")).await.0,
        200,
        "the stored verdict stands"
    );

    lab.queue
        .backdate_deferral(job.id, Utc::now() - chrono::Duration::hours(25))
        .await;
    lab.worker.run_once().await.unwrap();
    let v = lab.verdicts.get(&coord("1.1.0")).await.unwrap().unwrap();
    assert_eq!(v.state, VerdictState::Denied, "{v:?}");
    assert!(v.reason_codes.contains(&ReasonCode::MalwareSignal));
    assert!(!v.reason_codes.contains(&ReasonCode::ScannerError), "{v:?}");
    assert!(
        v.findings
            .iter()
            .any(|f| f.scanner == "osv" && f.code == ReasonCode::Vulnerability),
        "OSV's stored finding is carried: {v:?}"
    );
}

#[actix_web::test]
async fn a_webhook_on_a_deferred_version_promotes_the_row() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.advisory_db.store(true, Ordering::SeqCst);
    *lab.osv.rate_limited.lock().unwrap() = true;
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    lab.queue
        .enqueue(&coord("1.1.0"), None, ScanTrigger::Rescan)
        .await
        .unwrap();
    let job = lab.queue.open_jobs().await.remove(0);
    assert_eq!(
        job.trigger,
        ScanTrigger::FirstSeen,
        "a rescan does not outrank it"
    );
    // Deferred, then a webhook for a rescan-triggered row: promoted, leasable.
    lab.queue.complete(job.id, None).await.unwrap();
    lab.queue
        .enqueue(&coord("1.1.0"), None, ScanTrigger::Rescan)
        .await
        .unwrap();
    lab.worker.run_once().await.unwrap();
    assert_eq!(lab.worker.run_once().await.unwrap().leased, 0, "deferred");
    assert!(!lab
        .queue
        .enqueue(&coord("1.1.0"), None, ScanTrigger::Webhook)
        .await
        .unwrap());
    let promoted = lab.queue.open_jobs().await.remove(0);
    assert_eq!(promoted.trigger, ScanTrigger::Webhook);
    assert!(promoted.leased_until.is_none());
    let counts = lab.queue.queued().await.unwrap();
    assert_eq!((counts[0].count, counts[0].deferred), (1, 0));
}

#[actix_web::test]
async fn no_job_is_leased_while_the_databases_breaker_is_open() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    lab.osv.advisory_db.store(true, Ordering::SeqCst);
    status(&app, &tarball("1.1.0")).await;
    *lab.osv.open_for.lock().unwrap() = Some(Duration::from_secs(60));
    assert_eq!(lab.worker.run_once().await.unwrap().leased, 0);
    *lab.osv.open_for.lock().unwrap() = None;
    assert_eq!(lab.worker.run_once().await.unwrap().leased, 1);
}

/// Exhaust `id`'s attempts the way crashed workers would.
async fn exhaust(lab: &Lab) {
    for _ in 0..2 {
        lab.queue.lease("crashed", &[], 1, 60, 2).await.unwrap();
        lab.queue.expire_leases().await;
    }
}

/// T16: an exhausted job no longer drops the findings it carried — a denied
/// version stays denied.
#[actix_web::test]
async fn an_exhausted_job_keeps_a_denied_versions_findings() {
    let (app, lab) = lab(SecurityMode::Block, mature()).await;
    lab.osv.vuln("1.1.0", Severity::Critical);
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    assert_eq!(status(&app, &tarball("1.1.0")).await.0, 403);

    lab.queue
        .enqueue(&coord("1.1.0"), None, ScanTrigger::Webhook)
        .await
        .unwrap();
    exhaust(&lab).await;
    let r = lab.worker.run_once().await.unwrap();
    assert_eq!(r.exhausted, 1, "{r:?}");
    let v = lab.verdicts.get(&coord("1.1.0")).await.unwrap().unwrap();
    assert_eq!(v.state, VerdictState::Denied, "{v:?}");
    assert!(v.reason_codes.contains(&ReasonCode::Vulnerability));
}

#[actix_web::test]
async fn an_exhausted_rescan_leaves_the_verdict_alone() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let before = lab.verdicts.get(&coord("1.1.0")).await.unwrap().unwrap();
    lab.queue
        .enqueue(&coord("1.1.0"), None, ScanTrigger::Rescan)
        .await
        .unwrap();
    exhaust(&lab).await;
    assert_eq!(lab.worker.run_once().await.unwrap().exhausted, 1);
    assert!(lab.queue.open_jobs().await.is_empty(), "the row closed");
    // RFC 0044 decision 34: the closed row says it was exhausted, which is
    // the only trace an exhausted rescan leaves.
    let (open, closed) = lab
        .queue
        .jobs_for(&[coord("1.1.0")])
        .await
        .unwrap()
        .remove(0);
    assert!(open.is_none());
    let closed = closed.expect("the closed row");
    assert!(
        closed
            .last_error
            .as_deref()
            .is_some_and(|e| e.starts_with(batlehub_core::entities::EXHAUSTED_PREFIX)),
        "{closed:?}"
    );
    let after = lab.verdicts.get(&coord("1.1.0")).await.unwrap().unwrap();
    assert_eq!(
        after.evaluated_at, before.evaluated_at,
        "record_scan was not called"
    );
}

// ── RFC 0041 decision 33: release N reads what N+1 writes ─────────────────────

/// A verdict holding a code this release does not know is refused —
/// `UNRECOGNISED`, under `mode = "warn"` too — and neither the read nor the
/// worker rewrites the row.
#[actix_web::test]
async fn a_code_this_release_does_not_know_is_refused_and_left_alone() {
    let (app, lab) = lab(SecurityMode::Warn, old()).await;
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let mut v = lab.verdicts.get(&coord("1.1.0")).await.unwrap().unwrap();
    v.findings.push(Finding::new(
        "osv",
        FindingKind::Vulnerability,
        ReasonCode::Unrecognised,
        Severity::Unknown,
        "written by a newer release",
    ));
    v.reason_codes.push(ReasonCode::Unrecognised);
    lab.verdicts.upsert(&v).await.unwrap();

    let resp = get_as(&app, &tarball("1.1.0"), Some(USER_TOKEN)).await;
    assert_eq!(resp.status(), 403);
    assert_eq!(header(&resp, HEADER_VERDICT), Some("denied"));
    assert!(header(&resp, HEADER_REASON)
        .unwrap()
        .contains("UNRECOGNISED"));
    assert_eq!(
        lab.verdicts.get(&coord("1.1.0")).await.unwrap().unwrap(),
        v,
        "the read wrote nothing"
    );

    lab.queue
        .enqueue(&coord("1.1.0"), None, ScanTrigger::Rescan)
        .await
        .unwrap();
    lab.worker.run_once().await.unwrap();
    assert_eq!(
        lab.verdicts.get(&coord("1.1.0")).await.unwrap().unwrap(),
        v,
        "nor did the worker"
    );
    assert!(lab.queue.open_jobs().await.is_empty(), "the job closed");
}

// ── RFC 0050: what the worker tells the console ─────────────────────────────

/// A fresh `scanner_status` store on the lab's hot config.
async fn status_store(lab: &Lab) -> Arc<batlehub_adapters::in_memory::InMemoryScannerStatus> {
    let store = batlehub_adapters::in_memory::InMemoryScannerStatus::new();
    lab.hot.write().await.scanner_status =
        Some(Arc::clone(&store) as Arc<dyn batlehub_core::ports::ScannerStatusRepository>);
    store
}

/// The row the worker's spawned write leaves for `scanner`, once it lands.
async fn status_row(
    store: &batlehub_adapters::in_memory::InMemoryScannerStatus,
    scanner: &str,
) -> Option<batlehub_core::ports::ScannerStatus> {
    for _ in 0..100 {
        let row = store
            .list()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.scanner == scanner);
        if row.is_some() {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

/// An artifact the scanner cannot read is the verdict's business: the
/// scanner answered, so the console must not draw it as failing.
#[actix_web::test]
async fn an_unsupported_artifact_does_not_mark_the_scanner_failing() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let store = status_store(&lab).await;
    lab.osv.unsupported.store(true, Ordering::SeqCst);
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let row = status_row(&store, "osv").await.expect("a row");
    assert!(row.last_error_at.is_none(), "{row:?}");
    assert!(row.last_ok_at.is_some(), "{row:?}");
}

/// An enricher named in a profile writes its state like any scanner: it
/// used to have no row at all, read as never ran for good.
#[actix_web::test]
async fn an_enricher_outcome_is_recorded() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let store = status_store(&lab).await;
    if let Some(p) = lab.hot.write().await.security.get_mut(REG) {
        p.scanners.push("mlab".into());
    }
    lab.mlab.fail.store(true, Ordering::SeqCst);
    status(&app, &tarball("1.1.0")).await;
    lab.worker.run_once().await.unwrap();
    let row = status_row(&store, "mlab").await.expect("a row");
    assert_eq!(row.last_error_class.as_deref(), Some("upstream"), "{row:?}");
}

/// A profile scanner that cannot scan the registry's kind never runs there:
/// counting it drew a never-ran scanner, and `security status` exited 1, for
/// good.
#[actix_web::test]
async fn a_scanner_that_cannot_scan_the_kind_is_not_listed() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    status_store(&lab).await;
    let uri = "/api/v1/admin/security/scanners";
    let names = |body: &serde_json::Value| -> Vec<String> {
        body["scanners"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let read = || async {
        let resp = get_as(&app, uri, Some(ADMIN_TOKEN)).await;
        assert_eq!(resp.status(), 200);
        actix_web::test::read_body_json::<serde_json::Value, _>(resp).await
    };
    assert_eq!(names(&read().await), vec!["osv"]);
    lab.hot.write().await.scanner_kinds = Arc::new(HashMap::from([(
        "osv".to_owned(),
        vec![RegistryKind::Pypi],
    )]));
    assert!(names(&read().await).is_empty());
}

/// Counts how many scans run at the same moment.
struct Overlap {
    running: AtomicUsize,
    peak: AtomicUsize,
}

#[async_trait]
impl ArtifactScanner for Overlap {
    fn name(&self) -> &str {
        "overlap"
    }
    fn supports(&self, _: RegistryKind) -> bool {
        true
    }
    async fn scan(&self, _: &ScanInput) -> Result<Vec<Finding>, ScannerError> {
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.running.fetch_sub(1, Ordering::SeqCst);
        Ok(Vec::new())
    }
}

/// Every job of a batch is leased for `job_timeout` at once, so the batch
/// runs concurrently: run one after another, the last leases expired before
/// their job started and another worker re-leased them.
#[actix_web::test]
async fn a_leased_batch_runs_concurrently() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let overlap = Arc::new(Overlap {
        running: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    lab.hot
        .write()
        .await
        .internal_scanners
        .get_mut(REG)
        .unwrap()
        .push(Arc::clone(&overlap) as Arc<dyn ArtifactScanner>);
    status(&app, &tarball("1.0.0")).await;
    status(&app, &tarball("1.1.0")).await;
    assert_eq!(lab.queue.open_jobs().await.len(), 2);

    let report = lab.worker.run_once().await.unwrap();
    assert_eq!((report.leased, report.completed), (2, 2));
    assert_eq!(
        overlap.peak.load(Ordering::SeqCst),
        2,
        "both jobs ran at once"
    );
}

/// RFC 0051 §4.2: on a `[security]` registry the package allowlist runs ahead
/// of the verdict gate, so a refused version creates no verdict, queues no
/// scan job, and is never fetched by the worker.
#[actix_web::test]
async fn an_allowlist_refusal_queues_no_scan_and_records_no_verdict() {
    use batlehub_core::entities::RegistryKind;
    use batlehub_core::rules::{
        Allowlist, AllowlistEntrySpec, PackageAllowlistRule, PackageAllowlistVersionRule,
    };
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    {
        let mut hot = lab.hot.write().await;
        let sec = hot.security.get(REG).cloned().expect("the lab's profile");
        let service = Arc::new(VerdictService::new(
            Arc::clone(&lab.verdicts) as Arc<dyn VerdictRepository>,
            Arc::clone(&lab.queue) as Arc<dyn ScanQueue>,
        ));
        let list = Arc::new(Allowlist::new(
            RegistryKind::Npm,
            &[AllowlistEntrySpec {
                name: "pkg".to_owned(),
                versions: Some(vec!["^2".to_owned()]),
            }],
            vec![],
        ));
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: Some(Duration::from_secs(300)),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![
                    Box::new(PackageAllowlistRule::new(Arc::clone(&list))),
                    Box::new(PackageAllowlistVersionRule::new(list)),
                    Box::new(VerdictGateRule::new(service, sec, None)),
                ],
            }),
        );
    }

    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
    assert!(
        body.contains("package allowlist: version '1.1.0'"),
        "{body}"
    );
    assert!(!body.contains("SCAN_PENDING"), "not a hold: {body}");
    assert!(
        lab.queue.open_jobs().await.is_empty(),
        "no scan job for a refused version"
    );
    let pkg = PackageId::new(REG, "pkg", "1.1.0");
    assert!(
        lab.verdicts.get(&pkg).await.unwrap().is_none(),
        "no verdict for a refused version"
    );

    // Unlisted name: the same, before anything is resolved.
    let (code, _) = status(&app, &format!("/proxy/{REG}/other/1.0.0/tarball")).await;
    assert_eq!(code, 403);
    assert!(lab.queue.open_jobs().await.is_empty());
}

async fn queue_scans<S: TestService>(
    app: &S,
    token: Option<&str>,
    items: serde_json::Value,
) -> (u16, serde_json::Value) {
    let mut req = TestRequest::post()
        .uri("/api/v1/packages/scans/batch")
        .set_json(serde_json::json!({ "items": items }));
    if let Some(t) = token {
        req = req.insert_header(("Authorization", bearer(t)));
    }
    let resp = call_service(app, req.to_request()).await;
    let code = resp.status().as_u16();
    let body = actix_web::test::read_body(resp).await;
    (code, serde_json::from_slice(&body).unwrap_or_default())
}

fn outcomes(body: &serde_json::Value) -> Vec<&str> {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["outcome"].as_str().unwrap())
        .collect()
}

#[actix_web::test]
async fn queueing_scans_writes_the_first_sight_hold_and_job_once() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let item = serde_json::json!([{ "registry": REG, "name": "pkg", "version": "1.1.0" }]);

    let (code, body) = queue_scans(&app, Some(USER_TOKEN), item.clone()).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(outcomes(&body), ["queued"]);
    let jobs = lab.queue.open_jobs().await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].trigger, ScanTrigger::FirstSeen);
    assert!(jobs[0].published_at.is_some(), "the job carries the date");
    let held = lab.verdicts.get(&coord("1.1.0")).await.unwrap().unwrap();
    assert!(
        held.reason_codes.contains(&ReasonCode::ScanPending),
        "{held:?}"
    );

    let (_, body) = queue_scans(&app, Some(USER_TOKEN), item).await;
    assert_eq!(outcomes(&body), ["already_known"]);
    assert_eq!(lab.queue.open_jobs().await.len(), 1, "nothing re-queued");

    lab.worker.run_once().await.unwrap();
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200, "{body}");
}

#[actix_web::test]
async fn queueing_scans_needs_what_the_download_needs() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    {
        let mut perms = rbac_policy_perms();
        perms
            .roles
            .insert(batlehub_core::entities::Role::Anonymous, Vec::new());
        let grants = fixture_grants(REG, "npm", &RegistryMode::Proxy, &perms);
        lab.hot
            .write()
            .await
            .grants
            .insert(REG.to_owned(), Arc::new(grants));
    }
    let items = serde_json::json!([
        { "registry": REG, "name": "pkg", "version": "1.1.0" },
        { "registry": "no-such-registry", "name": "pkg", "version": "1.1.0" },
    ]);
    let (code, body) = queue_scans(&app, None, items).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(outcomes(&body), ["refused", "refused"]);
    assert!(lab.queue.open_jobs().await.is_empty());
    assert!(lab.verdicts.get(&coord("1.1.0")).await.unwrap().is_none());
}

#[actix_web::test]
async fn queueing_scans_runs_the_rules_ahead_of_the_gate() {
    use batlehub_core::rules::{Allowlist, AllowlistEntrySpec, PackageAllowlistVersionRule};
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    {
        let mut hot = lab.hot.write().await;
        let sec = hot.security.get(REG).cloned().expect("the lab's profile");
        let service = Arc::new(VerdictService::new(
            Arc::clone(&lab.verdicts) as Arc<dyn VerdictRepository>,
            Arc::clone(&lab.queue) as Arc<dyn ScanQueue>,
        ));
        let list = Arc::new(Allowlist::new(
            RegistryKind::Npm,
            &[AllowlistEntrySpec {
                name: "pkg".to_owned(),
                versions: Some(vec!["^2".to_owned()]),
            }],
            vec![],
        ));
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: Some(Duration::from_secs(300)),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![
                    Box::new(PackageAllowlistVersionRule::new(list)),
                    Box::new(VerdictGateRule::new(service, sec, None)),
                ],
            }),
        );
    }
    let items = serde_json::json!([{ "registry": REG, "name": "pkg", "version": "1.1.0" }]);
    let (_, body) = queue_scans(&app, Some(USER_TOKEN), items).await;
    assert_eq!(outcomes(&body), ["refused"], "{body}");
    assert!(lab.queue.open_jobs().await.is_empty());
    assert!(lab.verdicts.get(&coord("1.1.0")).await.unwrap().is_none());
}

#[actix_web::test]
async fn queueing_scans_validates_and_caps_the_batch() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    let items = serde_json::json!([{ "registry": REG, "name": "pkg", "version": "../../etc/x" }]);
    let (_, body) = queue_scans(&app, Some(USER_TOKEN), items).await;
    assert_eq!(outcomes(&body), ["error"]);
    assert!(lab.queue.open_jobs().await.is_empty());

    let many: Vec<_> = (0..51)
        .map(|i| serde_json::json!({ "registry": REG, "name": "pkg", "version": format!("1.0.{i}") }))
        .collect();
    let (code, _) = queue_scans(&app, Some(USER_TOKEN), many.into()).await;
    assert_eq!(code, 400);
}

#[actix_web::test]
async fn queueing_scans_on_a_registry_without_the_section_does_nothing() {
    let app = proxy_registry_app("npm-plain", "npm").await;
    let items = serde_json::json!([{ "registry": "npm-plain", "name": "pkg", "version": "1.1.0" }]);
    let (code, body) = queue_scans(&app, Some(USER_TOKEN), items).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(outcomes(&body), ["not_gated"]);
}

// ── RFC 0058 §14 q44, q55: `[worker] scan_max_bytes` ─────────────────────────

/// A storage that records a size for every key and fails the test if a
/// stream is ever opened.
struct SizedOnly(u64);

#[async_trait]
impl batlehub_core::ports::StorageBackend for SizedOnly {
    async fn store(
        &self,
        _: &str,
        _: bytes::Bytes,
        _: batlehub_core::ports::StorageMeta,
    ) -> Result<(), batlehub_core::error::CoreError> {
        Ok(())
    }
    async fn retrieve(
        &self,
        key: &str,
    ) -> Result<Option<batlehub_core::ports::StoredArtifact>, batlehub_core::error::CoreError> {
        panic!("a stream was opened for {key}, above the scan cap");
    }
    async fn size(&self, _: &str) -> Result<Option<u64>, batlehub_core::error::CoreError> {
        Ok(Some(self.0))
    }
    async fn exists(&self, _: &str) -> Result<bool, batlehub_core::error::CoreError> {
        Ok(true)
    }
    async fn delete(&self, _: &str) -> Result<bool, batlehub_core::error::CoreError> {
        Ok(false)
    }
    async fn delete_by_prefix(&self, _: &str) -> Result<usize, batlehub_core::error::CoreError> {
        Ok(0)
    }
    async fn stat_by_prefix(&self, _: &str) -> Result<(u64, u64), batlehub_core::error::CoreError> {
        Ok((0, 0))
    }
    async fn list_keys(&self, _: &str) -> Result<Vec<String>, batlehub_core::error::CoreError> {
        Ok(vec![])
    }
}

/// Counts the upstream fetches of the client it wraps.
struct CountingFetches(Arc<dyn RegistryClient>, Arc<AtomicUsize>);

#[async_trait]
impl RegistryClient for CountingFetches {
    fn registry_type(&self) -> &str {
        self.0.registry_type()
    }
    async fn resolve_metadata(
        &self,
        pkg: &PackageId,
    ) -> Result<PackageMetadata, batlehub_core::error::CoreError> {
        self.0.resolve_metadata(pkg).await
    }
    async fn fetch_artifact(
        &self,
        pkg: &PackageId,
    ) -> Result<FetchedArtifact, batlehub_core::error::CoreError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.fetch_artifact(pkg).await
    }
}

/// A worker over the lab's stores whose storage records every file as
/// 1 GiB, with a 1 MiB scan cap; and the upstream fetch counter.
async fn too_large_worker(lab: &Lab) -> (ScanWorker, Arc<AtomicUsize>) {
    let fetches = Arc::new(AtomicUsize::new(0));
    {
        let mut hot = lab.hot.write().await;
        let inner = Arc::clone(&hot.registries[REG]);
        hot.registries.insert(
            REG.to_owned(),
            Arc::new(CountingFetches(inner, Arc::clone(&fetches))),
        );
    }
    let queue = Arc::clone(&lab.queue) as Arc<dyn ScanQueue>;
    let worker = ScanWorker {
        config: WorkerConfig {
            worker_id: "too-large".into(),
            max_concurrent: 1,
            registries: vec![],
            job_timeout: Duration::from_secs(5),
            max_attempts: 2,
            idle_poll: Duration::from_millis(10),
        },
        queue: Arc::clone(&queue),
        verdicts: Arc::new(VerdictService::new(
            Arc::clone(&lab.verdicts) as Arc<dyn VerdictRepository>,
            queue,
        )),
        workers: None,
        sboms: None,
        hot: lab.hot.clone(),
        scanners: lab.worker.scanners.clone(),
        enrichers: HashMap::new(),
        storage: Some(Arc::new(SizedOnly(1 << 30))),
        scan_max_bytes: 1 << 20,
        notifier: None,
        events: None,
        status_writes: Default::default(),
    };
    (worker, fetches)
}

#[actix_web::test]
async fn a_file_above_scan_max_bytes_is_skipped_unopened_and_held_fail_closed() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    status(&app, &tarball("1.1.0")).await;
    let (worker, fetches) = too_large_worker(&lab).await;

    worker.run_once().await.unwrap();

    assert_eq!(fetches.load(Ordering::SeqCst), 0, "no upstream fetch");
    assert_eq!(
        lab.osv.scans.load(Ordering::SeqCst),
        0,
        "the byte scanner never ran"
    );
    let stored = lab
        .verdicts
        .get(&PackageId::new(REG, "pkg", "1.1.0"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        stored
            .findings
            .iter()
            .any(|f| f.summary.starts_with("skipped: too large")),
        "{:?}",
        stored.findings
    );
    // `scanner_error = quarantine` (the default): held.
    assert_eq!(stored.state, VerdictState::Quarantined);
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 403, "{body}");
}

#[actix_web::test]
async fn a_file_above_scan_max_bytes_is_served_fail_open() {
    let (app, lab) = lab(SecurityMode::Block, old()).await;
    // What a reload to `scanner_error = "ignore"` does: the worker's profile
    // and the gate that re-judges the stored row both change.
    {
        let mut hot = lab.hot.write().await;
        let mut sec = hot.security[REG].clone();
        sec.scanner_error = batlehub_core::entities::ScannerErrorMode::Ignore;
        let service = Arc::new(VerdictService::new(
            Arc::clone(&lab.verdicts) as Arc<dyn VerdictRepository>,
            Arc::clone(&lab.queue) as Arc<dyn ScanQueue>,
        ));
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: Some(Duration::from_secs(300)),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![Box::new(VerdictGateRule::new(service, sec.clone(), None))],
            }),
        );
        hot.security.insert(REG.to_owned(), sec);
    }
    status(&app, &tarball("1.1.0")).await;
    let (worker, fetches) = too_large_worker(&lab).await;

    worker.run_once().await.unwrap();

    assert_eq!(fetches.load(Ordering::SeqCst), 0);
    let (code, body) = status(&app, &tarball("1.1.0")).await;
    assert_eq!(code, 200, "{body}");
}
