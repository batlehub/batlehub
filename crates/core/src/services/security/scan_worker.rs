//! The worker role (RFC 0018 §5.4): lease a job, run every configured
//! scanner that speaks the registry's kind, judge, record, close.
//!
//! The two roles share nothing but the database. This loop never answers
//! HTTP, and the proxy never blocks a request on it: a dead or saturated
//! worker leaves versions below `mature_age_secs` refused with `SCAN_PENDING`
//! and versions above served `warned` — it degrades, it does not fail.
//!
//! Jobs are leased, not consumed. A lease that expires while a scanner is
//! still running returns the job to the queue; after `max_attempts` the job
//! is closed and the verdict carries `SCANNER_ERROR`.
//!
//! An advisory database (OSV) runs first, and a transient error from it
//! *defers* the job instead (RFC 0041 decision 44): the row waits, its
//! attempt given back, until the database answers or 24 hours have passed.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;

use crate::entities::{
    coordinate_purl, Finding, FindingKind, NotificationEvent, NotificationEventType,
    PackageMetadata, ReasonCode, RegistryKind, ScanJob, ScanTrigger, SecurityPolicy, Severity,
    Verdict, VerdictState,
};
use crate::error::CoreError;
use crate::ports::{
    ArtifactScanner, FindingEnricher, NotificationSink, PackageRepository, SbomRepository,
    ScanQueue, ScannerError, WorkerRegistry,
};
use crate::services::hot_config::HotConfigLock;
use crate::services::verdict::VerdictService;

/// How the worker is tuned (`[worker]`, RFC 0018 §4.1).
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub worker_id: String,
    pub max_concurrent: u32,
    /// Empty means every registry.
    pub registries: Vec<String>,
    pub job_timeout: Duration,
    pub max_attempts: u32,
    /// How long to sleep when the queue is empty.
    pub idle_poll: Duration,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            worker_id: format!("worker-{}", uuid::Uuid::new_v4()),
            max_concurrent: 4,
            registries: Vec::new(),
            job_timeout: Duration::from_secs(600),
            max_attempts: 3,
            idle_poll: Duration::from_secs(2),
        }
    }
}

/// Why a file was not scanned: above `scan_max_bytes`.
struct TooLarge(String);

pub struct ScanWorker {
    pub config: WorkerConfig,
    pub queue: Arc<dyn ScanQueue>,
    pub verdicts: Arc<VerdictService>,
    pub workers: Option<Arc<dyn WorkerRegistry>>,
    pub sboms: Option<Arc<dyn SbomRepository>>,
    /// The hot config: which registries have a `[security]` profile, their
    /// kinds, and their internal scanners.
    pub hot: HotConfigLock,
    /// The scanners built from `[scanners]`, by name.
    pub scanners: HashMap<String, Arc<dyn ArtifactScanner>>,
    /// The enrichment scanners (`mlab`), by name: run after the others over
    /// what they found (RFC 0018 §6.3).
    pub enrichers: HashMap<String, Arc<dyn FindingEnricher>>,
    /// The artifact cache, for the scanners that read bytes (phase 3): a
    /// cached artifact is read from here, an uncached one is fetched from
    /// upstream through the registry's client and *not* cached — the proxy
    /// path owns that, with its integrity checks.
    pub storage: Option<Arc<dyn crate::ports::StorageBackend>>,
    /// `[worker] scan_max_bytes`: the most bytes the worker holds for one
    /// scan. A stored file above it is skipped before any stream is opened
    /// (RFC 0058 §14 q44).
    pub scan_max_bytes: u64,
    /// Where a flip is reported (RFC 0018 decision 23) and a lifted hold
    /// announced. `None` records the transition and tells nobody.
    pub notifier: Option<Arc<dyn NotificationSink>>,
    /// The access log, for who pulled a version before its verdict flipped
    /// and who was refused it while it was held. `None` sends the alert
    /// without a pullers list, and says so on it.
    pub events: Option<Arc<dyn PackageRepository>>,
    /// What this worker last wrote to `scanner_status`, for the throttle.
    pub status_writes: ScannerWrites,
}

/// The longest an idle worker waits between polls of the queue. What a worker
/// in another process adds to a scan's start, at worst; an embedded worker is
/// woken by the enqueue itself.
pub const MAX_IDLE_POLL: Duration = Duration::from_secs(16);

/// How often the heartbeat and the queue-depth gauges are written (from their
/// own ticker, whatever a pass is doing), and the exhausted-jobs sweep runs
/// on an idle worker. The heartbeat is read with a 120 s window
/// (`security_overview::LIVE_WORKER`), so this leaves it four beats of slack.
const HOUSEKEEPING_INTERVAL: Duration = Duration::from_secs(30);

/// The last `(ok, breaker open)` written per scanner by one worker, and when
/// (RFC 0050 §6.1's throttle).
pub type ScannerWrites = Arc<std::sync::Mutex<HashMap<String, ((bool, bool), Instant)>>>;
const STATUS_WRITE_EVERY: Duration = Duration::from_secs(30);

