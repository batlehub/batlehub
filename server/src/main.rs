mod allocator;
mod builders;
mod db_metrics;
mod explain;
mod git;
mod grants;
mod hot_config;
mod memory_limit;
#[cfg(test)]
mod name_injection_probe;
#[cfg(feature = "profiling")]
mod profiling;
mod server_factory;
mod setup;
mod stores;
mod watcher;

#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use metrics_exporter_prometheus::PrometheusBuilder;

use batlehub_adapters::db::{
    PgConfigChangeRepository, PgPackageRepository, PgStorageAdminRepository,
};
use batlehub_adapters::vulnerability::OsvScanner;
use batlehub_core::ports::{UserTokenRepository, VulnerabilityRepository};
use batlehub_core::services::{
    new_hot_lock, AdminService, LocalRegistryService, ProxyMetrics, ProxyService,
    VulnerabilityScanService,
};
use batlehub_web::services::{BannerService, ConfigReloadParams, ConfigReloadService};
use batlehub_web::{new_access_lock, openapi_spec, RateLimitService};

use crate::explain::explain_config;

// ── CLI ───────────────────────────────────────────────────────────────────────

/// The optional cargo features this binary was compiled with.
///
/// Every one of them is a *backend that either exists in this build or does
/// not*: `[storage] type = "s3"` without `storage-s3` is a startup error, and
/// so is `[cache] type = "redis"` without `cache-redis`. All of them are
/// default features, so a published image carries the lot — but a build from
/// source need not, and "which backends does this binary have?" had no answer
/// short of provoking the error. `--version` answers it.
fn compiled_features() -> String {
    let features: Vec<&str> = [
        ("storage-s3", cfg!(feature = "storage-s3")),
        ("cache-redis", cfg!(feature = "cache-redis")),
        ("sbom", cfg!(feature = "sbom")),
        ("jemalloc", cfg!(feature = "jemalloc")),
        ("profiling", cfg!(feature = "profiling")),
    ]
    .iter()
    .filter_map(|(name, on)| on.then_some(*name))
    .collect();
    if features.is_empty() {
        "none".to_string()
    } else {
        features.join(", ")
    }
}

/// `<version> (features: …)`, which is what `batlehub --version` prints.
///
/// Through a `OnceLock` because clap's `version` wants a `&'static str` and the
/// list is only known at runtime — `cfg!` is a value, not a literal, so there
/// is no `concat!` that could build this at compile time.
fn version_line() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        format!(
            "{} (features: {})",
            env!("CARGO_PKG_VERSION"),
            compiled_features()
        )
    })
}

#[derive(Parser)]
#[command(
    name = "batlehub",
    version = version_line(),
    about = "BatleHub — smart artifact hub for package registries"
)]
struct Cli {
    /// Config file to read. Repeatable: each further `--config` is a layer
    /// merged over the ones before it, so credentials can live in a file with
    /// a different lifecycle from the rest of the configuration (a Kubernetes
    /// Secret beside a ConfigMap, a 0600 file beside a readable one). Every
    /// layer is watched for hot reload; only the first is served to, or
    /// rewritten by, the config editor.
    #[arg(short, long)]
    config: Vec<String>,

    /// What this process does (RFC 0018 §4.1): `proxy`, `worker`, or
    /// `proxy,worker`. Overrides `[server].roles`; absent means the config's
    /// value, which defaults to both.
    #[arg(long, value_delimiter = ',')]
    roles: Option<Vec<String>>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print the OpenAPI spec to stdout and exit (for frontend code generation).
    DumpSpec,
    /// Hash a plain-text token with Argon2id and print the result.
    HashToken {
        /// The plain-text token to hash.
        token: String,
    },
    /// Print the permissions each subject holds on each registry, expanded.
    ///
    /// RFC 0015 §4.2 moves wildcard expansion to config load, so what a `"*"`
    /// covers is a fact about the loaded model rather than something implied at
    /// each decision. This is what makes it visible — an expansion nobody can
    /// print is only half of that property.
    ExplainConfig {
        /// Config file to read. Defaults to the `--config` argument.
        path: Option<String>,
    },
    /// Print the JSON Schema of the config file and exit (RFC 0049): what an
    /// editor validates `config.toml` against through a `#:schema` line.
    DumpConfigSchema {
        /// The schema of one layer of a layered config: nothing is required,
        /// for a credentials file or any other overlay.
        #[arg(long)]
        layer: bool,
    },
}

// ── Startup steps ─────────────────────────────────────────────────────────────

/// The subcommands that print something and exit. `true` when one ran.
fn run_subcommand(cli: &Cli) -> Result<bool> {
    match &cli.command {
        Some(Command::DumpSpec) => {
            let spec = openapi_spec();
            println!("{}", spec.to_pretty_json().expect("serialize openapi spec"));
        }
        Some(Command::HashToken { token }) => {
            println!("{}", batlehub_adapters::auth::hash_static_token(token));
        }
        Some(Command::ExplainConfig { path }) => {
            // An explicit path explains that one file on its own; otherwise the
            // whole layer stack, because what a `"*"` expands to is a property
            // of the merged config and explaining only the primary would print
            // an expansion the server never uses.
            let paths = match path {
                Some(p) => vec![p.clone()],
                None => config_paths(cli),
            };
            explain_config(&paths)?;
        }
        Some(Command::DumpConfigSchema { layer }) => {
            use std::io::Write;
            let text = batlehub_config::json_schema_text(*layer);
            // `| head` closing the pipe is a reader that has what it wanted,
            // not a failure; `println!` would panic on it.
            match std::io::stdout().lock().write_all(text.as_bytes()) {
                Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => return Err(e.into()),
                _ => {}
            }
        }
        None => return Ok(false),
    }
    Ok(true)
}

/// The config files to load, first to last, later layers winning.
///
/// `--config` is repeatable. With none given, `BATLEHUB_CONFIG` is read and
/// split on `:` so a layered setup can be expressed in an environment where
/// only variables are available (a container image's `ENV`, a systemd unit).
/// With neither, the historical single `config.toml`.
///
/// Never empty: the callers rely on a first element being there to be the
/// editor's file.
fn config_paths(cli: &Cli) -> Vec<String> {
    if !cli.config.is_empty() {
        return cli.config.clone();
    }
    match std::env::var("BATLEHUB_CONFIG") {
        // `filter` rather than trusting the split: `BATLEHUB_CONFIG=""` and a
        // trailing `:` both produce empty segments, and an empty path is a
        // confusing "No such file or directory" rather than the default.
        Ok(raw) => {
            let paths: Vec<String> = raw
                .split(':')
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect();
            if paths.is_empty() {
                vec!["config.toml".to_owned()]
            } else {
                paths
            }
        }
        Err(_) => vec!["config.toml".to_owned()],
    }
}

