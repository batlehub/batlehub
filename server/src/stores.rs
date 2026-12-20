use std::sync::Arc;

use anyhow::{Context, Result};
use batlehub_config::schema::CacheBackend;

use batlehub_adapters::cache::InMemoryBannerStore;
#[cfg(feature = "cache-redis")]
use batlehub_adapters::cache::RedisBannerStore;
#[cfg(feature = "cache-redis")]
use batlehub_adapters::cache::RedisCacheStore;
use batlehub_adapters::cache::{InMemoryCacheStore, PgCacheStore};
use batlehub_adapters::db::PgBannerStore;
use batlehub_adapters::db::PgUserBlockRepository;
use batlehub_adapters::db::{
    PgArtifactMetaRepository, PgBetaChannelStore, PgGrantRepository, PgOwnershipStore,
    PgTeamNamespaceStore, PgVulnerabilityRepository,
};
use batlehub_adapters::local_registry::PostgresLocalRegistry;
use batlehub_adapters::notification::PgNotificationStore;
use batlehub_adapters::rate_limit::{
    InMemoryIpBlockStore, InMemoryRateLimitStore, PgIpBlockStore, PgRateLimitStore,
};
#[cfg(feature = "cache-redis")]
use batlehub_adapters::rate_limit::{RedisIpBlockStore, RedisRateLimitStore};
use batlehub_adapters::sbom::HttpSbomFetcher;
use batlehub_config::schema::AppConfig;
use batlehub_core::ports::LocalRegistryBackend;
use batlehub_core::ports::{
    BannerPort, CacheStore, IpBlockStore, NotificationPort, RateLimitStore, SbomRepository,
    UserBlockRepository,
};
use batlehub_core::ports::{BetaChannelPort, VulnerabilityRepository};
use batlehub_core::services::{QuotaService, SbomService};

pub(super) const DEFAULT_REDIS_URL: &str = "redis://127.0.0.1:6379";

/// Whether `[cache]` is a store several replicas share. The high-availability
/// guide requires one for more than one replica, so a `memory` cache is read
/// as a single server: nothing to keep in step with.
pub(super) fn cache_is_shared(config: &AppConfig) -> bool {
    !matches!(config.cache.cache_type, CacheBackend::Memory)
}

/// The huggingface tree index (RFC 0058 §5.2, §14 q45): rows in Postgres,
/// whatever `[cache]` is. The process's own map held every entry of a commit
/// in memory — 322 MiB more for a 1 000 000-file dataset under a `memory`
/// cache (heavy case 32) — and a commit's tree is immutable, so replicas
/// sharing its rows is harmless.
pub(super) fn huggingface_tree_index(
    repo: &Arc<batlehub_adapters::db::PgPackageRepository>,
    replica: String,
) -> Arc<batlehub_core::services::protocols::huggingface::tree_index::TreeIndex> {
    let store: Arc<dyn batlehub_core::ports::HuggingfaceRepoStore> = Arc::new(
        batlehub_adapters::db::PgHuggingfaceRepoStore::new(repo.pool()),
    );
    Arc::new(
        batlehub_core::services::protocols::huggingface::tree_index::TreeIndex::new(store, replica),
    )
}

/// The lease of a cold fill (RFC 0048-bis §6.5): a Postgres row every replica
/// sees when `[cache]` is shared, else the process's own map — a `memory`
/// cache means one replica, and adds no statement to a cold miss.
pub(super) fn create_fill_leases(
    config: &AppConfig,
    repo: &Arc<batlehub_adapters::db::PgPackageRepository>,
) -> Arc<dyn batlehub_core::ports::FillLeases> {
    if cache_is_shared(config) {
        Arc::new(
            batlehub_adapters::db::PgFillLeases::new(repo.pool())
                .with_read_caches(repo.read_caches()),
        )
    } else {
        Arc::new(batlehub_core::ports::InMemoryFillLeases::default())
    }
}

/// How often the elected replica deletes what dead cold fills left (T6).
const FILL_SWEEP_INTERVAL_SECS: u64 = 300;