/// The actor the worker's own events carry (RFC 0014 decision 12's form).
pub const WORKER_ACTOR: &str = "system:security-worker";

/// How long a job may wait out an advisory database's outage before it is
/// judged without it (RFC 0041 decision 44).
pub const DEFERRAL_BUDGET: Duration = Duration::from_secs(24 * 3600);

/// The first wait of a deferred job, and the longest.
const DEFER_MIN: Duration = Duration::from_secs(60);
const DEFER_MAX: Duration = Duration::from_secs(3600);

/// When a job deferred at `now` is leased again: 1 minute doubling to 1 hour
/// (the wait so far is the next wait, which doubles it), ±20 % jitter, or
/// the upstream's `Retry-After` when longer — capped at 1 hour either way.
pub fn defer_until(
    now: chrono::DateTime<Utc>,
    deferred_since: Option<chrono::DateTime<Utc>>,
    retry_after: Option<Duration>,
) -> chrono::DateTime<Utc> {
    let waited = deferred_since
        .and_then(|at| (now - at).to_std().ok())
        .unwrap_or_default();
    let base = waited.clamp(DEFER_MIN, DEFER_MAX);
    // ±20 %: a uniform draw from a v4 UUID's random bits, so a burst of
    // deferrals does not come back as one burst.
    let draw = (uuid::Uuid::new_v4().as_u128() % 4001) as f64 / 10_000.0; // 0.0..=0.4
    let jittered = base.mul_f64(0.8 + draw);
    let wait = retry_after
        .map_or(jittered, |r| r.max(jittered))
        .min(DEFER_MAX);
    now + chrono::Duration::from_std(wait).unwrap_or_else(|_| chrono::Duration::hours(1))
}

/// What running a job came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobOutcome {
    /// Recorded (or dropped): the row closes.
    Done,
    /// An advisory database could not answer, transiently: the row waits.
    Defer(Option<Duration>),
}

/// What one pass over the queue did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PassReport {
    pub leased: usize,
    pub completed: usize,
    pub failed: usize,
    pub exhausted: usize,
    pub deferred: usize,
}

impl ScanWorker {
    /// Tell the worker table this process is alive, and publish the queue
    /// depths. Neither is load-bearing for the pass, so neither fails it.
    async fn report_liveness(&self) {
        if let Some(w) = &self.workers {
            if let Err(e) = w
                .heartbeat(&self.config.worker_id, &self.config.registries)
                .await
            {
                tracing::warn!(error = %e, "security worker: heartbeat failed");
            }
        }
        let Ok(counts) = self.queue.queued().await else {
            return;
        };
        for c in counts {
            metrics::gauge!(
                "batlehub_scan_jobs_queued",
                "registry" => c.registry.clone(),
                "trigger" => c.trigger.as_str(),
            )
            .set(c.count as f64);
            metrics::gauge!(
                "batlehub_scan_jobs_deferred",
                "registry" => c.registry,
                "trigger" => c.trigger.as_str(),
            )
            .set(c.deferred as f64);
        }
    }

    /// Run one leased job and close its row, whichever way it went.
    async fn run_and_close(&self, job: &ScanJob) -> PassReport {
        let mut report = PassReport::default();
        let worker = self.config.worker_id.as_str();
        match self.run_job(job).await {
            Ok(JobOutcome::Done) => {
                report.completed += 1;
                if let Err(e) = self.queue.complete(job.id, Some(worker)).await {
                    tracing::warn!(job = %job.id, error = %e, "security worker: could not close job");
                }
            }
            Ok(JobOutcome::Defer(retry_after)) => {
                report.deferred += 1;
                let not_before = defer_until(Utc::now(), job.deferred_since, retry_after);
                tracing::info!(job = %job.id, package = %job.package, %not_before, "security worker: advisory database unavailable; job deferred");
                if let Err(e) = self.queue.defer(job.id, worker, not_before).await {
                    tracing::warn!(job = %job.id, error = %e, "security worker: could not defer job");
                }
            }
            Err(e) => {
                report.failed += 1;
                tracing::warn!(job = %job.id, package = %job.package, error = %e, "security worker: job failed");
                if let Err(e) = self.queue.fail(job.id, worker, &e.to_string()).await {
                    tracing::warn!(job = %job.id, error = %e, "security worker: could not record failure");
                }
            }
        }
        report
    }

    /// Which registries this pass may lease from: all of the configured ones,
    /// except — while an advisory database's circuit breaker is open — those
    /// whose profile names it, so the other scanners are not re-run for a
    /// job that will only defer. `None` when that leaves nothing.
    async fn lease_scope(&self) -> Option<Vec<String>> {
        let blocked: Vec<&String> = self
            .scanners
            .iter()
            .filter(|(_, s)| s.unavailable_for().is_some())
            .map(|(name, _)| name)
            .collect();
        if blocked.is_empty() {
            return Some(self.config.registries.clone());
        }
        let hot = self.hot.read().await;
        let open: Vec<String> = hot
            .security
            .iter()
            .filter(|(reg, _)| {
                self.config.registries.is_empty() || self.config.registries.contains(reg)
            })
            .filter(|(_, policy)| !policy.scanners.iter().any(|s| blocked.contains(&s)))
            .map(|(reg, _)| reg.clone())
            .collect();
        (!open.is_empty()).then_some(open)
    }