/// `--roles`, parsed. Overrides `[server].roles`.
fn parse_roles(roles: &[String]) -> Result<Vec<batlehub_config::schema::ProcessRole>> {
    let parsed = roles
        .iter()
        .map(|r| r.parse::<batlehub_config::schema::ProcessRole>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(anyhow::Error::msg)
        .context("--roles")?;
    if parsed.is_empty() {
        anyhow::bail!("--roles: a process that is neither proxy nor worker does nothing");
    }
    Ok(parsed)
}

/// `/metrics` is unauthenticated and was, until RFC 0004, unconditional — it
/// publishes cache hit rates, per-registry pull volumes and upstream latencies
/// to anyone who can reach the port. Consulting config here is what makes
/// `[stats] metrics_enabled = false` mean anything, and what makes the
/// handler's existing "metrics not configured" branch reachable in a real
/// server for the first time rather than only in tests.
fn install_metrics_recorder(
    config: &batlehub_config::schema::AppConfig,
) -> Result<Option<metrics_exporter_prometheus::PrometheusHandle>> {
    if !config.stats.metrics_enabled {
        tracing::info!("[stats] metrics_enabled = false — /metrics will report 503");
        return Ok(None);
    }
    Ok(Some(
        PrometheusBuilder::new()
            .install_recorder()
            .context("installing Prometheus metrics recorder")?,
    ))
}

/// One image client for every registry, because an image host is a third party
/// by construction: it is not the configured upstream, so none of a registry's
/// credentials apply to it. It does honour the **global** proxy settings, which
/// are about this network rather than about any one registry.
///
/// A failure here is not fatal, and is visible: `remote_images = "proxy"`
/// charts images instead, which is what `strip` does and is the answer the
/// panel already knows how to render.
fn readme_image_fetcher(
    config: &batlehub_config::schema::AppConfig,
) -> Option<Arc<batlehub_adapters::registry::HttpReadmeImageFetcher>> {
    let opts = batlehub_adapters::registry::http_client::UpstreamHttpOptions {
        proxy_url: config.proxy.as_ref().map(|p| p.url.clone()),
        proxy_username: config.proxy.as_ref().and_then(|p| p.username.clone()),
        proxy_password: config.proxy.as_ref().and_then(|p| p.password.clone()),
        no_proxy: config.proxy.as_ref().and_then(|p| p.no_proxy.clone()),
        ..Default::default()
    };
    match batlehub_adapters::registry::HttpReadmeImageFetcher::new(&opts) {
        Ok(fetcher) => Some(Arc::new(fetcher)),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "readme: could not build the image fetcher; images will be charted"
            );
            None
        }
    }
}

/// RFC 0008 §4.5, the third warning: an air-gapped registry with nothing cached
/// answers `503` to everything, and that is worth one line at boot rather than
/// a support ticket about a mirror that "does not work". Said once, here; the
/// Air gap page recomputes it, so it stays true after the first import rather
/// than freezing what was true at startup.
async fn warn_if_air_gapped_and_empty(
    config: &batlehub_config::schema::AppConfig,
    proxy_svc: &Arc<ProxyService>,
) {
    if !config.air_gap.as_ref().is_some_and(|a| a.enabled) {
        return;
    }
    let empty = batlehub_web::handlers::air_gap::empty_registries(proxy_svc).await;
    if empty.is_empty() {
        return;
    }
    tracing::warn!(
        count = empty.len(),
        registries = %empty.join(", "),
        "air gap: these registries hold no cached artifact, so they will answer 503 to \
         every request until a bundle is imported"
    );
}

/// Hourly cache-statistics rollup, so the dashboard's trend survives a deploy
/// (RFC 0004 §2.3). `history_enabled = false` restores the previous behaviour:
/// counters since this process started, and nothing older.
fn spawn_stats_rollup_if_enabled(
    config: &batlehub_config::schema::AppConfig,
    proxy_metrics: &Arc<ProxyMetrics>,
    stats_history: &Arc<dyn batlehub_core::ports::StatsHistoryRepository>,
    proxy_svc: &Arc<ProxyService>,
    registry_names: &[String],
) {
    if !config.stats.history_enabled {
        tracing::info!("[stats] history_enabled = false — no rollup recorded");
        return;
    }
    let rollup = Arc::new(batlehub_core::services::StatsRollupService::new(
        Arc::clone(proxy_metrics),
        Arc::clone(stats_history),
        config.stats.history_retention_days,
    ));
    watcher::spawn_stats_rollup(rollup, Arc::clone(proxy_svc), registry_names.to_vec());
    tracing::info!(
        retention_days = config.stats.history_retention_days,
        "stats-rollup: hourly cache-statistics history enabled"
    );
}

/// The daily security rollup behind `/security/trends` (RFC 0050 §5.2):
/// at startup, then hourly. Follows `[stats] history_enabled`.
fn spawn_security_rollup_if_enabled(
    config: &batlehub_config::schema::AppConfig,
    stores: &hot_config::SecurityStores,
    hot: &batlehub_core::services::hot_config::HotConfigLock,
) {
    if !config.stats.history_enabled {
        return;
    }
    let (Some(repo), Some(leader)) = (stores.security_daily.clone(), stores.queue.clone()) else {
        return;
    };
    watcher::spawn_security_rollup(Arc::new(batlehub_core::services::SecurityRollupService {
        repo,
        leader,
        hot: Arc::clone(hot),
        retention_days: config.stats.security_history_retention_days,
    }));
}

/// Periodic SBOM re-check against the OSV vulnerability database.
fn spawn_vuln_scan_if_enabled(
    config: &batlehub_config::schema::AppConfig,
    sbom_svc: &Arc<batlehub_core::services::SbomService>,
    vuln_repo: &Arc<dyn VulnerabilityRepository>,
    advisory_repo: &Arc<dyn batlehub_core::ports::AdvisoryRepository>,
    leader: &Arc<dyn watcher::LeaderLock>,
) -> Result<()> {
    let Some(vuln_cfg) = config.vulnerability_scan.as_ref().filter(|v| v.enabled) else {
        return Ok(());
    };
    let osv_client = reqwest::Client::builder()
        .user_agent("batlehub/0.1")
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("building OSV HTTP client")?;
    let scanner = Arc::new(OsvScanner::new(osv_client, vuln_cfg.osv_api_url.clone()));
    let scan_svc = Arc::new(
        VulnerabilityScanService::new(
            Arc::clone(&sbom_svc.repo),
            scanner,
            Arc::clone(vuln_repo),
            vuln_cfg.batch_size as u64,
        )
        .with_advisories(Arc::clone(advisory_repo)),
    );
    watcher::spawn_periodic_vuln_scan(vuln_cfg.interval_secs, scan_svc, Arc::clone(leader));
    tracing::info!(
        interval_secs = vuln_cfg.interval_secs,
        "vuln-scan: periodic SBOM re-check enabled"
    );
    Ok(())
}

/// Periodic collection of storage blobs nothing references. Off unless asked
/// for: it deletes on a timer with nobody watching, and the on-demand endpoint
/// covers the deployment that would rather look first.
fn spawn_coherence_sweep_if_enabled(
    config: &batlehub_config::schema::AppConfig,
    eviction_map: &batlehub_web::handlers::back_office::ops::eviction::EvictionServiceMap,
) {
    let Some(coh_cfg) = config.cache_coherence.as_ref().filter(|c| c.enabled) else {
        return;
    };
    watcher::spawn_periodic_coherence_sweep(coh_cfg.interval_secs, eviction_map.clone());
    tracing::info!(
        interval_secs = coh_cfg.interval_secs,
        registries = eviction_map.len(),
        "coherence: periodic orphan sweep enabled"
    );
}

/// What the scan worker is wired from. A struct rather than a dozen
/// parameters: every field is a store `main` has already built, and naming
/// them at the call site is what makes the wiring readable.
struct StartWorkerParams<'a> {
    replica: &'a str,
    config: &'a batlehub_config::schema::AppConfig,
    security_stores: &'a hot_config::SecurityStores,
    sbom_svc: &'a Arc<batlehub_core::services::SbomService>,
    hot: &'a batlehub_core::services::hot_config::HotConfigLock,
    storage: &'a Arc<dyn batlehub_core::ports::StorageBackend>,
    cache: &'a Arc<dyn batlehub_core::ports::CacheStore>,
    notification_svc: &'a Option<Arc<batlehub_web::services::NotificationService>>,
    repo: &'a Arc<PgPackageRepository>,
}