/// Run [`sweep_fills`](batlehub_core::services::proxy::sweep_fills) every five
/// minutes on the one replica holding its advisory lock.
pub(super) fn spawn_fill_sweep(
    leases: Arc<dyn batlehub_core::ports::FillLeases>,
    storage: Arc<dyn batlehub_core::ports::StorageBackend>,
    pool: sqlx::PgPool,
) {
    use batlehub_core::ports::LeaderLock;
    use batlehub_core::services::proxy::{sweep_fills, FILL_SWEEP_LEADER_KEY};
    let leader = batlehub_adapters::db::PgAdvisoryLeader::new(pool, FILL_SWEEP_LEADER_KEY);
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(std::time::Duration::from_secs(FILL_SWEEP_INTERVAL_SECS));
        loop {
            ticker.tick().await;
            match leader.try_lead().await {
                Ok(true) => {
                    sweep_fills(
                        leases.as_ref(),
                        storage.as_ref(),
                        batlehub_core::ports::LEASE_TTL,
                    )
                    .await;
                }
                Ok(false) => {}
                Err(e) => tracing::warn!(error = %e, "fill sweep: leader election failed"),
            }
        }
    });
}

/// How often the elected replica sweeps hosted Hugging Face content.
const HF_SWEEP_INTERVAL_SECS: u64 = 3600;

/// RFC 0058 §5.6 P3: drop expired uploads and hosted content no commit
/// references after a day, hourly, on the one replica holding the lock.
///
/// The lock is taken for one pass and given back, not held as
/// `PgAdvisoryLeader` holds its own: a leader pins a pooled connection for
/// the life of the process, and on a 5-connection pool this one more starved
/// the commit transaction (`tests/heavy/huggingface.sh`, RFC 0058 §16.5).
pub(super) fn spawn_hf_sweep(
    local: Arc<batlehub_core::services::LocalRegistryService>,
    pool: sqlx::PgPool,
) {
    let key = batlehub_core::services::HF_SWEEP_LEADER_KEY;
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(std::time::Duration::from_secs(HF_SWEEP_INTERVAL_SECS));
        loop {
            ticker.tick().await;
            let pass = async {
                local.hf_sweep_all().await;
            };
            if let Err(e) = batlehub_adapters::db::lead_once(&pool, key, pass).await {
                tracing::warn!(error = %e, "huggingface sweep: leader election failed");
            }
        }
    });
}

/// How often the RPM epoch migration looks for legacy objects (RFC 0054 §15 q4).
const RPM_EPOCH_MIGRATION_INTERVAL_SECS: u64 = 15 * 60;
/// One batch is cut after this long; dropping it rolls the lock back (§6.3).
const RPM_EPOCH_MIGRATION_BATCH_TIMEOUT_SECS: u64 = 5 * 60;

/// RFC 0054 §6.3: at start and every 15 minutes, move each RPM registry's
/// epoch-bearing objects to their epoch segment, one bounded batch per
/// `lead_once`, batches back to back while one reports more. Registries and
/// signers are read from the live routing maps, so a reload is seen.
pub(super) fn spawn_rpm_epoch_migration(
    storage: Arc<dyn batlehub_core::ports::StorageBackend>,
    routing: batlehub_web::RoutingMaps,
    pool: sqlx::PgPool,
) {
    use batlehub_web::handlers::proxy::repo::rpm_migration::RpmEpochMigration;
    let key = batlehub_core::services::RPM_EPOCH_MIGRATION_LEADER_KEY;
    let migration = RpmEpochMigration::default();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(
            RPM_EPOCH_MIGRATION_INTERVAL_SECS,
        ));
        loop {
            ticker.tick().await;
            for (registry, kind) in routing.registry_map.entries() {
                if kind != batlehub_core::entities::RegistryKind::Rpm {
                    continue;
                }
                loop {
                    let signer = routing.repo_signer_map.get(&registry);
                    let mut more = false;
                    let batch = async {
                        let run =
                            migration.migrate_batch(storage.as_ref(), &registry, signer.as_deref());
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(RPM_EPOCH_MIGRATION_BATCH_TIMEOUT_SECS),
                            run,
                        )
                        .await
                        {
                            Ok(Ok(outcome)) => more = outcome.more,
                            Ok(Err(e)) => {
                                tracing::debug!(registry, error = %e, "rpm epoch migration: batch failed; retried next pass");
                            }
                            Err(_) => {
                                tracing::debug!(
                                    registry,
                                    "rpm epoch migration: batch timed out; retried next pass"
                                );
                            }
                        }
                    };
                    if let Err(e) = batlehub_adapters::db::lead_once(&pool, key, batch).await {
                        tracing::warn!(error = %e, "rpm epoch migration: leader election failed");
                    }
                    if !more {
                        break;
                    }
                }
            }
        }
    });
}