    /// Lease and run one batch, then close out any job whose attempts are
    /// spent. Returns what happened so an embedded caller can pace itself.
    pub async fn run_once(&self) -> Result<PassReport, CoreError> {
        self.report_liveness().await;
        self.pass(true).await
    }

    /// One pass. `housekeeping` adds the exhausted-jobs sweep, which does not
    /// need the poll's cadence — and which a pass that ran jobs does anyway,
    /// since a failure is what exhausts one.
    async fn pass(&self, housekeeping: bool) -> Result<PassReport, CoreError> {
        let mut report = PassReport::default();

        let jobs = match self.lease_scope().await {
            Some(registries) => {
                self.queue
                    .lease(
                        &self.config.worker_id,
                        &registries,
                        self.config.max_concurrent,
                        self.config.job_timeout.as_secs(),
                        self.config.max_attempts,
                    )
                    .await?
            }
            None => Vec::new(),
        };
        report.leased = jobs.len();
        metrics::gauge!("batlehub_scan_jobs_leased", "worker" => self.config.worker_id.clone())
            .set(jobs.len() as f64);

        // Concurrently, not one after another: every job of the batch was
        // leased for `job_timeout` at once, so a sequential run let the last
        // leases expire before their job started, and another worker re-leased
        // (and re-scanned, or wrongly exhausted) them.
        for r in futures::future::join_all(jobs.iter().map(|job| self.run_and_close(job))).await {
            report.completed += r.completed;
            report.deferred += r.deferred;
            report.failed += r.failed;
        }

        if !housekeeping && report.leased == 0 {
            return Ok(report);
        }
        // Jobs nobody could finish: the verdict says so, and the row closes.
        for job in self
            .queue
            .exhausted(self.config.max_attempts, self.config.max_concurrent)
            .await?
        {
            report.exhausted += 1;
            self.close_exhausted(&job).await;
        }
        Ok(report)
    }

    /// Run forever, pacing on the queue.
    ///
    /// An idle pass is one statement (the lease), and the wait between idle
    /// passes doubles from `idle_poll` up to [`MAX_IDLE_POLL`]: an empty
    /// queue polled every two seconds was five statements, three of them
    /// writes, around 216 000 a day per replica with no traffic at all. A job
    /// this process enqueues wakes it at once ([`ScanQueue::wait_for_work`]).
    pub async fn run(self: Arc<Self>) {
        // Its own ticker: a pass of four slow scans outlasts the liveness
        // window, and a busy worker must not read as dead. Same task, so it
        // stops with the loop.
        let beat = async {
            let mut tick = tokio::time::interval(HOUSEKEEPING_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                self.report_liveness().await;
            }
        };
        tokio::join!(beat, self.poll());
    }

    /// The queue loop of [`Self::run`].
    async fn poll(&self) {
        let mut idle = self.config.idle_poll;
        let mut last_housekeeping: Option<Instant> = None;
        loop {
            let housekeeping =
                last_housekeeping.is_none_or(|at| at.elapsed() >= HOUSEKEEPING_INTERVAL);
            if housekeeping {
                last_housekeeping = Some(Instant::now());
            }
            match self.pass(housekeeping).await {
                Ok(r) if r.leased == 0 && r.exhausted == 0 => {
                    self.queue.wait_for_work(idle).await;
                    idle = (idle * 2).min(MAX_IDLE_POLL.max(self.config.idle_poll));
                }
                Ok(_) => idle = self.config.idle_poll,
                Err(e) => {
                    tracing::warn!(error = %e, "security worker: pass failed; retrying");
                    tokio::time::sleep(self.config.idle_poll).await;
                }
            }
        }
    }

    /// The registry's profile and kind, and the scanners to run for it.
    async fn plan(
        &self,
        registry: &str,
    ) -> Option<(SecurityPolicy, RegistryKind, Vec<Arc<dyn ArtifactScanner>>)> {
        let hot = self.hot.read().await;
        let policy = hot.security.get(registry)?.clone();
        let kind: RegistryKind = hot.registries.get(registry)?.registry_type().parse().ok()?;
        let mut scanners: Vec<Arc<dyn ArtifactScanner>> = hot
            .internal_scanners
            .get(registry)
            .cloned()
            .unwrap_or_default();
        for name in &policy.scanners {
            if let Some(s) = self.scanners.get(name) {
                scanners.push(Arc::clone(s));
            }
        }
        Some((policy, kind, scanners))
    }