/// RFC 0018 §5.4 — the worker role: lease scan jobs, run the scanners, record
/// verdicts. Embedded by default; `--roles worker` runs it alone.
fn start_scan_worker(p: &StartWorkerParams<'_>) -> Result<()> {
    let setup::BuiltScanners {
        scanners,
        enrichers,
    } = setup::build_scanners(p.config).context("building scanners")?;
    let worker = Arc::new(batlehub_core::services::ScanWorker {
        config: batlehub_core::services::WorkerConfig {
            worker_id: format!("{}-{}", p.replica, std::process::id()),
            max_concurrent: p.config.worker.max_concurrent,
            registries: p.config.worker.registries.clone(),
            job_timeout: std::time::Duration::from_secs(p.config.worker.job_timeout_secs),
            max_attempts: p.config.worker.max_attempts,
            idle_poll: std::time::Duration::from_secs(2),
        },
        queue: Arc::clone(p.security_stores.queue.as_ref().expect("built above")),
        verdicts: p.security_stores.service().expect("built above"),
        workers: p.security_stores.workers.clone(),
        sboms: Some(Arc::clone(&p.sbom_svc.repo)),
        hot: Arc::clone(p.hot),
        scanners,
        enrichers,
        storage: Some(Arc::clone(p.storage)),
        scan_max_bytes: p.config.effective_scan_max_bytes(),
        // RFC 0018 phase 4: the flip alert and the release announcement
        // go through the same channels a publish does, with the pullers
        // read from the same access log the audit page reads.
        notifier: p.notification_svc.as_ref().map(|n| {
            Arc::new(batlehub_web::services::NotificationSinkAdapter(Arc::clone(
                n,
            ))) as Arc<dyn batlehub_core::ports::NotificationSink>
        }),
        events: Some(Arc::clone(p.repo) as Arc<dyn batlehub_core::ports::PackageRepository>),
        status_writes: Default::default(),
    });
    tokio::spawn(Arc::clone(&worker).run());
    // RFC 0018 phase 4: the rescan timer, one per estate — every worker
    // process ticks, the one holding the advisory lock queues.
    if p.config.registries.iter().any(|r| {
        r.security
            .as_ref()
            .and_then(|s| s.rescan.as_ref())
            .is_some_and(|x| x.interval_secs > 0)
    }) {
        let scheduler = Arc::new(batlehub_core::services::RescanScheduler {
            verdicts: Arc::clone(p.security_stores.verdicts.as_ref().expect("built above")),
            queue: Arc::clone(p.security_stores.queue.as_ref().expect("built above")),
            hot: Arc::clone(p.hot),
            cache: Some(Arc::clone(p.cache)),
            batch: 500,
        });
        watcher::spawn_rescan_scheduler(scheduler);
        tracing::info!("security: rescan scheduler started");
    }
    tracing::info!(
        max_concurrent = p.config.worker.max_concurrent,
        registries = ?p.config.worker.registries,
        "security worker: started"
    );
    Ok(())
}

/// A proxy-only process with a quarantine and nobody scanning: the §4.3
/// warning, from the heartbeat table rather than a guess.
async fn warn_if_no_worker(security_stores: &hot_config::SecurityStores, quarantined: &[String]) {
    let live = match &security_stores.workers {
        Some(w) => w.live_count(120).await.unwrap_or(0),
        None => 0,
    };
    metrics::gauge!("batlehub_workers_live").set(live as f64);
    if live == 0 {
        tracing::warn!(
            registries = ?quarantined,
            "security: no worker has sent a heartbeat in the last two minutes; versions of \
             these registries below mature_age_secs will stay refused with SCAN_PENDING \
             until one runs (start a process with --roles worker)"
        );
    }
}

/// What the upstream audit is wired from.
struct UpstreamAuditParams<'a> {
    config: &'a batlehub_config::schema::AppConfig,
    is_worker: bool,
    security_stores: &'a hot_config::SecurityStores,
    hot: &'a batlehub_core::services::hot_config::HotConfigLock,
    cache: &'a Arc<dyn batlehub_core::ports::CacheStore>,
    repo: &'a Arc<PgPackageRepository>,
    admin_svc: &'a Arc<AdminService>,
    notification_svc: &'a Option<Arc<batlehub_web::services::NotificationService>>,
    leader: &'a Arc<dyn watcher::LeaderLock>,
}

/// RFC 0014: the upstream audit, on the worker role (§13). A proxy-only
/// process with it enabled is told, once, that it is not the one sweeping. The
/// handle is returned for the admin surface (§4.6): `recheck` drives the same
/// probe on demand.
fn build_upstream_audit(
    p: &UpstreamAuditParams<'_>,
) -> Option<Arc<batlehub_core::services::UpstreamAuditService>> {
    if !p.config.upstream_audit.enabled {
        return None;
    }
    if !p.is_worker {
        tracing::warn!(
            "upstream audit: enabled, but this process has no worker role; the sweep runs \
             on a worker, and unless another process has that role nothing is audited"
        );
        return None;
    }
    // Built by `SecurityStores` whenever the audit is enabled, so this is the
    // impossible branch rather than a second "not audited" case.
    let status = p.security_stores.upstream_status.clone()?;
    let audit = &p.config.upstream_audit;
    let svc = batlehub_core::services::UpstreamAuditService::new(
        Arc::new(batlehub_adapters::db::PgArtifactMetaRepository::new(
            p.repo.pool(),
        )) as Arc<dyn batlehub_core::ports::ArtifactInventory>,
        status,
        Arc::clone(p.hot),
        Some(Arc::clone(p.cache)),
        p.security_stores.queue.clone(),
        batlehub_core::services::UpstreamAuditPolicy {
            confirm_after: audit.confirm_after,
            confirm_min_age: std::time::Duration::from_secs(audit.confirm_min_age_secs),
            outage_ratio: audit.outage_ratio,
            retain_disappeared: audit.retain_disappeared,
            skip_recently_seen: audit.skip_recently_seen,
            metadata_pin_ttl: std::time::Duration::from_secs(2 * audit.interval_secs),
            on_confirmed: audit.on_confirmed.parse().unwrap_or_default(),
        },
        p.config.worker.max_concurrent as usize,
        p.config.upstream_audit_registries(),
    );
    // RFC 0014 §4.5: a transition is reported through the same channels a
    // publish is. No notification service (disabled in config) means the sweep
    // records and holds, and tells nobody.
    let svc = match p.notification_svc {
        Some(n) => svc.with_notifier(Arc::new(batlehub_web::services::NotificationSinkAdapter(
            Arc::clone(n),
        ))),
        None => svc,
    };
    // RFC 0014 §4.3, §6.5: under `"block"` the sweep writes through the same
    // service an admin's block goes through, so the block is in shape and in
    // the audit trail exactly theirs. Whether a registry blocks is decided per
    // registry (§13 O6), so the pen is always handed over.
    let svc = svc.with_admin(Arc::clone(p.admin_svc));
    log_blocking_registries(p.config, &svc);
    let svc = Arc::new(svc);
    watcher::spawn_upstream_audit(audit.interval_secs, Arc::clone(&svc), Arc::clone(p.leader));
    tracing::info!(
        interval_secs = audit.interval_secs,
        confirm_after = audit.confirm_after,
        confirm_min_age_secs = audit.confirm_min_age_secs,
        on_confirmed = %audit.on_confirmed,
        registries = ?p.config.upstream_audit_registries(),
        "upstream audit: enabled"
    );
    Some(svc)
}