/// How far back `prune_expired` reaches on each sweep. Generously larger than
/// any realistic rate-limit window so a stale row is never pruned mid-window.
const RATE_LIMIT_PRUNE_RETENTION_SECS: u64 = 24 * 60 * 60;
const RATE_LIMIT_PRUNE_INTERVAL_SECS: u64 = 60;

/// How long a pending publish row must be older than before it is deleted.
/// Two cleanup intervals — so a row created just before one sweep survives long
/// enough to be promoted before the next sweep can remove it.
const PENDING_CLEANUP_INTERVAL_SECS: u64 = 3600;

/// Periodically delete orphaned `status = 'pending'` rows left by hard crashes.
/// A normal publish either promotes the row to `'published'` or removes it on
/// error; rows that survive are only from processes that died mid-publish. The
/// cleanup threshold is twice the interval so a row created just before a sweep
/// cannot be deleted before it has time to be promoted.
pub(super) fn spawn_pending_publish_cleanup(backend: Arc<PostgresLocalRegistry>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(
            PENDING_CLEANUP_INTERVAL_SECS,
        ));
        loop {
            ticker.tick().await;
            let older_than = std::time::Duration::from_secs(PENDING_CLEANUP_INTERVAL_SECS * 2);
            match backend.cleanup_pending(older_than).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(deleted = n, "cleaned up orphaned pending publish rows"),
                Err(e) => tracing::warn!(error = %e, "pending publish cleanup failed"),
            }
        }
    });
}

/// How often quota usage/limit gauges are re-sampled. Usage changes only on
/// publish/revoke, much less often than pool stats, so a longer interval is fine.
const QUOTA_GAUGE_INTERVAL_SECS: u64 = 60;

/// Periodically sample the quota rows into per-registry gauges:
/// `batlehub_quota_bytes_used` (all publishers together),
/// `batlehub_quota_bytes_used_max` (the largest single publisher) and
/// `batlehub_quota_bytes_limit` (the per-publisher limit).
///
/// No `user` label: `/metrics` is unauthenticated and a `user_id` is often an
/// email. A developer's own usage is `GET /api/v1/me/quota`. The `metrics`
/// facade never drops a label set, so a registry that leaves `list_usage` is
/// zeroed on the tick it disappears rather than frozen at its last value.
pub(super) fn spawn_quota_gauge_sampler(quota_svc: Arc<QuotaService>) {
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(std::time::Duration::from_secs(QUOTA_GAUGE_INTERVAL_SECS));
        let mut previous: std::collections::BTreeMap<String, RegistryQuotaUsage> =
            std::collections::BTreeMap::new();
        loop {
            ticker.tick().await;
            let usages = match quota_svc.list_usage(None).await {
                Ok(usages) => usages,
                Err(e) => {
                    tracing::warn!(error = %e, "quota gauge sampler: list_usage failed");
                    continue;
                }
            };
            let current = quota_usage_by_registry(&usages);
            for registry in previous.keys().filter(|r| !current.contains_key(*r)) {
                set_quota_gauges(registry, RegistryQuotaUsage::default(), Some(0));
            }
            for (registry, usage) in &current {
                set_quota_gauges(registry, *usage, quota_svc.max_storage_bytes(registry));
            }
            previous = current;
        }
    });
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RegistryQuotaUsage {
    total: u64,
    largest: u64,
}

fn quota_usage_by_registry(
    usages: &[batlehub_core::ports::QuotaUsage],
) -> std::collections::BTreeMap<String, RegistryQuotaUsage> {
    let mut by_registry = std::collections::BTreeMap::<String, RegistryQuotaUsage>::new();
    for usage in usages {
        let entry = by_registry.entry(usage.registry.clone()).or_default();
        entry.total = entry.total.saturating_add(usage.bytes_published);
        entry.largest = entry.largest.max(usage.bytes_published);
    }
    by_registry
}

fn set_quota_gauges(registry: &str, usage: RegistryQuotaUsage, limit: Option<u64>) {
    let registry = registry.to_owned();
    metrics::gauge!("batlehub_quota_bytes_used", "registry" => registry.clone())
        .set(usage.total as f64);
    metrics::gauge!("batlehub_quota_bytes_used_max", "registry" => registry.clone())
        .set(usage.largest as f64);
    if let Some(limit) = limit {
        metrics::gauge!("batlehub_quota_bytes_limit", "registry" => registry).set(limit as f64);
    }
}