    async fn run_job(&self, job: &ScanJob) -> Result<JobOutcome, CoreError> {
        let Some((policy, kind, scanners)) = self.plan(&job.package.registry).await else {
            // The registry left `[security]` (or the config) since the job
            // was queued: nothing to judge, and nothing to hold.
            tracing::info!(package = %job.package, "security worker: registry has no security profile any more; dropping job");
            return Ok(JobOutcome::Done);
        };
        let package = self.dated_metadata(job).await;
        // A required scanner that does not cover this kind can never answer
        // here: left out of `done`, it held every version SCAN_PENDING for
        // good (an undated one never matures). It counts as answered, with no
        // findings; server startup warns about such a profile.
        //
        // A `huggingface` job is a commit, a tree of files, and no byte is
        // sent to a scanner for it: weights are judged on the request path by
        // `pickle` and `remote_code` (RFC 0058 §6.5, §14 q6). A byte scanner
        // there would answer SCANNER_UNSUPPORTED, which a fail-closed
        // `scanner_error` holds for good, so it counts as not covering.
        let covers = |s: &Arc<dyn ArtifactScanner>| {
            s.supports(kind) && !(kind == RegistryKind::Huggingface && s.needs_artifact())
        };
        let uncovered: Vec<String> = scanners
            .iter()
            .filter(|s| !covers(s))
            .map(|s| s.name().to_owned())
            .filter(|n| policy.required_scanners.contains(n))
            .collect();
        let mut applicable: Vec<Arc<dyn ArtifactScanner>> =
            scanners.into_iter().filter(|s| covers(s)).collect();
        // Advisory databases first: a transient error from one stops the job
        // before anything else has run for nothing (RFC 0041 decision 44).
        applicable.sort_by_key(|s| !s.is_advisory_db());
        let (input, too_large) = self.scan_input(job, kind, &package, &applicable).await;
        let artifact_unavailable = input.artifact.is_none();

        let mut findings: Vec<Finding> = Vec::new();
        let mut done: Vec<String> = Vec::new();
        for scanner in applicable {
            if let Some(retry_after) = self
                .run_scanner(
                    job,
                    &scanner,
                    &input,
                    (artifact_unavailable, too_large.as_deref()),
                    &mut findings,
                    &mut done,
                )
                .await
            {
                return Ok(JobOutcome::Defer(retry_after));
            }
            if let Err(e) = self
                .queue
                .heartbeat(job.id, self.config.job_timeout.as_secs())
                .await
            {
                tracing::debug!(job = %job.id, error = %e, "security worker: heartbeat failed");
            }
        }
        self.enrich(job, &policy, &mut findings, &mut done).await;
        for n in uncovered {
            if !done.contains(&n) {
                done.push(n);
            }
        }
        self.record(job, &package, &policy, findings, done).await?;
        Ok(JobOutcome::Done)
    }

    /// Whether this job has waited out its deferral budget.
    fn deferral_spent(job: &ScanJob) -> bool {
        job.deferred_since
            .is_some_and(|at| (Utc::now() - at).to_std().unwrap_or_default() >= DEFERRAL_BUDGET)
    }

    /// The version's metadata, resolved and dated.
    ///
    /// The whole document, not just the date: on a `[security]` registry
    /// `license_gate`, `require_signed_release` and `trusted_publisher` are
    /// removed from the request chain and run here as `RuleAsScanner`s instead,
    /// and every one of them judges a field of this metadata (`license`,
    /// `is_signed`, `extra["publisher"]`). Handing them a
    /// `PackageMetadata::minimal(_, Null)` made the signature gate a permanent
    /// no-op under its default (`deny_missing_signature = false`) and made
    /// `trusted_publisher` fail closed on every package — in both cases judging
    /// the absence of a field rather than the field.
    ///
    /// A rescan queued without the date — the metadata cache had let it go —
    /// must not re-judge a dated version as `TIMESTAMP_MISSING` either, so the
    /// job's own `published_at` still wins when it has one.
    async fn dated_metadata(&self, job: &ScanJob) -> PackageMetadata {
        let mut package = PackageMetadata::minimal(job.package.clone(), serde_json::Value::Null);
        package.published_at = job.published_at;
        let client = self
            .hot
            .read()
            .await
            .registries
            .get(&job.package.registry)
            .cloned();
        let Some(client) = client else {
            return package;
        };
        match client.resolve_metadata_for_scan(&job.package).await {
            Ok(meta) => {
                let queued_date = package.published_at;
                package = meta;
                // The date the job carried is the one the request saw, so it
                // stays authoritative; upstream's only fills a gap.
                package.published_at = queued_date.or(package.published_at);
            }
            Err(e) => {
                tracing::debug!(package = %job.package, error = %e, "security worker: upstream did not answer for the rescan; judging on the coordinate alone")
            }
        }
        package
    }

    /// The CycloneDX SBOM already recorded for the version, where the instance
    /// keeps one.
    async fn stored_sbom(&self, job: &ScanJob) -> Option<serde_json::Value> {
        let repo = self.sboms.as_ref()?;
        repo.get_sbom_by_coordinates(
            &job.package.registry,
            &job.package.name,
            &job.package.version,
            &crate::entities::SbomFormat::CycloneDx,
        )
        .await
        .ok()
        .flatten()
        .map(|s| s.document)
    }