/// §4.4: the setting that can break a build is said once, at startup, where an
/// operator reading the log will see it.
fn log_blocking_registries(
    config: &batlehub_config::schema::AppConfig,
    svc: &batlehub_core::services::UpstreamAuditService,
) {
    let blocking_registries: Vec<&str> = config
        .registries
        .iter()
        .filter(|r| r.on_confirmed.as_deref() == Some("block"))
        .map(|r| r.name.as_str())
        .collect();
    if !svc.blocks() && blocking_registries.is_empty() {
        return;
    }
    tracing::info!(
        blocked_by = batlehub_core::services::upstream_audit::SYSTEM_ACTOR,
        estate = %config.upstream_audit.on_confirmed,
        registries_blocking = ?blocking_registries,
        "upstream audit: on_confirmed = \"block\" — a confirmed disappearance is \
         refused on the wire through the admin block list; a reappearance lifts only \
         this audit's own blocks"
    );
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Everything [`start_background_tasks`] hands to the jobs it starts.
struct BackgroundTasks<'a> {
    config: &'a batlehub_config::schema::AppConfig,
    replica: &'a str,
    cluster_state: Option<Arc<dyn batlehub_core::ports::ClusterStatePort>>,
    org_svc: &'a Arc<batlehub_core::services::organisation::OrgService>,
    admin_svc: &'a Arc<AdminService>,
    reload_svc: &'a Arc<ConfigReloadService>,
    hot_reload_enabled: bool,
    config_paths: &'a [String],
    warming_map: &'a batlehub_web::handlers::back_office::ops::warming::WarmingServiceMap,
    release_imports: &'a batlehub_web::handlers::back_office::ops::release_import::ReleaseImportMap,
    import_history: &'a Arc<dyn batlehub_core::ports::ImportHistory>,
    periodic_leader: &'a Arc<dyn watcher::LeaderLock>,
    audit_leader: &'a Arc<dyn watcher::LeaderLock>,
    proxy_metrics: &'a Arc<ProxyMetrics>,
    stats_history: &'a Arc<dyn batlehub_core::ports::StatsHistoryRepository>,
    proxy_svc: &'a Arc<ProxyService>,
    registry_names: &'a [String],
    security_stores: &'a hot_config::SecurityStores,
    hot: &'a batlehub_core::services::hot_config::HotConfigLock,
    sbom_svc: &'a Arc<batlehub_core::services::SbomService>,
    vuln_repo: &'a Arc<dyn VulnerabilityRepository>,
    advisory_repo: &'a Arc<dyn batlehub_core::ports::AdvisoryRepository>,
    repo: &'a Arc<PgPackageRepository>,
    is_worker: bool,
    storage: &'a Arc<dyn batlehub_core::ports::StorageBackend>,
    cache: &'a Arc<dyn batlehub_core::ports::CacheStore>,
    notification_svc: &'a Option<Arc<batlehub_web::services::NotificationService>>,
}

/// What the background start produces that the HTTP server still serves.
struct BackgroundHandles {
    audit_trail: Arc<batlehub_core::services::audit_trail::AuditTrailService>,
    upstream_audit: Option<Arc<batlehub_core::services::UpstreamAuditService>>,
}

/// Start the jobs that run beside the HTTP server: cluster sync, the config
/// watcher, warming, release imports, the rollups, the vulnerability re-scan,
/// the audit-trail jobs, the scan worker and the upstream audit.
async fn start_background_tasks(p: BackgroundTasks<'_>) -> Result<BackgroundHandles> {
    let BackgroundTasks {
        config,
        replica,
        cluster_state,
        org_svc,
        admin_svc,
        reload_svc,
        hot_reload_enabled,
        config_paths,
        warming_map,
        release_imports,
        import_history,
        periodic_leader,
        audit_leader,
        proxy_metrics,
        stats_history,
        proxy_svc,
        registry_names,
        security_stores,
        hot,
        sbom_svc,
        vuln_repo,
        advisory_repo,
        repo,
        is_worker,
        storage,
        cache,
        notification_svc,
    } = p;

    // Report the config in force, so the console can say when the replicas
    // disagree (`config.replica-drift`). The pod name under Kubernetes.
    if let Some(cluster) = cluster_state {
        reload_svc.share_with(cluster, replica.to_owned());
        watcher::spawn_cluster_sync(
            Arc::clone(admin_svc),
            Arc::clone(reload_svc),
            Arc::clone(org_svc),
        );
    }

    if hot_reload_enabled {
        watcher::spawn_config_watcher(config_paths.to_vec(), Arc::clone(reload_svc));
        tracing::info!("hot reload: enabled (watching {})", config_paths.join(", "));
    } else {
        tracing::info!("hot reload: disabled (BATLEHUB_DISABLE_HOT_RELOAD=1)");
    }

    tracing::info!(
        addr = %format!("{}:{}", config.server.host, config.server.port),
        "listening"
    );
    watcher::spawn_startup_warming(config, warming_map);
    watcher::spawn_release_imports(
        config,
        release_imports,
        Some(Arc::clone(import_history)),
        periodic_leader,
    );

    // Hourly cache-statistics rollup, so the dashboard's trend survives a
    // deploy (RFC 0004 §2.3). `history_enabled = false` restores the previous
    // behaviour: counters since this process started, and nothing older.
    spawn_stats_rollup_if_enabled(
        config,
        proxy_metrics,
        stats_history,
        proxy_svc,
        registry_names,
    );

    // RFC 0050 §5.2: the daily security rollup, on the proxy and worker
    // roles alike; the leader lock picks one process per estate.
    spawn_security_rollup_if_enabled(config, security_stores, hot);

    // Periodic SBOM re-check against the OSV vulnerability database.
    spawn_vuln_scan_if_enabled(config, sbom_svc, vuln_repo, advisory_repo, periodic_leader)?;

    // RFC 0018 §5.4 — the worker role: lease scan jobs, run the scanners,
    // record verdicts. Embedded by default; `--roles worker` runs it alone.
    let quarantined: Vec<String> = config
        .registries
        .iter()
        .filter(|r| r.security.is_some())
        .map(|r| r.name.clone())
        .collect();
    // RFC 0036: the audit trail. Served by every proxy (purge, erase, export,
    // verify); its sealer and lifecycle run on the worker role.
    let audit_trail = Arc::new(setup::build_audit_trail(config, repo)?);
    if is_worker {
        watcher::spawn_audit_trail_jobs(
            Arc::clone(&audit_trail),
            config
                .audit
                .as_ref()
                .filter(|a| a.sealing())
                .map(|a| std::time::Duration::from_secs(a.seal_interval_secs)),
        );
    }
    if is_worker {
        start_scan_worker(&StartWorkerParams {
            replica,
            config,
            security_stores,
            sbom_svc,
            hot,
            storage,
            cache,
            notification_svc,
            repo,
        })?;
    } else if !quarantined.is_empty() {
        warn_if_no_worker(security_stores, &quarantined).await;
    }
    // RFC 0014: the upstream audit, on the worker role (§13). A proxy-only
    // process with it enabled is told, once, that it is not the one sweeping.
    // The handle is kept for the admin surface (§4.6): `recheck` drives the
    // same probe on demand.
    //
    // Built *above* the worker-only early return, because the sweep is a worker
    // job: below it, a `--roles worker` process never reached this call and a
    // `--roles proxy` process declines to sweep, so the documented split
    // deployment swept nowhere and no `upstream_status` row was ever written.
    let upstream_audit = build_upstream_audit(&UpstreamAuditParams {
        config,
        is_worker,
        security_stores,
        hot,
        cache,
        repo,
        admin_svc,
        notification_svc,
        leader: audit_leader,
    });

    Ok(BackgroundHandles {
        audit_trail,
        upstream_audit,
    })
}