/// How often the DB connection pool gauges are re-sampled.
const DB_POOL_GAUGE_INTERVAL_SECS: u64 = 15;

/// Periodically sample the DB connection pool's size and idle-connection count
/// into Prometheus gauges. `sqlx::Pool::size`/`num_idle` are cheap, in-memory
/// reads, so a short interval is fine.
pub(super) fn spawn_db_pool_gauge_sampler(pool: sqlx::PgPool) {
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(std::time::Duration::from_secs(DB_POOL_GAUGE_INTERVAL_SECS));
        loop {
            ticker.tick().await;
            metrics::gauge!("batlehub_db_pool_size").set(pool.size() as f64);
            metrics::gauge!("batlehub_db_pool_available_connections").set(pool.num_idle() as f64);
        }
    });
}

/// How often `db::housekeeping::sweep` runs.
const HOUSEKEEPING_INTERVAL_SECS: u64 = 3600;

/// Periodically delete the operational rows nothing reads any more (expired
/// metadata cache entries, finished scan jobs, …) — see
/// `batlehub_adapters::db::housekeeping` for the list and each cutoff.
pub(super) fn spawn_db_housekeeping(pool: sqlx::PgPool) {
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(std::time::Duration::from_secs(HOUSEKEEPING_INTERVAL_SECS));
        loop {
            ticker.tick().await;
            match batlehub_adapters::db::housekeeping::sweep(&pool).await {
                Ok(deleted) => {
                    for (table, n) in deleted.into_iter().filter(|(_, n)| *n > 0) {
                        tracing::info!(table, deleted = n, "db housekeeping");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "db housekeeping failed"),
            }
        }
    });
}

/// Periodically delete expired `rate_limit_counters` rows in the background,
/// instead of pruning inline on every `increment()` call. Mirrors the detached
/// `tokio::spawn` + `tokio::time::interval` pattern used by
/// `watcher::spawn_periodic_vuln_scan`.
fn spawn_rate_limit_prune(store: Arc<PgRateLimitStore>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(
            RATE_LIMIT_PRUNE_INTERVAL_SECS,
        ));
        loop {
            ticker.tick().await;
            if let Err(e) = store.prune_expired(RATE_LIMIT_PRUNE_RETENTION_SECS).await {
                tracing::warn!(error = %e, "rate-limit: periodic prune failed");
            }
        }
    });
}

pub(super) async fn create_cache_store(
    config: &AppConfig,
    pool: sqlx::PgPool,
) -> Result<Arc<dyn CacheStore>> {
    let store: Arc<dyn CacheStore> = match config.cache.cache_type {
        CacheBackend::Postgres => {
            tracing::info!("metadata cache: postgres");
            Arc::new(PgCacheStore::new(pool))
        }
        CacheBackend::Redis => {
            #[cfg(feature = "cache-redis")]
            {
                let url = config.cache.url.as_deref().unwrap_or(DEFAULT_REDIS_URL);
                tracing::info!(url, "metadata cache: redis");
                Arc::new(
                    RedisCacheStore::new(url)
                        .await
                        .context("connecting to Redis cache")?,
                )
            }
            #[cfg(not(feature = "cache-redis"))]
            {
                tracing::warn!(
                    "compiled without cache-redis feature; falling back to in-memory cache"
                );
                Arc::new(InMemoryCacheStore::new())
            }
        }
        CacheBackend::Memory => {
            tracing::warn!(
                "metadata cache: in-memory — rate-limit, quota, and session state \
                 are NOT shared between replicas; use [cache] type = \"postgres\" or \
                 type = \"redis\" in multi-instance deployments"
            );
            Arc::new(InMemoryCacheStore::new())
        }
    };
    let tier = config.cache.memory_tier_ttl_seconds;
    // An in-memory cache already answers from memory.
    if tier == 0 || config.cache.cache_type == CacheBackend::Memory {
        return Ok(store);
    }
    tracing::info!(
        ttl_seconds = tier,
        max_entries = config.cache.memory_tier_max_entries,
        "metadata cache: in-process memory tier"
    );
    Ok(Arc::new(
        batlehub_adapters::cache::MemoryTierCacheStore::new(
            store,
            std::time::Duration::from_secs(tier),
            config.cache.memory_tier_max_entries.max(1),
        ),
    ))
}