    /// Everything the scanners will be given.
    ///
    /// Bytes and the listing only when a scanner will read them: a
    /// metadata-only profile is one row read and no egress.
    async fn scan_input(
        &self,
        job: &ScanJob,
        kind: RegistryKind,
        package: &PackageMetadata,
        applicable: &[Arc<dyn ArtifactScanner>],
    ) -> (crate::ports::ScanInput, Option<String>) {
        let mut too_large = None;
        let artifact = match applicable.iter().any(|s| s.needs_artifact()) {
            false => None,
            true => match self.artifact_bytes(&job.package, kind).await {
                Ok(bytes) => bytes,
                Err(TooLarge(why)) => {
                    tracing::info!(package = %job.package, %why, "security worker: skipped: too large");
                    too_large = Some(why);
                    None
                }
            },
        };
        let listing = match applicable.iter().any(|s| s.needs_listing()) {
            false => None,
            true => self.listing_document(&job.package).await,
        };
        let input = crate::ports::ScanInput {
            package: package.clone(),
            kind,
            purl: coordinate_purl(kind, &job.package.name, &job.package.version),
            artifact,
            sbom: self.stored_sbom(job).await,
            listing,
        };
        (input, too_large)
    }

    /// RFC 0050 §6.1: record a scanner's outcome on `scanner_status` — only
    /// when its state changes, or at most every 30 s per scanner per worker
    /// — spawned with a 2 s timeout, so it never delays or fails the job. A
    /// write that fails is forgotten, so the next outcome retries it.
    /// An error **class**, never the text. Also the breaker gauge.
    fn note_scanner(
        &self,
        name: &str,
        advisory_db: bool,
        until: Option<Duration>,
        error_class: Option<&'static str>,
    ) {
        let name = name.to_owned();
        if advisory_db {
            metrics::gauge!("batlehub_osv_breaker_open", "scanner" => name.clone())
                .set(if until.is_some() { 1.0 } else { 0.0 });
        }
        let state = (error_class.is_none(), until.is_some());
        let stamp = Instant::now();
        {
            let mut seen = self
                .status_writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if seen.get(&name).is_some_and(|(was, at)| {
                *was == state && stamp.duration_since(*at) < STATUS_WRITE_EVERY
            }) {
                return;
            }
            seen.insert(name.clone(), (state, stamp));
        }
        let hot = Arc::clone(&self.hot);
        let writes = Arc::clone(&self.status_writes);
        tokio::spawn(async move {
            let key = name.clone();
            let Some(repo) = hot.read().await.scanner_status.clone() else {
                return;
            };
            let now = Utc::now();
            let status = crate::ports::ScannerStatus {
                scanner: name,
                last_ok_at: error_class.is_none().then_some(now),
                last_error_at: error_class.is_some().then_some(now),
                last_error_class: error_class.map(str::to_owned),
                unavailable_until: until
                    .and_then(|d| chrono::Duration::from_std(d).ok())
                    .map(|d| now + d),
            };
            match tokio::time::timeout(Duration::from_secs(2), repo.record(&status)).await {
                Ok(Ok(())) => return,
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "security worker: scanner status write failed")
                }
                Err(_) => tracing::warn!("security worker: scanner status write timed out"),
            }
            // Not written: drop the mark, unless a newer outcome replaced it.
            let mut seen = writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if seen.get(&key).is_some_and(|(_, at)| *at == stamp) {
                seen.remove(&key);
            }
        });
    }

    /// One scanner: what it found, or why it did not answer. `Some` asks to
    /// defer the job (with the upstream's `Retry-After`, if it gave one): an
    /// advisory database failed transiently, inside the deferral budget.
    async fn run_scanner(
        &self,
        job: &ScanJob,
        scanner: &Arc<dyn ArtifactScanner>,
        input: &crate::ports::ScanInput,
        (artifact_unavailable, too_large): (bool, Option<&str>),
        findings: &mut Vec<Finding>,
        done: &mut Vec<String>,
    ) -> Option<Option<Duration>> {
        // Above `scan_max_bytes`: a scanner error, so the registry's
        // `scanner_error` mode decides — fail-closed holds, fail-open serves
        // (RFC 0058 §14 q55).
        if let Some(why) = too_large.filter(|_| scanner.needs_artifact()) {
            findings.push(Finding::new(
                scanner.name(),
                FindingKind::ScannerError,
                ReasonCode::ScannerError,
                Severity::High,
                format!("skipped: too large ({why})"),
            ));
            // Answered: a retry would find the same size, so the verdict is
            // the mode's, not an open-ended pending hold.
            done.push(scanner.name().to_owned());
            return None;
        }
        // A scanner that reads bytes it could not be given did not run:
        // `SCANNER_UNSUPPORTED` names the reason without pretending the scan
        // happened (RFC 0018 §11 q1).
        if scanner.needs_artifact() && artifact_unavailable {
            findings.push(Finding::new(
                scanner.name(),
                FindingKind::ScannerError,
                ReasonCode::ScannerUnsupported,
                Severity::High,
                "the artifact bytes could not be obtained for scanning",
            ));
            return None;
        }
        let started = Instant::now();
        let outcome = tokio::time::timeout(self.config.job_timeout, scanner.scan(input))
            .await
            .unwrap_or(Err(ScannerError::Timeout));
        metrics::histogram!(
            "batlehub_scan_job_duration_seconds",
            "registry" => job.package.registry.clone(),
            "scanner" => scanner.name().to_owned(),
            "outcome" => if outcome.is_ok() { "ok" } else { "error" },
        )
        .record(started.elapsed().as_secs_f64());
        // An artifact the scanner cannot read is the verdict's
        // `SCANNER_UNSUPPORTED`, not a failing scanner: it answered.
        let failed = outcome
            .as_ref()
            .err()
            .filter(|e| !matches!(e, ScannerError::Unsupported(_)));
        self.note_scanner(
            scanner.name(),
            scanner.is_advisory_db(),
            scanner.unavailable_for(),
            failed.map(ScannerError::class),
        );
        let e = match outcome {
            Ok(found) => {
                findings.extend(found);
                done.push(scanner.name().to_owned());
                return None;
            }
            Err(e) => e,
        };
        metrics::counter!(
            "batlehub_scanner_errors_total",
            "scanner" => scanner.name().to_owned(),
            "class" => e.class(),
        )
        .increment(1);
        tracing::warn!(package = %job.package, scanner = scanner.name(), error = %e, "security worker: scanner did not answer");
        let advisory_db = scanner.is_advisory_db();
        if advisory_db && e.is_deferrable() {
            if !Self::deferral_spent(job) {
                let retry_after = match e {
                    ScannerError::RateLimited { retry_after } => retry_after,
                    _ => None,
                };
                return Some(retry_after);
            }
            // Out of budget. A rescan is judged by the other scanners, the
            // database's stored findings carried forward by `record_scan`
            // because it is not `done` — a new refusal is not lost to the
            // outage, and no `SCANNER_ERROR` is added. A first sight gets the
            // error, which the maturity bypass does not lift.
            if matches!(job.trigger, ScanTrigger::Rescan | ScanTrigger::Backfill) {
                return None;
            }
        }
        let code = match e {
            ScannerError::Unsupported(_) => ReasonCode::ScannerUnsupported,
            _ => ReasonCode::ScannerError,
        };
        let kind = if advisory_db {
            FindingKind::AdvisoryDbError
        } else {
            FindingKind::ScannerError
        };
        findings.push(Finding::new(
            scanner.name(),
            kind,
            code,
            Severity::High,
            e.to_string(),
        ));
        None
    }

    /// Enrichment, over everything the scanners said. A registry names an
    /// enricher in `scanners` like any other, and it is "done" only when it
    /// answered.
    async fn enrich(
        &self,
        job: &ScanJob,
        policy: &SecurityPolicy,
        findings: &mut Vec<Finding>,
        done: &mut Vec<String>,
    ) {
        for name in &policy.scanners {
            let Some(enricher) = self.enrichers.get(name) else {
                continue;
            };
            let outcome = match tokio::time::timeout(
                self.config.job_timeout,
                enricher.enrich(findings),
            )
            .await
            {
                Ok(Ok(())) => {
                    done.push(enricher.name().to_owned());
                    None
                }
                Ok(Err(e)) => {
                    tracing::warn!(package = %job.package, scanner = enricher.name(), error = %e, "security worker: enrichment did not answer");
                    Some(e.class())
                }
                Err(_) => {
                    tracing::warn!(package = %job.package, scanner = enricher.name(), "security worker: enrichment timed out");
                    Some(ScannerError::Timeout.class())
                }
            };
            // The console reads an enricher's state like any scanner's.
            self.note_scanner(enricher.name(), false, None, outcome);
        }
    }

    /// Write the verdict, count it, and tell whoever the transition concerns.
    async fn record(
        &self,
        job: &ScanJob,
        package: &PackageMetadata,
        policy: &SecurityPolicy,
        findings: Vec<Finding>,
        done: Vec<String>,
    ) -> Result<(), CoreError> {
        let (from, verdict) = self
            .verdicts
            .record_scan(package, policy, findings, done, Utc::now())
            .await?;
        metrics::counter!(
            "batlehub_verdicts_total",
            "registry" => job.package.registry.clone(),
            "state" => verdict.state.as_str(),
            "trigger" => job.trigger.as_str(),
        )
        .increment(1);
        tracing::info!(
            package = %job.package,
            from = ?from,
            to = %verdict.state,
            codes = ?verdict.reason_codes,
            "security worker: verdict recorded"
        );
        // RFC 0018 decision 23: a version that was being served and is now
        // refused is the one transition an incident is built on — the admin is
        // told, with who pulled it. A version that was held and is now served
        // is told to the ones who were refused.
        let Some(from) = from else {
            return Ok(());
        };
        if from.is_served() && verdict.state == VerdictState::Denied {
            self.alert_flip(job, policy, from, &verdict).await;
        } else if from == VerdictState::Quarantined && verdict.is_served() {
            self.announce_release(job, policy, from, &verdict).await;
        }
        Ok(())
    }

    /// `verdict_changed` (RFC 0018 §4.2 *Rescan*): the coordinate, the
    /// codes, the findings, and the identities that pulled it inside
    /// `pullers_window` — to the operator's subscriptions, never to the
    /// pullers.
    async fn alert_flip(
        &self,
        job: &ScanJob,
        policy: &SecurityPolicy,
        from: VerdictState,
        verdict: &Verdict,
    ) {
        let Some(sink) = &self.notifier else {
            return;
        };
        let window = chrono::Duration::from_std(policy.pullers_window).unwrap_or_default();
        let since = Utc::now() - window;
        let (pullers, pullers_known) = match &self.events {
            Some(repo) => {
                match crate::services::pullers_for(repo.as_ref(), &job.package, since).await {
                    Ok(p) => (p, true),
                    Err(e) => {
                        tracing::warn!(package = %job.package, error = %e, "security worker: could not list pullers for the alert");
                        (Vec::new(), false)
                    }
                }
            }
            None => (Vec::new(), false),
        };
        let mut event = NotificationEvent::new(
            NotificationEventType::VerdictChanged,
            &job.package.registry,
            &job.package.name,
            Some(job.package.version.clone()),
            WORKER_ACTOR,
        );
        event.metadata = serde_json::json!({
            "from": from.as_str(),
            "to": verdict.state.as_str(),
            "reason_codes": verdict.reason_codes,
            "trigger": job.trigger.as_str(),
            "findings": verdict.findings.iter().map(|f| serde_json::json!({
                "scanner": f.scanner,
                "code": f.code,
                "severity": f.severity.as_str(),
                "summary": f.summary,
                "reference": f.reference,
            })).collect::<Vec<_>>(),
            "pullers": pullers,
            "pullers_known": pullers_known,
            "pullers_window_days": policy.pullers_window.as_secs() / 86_400,
            "since": since,
        });
        tracing::warn!(
            package = %job.package,
            from = %from,
            to = %verdict.state,
            pullers = pullers.len(),
            "security worker: served verdict flipped to denied; admin alert sent"
        );
        sink.emit(event);
    }

    /// `artifact_released` (RFC 0018 §4.2): a hold lifted; carries the
    /// identities that were refused the version while it was held, and is
    /// sent only when there is at least one.
    async fn announce_release(
        &self,
        job: &ScanJob,
        policy: &SecurityPolicy,
        from: VerdictState,
        verdict: &Verdict,
    ) {
        let (Some(sink), Some(repo)) = (&self.notifier, &self.events) else {
            return;
        };
        let window = chrono::Duration::from_std(policy.pullers_window).unwrap_or_default();
        let since = Utc::now() - window;
        let refused = match crate::services::refused_for(repo.as_ref(), &job.package, since).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(package = %job.package, error = %e, "security worker: could not list who was refused");
                return;
            }
        };
        if refused.is_empty() {
            return;
        }
        let mut event = NotificationEvent::new(
            NotificationEventType::ArtifactReleased,
            &job.package.registry,
            &job.package.name,
            Some(job.package.version.clone()),
            WORKER_ACTOR,
        );
        event.metadata = serde_json::json!({
            "from": from.as_str(),
            "to": verdict.state.as_str(),
            "reason_codes": verdict.reason_codes,
            "trigger": job.trigger.as_str(),
            "recipients": refused,
            "since": since,
        });
        sink.emit(event);
    }

    /// The bytes of the version's primary artifact — the one file the kind
    /// names for a version (`RegistryKind::warm_artifact`) — from the cache
    /// when it is there, else from upstream. `None` for a kind that names a
    /// set of files (PyPI, Maven, conda, Terraform), which the archive
    /// scanners answer `SCANNER_UNSUPPORTED` for.
    ///
    /// `Err` only for a file above `scan_max_bytes`: decided from the stored
    /// size before any stream is opened when the size is recorded, else by
    /// the bytes read. Any other failure is `Ok(None)`, logged.
    async fn artifact_bytes(
        &self,
        package: &crate::entities::PackageId,
        kind: RegistryKind,
    ) -> Result<Option<bytes::Bytes>, TooLarge> {
        let limit = self.scan_max_bytes;
        match self.read_artifact(package, kind, limit).await {
            Ok(bytes) => Ok(bytes),
            Err(CoreError::PayloadTooLarge(why)) => Err(TooLarge(why)),
            Err(e) => {
                tracing::warn!(package = %package, error = %e, "security worker: could not fetch the artifact for scanning");
                Ok(None)
            }
        }
    }

    async fn read_artifact(
        &self,
        package: &crate::entities::PackageId,
        kind: RegistryKind,
        limit: u64,
    ) -> Result<Option<bytes::Bytes>, CoreError> {
        use futures::StreamExt;
        let coordinate = kind.fetch_coordinate(&package.registry, &package.name, &package.version);
        // A local publish first: in hybrid mode the upstream bytes of the same
        // coordinate are not the ones this registry serves.
        let mut keys = vec![crate::services::local_registry::artifact_storage_key(
            &package.registry,
            &package.name,
            &package.version,
        )];
        keys.extend(
            coordinate
                .as_ref()
                .map(|c| format!("artifact:{}", c.cache_key())),
        );
        let mut stream = None;
        if let Some(storage) = &self.storage {
            for key in &keys {
                // The size first: a file above the cap opens no stream and
                // costs no upstream fetch.
                if let Some(size) = storage.size(key).await?.filter(|s| *s > limit) {
                    return Err(CoreError::PayloadTooLarge(format!(
                        "{size} bytes, above [worker] scan_max_bytes = {limit}"
                    )));
                }
                if let Some(stored) = storage.retrieve(key).await? {
                    stream = Some(stored.stream);
                    break;
                }
            }
        }
        let mut stream = match stream {
            Some(stream) => stream,
            None => {
                let Some(coordinate) = coordinate else {
                    return Ok(None);
                };
                let client = {
                    let hot = self.hot.read().await;
                    hot.registries.get(&package.registry).cloned()
                };
                let Some(client) = client else {
                    return Ok(None);
                };
                client.fetch_artifact(&coordinate).await?.stream
            }
        };
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if buf.len() as u64 + chunk.len() as u64 > limit {
                return Err(CoreError::PayloadTooLarge(format!(
                    "more than [worker] scan_max_bytes = {limit} bytes"
                )));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(Some(bytes::Bytes::from(buf)))
    }

    /// The registry's listing document for the package, or nothing — a
    /// scanner that needs it says so in its own finding.
    async fn listing_document(
        &self,
        package: &crate::entities::PackageId,
    ) -> Option<crate::ports::VersionDocument> {
        let client = {
            let hot = self.hot.read().await;
            hot.registries.get(&package.registry).cloned()
        }?;
        client
            .fetch_version_document(&package.name, crate::ports::DocumentKind::Versions)
            .await
            .ok()
    }

    /// A job whose attempts are spent: every required scanner that never
    /// answered becomes `SCANNER_ERROR`, and the row closes.
    ///
    /// Reached only for errors outside a scanner (a database write): a
    /// scanner's own error is recorded by `run_scanner`. A `Rescan` or a
    /// `Backfill` row closes without touching the verdict, which stands. A
    /// required scanner with an earlier answer is *not* passed as done, so
    /// `record_scan` carries its stored findings — passing it as done dropped
    /// them, and a lone `SCANNER_ERROR` was then served by the maturity
    /// bypass (RFC 0041 §6.8). On a version never scanned there is nothing
    /// to carry, and an empty `done` would hold it as pending whatever
    /// `scanner_error` says, so there every required scanner stays done.
    async fn close_exhausted(&self, job: &ScanJob) {
        metrics::counter!(
            "batlehub_scan_jobs_expired_total",
            "registry" => job.package.registry.clone(),
            "scanner" => "job",
        )
        .increment(1);
        let judge = !matches!(job.trigger, ScanTrigger::Rescan | ScanTrigger::Backfill);
        if let Some((policy, _, _)) = self.plan(&job.package.registry).await.filter(|_| judge) {
            let mut package =
                PackageMetadata::minimal(job.package.clone(), serde_json::Value::Null);
            package.published_at = job.published_at;
            let findings = policy
                .required_scanners
                .iter()
                .map(|s| {
                    Finding::new(
                        s.clone(),
                        FindingKind::ScannerError,
                        ReasonCode::ScannerError,
                        Severity::High,
                        format!(
                            "no attempt out of {} completed within {}s",
                            self.config.max_attempts,
                            self.config.job_timeout.as_secs()
                        ),
                    )
                })
                .collect();
            let answered_before: Vec<String> = match self
                .verdicts
                .verdicts
                .get(&crate::services::verdict::coordinate_key(&job.package))
                .await
            {
                Ok(Some(prev)) => prev.scanners_done,
                Ok(None) => Vec::new(),
                Err(e) => {
                    tracing::warn!(package = %job.package, error = %e, "security worker: could not read the verdict to close an exhausted job; left for the next sweep");
                    return;
                }
            };
            let done: Vec<String> = policy
                .required_scanners
                .iter()
                .filter(|s| !answered_before.contains(s))
                .cloned()
                .collect();
            if let Err(e) = self
                .verdicts
                .record_scan(&package, &policy, findings, done, Utc::now())
                .await
            {
                tracing::warn!(package = %job.package, error = %e, "security worker: could not record SCANNER_ERROR");
            }
        }
        // The prefix is what tells a reader this row failed (RFC 0044
        // decision 34): a `Rescan` or `Backfill` closing here writes no
        // `SCANNER_ERROR`, and would otherwise read as a finished scan.
        let last_error = format!(
            "{}{}",
            crate::entities::EXHAUSTED_PREFIX,
            // A deferral's anchor is a date, not the error.
            job.last_error
                .as_deref()
                .filter(|_| job.deferred_since.is_none())
                .unwrap_or_default()
        );
        if let Err(e) = self.queue.complete_exhausted(job.id, &last_error).await {
            tracing::warn!(job = %job.id, error = %e, "security worker: could not close exhausted job");
        }
    }
}