/// The process's transfer budget, sized from the memory limit; the limit is
/// also the `batlehub_memory_limit_bytes` gauge (RFC 0058 §10.1).
fn transfer_budget(
    config: &batlehub_config::schema::AppConfig,
    cgroup_limit: Option<u64>,
) -> Arc<batlehub_core::services::transfer_budget::TransferBudget> {
    let limit = config.memory_limit(cgroup_limit);
    if let Some(limit) = limit {
        metrics::gauge!("batlehub_memory_limit_bytes").set(limit as f64);
    }
    let permits = config.transfer_permits(cgroup_limit);
    tracing::info!(memory_limit = ?limit, permits, "transfer budget");
    batlehub_core::services::transfer_budget::TransferBudget::new(permits)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if run_subcommand(&cli)? {
        return Ok(());
    }

    let config_paths = config_paths(&cli);
    let replica = replica_name();
    // Before the load: validation sizes the transfer budget from it.
    let cgroup_limit =
        memory_limit::read_cgroup_limit(std::path::Path::new(memory_limit::CGROUP_MEMORY_MAX));
    batlehub_config::schema::set_detected_memory_limit(cgroup_limit);
    // `startup_layers` is the text `restart_required` is diffed against (RFC
    // 0037 §6.5), from the same single read the config was built from.
    let (mut config, startup_layers) = batlehub_config::load_layered_text(&config_paths)
        .with_context(|| format!("loading config from {}", config_paths.join(", ")))?;
    // The first layer is the one the config editor reads and rewrites; the rest
    // are merged over it and never leave the process.
    let (config_path, config_overlays) = config_paths
        .split_first()
        .map(|(first, rest)| (first.clone(), rest.to_vec()))
        .expect("config_paths is never empty");
    if let Some(roles) = cli.roles {
        config.server.roles = parse_roles(&roles)?;
    }
    let roles = config.server.roles.clone();
    let is_proxy = roles.contains(&batlehub_config::schema::ProcessRole::Proxy);
    let is_worker = roles.contains(&batlehub_config::schema::ProcessRole::Worker);
    tracing::info!(?roles, "process roles");

    let prometheus_handle = install_metrics_recorder(&config)?;

    let _tracer_provider = watcher::init_tracing(config.otel.as_ref(), config.logging.format);
    tracing::info!(config = %config_paths.join(", "), "batlehub starting");

    let repo = Arc::new(
        PgPackageRepository::new(
            &config.database.url,
            batlehub_adapters::db::packages::PoolOptions {
                max_connections: config.database.max_connections,
                min_connections: config.database.min_connections,
                acquire_timeout_secs: config.database.acquire_timeout_secs,
            },
        )
        .await
        .context("connecting to database")?,
    );
    repo.run_migrations().await.context("running migrations")?;
    scope_bare_user_principals(&repo.pool(), &config).await;
    let galaxy: Vec<String> = config
        .registries
        .iter()
        .filter(|r| r.registry_type == batlehub_core::entities::RegistryKind::Galaxy)
        .map(|r| r.name.clone())
        .collect();
    if let Err(e) = batlehub_adapters::db::governance::team_namespace::fix_dotted_separators(
        &repo.pool(),
        &galaxy,
    )
    .await
    {
        tracing::warn!(error = %e, "repairing Galaxy claim separators failed");
    }
    // The per-download reads are cached only while this listener is connected
    // (migration 066's triggers keep every replica's copy coherent).
    // `read_cache = false`: never live, so every read goes to the database.
    if config.database.read_cache {
        batlehub_adapters::db::read_cache::spawn_invalidation_listener(
            repo.pool(),
            config.database.listen_url.clone(),
            repo.read_caches(),
        );
    }
    stores::spawn_db_pool_gauge_sampler(repo.pool());
    stores::spawn_db_housekeeping(repo.pool());
    let periodic_leader: Arc<dyn watcher::LeaderLock> =
        Arc::new(batlehub_adapters::db::PgAdvisoryLeader::new(
            repo.pool(),
            watcher::PERIODIC_JOBS_LEADER_KEY,
        ));
    // Not the periodic lock: only workers audit, and a proxy pod holding the
    // shared lock would keep every worker from ever leading it.
    let audit_leader: Arc<dyn watcher::LeaderLock> =
        Arc::new(batlehub_adapters::db::PgAdvisoryLeader::new(
            repo.pool(),
            watcher::UPSTREAM_AUDIT_LEADER_KEY,
        ));
    allocator::spawn_allocator_gauge_sampler();

    let storage = setup::initialize_storage(&config, &repo).await?;
    let setup::AuthSetup {
        providers: mut auth_providers,
        sso_flows: oidc_sso_flows,
        oidc_provider_names,
    } = setup::initialize_auth_providers(&config).await?;
    let token_repo = repo.clone() as Arc<dyn UserTokenRepository>;
    setup::add_user_token_provider(
        &mut auth_providers,
        token_repo.clone(),
        repo.clone() as Arc<dyn batlehub_core::ports::PackageRepository>,
    );

    // Postgres-backed rather than Redis: the server always has a database, a
    // login writes one row and deletes it, and `DELETE … RETURNING` gives the
    // one-time-use guarantee for free across replicas.
    let login_states = repo.clone() as Arc<dyn batlehub_core::ports::LoginStateStore>;
    setup::spawn_login_state_prune(Arc::clone(&login_states));

    let stores::Stores {
        cache,
        rate_limit_store,
        stats_history,
        artifact_meta,
        vuln_repo,
        local_registry_backend,
        quota_svc,
        beta_channel_store,
        grant_repo,
        ownership_store,
        signing_key_store,
        team_namespace_store,
        org_store,
        org_grants,
        policy_repo,
        sbom_repo,
        mut forge_stores,
        advisory_repo,
        air_gap_stores,
        import_history,
        security_stores,
    } = stores::build_stores(&config, &repo).await?;
    // RFC 0058 §5.2: one tree-index walker per process, outside the actix
    // factory, its rows in Postgres for every replica.
    forge_stores.huggingface_tree_index =
        Some(stores::huggingface_tree_index(&repo, replica.clone()));
    let rate_limit_configs: HashMap<_, _> = config
        .registries
        .iter()
        .filter_map(|r| r.rate_limit.clone().map(|rl| (r.name.clone(), rl)))
        .collect();
    let rate_limit_svc = Arc::new(RateLimitService::new(&rate_limit_configs, rate_limit_store));

    let registry_names: Vec<String> = config.registries.iter().map(|r| r.name.clone()).collect();
    let proxy_metrics = Arc::new(ProxyMetrics::new(&registry_names));

    // RFC 0041 §6.8: how many versions and artifacts hold an unrated
    // advisory the next release will judge by `unknown_severity` — once per
    // process start, one replica (an advisory transaction lock), off the
    // start-up path.
    if let Some(verdicts) = security_stores.verdicts.clone() {
        let vulns = Arc::clone(&vuln_repo);
        let names = registry_names.clone();
        tokio::spawn(async move {
            batlehub_core::services::upgrade_counts::log_unrated_upgrade_counts(
                verdicts.as_ref(),
                vulns.as_ref(),
                &names,
            )
            .await;
        });
    }

    // Per-registry README capture is configured in `HotConfig::readme` and
    // defaults to on, so the service is always wired: an absent
    // `[registries.readme]` block means enabled, not disabled (RFC 0007 §4.1).
    // Prose search is opt-in, and the index is a generated column built with one
    // text search configuration. Settling it here — before the repository is
    // built — is what keeps the column and the query agreeing: searching with
    // `french` against a column built with `english` matches almost nothing and
    // reports it as a `200` with an empty list (RFC 0007-bis §5.2). The
    // repository queries with the configuration the column *actually* has, so a
    // reload that turns `[search] readmes` on cannot reintroduce that mismatch,
    // and the settled name is handed to the hot builder so a reload naming a
    // configuration this server does not have is refused rather than deferred to
    // the next restart — see `SettledTextConfig`.
    let settled_text_config = hot_config::settle_text_config(&repo.pool(), &config.search).await?;
    let text_config_in_force = settled_text_config.in_force().to_owned();
    // RFC 0056 §6.6: one budget per process, shared by every mirror a reload
    // rebuilds.
    let git_stores = git::GitStores::new(&config, storage.clone(), repo.pool());
    git_stores.spawn_sweep();
    let hot_builder = hot_config::make_hot_builder(
        Arc::clone(&beta_channel_store),
        repo.clone() as Arc<dyn batlehub_core::ports::PackageRepository>,
        Arc::clone(&vuln_repo),
        Arc::clone(&sbom_repo),
        grant_repo.clone(),
        Some(Arc::clone(&policy_repo)),
        Some(Arc::clone(&signing_key_store)),
        forge_stores.clone(),
        security_stores.clone(),
        air_gap_stores.clone(),
        settled_text_config,
        Arc::clone(&org_store),
        Arc::clone(&org_grants),
        Some(git_stores.clone()),
    );
    // Startup state comes from the reload builder itself, so the two paths
    // cannot drift: whatever a reload would build is what the process boots on.
    let batlehub_web::services::BuiltHotState {
        hot: init_hot,
        access: init_access,
        routing,
        search_readmes: _,
        text_config_owed: _,
    } = hot_builder(&config)?;
    let warming_clients: HashMap<String, Arc<dyn batlehub_core::ports::RegistryClient>> = init_hot
        .registries
        .iter()
        .map(|(k, v)| (k.clone(), Arc::clone(v)))
        .collect();
    let hot = new_hot_lock(init_hot);
    // Built after the hot lock because block/unblock propagate into the verdict
    // pipeline it carries: on a `[security]` registry `BlockListRule` is not in
    // the download chain, so a block that only writes the status row would never
    // reach the gate (RFC 0018 §6.1).
    let admin_svc = Arc::new(
        AdminService::new(repo.clone() as Arc<dyn batlehub_core::ports::PackageRepository>)
            .with_vulnerability_repo(Arc::clone(&vuln_repo))
            .with_hot_config(hot.clone()),
    );
    // What the replicas share: the catalogue's invalidations here, the
    // fingerprint of each one's config below — kept in Postgres, through which
    // every replica already talks. Only when `[cache]` is shared, which the HA
    // guide requires of more than one replica: a single server would pay a
    // statement every few seconds to agree with nobody.
    let cluster_state: Option<Arc<dyn batlehub_core::ports::ClusterStatePort>> =
        stores::cache_is_shared(&config).then(|| {
            Arc::new(batlehub_adapters::db::PgClusterState::new(repo.pool()))
                as Arc<dyn batlehub_core::ports::ClusterStatePort>
        });
    if let Some(ref cluster) = cluster_state {
        admin_svc.explore_cache.share_with(Arc::clone(cluster));
    }
    // RFC 0015-bis §5.2: the organisations' role grants. A replica that cannot
    // build the snapshot refuses to start, as it does for a failed migration.
    let mut org_svc = batlehub_core::services::organisation::OrgService::new(
        Arc::clone(&org_store),
        Arc::clone(&hot),
    )
    .with_ownership(Arc::clone(&ownership_store))
    .with_packages(Arc::clone(&team_namespace_store))
    .with_audit(repo.clone() as Arc<dyn batlehub_core::ports::PackageRepository>)
    .with_tokens(repo.clone() as Arc<dyn batlehub_core::ports::UserTokenRepository>)
    .with_explore_cache(Arc::clone(&admin_svc.explore_cache));
    if let Some(ref cluster) = cluster_state {
        org_svc = org_svc.with_cluster(Arc::clone(cluster));
    }
    let org_svc = Arc::new(org_svc);
    org_svc
        .canonicalise_prefixes()
        .await
        .context("canonicalising the organisations' namespace prefixes")?;
    org_svc
        .rebuild()
        .await
        .context("building the organisation grants snapshot")?;

    let sbom_svc = stores::build_sbom_service(repo.pool())?;
    let mut readme_svc = batlehub_core::services::ReadmeService::new(Arc::new(
        batlehub_adapters::db::PgReadmeRepository::new(repo.pool())
            .with_text_config(&text_config_in_force),
    ))
    // The render cache, content-addressed by digest and renderer version
    // (RFC 0007 §5.3). Also where a proxied image's bytes live, keyed by the
    // digest of its URL — one entry for the shields.io badge a thousand READMEs
    // share (RFC 0007-bis §5.1).
    .with_cache(cache.clone());
    // One image client for every registry, because an image host is a third
    // party by construction: it is not the configured upstream, so none of a
    // registry's credentials apply to it. It does honour the **global** proxy
    // settings, which are about this network rather than about any one registry.
    if let Some(fetcher) = readme_image_fetcher(&config) {
        readme_svc = readme_svc.with_image_fetcher(fetcher);
    }
    let readme_svc = Arc::new(readme_svc);
    let fill_leases = stores::create_fill_leases(&config, &repo);
    stores::spawn_fill_sweep(Arc::clone(&fill_leases), storage.clone(), repo.pool());
    let proxy_svc = Arc::new(ProxyService {
        hot: Arc::clone(&hot),
        storage: storage.clone(),
        cache: cache.clone(),
        repo: repo.clone() as Arc<dyn batlehub_core::ports::PackageRepository>,
        artifact_meta: Arc::clone(&artifact_meta)
            as Arc<dyn batlehub_core::ports::ArtifactCacheMeta>,
        metrics: Arc::clone(&proxy_metrics),
        sbom: Some(Arc::clone(&sbom_svc)),
        readme: Some(Arc::clone(&readme_svc)),
        // Outside the actix factory: one coordinator per process, not per
        // worker, and so one transfer budget (RFC 0058 §5.3 L5).
        fills: Arc::new(
            batlehub_core::services::proxy::FillCoordinator::new(fill_leases, replica.clone())
                .with_budget(transfer_budget(&config, cgroup_limit)),
        ),
        discovery: Default::default(),
        explore_cache: Some(Arc::clone(&admin_svc.explore_cache)),
    });

    // RFC 0008 §4.5, the third warning: an air-gapped registry with nothing
    // cached answers `503` to everything, and that is worth one line at boot
    // rather than a support ticket about a mirror that "does not work". Said
    // once, here; the Air gap page recomputes it, so it stays true after the
    // first import rather than freezing what was true at startup.
    warn_if_air_gapped_and_empty(&config, &proxy_svc).await;

    let ip_block_store = stores::create_ip_block_store(&config, repo.pool()).await?;
    let user_block_repo = stores::create_user_block_repository(&repo);
    let ip_blocking_cfg = config.ip_blocking.clone();
    // `[server].trusted_proxies`, falling back to the deprecated
    // `[ip_blocking].trusted_proxies`. Hot-reloadable, and handed to the reload
    // service below: it decides which peers may influence routing, so it has to
    // move in step with the host-routing table (which is hot-reloadable) or a
    // reload that turns host routing on would run under the startup policy. Each
    // request resolves its verdict once, so no in-flight request straddles two
    // policies.
    let routing = batlehub_web::RoutingMaps {
        proxy_trust: batlehub_web::ProxyTrust::from_config(config.effective_trusted_proxies()),
        ..routing
    };
    let local_svc = Arc::new(LocalRegistryService {
        backend: local_registry_backend,
        storage: storage.clone(),
        hot: Arc::clone(&hot),
        quota: Some(Arc::clone(&quota_svc)),
        ownership: Some(Arc::clone(&ownership_store)),
        team_namespace: Some(Arc::clone(&team_namespace_store)),
        sbom: Some(Arc::clone(&sbom_svc)),
        readme: Some(Arc::clone(&readme_svc)),
        explore_cache: Some(Arc::clone(&admin_svc.explore_cache)),
        package_repo: Some(repo.clone() as Arc<dyn batlehub_core::ports::PackageRepository>),
    });

    stores::spawn_hf_sweep(Arc::clone(&local_svc), repo.pool());
    // Proxies only: a worker may hold a stale signer for the repodata it would sign.
    if is_proxy {
        stores::spawn_rpm_epoch_migration(storage.clone(), routing.clone(), repo.pool());
    }

    let warm_coordinator = stores::create_warm_coordinator(&config).await?;
    let warming_map = setup::build_warming_map(
        &config,
        &warming_clients,
        storage.clone(),
        repo.pool(),
        warm_coordinator,
        Arc::clone(&proxy_metrics),
        &proxy_svc,
    );
    let release_imports = setup::build_release_import_map(&config, &warming_clients, &local_svc);
    let eviction_map = setup::build_eviction_map(
        &config,
        storage.clone(),
        repo.pool(),
        repo.clone() as Arc<dyn batlehub_core::ports::PackageRepository>,
        security_stores
            .upstream_status
            .clone()
            .filter(|_| config.upstream_audit.retain_disappeared),
        forge_stores.huggingface_tree_index.clone(),
    );
    let access_config = new_access_lock(init_access);
    // Prose search, shared between the app and the reload path so an operator
    // can turn it off without a restart (RFC 0007-bis §4.1). The **index** is
    // not torn down when it goes off — nothing reads it, and rebuilding it on
    // the next flip would be a surprise measured in minutes.
    let search_config = batlehub_web::new_search_lock(config.search.readmes);

    let hot_reload_enabled = std::env::var("BATLEHUB_DISABLE_HOT_RELOAD")
        .map(|v| v != "1" && v.to_lowercase() != "true")
        .unwrap_or(true);
    let banner_store = stores::create_banner_store(&config, repo.pool()).await?;
    let banner_svc = Arc::new(BannerService::new(banner_store));
    let notification_store = stores::create_notification_store(repo.pool());
    let notification_svc =
        stores::build_notification_service(Arc::clone(&notification_store), &config.notifications);

    let config_change_repo: Arc<dyn batlehub_core::ports::ConfigChangeRepository> =
        Arc::new(PgConfigChangeRepository::new(repo.pool()));
    let storage_admin_repo: Arc<dyn batlehub_core::ports::StorageAdminRepository> =
        Arc::new(PgStorageAdminRepository::new(repo.pool()));
    let reload_svc = Arc::new(ConfigReloadService::new(ConfigReloadParams {
        hot: Arc::clone(&hot),
        access: Arc::clone(&access_config),
        search: Arc::clone(&search_config),
        // The same handles registered as `app_data` below, and for
        // `proxy_trust` wrapped into the host-routing middleware — clones share
        // their locks, which is what lets a reload reach what requests read.
        routing: routing.clone(),
        discovery: Arc::clone(&proxy_svc.discovery),
        config_path: config_path.clone(),
        config_overlays: config_overlays.clone(),
        startup_layers,
        config_change_repo: Some(Arc::clone(&config_change_repo)),
        hot_reload_enabled,
        builder: hot_builder,
        banner: Some(Arc::clone(&banner_svc)),
    }));

    // Seed the warning store from the config we booted with (this also logs each
    // one). Reloads refresh it themselves.
    reload_svc.set_warnings(config.warnings());
    // RFC 0045 §4.3: the overlay archive and its † warnings, off the startup path.
    reload_svc.build_mise_overlay_eagerly(Arc::clone(&proxy_svc));
    reload_svc
        .registry_views()
        .replace(batlehub_web::handlers::back_office::registries::project(
            &config,
        ));

    let BackgroundHandles {
        audit_trail,
        upstream_audit,
    } = start_background_tasks(BackgroundTasks {
        config: &config,
        cluster_state,
        org_svc: &org_svc,
        admin_svc: &admin_svc,
        reload_svc: &reload_svc,
        hot_reload_enabled,
        config_paths: &config_paths,
        warming_map: &warming_map,
        release_imports: &release_imports,
        import_history: &import_history,
        periodic_leader: &periodic_leader,
        audit_leader: &audit_leader,
        proxy_metrics: &proxy_metrics,
        stats_history: &stats_history,
        proxy_svc: &proxy_svc,
        registry_names: &registry_names,
        security_stores: &security_stores,
        hot: &hot,
        sbom_svc: &sbom_svc,
        vuln_repo: &vuln_repo,
        advisory_repo: &advisory_repo,
        repo: &repo,
        is_worker,
        storage: &storage,
        cache: &cache,
        notification_svc: &notification_svc,
        replica: &replica,
    })
    .await?;

    if !is_proxy {
        tracing::info!("proxy role absent: serving only /livez and /metrics");
        return server_factory::run_worker_only_server(
            format!("{}:{}", config.server.host, config.server.port),
            prometheus_handle,
        )
        .await;
    }

    // Periodic collection of storage blobs nothing references. Off unless asked
    // for: it deletes on a timer with nobody watching, and the on-demand
    // endpoint covers the deployment that would rather look first.
    spawn_coherence_sweep_if_enabled(&config, &eviction_map);

    // One multi-row INSERT per ~100 ms instead of one statement per request
    // (TD-0004 §2), flushed below once actix has drained its requests.
    repo.start_access_batching();
    let batlehub_web::RoutingMaps {
        registry_map,
        registry_mode_map,
        upstream_map,
        cargo_index_map,
        repo_signer_map,
        apk_signer_map,
        vuln_db_map,
        sumdb_map,
        proxy_trust,
        registry_host_map,
    } = routing;
    let served = server_factory::run_actix_server(server_factory::ServerParams {
        bind_addr: format!("{}:{}", config.server.host, config.server.port),
        shutdown_timeout_secs: config.server.shutdown_timeout_secs,
        static_dir: config.server.static_dir.clone(),
        scalar_agent: config
            .server
            .api_docs
            .ai_agent
            .then(|| batlehub_web::ScalarAgent {
                key: config.server.api_docs.ai_agent_key.clone(),
            }),
        cli_binary_path: config
            .server
            .cli_binary_path
            .as_deref()
            .map(std::path::PathBuf::from),
        cors_allowed_origins: config
            .server
            .cors_allowed_origins
            .clone()
            .unwrap_or_default(),
        db_pool: repo.pool(),
        proxy_svc,
        admin_svc,
        audit_trail,
        token_repo,
        access_config,
        search_config: Arc::clone(&search_config),
        registry_map,
        upstream_map,
        vuln_db_map,
        sumdb_map,
        oidc_sso_flows,
        oidc_provider_names,
        login_states,
        warming_map,
        release_imports,
        import_history: Some(Arc::clone(&import_history)),
        eviction_map,
        proxy_metrics,
        prometheus_handle,
        stats_history,
        sbom_svc,
        notification_svc,
        notification_store,
        notifications_config: config.notifications.clone(),
        upstream_audit,
        artifact_inventory: Arc::clone(&artifact_meta)
            as Arc<dyn batlehub_core::ports::ArtifactInventory>,
        local_svc,
        quota_svc,
        registry_mode_map,
        repo_signer_map,
        apk_signer_map,
        ip_block_store,
        user_block_repo,
        beta_channel_store,
        team_namespace_store,
        org_svc: Arc::clone(&org_svc),
        policy_repo,
        bundle_history: air_gap_stores.bundle_history.clone().expect("built above"),
        advisory_repo: Arc::clone(&advisory_repo),
        flag_svc: Arc::new(batlehub_core::services::FlagService::new(
            Arc::clone(&advisory_repo),
            Arc::clone(&hot),
        )),
        flag_sources: batlehub_web::FlagSources(config.flag_sources.clone()),
        exposure_config: batlehub_web::ExposureConfig {
            sbom_registries: config
                .registries
                .iter()
                .filter(|r| r.sbom.is_some())
                .count() as u64,
            sbom_recheck_interval: config
                .vulnerability_scan
                .as_ref()
                .filter(|v| v.enabled)
                .map(|v| std::time::Duration::from_secs(v.interval_secs)),
        },
        ip_blocking_cfg,
        proxy_trust,
        registry_host_map,
        cargo_index_map,
        rate_limit_svc,
        auth_providers,
        reload_svc,
        banner_svc,
        storage_admin_repo,
        security_console_cache: actix_web::web::Data::new(
            batlehub_web::handlers::security_console::SourceCache::new(config.database.read_cache),
        ),
        security_history_enabled: config.stats.history_enabled,
    })
    .await;
    repo.flush_access_events().await;
    served
}