pub(super) async fn create_rate_limit_store(
    config: &AppConfig,
    pool: sqlx::PgPool,
) -> Result<Arc<dyn RateLimitStore>> {
    let store: Arc<dyn RateLimitStore> = match config.cache.cache_type {
        CacheBackend::Postgres => {
            tracing::info!("rate limit store: postgres");
            let store = Arc::new(PgRateLimitStore::new(pool));
            spawn_rate_limit_prune(Arc::clone(&store));
            store
        }
        CacheBackend::Redis => {
            #[cfg(feature = "cache-redis")]
            {
                let url = config.cache.url.as_deref().unwrap_or(DEFAULT_REDIS_URL);
                tracing::info!(url, "rate limit store: redis");
                Arc::new(
                    RedisRateLimitStore::new(url)
                        .await
                        .context("connecting to Redis rate limit store")?,
                )
            }
            #[cfg(not(feature = "cache-redis"))]
            {
                tracing::warn!(
                    "compiled without cache-redis feature; falling back to in-memory rate limit store"
                );
                Arc::new(InMemoryRateLimitStore::new())
            }
        }
        CacheBackend::Memory => Arc::new(InMemoryRateLimitStore::new()),
    };
    Ok(store)
}

pub(super) async fn create_ip_block_store(
    config: &AppConfig,
    pool: sqlx::PgPool,
) -> Result<Arc<dyn IpBlockStore>> {
    let store: Arc<dyn IpBlockStore> = match config.cache.cache_type {
        CacheBackend::Postgres => {
            tracing::info!("ip block store: postgres");
            Arc::new(PgIpBlockStore::new(pool))
        }
        CacheBackend::Redis => {
            #[cfg(feature = "cache-redis")]
            {
                let url = config.cache.url.as_deref().unwrap_or(DEFAULT_REDIS_URL);
                tracing::info!(url, "ip block store: redis");
                Arc::new(
                    RedisIpBlockStore::new(url)
                        .await
                        .context("connecting to Redis ip block store")?,
                )
            }
            #[cfg(not(feature = "cache-redis"))]
            {
                tracing::warn!(
                    "compiled without cache-redis feature; falling back to in-memory ip block store"
                );
                Arc::new(InMemoryIpBlockStore::new())
            }
        }
        CacheBackend::Memory => Arc::new(InMemoryIpBlockStore::new()),
    };
    Ok(store)
}

/// User blocks always use Postgres when available (in-memory in dev/test without a DB).
pub(super) fn create_user_block_repository(
    repo: &Arc<batlehub_adapters::db::PgPackageRepository>,
) -> Arc<dyn UserBlockRepository> {
    tracing::info!("user block repository: postgres");
    Arc::new(PgUserBlockRepository::new(repo.pool()).with_read_caches(repo.read_caches()))
}

pub(super) async fn create_banner_store(
    config: &AppConfig,
    pool: sqlx::PgPool,
) -> Result<Arc<dyn BannerPort>> {
    let store: Arc<dyn BannerPort> = match config.cache.cache_type {
        CacheBackend::Postgres => Arc::new(PgBannerStore::new(pool)),
        CacheBackend::Redis => {
            #[cfg(feature = "cache-redis")]
            {
                let url = config.cache.url.as_deref().unwrap_or(DEFAULT_REDIS_URL);
                Arc::new(
                    RedisBannerStore::new(url)
                        .await
                        .context("connecting to Redis banner store")?,
                )
            }
            #[cfg(not(feature = "cache-redis"))]
            Arc::new(InMemoryBannerStore::new())
        }
        CacheBackend::Memory => Arc::new(InMemoryBannerStore::new()),
    };
    Ok(store)
}

pub(super) async fn create_warm_coordinator(
    config: &AppConfig,
) -> Result<Arc<dyn batlehub_core::ports::WarmCoordinator>> {
    use batlehub_core::ports::NoopWarmCoordinator;

    let coordinator: Arc<dyn batlehub_core::ports::WarmCoordinator> = match config.cache.cache_type
    {
        CacheBackend::Redis => {
            #[cfg(feature = "cache-redis")]
            {
                let url = config.cache.url.as_deref().unwrap_or(DEFAULT_REDIS_URL);
                tracing::info!(url, "warm-up coordinator: redis");
                Arc::new(
                    batlehub_adapters::cache::RedisWarmCoordinator::new(url)
                        .await
                        .context("connecting to Redis warm coordinator")?,
                )
            }
            #[cfg(not(feature = "cache-redis"))]
            {
                tracing::warn!(
                    "compiled without cache-redis feature; warm-up coordination disabled"
                );
                Arc::new(NoopWarmCoordinator)
            }
        }
        CacheBackend::Postgres | CacheBackend::Memory => Arc::new(NoopWarmCoordinator),
    };
    Ok(coordinator)
}