/// The host name, for a worker id that says where it ran.
/// This process's name among the replicas: in a lease row, in the cluster's
/// config report, and (with the pid) as the scan worker's id.
///
/// The pod name under Kubernetes (`HOSTNAME`, else `/etc/hostname`); off it, a
/// name no other process will share, so two replicas never look like one.
fn replica_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| {
            let started = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or_default();
            format!("pid{}-{started}", std::process::id())
        })
}

/// Scope the `user:` grants and user owners written before they carried their
/// provider. Never fatal: a failure leaves bare rows, which match nobody.
async fn scope_bare_user_principals(pool: &sqlx::PgPool, config: &batlehub_config::AppConfig) {
    let providers = config.user_id_providers();
    match batlehub_adapters::db::governance::grants::scope_bare_user_principals(pool, &providers)
        .await
    {
        Ok(r) if r.left > 0 => tracing::warn!(
            scoped = r.scoped,
            left = r.left,
            providers = %providers.join(", "),
            "user grants/owners without an identity provider match nobody: \
             several providers yield user ids, so re-grant them as \
             'user:<provider>:<id>' (owners: '<provider>:<id>')"
        ),
        Ok(r) if r.scoped > 0 => {
            tracing::info!(
                scoped = r.scoped,
                "scoped legacy user grants/owners to their provider"
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "scoping legacy user grants/owners failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `config_paths` reads `BATLEHUB_CONFIG` from the single process-wide
    /// environment table, so the tests that set it must not interleave.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Run `f` with `BATLEHUB_CONFIG` set to `value`, or unset when `None`,
    /// restoring whatever was there before.
    fn with_env<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var("BATLEHUB_CONFIG").ok();
        // SAFETY: serialised by ENV_LOCK, so no other thread in this binary's
        // test run reads or writes the variable while it is being changed.
        unsafe {
            match value {
                Some(v) => std::env::set_var("BATLEHUB_CONFIG", v),
                None => std::env::remove_var("BATLEHUB_CONFIG"),
            }
        }
        let out = f();
        unsafe {
            match previous {
                Some(v) => std::env::set_var("BATLEHUB_CONFIG", v),
                None => std::env::remove_var("BATLEHUB_CONFIG"),
            }
        }
        out
    }

    fn cli(args: &[&str]) -> Cli {
        let mut argv = vec!["batlehub"];
        argv.extend_from_slice(args);
        Cli::parse_from(argv)
    }

    // ── Layer order ───────────────────────────────────────────────────────────
    //
    // Order is the whole semantics: later layers win, and the *first* is the one
    // the config editor reads and rewrites. A resolver that returned the paths in
    // any other order would put credentials in the editor and let the base config
    // overwrite them, both silently.

    #[test]
    fn a_single_config_flag_is_one_layer() {
        let paths = with_env(None, || config_paths(&cli(&["--config", "a.toml"])));
        assert_eq!(paths, vec!["a.toml".to_owned()]);
    }

    #[test]
    fn repeated_config_flags_keep_their_order() {
        let paths = with_env(None, || {
            config_paths(&cli(&[
                "--config",
                "base.toml",
                "--config",
                "credentials.toml",
            ]))
        });
        assert_eq!(
            paths,
            vec!["base.toml".to_owned(), "credentials.toml".to_owned()]
        );
    }

    #[test]
    fn the_short_flag_repeats_the_same_way() {
        let paths = with_env(None, || {
            config_paths(&cli(&["-c", "base.toml", "-c", "credentials.toml"]))
        });
        assert_eq!(
            paths,
            vec!["base.toml".to_owned(), "credentials.toml".to_owned()]
        );
    }

    // ── The environment fallback ──────────────────────────────────────────────

    #[test]
    fn batlehub_config_supplies_one_path() {
        let paths = with_env(Some("/etc/batlehub/config.toml"), || {
            config_paths(&cli(&[]))
        });
        assert_eq!(paths, vec!["/etc/batlehub/config.toml".to_owned()]);
    }

    /// The list form, for the places where only environment variables are
    /// available — a container image's `ENV`, a systemd unit.
    #[test]
    fn batlehub_config_splits_a_colon_separated_list_in_order() {
        let paths = with_env(
            Some("/etc/batlehub/config.toml:/etc/batlehub/credentials/credentials.toml"),
            || config_paths(&cli(&[])),
        );
        assert_eq!(
            paths,
            vec![
                "/etc/batlehub/config.toml".to_owned(),
                "/etc/batlehub/credentials/credentials.toml".to_owned(),
            ]
        );
    }

    /// An empty segment is a path of `""`, which fails to open with a "No such
    /// file or directory" naming nothing — far worse than falling back.
    #[test]
    fn empty_segments_are_dropped_rather_than_becoming_empty_paths() {
        let paths = with_env(Some("/etc/batlehub/config.toml:"), || {
            config_paths(&cli(&[]))
        });
        assert_eq!(paths, vec!["/etc/batlehub/config.toml".to_owned()]);
    }

    #[test]
    fn an_empty_batlehub_config_falls_back_to_the_default() {
        let paths = with_env(Some(""), || config_paths(&cli(&[])));
        assert_eq!(paths, vec!["config.toml".to_owned()]);

        let only_separators = with_env(Some("::"), || config_paths(&cli(&[])));
        assert_eq!(only_separators, vec!["config.toml".to_owned()]);
    }

    // ── Precedence and the default ────────────────────────────────────────────

    /// The flag is the explicit instruction and the variable is the ambient one,
    /// so the flag wins outright rather than the two being concatenated — a
    /// merge of the two would make the effective config depend on an
    /// environment the operator did not mention on the command line.
    #[test]
    fn the_flag_wins_over_the_environment_entirely() {
        let paths = with_env(Some("/etc/batlehub/from-env.toml"), || {
            config_paths(&cli(&["--config", "from-flag.toml"]))
        });
        assert_eq!(paths, vec!["from-flag.toml".to_owned()]);
    }

    #[test]
    fn with_neither_flag_nor_variable_the_default_is_a_single_config_toml() {
        let paths = with_env(None, || config_paths(&cli(&[])));
        assert_eq!(paths, vec!["config.toml".to_owned()]);
    }

    /// Every caller indexes the first element to find the editor's file, so an
    /// empty result would be a panic at startup rather than a bad config.
    #[test]
    fn the_result_is_never_empty() {
        for env in [None, Some(""), Some(":"), Some("a.toml")] {
            let paths = with_env(env, || config_paths(&cli(&[])));
            assert!(!paths.is_empty(), "empty for BATLEHUB_CONFIG={env:?}");
        }
    }
}