pub(super) fn create_notification_store(pool: sqlx::PgPool) -> Arc<dyn NotificationPort> {
    Arc::new(PgNotificationStore::new(pool))
}

pub(super) fn build_notification_service(
    notification_store: Arc<dyn NotificationPort>,
    notifications_config: &Option<batlehub_config::schema::NotificationsConfig>,
) -> Option<Arc<batlehub_web::services::NotificationService>> {
    let explicitly_disabled = notifications_config
        .as_ref()
        .map(|nc| !nc.enabled)
        .unwrap_or(false);
    if explicitly_disabled {
        return None;
    }
    let effective = notifications_config.as_ref().cloned().unwrap_or_default();
    Some(Arc::new(batlehub_web::services::NotificationService::new(
        notification_store,
        &effective,
    )))
}

pub(super) fn build_sbom_service(pool: sqlx::PgPool) -> Result<Arc<SbomService>> {
    use batlehub_adapters::db::PgSbomRepository;

    let sbom_repo: Arc<dyn SbomRepository> = Arc::new(PgSbomRepository::new(pool));
    #[cfg(feature = "sbom")]
    let sbom_extractor: Option<Arc<dyn batlehub_core::ports::SbomExtractor>> =
        Some(Arc::new(batlehub_adapters::sbom::ArchiveSbomExtractor));
    #[cfg(not(feature = "sbom"))]
    let sbom_extractor: Option<Arc<dyn batlehub_core::ports::SbomExtractor>> = None;

    let sbom_http = reqwest::Client::builder()
        .user_agent("batlehub/sbom")
        .build()
        .context("building SBOM HTTP client")?;
    Ok(Arc::new(SbomService::new(
        sbom_repo,
        sbom_extractor,
        Some(Arc::new(HttpSbomFetcher::new(sbom_http))),
    )))
}

// ── Store construction ────────────────────────────────────────────────────────

/// Every database-backed store `main` wires into the services, by name.
pub(super) struct Stores {
    pub cache: Arc<dyn CacheStore>,
    pub rate_limit_store: Arc<dyn RateLimitStore>,
    pub stats_history: Arc<dyn batlehub_core::ports::StatsHistoryRepository>,
    pub artifact_meta: Arc<PgArtifactMetaRepository>,
    pub vuln_repo: Arc<dyn VulnerabilityRepository>,
    pub local_registry_backend: Arc<PostgresLocalRegistry>,
    pub quota_svc: Arc<QuotaService>,
    pub beta_channel_store: Arc<dyn BetaChannelPort>,
    pub grant_repo: Option<Arc<dyn batlehub_core::ports::GrantRepository>>,
    pub ownership_store: Arc<dyn batlehub_core::ports::OwnershipPort>,
    pub signing_key_store: Arc<dyn batlehub_core::ports::SigningKeyPort>,
    pub team_namespace_store: Arc<dyn batlehub_core::ports::TeamNamespacePort>,
    /// RFC 0015-bis: organisations, and the role-grant snapshot built from them.
    pub org_store: Arc<dyn batlehub_core::ports::OrganisationPort>,
    pub org_grants: Arc<batlehub_core::services::org_grants::OrgGrants>,
    pub policy_repo: Arc<dyn batlehub_core::ports::PolicyRepository>,
    pub sbom_repo: Arc<dyn batlehub_core::ports::SbomRepository>,
    pub forge_stores: crate::hot_config::ForgeStores,
    pub advisory_repo: Arc<dyn batlehub_core::ports::AdvisoryRepository>,
    pub air_gap_stores: crate::hot_config::AirGapStores,
    pub import_history: Arc<dyn batlehub_core::ports::ImportHistory>,
    pub security_stores: crate::hot_config::SecurityStores,
}

/// Build the stores, and start the two samplers that watch them, in the order
/// `main` used to do inline.
pub(super) async fn build_stores(
    config: &AppConfig,
    repo: &Arc<batlehub_adapters::db::PgPackageRepository>,
) -> Result<Stores> {
    let cache = create_cache_store(config, repo.pool()).await?;

    let rate_limit_store = create_rate_limit_store(config, repo.pool()).await?;

    // Shared between the hourly rollup writer and the admin read endpoint, so
    // both sides of the series are the same table.
    let stats_history: Arc<dyn batlehub_core::ports::StatsHistoryRepository> = Arc::new(
        batlehub_adapters::db::PgStatsHistoryRepository::new(repo.pool()),
    );
    let artifact_meta = Arc::new(PgArtifactMetaRepository::new(repo.pool()));
    let vuln_repo: Arc<dyn VulnerabilityRepository> =
        Arc::new(PgVulnerabilityRepository::new(repo.pool()));
    let local_registry_backend = Arc::new(PostgresLocalRegistry::new(repo.pool()));
    spawn_pending_publish_cleanup(Arc::clone(&local_registry_backend));
    let quota_svc = Arc::new(crate::builders::build_quota_service(
        repo.pool(),
        &config.registries,
    ));
    spawn_quota_gauge_sampler(Arc::clone(&quota_svc));
    let beta_channel_store: Arc<dyn BetaChannelPort> =
        Arc::new(PgBetaChannelStore::new(repo.pool()));
    // RFC 0015 §6.3 — the package and version grant tiers.
    let grant_repo: Option<Arc<dyn batlehub_core::ports::GrantRepository>> =
        Some(Arc::new(PgGrantRepository::new(repo.pool())));
    // RFC 0015 §10 rule 9 — ownership *is* a package-tier grant, so the store
    // that records it writes both. Wrapped here rather than at each caller
    // because ownership changes through five doors and four of them used to
    // write only `package_owners`; see `OwnershipGrants`.
    let ownership_store = {
        let inner = Arc::new(PgOwnershipStore::new(repo.pool()))
            as Arc<dyn batlehub_core::ports::OwnershipPort>;
        match grant_repo.clone() {
            Some(grants) => {
                batlehub_core::services::ownership_grants::OwnershipGrants::wrap(inner, grants)
            }
            None => inner,
        }
    };
    // RFC 0015 §4.2 — the GPG keys a Terraform namespace signs its providers
    // with. Absent, the download response serves the empty list it always did.
    let signing_key_store: Arc<dyn batlehub_core::ports::SigningKeyPort> =
        Arc::new(batlehub_adapters::db::PgSigningKeyStore::new(repo.pool()));
    let team_namespace_store: Arc<dyn batlehub_core::ports::TeamNamespacePort> =
        Arc::new(PgTeamNamespaceStore::new(repo.pool()).with_read_caches(repo.read_caches()));
    let org_store: Arc<dyn batlehub_core::ports::OrganisationPort> =
        Arc::new(batlehub_adapters::db::PgOrganisationStore::new(repo.pool()));
    let org_grants = batlehub_core::services::org_grants::OrgGrants::new();
    // RFC 0015 §6.3 — the package and version policy tiers, the twin of
    // `grant_repo` above for the five policies that compose deepest-wins.
    let policy_repo: Arc<dyn batlehub_core::ports::PolicyRepository> =
        Arc::new(batlehub_adapters::db::PgPolicyRepository::new(repo.pool()));

    // Built before the hot bundle because `license_gate` reads the recorded
    // licence through it; `build_sbom_service` below wraps the same repository.
    let sbom_repo: Arc<dyn batlehub_core::ports::SbomRepository> =
        Arc::new(batlehub_adapters::db::PgSbomRepository::new(repo.pool()));
    // RFC 0019 §5.2 — where forge refs are remembered and the rate-limit
    // budget the forge clients share. In the database because it is the one
    // store every deployment has, and because the budget only means something
    // if every process on the token reads the same row.
    let forge_stores = crate::hot_config::ForgeStores {
        ref_resolutions: Some(Arc::new(
            batlehub_adapters::db::PgRefResolutionRepository::new(repo.pool()),
        )),
        rate_limit_budget: Some(Arc::new(batlehub_adapters::db::PgRateLimitBudget::new(
            repo.pool(),
        ))),
        artifact_meta: Some(
            Arc::clone(&artifact_meta) as Arc<dyn batlehub_core::ports::ArtifactCacheMeta>
        ),
        // Set by `main`, which knows the replica's name.
        huggingface_tree_index: None,
        // Hosted commits are published data, not a cache: always the
        // database, unlike the tree index above.
        huggingface_hosted: Some(Arc::new(
            batlehub_adapters::db::PgHuggingfaceRepoStore::new(repo.pool()),
        )),
    };
    // RFC 0018 §6.3 — verdicts, the leased scan queue and worker heartbeats,
    // all in PostgreSQL: the one store every deployment has, and the only
    // thing the proxy and worker roles share.
    // RFC 0002 (recast): pushed flags and the exposure report's scan state.
    let advisory_repo: Arc<dyn batlehub_core::ports::AdvisoryRepository> = Arc::new(
        batlehub_adapters::db::PgAdvisoryRepository::new(repo.pool())
            .with_read_caches(repo.read_caches()),
    );
    // RFC 0008 §6.3 — the miss log. Always wired: a connected instance
    // records nothing because nothing refuses, and an instance that later
    // turns the mode on has the table already.
    let air_gap_stores = crate::hot_config::AirGapStores {
        miss_recorder: Some(Arc::new(batlehub_adapters::db::PgMissRecorder::new(
            repo.pool(),
        ))),
        bundle_history: Some(Arc::new(batlehub_adapters::db::PgBundleHistory::new(
            repo.pool(),
        ))),
    };
    // RFC 0021 §6.5: the console's "last run". Always constructed, like the
    // air-gap stores above and for the same reason — the table exists whether
    // or not any `[[release_imports]]` is configured, and one that is added
    // later has its history from the first run rather than from the next
    // restart.
    let import_history: Arc<dyn batlehub_core::ports::ImportHistory> = Arc::new(
        batlehub_adapters::db::release_import::PgImportHistory::new(repo.pool()),
    );

    let security_stores = crate::hot_config::SecurityStores {
        advisories: Some(Arc::clone(&advisory_repo)),
        verdicts: Some(Arc::new(batlehub_adapters::db::PgVerdictRepository::new(
            repo.pool(),
        ))),
        queue: Some(Arc::new(batlehub_adapters::db::PgScanQueue::new(
            repo.pool(),
        ))),
        workers: Some(Arc::new(batlehub_adapters::db::PgWorkerRegistry::new(
            repo.pool(),
        ))),
        scanner_status: Some(Arc::new(
            batlehub_adapters::db::PgScannerStatusRepository::new(repo.pool()),
        )),
        security_daily: Some(Arc::new(
            batlehub_adapters::db::PgSecurityDailyRepository::new(repo.pool()),
        )),
        // RFC 0014: only when the audit is on. Absent, the presence scanner is
        // not built and the eviction hold holds nothing — the pre-0014 tree.
        upstream_status: config.upstream_audit.enabled.then(|| {
            Arc::new(batlehub_adapters::db::PgUpstreamStatusStore::new(
                repo.pool(),
            )) as Arc<dyn batlehub_core::ports::UpstreamStatusPort>
        }),
        // The config `initialize_auth_providers` read above; `[auth]` is
        // restart-only, so a reload keeps these.
        plain_static_tokens: Arc::new(config.plain_static_tokens()),
        scanner_kinds: Arc::new(crate::setup::scanner_kinds(config)),
    };

    Ok(Stores {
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
        forge_stores,
        advisory_repo,
        air_gap_stores,
        import_history,
        security_stores,
    })
}

#[cfg(test)]
mod quota_gauge_tests {
    use super::*;
    use batlehub_core::ports::QuotaUsage;

    fn usage(user: &str, registry: &str, bytes: u64) -> QuotaUsage {
        QuotaUsage {
            user_id: user.to_owned(),
            registry: registry.to_owned(),
            bytes_published: bytes,
            packages_count: 1,
        }
    }

    #[test]
    fn quota_usage_is_summed_per_registry_and_keeps_the_largest_publisher() {
        let by_registry = quota_usage_by_registry(&[
            usage("alice@example.com", "npm", 30),
            usage("bob@example.com", "npm", 50),
            usage("alice@example.com", "pypi", 7),
        ]);
        assert_eq!(
            by_registry.into_iter().collect::<Vec<_>>(),
            vec![
                (
                    "npm".to_owned(),
                    RegistryQuotaUsage {
                        total: 80,
                        largest: 50
                    }
                ),
                (
                    "pypi".to_owned(),
                    RegistryQuotaUsage {
                        total: 7,
                        largest: 7
                    }
                ),
            ]
        );
    }
}
