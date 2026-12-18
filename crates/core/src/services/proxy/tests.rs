use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use futures::stream;

use std::time::Duration;

use super::*;
use crate::entities::{
    AccessEvent, AccessResult, EventFilter, Identity, PackageFilter, PackageId, PackageMetadata,
    PackageStatus, PackageSummary,
};
use crate::ports::ByteStream;
use crate::ports::{
    ArtifactCacheMeta, ArtifactMeta, ArtifactMetaRecord, CacheStore, FetchedArtifact,
    PackageRepository, RegistryClient, StorageBackend, StorageMeta, StoredArtifact,
};
use crate::services::hot_config::{new_hot_lock, HotConfig, RegistryPolicy};
use crate::services::metrics::ProxyMetrics;

fn make_hot(
    registry_name: &str,
    client: Arc<dyn RegistryClient>,
    policy: RegistryPolicy,
    max_bytes: Option<u64>,
) -> crate::services::hot_config::HotConfigLock {
    let mut registries = HashMap::new();
    registries.insert(registry_name.to_owned(), client);
    let mut policies = HashMap::new();
    policies.insert(registry_name.to_owned(), Arc::new(policy));
    new_hot_lock(HotConfig {
        registries,
        policies,
        max_artifact_size_bytes: max_bytes,
        ..Default::default()
    })
}

fn empty_hot(
    registry_name: &str,
    client: Arc<dyn RegistryClient>,
) -> crate::services::hot_config::HotConfigLock {
    let mut registries = HashMap::new();
    registries.insert(registry_name.to_owned(), client);
    new_hot_lock(HotConfig {
        registries,
        policies: HashMap::new(),
        ..Default::default()
    })
}

// ── Minimal in-memory mocks ───────────────────────────────────────────────

struct NoopArtifactMeta;
impl NoopArtifactMeta {
    fn arc() -> Arc<dyn ArtifactCacheMeta> {
        Arc::new(Self)
    }
}
#[async_trait]
impl ArtifactCacheMeta for NoopArtifactMeta {
    async fn record_artifact(&self, _rec: ArtifactMetaRecord<'_>) -> Result<(), CoreError> {
        Ok(())
    }
    async fn get_artifact_checksum(&self, _key: &str) -> Result<Option<String>, CoreError> {
        Ok(None)
    }
    async fn touch_artifact(&self, _key: &str) -> Result<(), CoreError> {
        Ok(())
    }
    async fn is_artifact_expired(
        &self,
        _key: &str,
        _older_than: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, CoreError> {
        Ok(false)
    }
    async fn delete_artifact_meta(&self, _key: &str) -> Result<(), CoreError> {
        Ok(())
    }
}

/// Records `record_artifact` and `touch_artifact` calls; returns configurable
/// expired-artifact list from `list_expired_by_ttl`.
struct SpyArtifactMeta {
    recorded: Mutex<Vec<String>>,
    touched: Mutex<Vec<String>>,
    expired: Mutex<Vec<ArtifactMeta>>,
    checksums: Mutex<HashMap<String, String>>,
    fail_checksum_lookup: std::sync::atomic::AtomicBool,
}
impl SpyArtifactMeta {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            recorded: Mutex::new(vec![]),
            touched: Mutex::new(vec![]),
            expired: Mutex::new(vec![]),
            checksums: Mutex::new(HashMap::new()),
            fail_checksum_lookup: std::sync::atomic::AtomicBool::new(false),
        })
    }
    fn with_expired(expired: Vec<ArtifactMeta>) -> Arc<Self> {
        Arc::new(Self {
            recorded: Mutex::new(vec![]),
            touched: Mutex::new(vec![]),
            expired: Mutex::new(expired),
            checksums: Mutex::new(HashMap::new()),
            fail_checksum_lookup: std::sync::atomic::AtomicBool::new(false),
        })
    }
    /// Make `get_artifact_checksum` return an error, simulating a transient
    /// metadata-store failure (used to assert the re-serve path fails closed).
    fn fail_checksum_lookups(&self) {
        self.fail_checksum_lookup
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn recorded_keys(&self) -> Vec<String> {
        self.recorded.lock().unwrap().clone()
    }
    fn touched_keys(&self) -> Vec<String> {
        self.touched.lock().unwrap().clone()
    }
}
#[async_trait]
impl ArtifactCacheMeta for SpyArtifactMeta {
    async fn record_artifact(&self, rec: ArtifactMetaRecord<'_>) -> Result<(), CoreError> {
        self.recorded.lock().unwrap().push(rec.key.to_owned());
        if let Some(c) = rec.checksum {
            self.checksums
                .lock()
                .unwrap()
                .insert(rec.key.to_owned(), c.to_owned());
        }
        Ok(())
    }
    async fn get_artifact_checksum(&self, key: &str) -> Result<Option<String>, CoreError> {
        if self
            .fail_checksum_lookup
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(CoreError::Storage("checksum lookup failed".into()));
        }
        Ok(self.checksums.lock().unwrap().get(key).cloned())
    }
    async fn touch_artifact(&self, key: &str) -> Result<(), CoreError> {
        self.touched.lock().unwrap().push(key.to_owned());
        Ok(())
    }
    async fn is_artifact_expired(
        &self,
        key: &str,
        older_than: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, CoreError> {
        // If the key has been "recorded" (has metadata) and is NOT explicitly in the
        // expired list, treat it as fresh.  If no metadata has been recorded, treat
        // it as expired (matches PgArtifactMetaRepository semantics: missing row → expired).
        let recorded = self.recorded.lock().unwrap();
        let expired = self.expired.lock().unwrap();
        let has_meta =
            recorded.contains(&key.to_owned()) || expired.iter().any(|m| m.artifact_key == key);
        if !has_meta {
            return Ok(true);
        }
        let is_expired = expired
            .iter()
            .any(|m| m.artifact_key == key && m.cached_at < older_than);
        Ok(is_expired)
    }
    async fn delete_artifact_meta(&self, _: &str) -> Result<(), CoreError> {
        Ok(())
    }
}

struct TestCacheStore {
    data: Mutex<HashMap<String, crate::ports::CacheEntry>>,
}

impl TestCacheStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(HashMap::new()),
        })
    }

    fn seed_expired(&self, key: &str, metadata: PackageMetadata) {
        let entry = crate::ports::CacheEntry {
            metadata,
            cached_at: Utc::now() - chrono::Duration::hours(2),
            expires_at: Some(Utc::now() - chrono::Duration::hours(1)),
        };
        self.data.lock().unwrap().insert(key.to_owned(), entry);
    }
}

#[async_trait]
impl CacheStore for TestCacheStore {
    async fn get(&self, key: &str) -> Result<Option<crate::ports::CacheEntry>, CoreError> {
        let map = self.data.lock().unwrap();
        Ok(map.get(key).filter(|e| !e.is_expired()).cloned())
    }
    async fn set(
        &self,
        key: &str,
        mut entry: crate::ports::CacheEntry,
        ttl: Option<std::time::Duration>,
    ) -> Result<(), CoreError> {
        if let Some(ttl) = ttl {
            entry.expires_at =
                Some(Utc::now() + chrono::Duration::from_std(ttl).unwrap_or_default());
        }
        self.data.lock().unwrap().insert(key.to_owned(), entry);
        Ok(())
    }
    async fn invalidate(&self, key: &str) -> Result<(), CoreError> {
        self.data.lock().unwrap().remove(key);
        Ok(())
    }
    async fn get_stale(&self, key: &str) -> Result<Option<crate::ports::CacheEntry>, CoreError> {
        Ok(self.data.lock().unwrap().get(key).cloned())
    }
}

struct SpyRepo {
    events: Mutex<Vec<AccessEvent>>,
    /// How many events had been recorded at the last `flush_access_events`.
    flushed: Mutex<usize>,
}

impl SpyRepo {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(vec![]),
            flushed: Mutex::new(0),
        })
    }

    fn events(&self) -> Vec<AccessEvent> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait]
impl PackageRepository for SpyRepo {
    async fn record_access(&self, event: AccessEvent) -> Result<(), CoreError> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
    async fn flush_access_events(&self) {
        *self.flushed.lock().unwrap() = self.events.lock().unwrap().len();
    }
    async fn get_status(&self, _pkg: &PackageId) -> Result<PackageStatus, CoreError> {
        Ok(PackageStatus::Available)
    }
    async fn set_status(&self, _pkg: &PackageId, _status: PackageStatus) -> Result<(), CoreError> {
        Ok(())
    }
    async fn list_packages(
        &self,
        _filter: PackageFilter,
    ) -> Result<Vec<PackageSummary>, CoreError> {
        Ok(vec![])
    }
    async fn count_packages(&self, _filter: PackageFilter) -> Result<u64, CoreError> {
        Ok(0)
    }
    async fn list_events(&self, _filter: EventFilter) -> Result<Vec<AccessEvent>, CoreError> {
        Ok(self.events.lock().unwrap().clone())
    }
    async fn count_events(&self, _filter: EventFilter) -> Result<u64, CoreError> {
        Ok(self.events.lock().unwrap().len() as u64)
    }
    async fn delete_package(&self, _pkg: &PackageId) -> Result<bool, CoreError> {
        Ok(false)
    }
}

struct MemStorage {
    data: Mutex<HashMap<String, Bytes>>,
}

impl MemStorage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(HashMap::new()),
        })
    }
}

#[async_trait]
impl StorageBackend for MemStorage {
    async fn store(&self, key: &str, data: Bytes, _meta: StorageMeta) -> Result<(), CoreError> {
        self.data.lock().unwrap().insert(key.to_owned(), data);
        Ok(())
    }
    async fn retrieve(&self, key: &str) -> Result<Option<StoredArtifact>, CoreError> {
        let lock = self.data.lock().unwrap();
        Ok(lock.get(key).map(|bytes| {
            let b = bytes.clone();
            let s: ByteStream = Box::pin(stream::once(async move { Ok::<Bytes, CoreError>(b) }));
            StoredArtifact {
                stream: s,
                meta: StorageMeta::default(),
            }
        }))
    }
    async fn exists(&self, key: &str) -> Result<bool, CoreError> {
        Ok(self.data.lock().unwrap().contains_key(key))
    }
    async fn delete(&self, key: &str) -> Result<bool, CoreError> {
        Ok(self.data.lock().unwrap().remove(key).is_some())
    }
    async fn delete_by_prefix(&self, prefix: &str) -> Result<usize, CoreError> {
        let mut map = self.data.lock().unwrap();
        let keys: Vec<String> = map
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        let count = keys.len();
        for k in keys {
            map.remove(&k);
        }
        Ok(count)
    }
    async fn stat_by_prefix(&self, prefix: &str) -> Result<(u64, u64), CoreError> {
        let map = self.data.lock().unwrap();
        let (count, bytes) = map
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .fold((0u64, 0u64), |(c, b), (_, v)| (c + 1, b + v.len() as u64));
        Ok((count, bytes))
    }
    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, CoreError> {
        let map = self.data.lock().unwrap();
        Ok(map
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
}

struct FixedRegistry;

#[async_trait]
impl RegistryClient for FixedRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }

    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        Ok(PackageMetadata {
            id: pkg.clone(),
            published_at: Some(Utc::now() - chrono::Duration::days(30)),
            download_url: None,
            checksum: None,
            is_signed: None,
            extra: serde_json::json!({}),
            cache_control: None,
        })
    }

    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        let data = Bytes::from(format!("artifact:{}", pkg.cache_key()));
        Ok(FetchedArtifact {
            stream: Box::pin(stream::once(async move { Ok::<Bytes, CoreError>(data) })),
            cache_control: None,
        })
    }
}

struct DenyRegistry;

#[async_trait]
impl RegistryClient for DenyRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        Ok(PackageMetadata {
            id: pkg.clone(),
            published_at: Some(Utc::now() - chrono::Duration::days(30)),
            download_url: None,
            checksum: None,
            is_signed: None,
            extra: serde_json::json!({}),
            cache_control: None,
        })
    }
    async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        Err(CoreError::Registry("should not be called".into()))
    }
}

struct AlwaysDenyRule;

#[async_trait]
impl crate::rules::Rule for AlwaysDenyRule {
    fn name(&self) -> &str {
        "always_deny"
    }
    async fn evaluate(&self, _ctx: &crate::rules::RuleContext<'_>) -> crate::rules::RuleDecision {
        crate::rules::RuleDecision::Deny {
            reason: "test denial".to_owned(),
        }
    }
}

fn req(registry: &str) -> ProxyRequest {
    ProxyRequest {
        package_id: PackageId::new(registry, "test-pkg", "1.0.0"),
        identity: Identity::anonymous(),
        action: Action::ReleasesRead,
        ip_address: None,
        user_agent: None,
    }
}

fn proxy(
    registry_name: &str,
    client: Arc<dyn RegistryClient>,
    repo: Arc<dyn PackageRepository>,
    rules: Vec<Box<dyn crate::rules::Rule>>,
) -> ProxyService {
    let policy = RegistryPolicy {
        metadata_ttl: None,
        firewall_only: false,
        serve_stale_metadata: false,
        artifact_ttl: None,
        rules,
    };
    ProxyService {
        hot: make_hot(registry_name, client, policy, None),
        storage: MemStorage::new(),
        cache: TestCacheStore::new(),
        repo,
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn unknown_registry_returns_error() {
    let svc = proxy("npm", Arc::new(FixedRegistry), SpyRepo::new(), vec![]);
    let result = svc.handle(req("unknown")).await;
    assert!(matches!(result, Err(CoreError::UnknownRegistry(_))));
}

#[tokio::test]
async fn rejects_path_traversal_in_coordinate() {
    let svc = proxy("npm", Arc::new(FixedRegistry), SpyRepo::new(), vec![]);

    // `..` in the name escapes the storage root once interpolated into the cache
    // key — the edge chokepoint must reject it before any cache/storage access.
    let bad_name = ProxyRequest {
        package_id: PackageId::new("npm", "../../../../etc/passwd", "1.0.0"),
        identity: Identity::anonymous(),
        action: Action::ReleasesRead,
        ip_address: None,
        user_agent: None,
    };
    assert!(
        matches!(svc.handle(bad_name).await, Err(CoreError::InvalidInput(_))),
        "traversal in name must be rejected"
    );

    // ...and in the version segment...
    let bad_version = ProxyRequest {
        package_id: PackageId::new("npm", "test-pkg", "../../etc"),
        identity: Identity::anonymous(),
        action: Action::ReleasesRead,
        ip_address: None,
        user_agent: None,
    };
    assert!(
        matches!(
            svc.handle(bad_version).await,
            Err(CoreError::InvalidInput(_))
        ),
        "traversal in version must be rejected"
    );

    // ...and in the sub-artifact.
    let bad_artifact = ProxyRequest {
        package_id: PackageId::new("npm", "test-pkg", "1.0.0").with_artifact("../evil"),
        identity: Identity::anonymous(),
        action: Action::SourceRead,
        ip_address: None,
        user_agent: None,
    };
    assert!(
        matches!(
            svc.handle(bad_artifact).await,
            Err(CoreError::InvalidInput(_))
        ),
        "traversal in artifact must be rejected"
    );
}

#[tokio::test]
async fn metadata_cache_miss_then_hit() {
    let repo = SpyRepo::new();
    let cache = TestCacheStore::new();
    let svc = ProxyService {
        hot: make_hot(
            "npm",
            Arc::new(FixedRegistry),
            RegistryPolicy {
                metadata_ttl: Some(Duration::from_secs(300)),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![],
            },
            None,
        ),
        storage: MemStorage::new(),
        cache: cache.clone(),
        repo: repo.clone(),
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let cache_key = format!("meta:{}", req("npm").package_id.cache_key());

    // First call: cache miss — metadata is fetched and stored
    assert!(cache.get(&cache_key).await.unwrap().is_none());
    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
    assert!(
        cache.get(&cache_key).await.unwrap().is_some(),
        "metadata should be cached after first call"
    );

    // Second call: cache hit — lines 86-87 are exercised
    let resp2 = svc.handle(req("npm")).await.unwrap();
    assert!(
        matches!(resp2, ProxyResponse::Stream(_)),
        "second call must still return Stream"
    );
}

#[tokio::test]
async fn rule_denial_returns_denied_and_records_event() {
    let repo = SpyRepo::new();
    let svc = proxy(
        "npm",
        Arc::new(DenyRegistry),
        repo.clone(),
        vec![Box::new(AlwaysDenyRule)],
    );

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(
        matches!(resp, ProxyResponse::Denied { reason, .. } if reason == "test denial"),
        "expected Denied response"
    );
    let events = repo.events();
    assert_eq!(events.len(), 1, "one denied event should be recorded");
    assert!(matches!(events[0].result, AccessResult::Denied { .. }));
}

#[tokio::test]
async fn artifact_cache_hit_returns_stored_bytes() {
    let storage = MemStorage::new();
    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let artifact_key = format!("artifact:{}", pkg.cache_key());
    // Pre-populate storage
    storage
        .store(
            &artifact_key,
            Bytes::from("cached!"),
            StorageMeta::default(),
        )
        .await
        .unwrap();

    let repo = SpyRepo::new();
    let svc = ProxyService {
        hot: make_hot(
            "npm",
            Arc::new(FixedRegistry),
            RegistryPolicy {
                metadata_ttl: None,
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![],
            },
            None,
        ),
        storage: storage.clone(),
        cache: TestCacheStore::new(),
        repo: repo.clone(),
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
    // Access event should be recorded for the cache hit
    assert!(!repo.events().is_empty(), "access event should be recorded");
}

#[tokio::test]
async fn artifact_cache_miss_fetches_from_upstream() {
    let repo = SpyRepo::new();
    let svc = proxy("npm", Arc::new(FixedRegistry), repo.clone(), vec![]);

    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let artifact_key = format!("artifact:{}", pkg.cache_key());

    // Storage is empty — must fetch from upstream
    assert!(!svc.storage.exists(&artifact_key).await.unwrap());

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));

    // Artifact should now be stored
    assert!(
        svc.storage.exists(&artifact_key).await.unwrap(),
        "artifact should be stored after fetch"
    );
    assert!(!repo.events().is_empty(), "access event should be recorded");
    // The status row the catalogue lists this package from is written by the
    // access event, which Postgres batches: unflushed, the console's Fetch
    // answered 200 while the upstream search still said `already_cached: false`.
    assert_eq!(
        *repo.flushed.lock().unwrap(),
        repo.events().len(),
        "the first cache write must flush its access event before answering"
    );
}

#[tokio::test]
async fn payload_too_large_returns_error() {
    let repo = SpyRepo::new();
    let svc = ProxyService {
        hot: make_hot(
            "npm",
            Arc::new(FixedRegistry),
            RegistryPolicy {
                metadata_ttl: None,
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![],
            },
            Some(5), // FixedRegistry sends >5 bytes
        ),
        storage: MemStorage::new(),
        cache: TestCacheStore::new(),
        repo: repo.clone(),
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let result = svc.handle(req("npm")).await;
    assert!(matches!(result, Err(CoreError::PayloadTooLarge(_))));
}

#[tokio::test]
async fn unused_registry_id_in_policies_does_not_panic() {
    let repo = SpyRepo::new();
    // no policy for "npm" — should use empty rule set
    let svc = ProxyService {
        hot: empty_hot("npm", Arc::new(FixedRegistry)),
        storage: MemStorage::new(),
        cache: TestCacheStore::new(),
        repo: repo.clone(),
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
}

#[tokio::test]
async fn firewall_only_streams_without_storing() {
    let storage = MemStorage::new();
    let repo = SpyRepo::new();
    let svc = ProxyService {
        hot: make_hot(
            "npm",
            Arc::new(FixedRegistry),
            RegistryPolicy {
                metadata_ttl: None,
                firewall_only: true,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![],
            },
            None,
        ),
        storage: storage.clone(),
        cache: TestCacheStore::new(),
        repo: repo.clone(),
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let artifact_key = format!("artifact:{}", pkg.cache_key());

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
    assert!(
        !storage.exists(&artifact_key).await.unwrap(),
        "firewall-only: artifact must not be stored"
    );
    assert!(!repo.events().is_empty(), "access event should be recorded");
}

struct UnavailableRegistry;

#[async_trait]
impl RegistryClient for UnavailableRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, _pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        Err(CoreError::Registry("upstream down".into()))
    }
    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        let data = Bytes::from(format!("artifact:{}", pkg.cache_key()));
        Ok(FetchedArtifact {
            stream: Box::pin(stream::once(async move { Ok::<Bytes, CoreError>(data) })),
            cache_control: None,
        })
    }
}

fn proxy_with_stale(
    client: Arc<dyn RegistryClient>,
    repo: Arc<dyn PackageRepository>,
    cache: Arc<dyn CacheStore>,
    serve_stale: bool,
) -> ProxyService {
    ProxyService {
        hot: make_hot(
            "npm",
            client,
            RegistryPolicy {
                metadata_ttl: Some(Duration::from_secs(300)),
                firewall_only: false,
                serve_stale_metadata: serve_stale,
                artifact_ttl: None,
                rules: vec![],
            },
            None,
        ),
        storage: MemStorage::new(),
        cache,
        repo,
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    }
}

#[tokio::test]
async fn stale_metadata_served_when_upstream_unavailable() {
    let repo = SpyRepo::new();
    let cache = TestCacheStore::new();
    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let cache_key = format!("meta:{}", pkg.cache_key());
    let stale_meta = PackageMetadata {
        id: pkg.clone(),
        published_at: Some(Utc::now() - chrono::Duration::days(10)),
        download_url: None,
        checksum: None,
        is_signed: None,
        extra: serde_json::json!({}),
        cache_control: None,
    };
    cache.seed_expired(&cache_key, stale_meta);

    let svc = proxy_with_stale(Arc::new(UnavailableRegistry), repo.clone(), cache, true);
    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(
        matches!(resp, ProxyResponse::Stream(_)),
        "stale fallback should succeed"
    );
    assert!(
        repo.events()
            .iter()
            .all(|e| !matches!(e.result, AccessResult::ProxyError { .. })),
        "no proxy_error should be recorded when stale metadata is served"
    );
}

#[tokio::test]
async fn stale_not_used_when_serve_stale_false() {
    let repo = SpyRepo::new();
    let cache = TestCacheStore::new();
    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let cache_key = format!("meta:{}", pkg.cache_key());
    let stale_meta = PackageMetadata {
        id: pkg.clone(),
        published_at: Some(Utc::now() - chrono::Duration::days(10)),
        download_url: None,
        checksum: None,
        is_signed: None,
        extra: serde_json::json!({}),
        cache_control: None,
    };
    cache.seed_expired(&cache_key, stale_meta);

    let svc = proxy_with_stale(Arc::new(UnavailableRegistry), repo.clone(), cache, false);
    let result = svc.handle(req("npm")).await;
    assert!(
        matches!(result, Err(CoreError::Registry(_))),
        "should propagate the upstream error"
    );
    assert!(
        repo.events()
            .iter()
            .any(|e| matches!(e.result, AccessResult::ProxyError { .. })),
        "proxy_error must be recorded"
    );
}

/// A cache store whose every read fails, as while Redis restarts.
struct FailingCacheStore;

#[async_trait]
impl CacheStore for FailingCacheStore {
    async fn get(&self, _: &str) -> Result<Option<crate::ports::CacheEntry>, CoreError> {
        Err(CoreError::Cache("connection refused".into()))
    }
    async fn set(
        &self,
        _: &str,
        _: crate::ports::CacheEntry,
        _: Option<std::time::Duration>,
    ) -> Result<(), CoreError> {
        Ok(())
    }
    async fn invalidate(&self, _: &str) -> Result<(), CoreError> {
        Ok(())
    }
    async fn get_stale(&self, _: &str) -> Result<Option<crate::ports::CacheEntry>, CoreError> {
        Err(CoreError::Cache("connection refused".into()))
    }
}

#[tokio::test]
async fn a_failing_cache_read_is_a_miss_not_a_failed_request() {
    let svc = proxy_with_stale(
        Arc::new(FixedRegistry),
        SpyRepo::new(),
        Arc::new(FailingCacheStore),
        true,
    );
    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
}

#[tokio::test]
async fn a_failing_stale_read_answers_the_upstreams_error() {
    let svc = proxy_with_stale(
        Arc::new(UnavailableRegistry),
        SpyRepo::new(),
        Arc::new(FailingCacheStore),
        true,
    );
    let result = svc.handle(req("npm")).await;
    assert!(matches!(result, Err(CoreError::Registry(_))));
}

#[tokio::test]
async fn cold_start_with_upstream_down_returns_error() {
    let repo = SpyRepo::new();
    let cache = TestCacheStore::new(); // empty — no stale entry

    let svc = proxy_with_stale(Arc::new(UnavailableRegistry), repo.clone(), cache, true);
    let result = svc.handle(req("npm")).await;
    assert!(
        matches!(result, Err(CoreError::Registry(_))),
        "no stale entry + upstream down must return error"
    );
}

#[tokio::test]
async fn not_found_from_upstream_is_not_stale_eligible() {
    struct NotFoundRegistry;
    #[async_trait]
    impl RegistryClient for NotFoundRegistry {
        fn registry_type(&self) -> &str {
            "test"
        }
        async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
            Err(CoreError::NotFound(pkg.name.clone()))
        }
        async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
            Err(CoreError::NotFound("no artifact".into()))
        }
    }

    let repo = SpyRepo::new();
    let cache = TestCacheStore::new();
    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let cache_key = format!("meta:{}", pkg.cache_key());
    let stale_meta = PackageMetadata {
        id: pkg.clone(),
        published_at: Some(Utc::now() - chrono::Duration::days(10)),
        download_url: None,
        checksum: None,
        is_signed: None,
        extra: serde_json::json!({}),
        cache_control: None,
    };
    cache.seed_expired(&cache_key, stale_meta);

    let svc = proxy_with_stale(Arc::new(NotFoundRegistry), repo.clone(), cache, true);
    let result = svc.handle(req("npm")).await;
    assert!(
        matches!(result, Err(CoreError::NotFound(_))),
        "NotFound must not fall back to stale"
    );
}

// ── Cache-Control and ArtifactMeta integration tests ─────────────────────

struct NoStoreMetaRegistry;

#[async_trait]
impl RegistryClient for NoStoreMetaRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        Ok(PackageMetadata {
            id: pkg.clone(),
            published_at: Some(Utc::now() - chrono::Duration::days(1)),
            download_url: None,
            checksum: None,
            is_signed: None,
            extra: serde_json::json!({}),
            cache_control: Some("no-store".to_owned()),
        })
    }
    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        let data = Bytes::from(format!("artifact:{}", pkg.cache_key()));
        Ok(FetchedArtifact {
            stream: Box::pin(stream::once(async move { Ok::<Bytes, CoreError>(data) })),
            cache_control: None,
        })
    }
}

#[derive(Default)]
struct NoStoreArtifactRegistry {
    fetches: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl RegistryClient for NoStoreArtifactRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        Ok(PackageMetadata {
            id: pkg.clone(),
            published_at: Some(Utc::now() - chrono::Duration::days(1)),
            download_url: None,
            checksum: None,
            is_signed: None,
            extra: serde_json::json!({}),
            cache_control: None,
        })
    }
    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        self.fetches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let data = Bytes::from(format!("artifact:{}", pkg.cache_key()));
        Ok(FetchedArtifact {
            stream: Box::pin(stream::once(async move { Ok::<Bytes, CoreError>(data) })),
            cache_control: Some("no-store".to_owned()),
        })
    }
}

#[tokio::test]
async fn metadata_no_store_skips_cache() {
    let repo = SpyRepo::new();
    let cache = TestCacheStore::new();
    let svc = ProxyService {
        hot: make_hot(
            "npm",
            Arc::new(NoStoreMetaRegistry),
            RegistryPolicy {
                metadata_ttl: Some(Duration::from_secs(300)),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![],
            },
            None,
        ),
        storage: MemStorage::new(),
        cache: cache.clone(),
        repo,
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let cache_key = format!("meta:{}", req("npm").package_id.cache_key());
    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(
        matches!(resp, ProxyResponse::Stream(_)),
        "response must still be a stream"
    );
    assert!(
        cache.get(&cache_key).await.unwrap().is_none(),
        "metadata must NOT be cached when upstream returns Cache-Control: no-store"
    );
}

#[tokio::test]
async fn artifact_no_store_skips_storage() {
    let repo = SpyRepo::new();
    let storage = MemStorage::new();
    let svc = ProxyService {
        hot: empty_hot("npm", Arc::new(NoStoreArtifactRegistry::default())),
        storage: storage.clone(),
        cache: TestCacheStore::new(),
        repo,
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let artifact_key = format!("artifact:{}", pkg.cache_key());

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(
        matches!(resp, ProxyResponse::Stream(_)),
        "response must still be a stream"
    );
    assert!(
        !storage.exists(&artifact_key).await.unwrap(),
        "artifact must NOT be stored when upstream returns Cache-Control: no-store"
    );
}

#[tokio::test]
async fn a_no_store_artifact_is_fetched_once_for_the_request_that_started_the_fill() {
    let client = Arc::new(NoStoreArtifactRegistry::default());
    let svc = proxy(
        "npm",
        Arc::clone(&client) as Arc<dyn RegistryClient>,
        SpyRepo::new(),
        vec![],
    );
    let body = read_all(stream_of(svc.handle(req("npm")).await.unwrap()))
        .await
        .unwrap();
    assert!(!body.is_empty());
    assert_eq!(client.fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_no_store_serve_waits_for_a_free_buffer() {
    let svc = proxy(
        "npm",
        Arc::new(NoStoreArtifactRegistry::default()),
        SpyRepo::new(),
        vec![],
    );
    let all = super::cache::NO_STORE_BUFFERS
        .acquire_many(4)
        .await
        .unwrap();
    let waiting = tokio::spawn(async move { svc.handle(req("npm")).await.is_ok() });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !waiting.is_finished(),
        "served while every buffer was taken"
    );
    drop(all);
    assert!(waiting.await.unwrap());
}

#[tokio::test]
async fn artifact_ttl_expired_refetches_from_upstream() {
    let storage = MemStorage::new();
    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let artifact_key = format!("artifact:{}", pkg.cache_key());
    storage
        .store(
            &artifact_key,
            Bytes::from("stale-bytes"),
            StorageMeta::default(),
        )
        .await
        .unwrap();

    // Spy meta says artifact is expired
    let expired_meta = ArtifactMeta {
        artifact_key: artifact_key.clone(),
        registry: "npm".to_owned(),
        package_name: "test-pkg".to_owned(),
        version: "1.0.0".to_owned(),
        size_bytes: Some(11),
        cached_at: Utc::now() - chrono::Duration::hours(2),
        last_accessed_at: Utc::now() - chrono::Duration::hours(2),
    };
    let spy_meta = SpyArtifactMeta::with_expired(vec![expired_meta]);

    let repo = SpyRepo::new();
    let svc = ProxyService {
        hot: make_hot(
            "npm",
            Arc::new(FixedRegistry),
            RegistryPolicy {
                metadata_ttl: None,
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: Some(Duration::from_secs(3600)), // 1h TTL
                rules: vec![],
            },
            None,
        ),
        storage: storage.clone(),
        cache: TestCacheStore::new(),
        repo,
        artifact_meta: spy_meta.clone(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        // Shared, as a Postgres lease is: its "already in storage?" check
        // must not answer an expired copy with itself (review of PR 363).
        fills: Arc::new(fill::FillCoordinator::new(
            Arc::new(crate::ports::InMemoryFillLeases::default().as_shared()),
            "a".into(),
        )),
        discovery: Default::default(),
        explore_cache: None,
    };

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
    // After re-fetch, record_artifact should have been called
    assert!(
        !spy_meta.recorded_keys().is_empty(),
        "record_artifact must be called after re-fetch"
    );
    // Storage should now contain the freshly fetched artifact
    assert!(storage.exists(&artifact_key).await.unwrap());
}

/// Storage that misses a key on its first read, as if another replica's fill
/// landed between this request's miss and its lease.
struct FilledElsewhere {
    inner: Arc<MemStorage>,
    missed: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl StorageBackend for FilledElsewhere {
    async fn store(&self, key: &str, data: Bytes, meta: StorageMeta) -> Result<(), CoreError> {
        self.inner.store(key, data, meta).await
    }
    async fn retrieve(&self, key: &str) -> Result<Option<StoredArtifact>, CoreError> {
        if !self.missed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Ok(None);
        }
        self.inner.retrieve(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool, CoreError> {
        self.inner.exists(key).await
    }
    async fn delete(&self, key: &str) -> Result<bool, CoreError> {
        self.inner.delete(key).await
    }
    async fn delete_by_prefix(&self, prefix: &str) -> Result<usize, CoreError> {
        self.inner.delete_by_prefix(prefix).await
    }
    async fn stat_by_prefix(&self, prefix: &str) -> Result<(u64, u64), CoreError> {
        self.inner.stat_by_prefix(prefix).await
    }
    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, CoreError> {
        self.inner.list_keys(prefix).await
    }
}

/// A plain miss on a TTL registry keeps R5: a copy another replica stored
/// meanwhile is served, not fetched again. Only an *expired* copy skips it
/// (`artifact_ttl_expired_refetches_from_upstream`).
#[tokio::test]
async fn a_ttl_miss_still_takes_another_replicas_fill() {
    let inner = MemStorage::new();
    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let artifact_key = format!("artifact:{}", pkg.cache_key());
    inner
        .store(&artifact_key, Bytes::from("theirs"), StorageMeta::default())
        .await
        .unwrap();
    let svc = ProxyService {
        hot: make_hot(
            "npm",
            Arc::new(DenyRegistry),
            RegistryPolicy {
                metadata_ttl: None,
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: Some(Duration::from_secs(3600)),
                rules: vec![],
            },
            None,
        ),
        storage: Arc::new(FilledElsewhere {
            inner,
            missed: Default::default(),
        }),
        cache: TestCacheStore::new(),
        repo: SpyRepo::new(),
        artifact_meta: SpyArtifactMeta::new(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Arc::new(fill::FillCoordinator::new(
            Arc::new(crate::ports::InMemoryFillLeases::default().as_shared()),
            "a".into(),
        )),
        discovery: Default::default(),
        explore_cache: None,
    };
    // `DenyRegistry::fetch_artifact` fails: reaching upstream is the bug.
    let resp = svc.handle(req("npm")).await;
    assert!(
        matches!(resp, Ok(ProxyResponse::Stream(_))),
        "served from the other replica's fill, not fetched again"
    );
}

#[tokio::test]
async fn artifact_cache_hit_records_touch() {
    let storage = MemStorage::new();
    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let artifact_key = format!("artifact:{}", pkg.cache_key());
    storage
        .store(
            &artifact_key,
            Bytes::from("cached!"),
            StorageMeta::default(),
        )
        .await
        .unwrap();

    // Pre-seed the artifact metadata to simulate a previous record_artifact call.
    // Without this, is_artifact_expired treats the missing row as expired (correct
    // production behavior) and the proxy re-fetches instead of serving from cache.
    let spy_meta = SpyArtifactMeta::new();
    spy_meta
        .record_artifact(ArtifactMetaRecord {
            key: &artifact_key,
            registry: "npm",
            package_name: "test-pkg",
            version: "1.0.0",
            size: None,
            checksum: None,
        })
        .await
        .unwrap();
    let svc = ProxyService {
        hot: make_hot(
            "npm",
            Arc::new(FixedRegistry),
            RegistryPolicy {
                metadata_ttl: None,
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: Some(Duration::from_secs(3600)),
                rules: vec![],
            },
            None,
        ),
        storage: storage.clone(),
        cache: TestCacheStore::new(),
        repo: SpyRepo::new(),
        artifact_meta: spy_meta.clone(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
    // touch_artifact is called from tokio::spawn — yield to let it complete
    tokio::task::yield_now().await;
    assert!(
        spy_meta.touched_keys().contains(&artifact_key),
        "touch_artifact must be called on cache hit"
    );
}

#[tokio::test]
async fn artifact_cache_miss_records_meta() {
    let spy_meta = SpyArtifactMeta::new();
    let repo = SpyRepo::new();
    let svc = ProxyService {
        hot: empty_hot("npm", Arc::new(FixedRegistry)),
        storage: MemStorage::new(),
        cache: TestCacheStore::new(),
        repo,
        artifact_meta: spy_meta.clone(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let artifact_key = format!("artifact:{}", pkg.cache_key());

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
    assert!(
        spy_meta.recorded_keys().contains(&artifact_key),
        "record_artifact must be called after a cache miss and successful upstream fetch"
    );
}

#[tokio::test]
async fn metrics_artifact_miss_then_hit() {
    let proxy_metrics = Arc::new(ProxyMetrics::new(&["npm".to_owned()]));
    let storage = MemStorage::new();
    let svc = ProxyService {
        hot: make_hot(
            "npm",
            Arc::new(FixedRegistry),
            RegistryPolicy {
                metadata_ttl: Some(Duration::from_secs(300)),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![],
            },
            None,
        ),
        storage: storage.clone(),
        cache: TestCacheStore::new(),
        repo: SpyRepo::new(),
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: proxy_metrics.clone(),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let npm = proxy_metrics.all().get("npm").unwrap();

    // First call: artifact not in storage → miss counter incremented
    svc.handle(req("npm")).await.unwrap();
    assert_eq!(npm.misses(), 1, "first call must register a miss");
    assert_eq!(npm.hits(), 0);

    // Second call: artifact now in storage → hit counter incremented
    svc.handle(req("npm")).await.unwrap();
    assert_eq!(npm.misses(), 1, "miss count must not change on second call");
    assert_eq!(npm.hits(), 1, "second call must register a hit");
}

// ── Integrity verification ─────────────────────────────────────────────────

/// Registry whose metadata advertises a configurable checksum and whose
/// artifact body is fixed, so a test can force verified / mismatch / missing.
struct ChecksumRegistry {
    checksum: Option<String>,
    body: &'static [u8],
}

#[async_trait]
impl RegistryClient for ChecksumRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        Ok(PackageMetadata {
            id: pkg.clone(),
            published_at: Some(Utc::now() - chrono::Duration::days(30)),
            download_url: None,
            checksum: self.checksum.clone(),
            is_signed: None,
            extra: serde_json::json!({"size": self.body.len()}),
            cache_control: None,
        })
    }
    async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        let data = Bytes::from_static(self.body);
        Ok(FetchedArtifact {
            stream: Box::pin(stream::once(async move { Ok::<Bytes, CoreError>(data) })),
            cache_control: None,
        })
    }
}

/// Like [`ChecksumRegistry`], but the fetched artifact is `Cache-Control:
/// no-store`, so it's served via `ProxyService::serve_no_store` rather than
/// the streaming-verifier path — exercises integrity checking on that
/// separate code path.
struct NoStoreChecksumRegistry {
    checksum: Option<String>,
    body: &'static [u8],
}

#[async_trait]
impl RegistryClient for NoStoreChecksumRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        Ok(PackageMetadata {
            id: pkg.clone(),
            published_at: Some(Utc::now() - chrono::Duration::days(30)),
            download_url: None,
            checksum: self.checksum.clone(),
            is_signed: None,
            extra: serde_json::json!({}),
            cache_control: None,
        })
    }
    async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        let data = Bytes::from_static(self.body);
        Ok(FetchedArtifact {
            stream: Box::pin(stream::once(async move { Ok::<Bytes, CoreError>(data) })),
            cache_control: Some("no-store".to_owned()),
        })
    }
}

/// Build a proxy whose single registry has the given integrity policy (when
/// `None`, the registry has no explicit block so the default policy applies).
/// Returns the service together with its storage so caching can be asserted.
fn proxy_with_integrity(
    registry_name: &str,
    client: Arc<dyn RegistryClient>,
    integrity: Option<crate::services::IntegrityPolicy>,
) -> (ProxyService, Arc<MemStorage>) {
    let mut registries: HashMap<String, Arc<dyn RegistryClient>> = HashMap::new();
    registries.insert(registry_name.to_owned(), client);
    let mut policies = HashMap::new();
    policies.insert(
        registry_name.to_owned(),
        Arc::new(RegistryPolicy {
            metadata_ttl: None,
            firewall_only: false,
            serve_stale_metadata: false,
            artifact_ttl: None,
            rules: vec![],
        }),
    );
    let mut integrity_map = HashMap::new();
    if let Some(i) = integrity {
        integrity_map.insert(registry_name.to_owned(), i);
    }
    let hot = new_hot_lock(HotConfig {
        registries,
        policies,
        integrity: integrity_map,
        ..Default::default()
    });
    let storage = MemStorage::new();
    let svc = ProxyService {
        hot,
        storage: storage.clone(),
        cache: TestCacheStore::new(),
        repo: SpyRepo::new(),
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };
    (svc, storage)
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}

const BODY: &[u8] = b"the-real-artifact-bytes";

#[tokio::test]
async fn integrity_verified_artifact_is_cached_and_served() {
    let reg = Arc::new(ChecksumRegistry {
        checksum: Some(sha256_hex(BODY)),
        body: BODY,
    });
    // No explicit policy → default (enabled, block-on-mismatch).
    let (svc, storage) = proxy_with_integrity("npm", reg, None);

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));

    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(
        storage.exists(&artifact_key).await.unwrap(),
        "verified artifact must be cached"
    );
    // The block-on-mismatch path streams to a private `staging:` key and promotes
    // only after verification; once served, no staging key must remain behind.
    let staging = storage.list_keys("staging:").await.unwrap();
    assert!(
        staging.is_empty(),
        "staging keys leaked after promotion: {staging:?}"
    );
}

#[tokio::test]
async fn integrity_mismatch_never_exposes_a_servable_key() {
    let reg = Arc::new(ChecksumRegistry {
        checksum: Some(sha256_hex(b"some-other-bytes")),
        body: BODY,
    });
    // Default policy blocks on mismatch.
    let (svc, storage) = proxy_with_integrity("npm", reg, None);

    let result = svc.handle(req("npm")).await;
    assert!(matches!(result, Err(CoreError::IntegrityFailure(_))));

    // Neither the real key nor any staging key should be left servable — the
    // mismatched bytes were only ever under the private staging key, now evicted.
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(!storage.exists(&artifact_key).await.unwrap());
    let leaked = storage.list_keys("staging:").await.unwrap();
    assert!(
        leaked.is_empty(),
        "mismatch left staging keys behind: {leaked:?}"
    );
}

fn gitsha1(data: &[u8]) -> String {
    use base64::Engine as _;
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", data.len()));
    h.update(data);
    format!(
        "gitsha1-{}",
        base64::engine::general_purpose::STANDARD.encode(h.finalize())
    )
}

#[tokio::test]
async fn a_gitsha1_checksum_is_verified_with_the_size_its_metadata_carries() {
    let good = Arc::new(ChecksumRegistry {
        checksum: Some(gitsha1(BODY)),
        body: BODY,
    });
    let (svc, storage) = proxy_with_integrity("npm", good, None);
    assert!(svc.handle(req("npm")).await.is_ok());
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(storage.exists(&artifact_key).await.unwrap());

    let bad = Arc::new(ChecksumRegistry {
        checksum: Some(gitsha1(b"some-other-bytes")),
        body: BODY,
    });
    let (svc, storage) = proxy_with_integrity("npm", bad, None);
    let result = svc.handle(req("npm")).await;
    assert!(matches!(result, Err(CoreError::IntegrityFailure(_))));
    assert!(!storage.exists(&artifact_key).await.unwrap());
}

#[tokio::test]
async fn integrity_mismatch_blocks_and_is_not_cached() {
    let reg = Arc::new(ChecksumRegistry {
        // Advertise the checksum of *different* bytes → mismatch.
        checksum: Some(sha256_hex(b"some-other-bytes")),
        body: BODY,
    });
    let (svc, storage) = proxy_with_integrity("npm", reg, None);

    let result = svc.handle(req("npm")).await;
    assert!(
        matches!(result, Err(CoreError::IntegrityFailure(_))),
        "mismatch must fail the download"
    );

    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(
        !storage.exists(&artifact_key).await.unwrap(),
        "bytes that fail verification must never be cached"
    );
}

#[tokio::test]
async fn integrity_missing_metadata_warns_and_serves_by_default() {
    let reg = Arc::new(ChecksumRegistry {
        checksum: None,
        body: BODY,
    });
    // Default policy: require_metadata = false → missing only warns.
    let (svc, storage) = proxy_with_integrity("npm", reg, None);

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(storage.exists(&artifact_key).await.unwrap());
}

#[tokio::test]
async fn integrity_require_metadata_blocks_when_absent() {
    let reg = Arc::new(ChecksumRegistry {
        checksum: None,
        body: BODY,
    });
    let policy = crate::services::IntegrityPolicy {
        enabled: true,
        block_on_mismatch: true,
        require_metadata: true,
        bypass_roles: vec![],
        verify_on_serve: false,
    };
    let (svc, storage) = proxy_with_integrity("npm", reg, Some(policy));

    let result = svc.handle(req("npm")).await;
    assert!(
        matches!(result, Err(CoreError::IntegrityFailure(_))),
        "require_metadata must block a checksum-less download"
    );
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(!storage.exists(&artifact_key).await.unwrap());
}

#[tokio::test]
async fn integrity_require_metadata_bypass_role_is_allowed() {
    let reg = Arc::new(ChecksumRegistry {
        checksum: None,
        body: BODY,
    });
    let policy = crate::services::IntegrityPolicy {
        enabled: true,
        block_on_mismatch: true,
        require_metadata: true,
        bypass_roles: vec![crate::entities::Role::Admin],
        verify_on_serve: false,
    };
    let (svc, _storage) = proxy_with_integrity("npm", reg, Some(policy));

    let admin_req = ProxyRequest {
        package_id: PackageId::new("npm", "test-pkg", "1.0.0"),
        identity: Identity {
            user_id: None,
            role: crate::entities::Role::Admin,
            auth_provider: None,
            groups: vec![],
        },
        action: Action::ReleasesRead,
        ip_address: None,
        user_agent: None,
    };
    let resp = svc.handle(admin_req).await.unwrap();
    assert!(
        matches!(resp, ProxyResponse::Stream(_)),
        "a bypass-role caller must be served despite missing metadata"
    );
}

#[tokio::test]
async fn integrity_mismatch_warn_only_serves_and_caches() {
    let reg = Arc::new(ChecksumRegistry {
        checksum: Some(sha256_hex(b"some-other-bytes")),
        body: BODY,
    });
    // block_on_mismatch = false → warn but do not block; bytes are still cached.
    let policy = crate::services::IntegrityPolicy {
        enabled: true,
        block_on_mismatch: false,
        require_metadata: false,
        bypass_roles: vec![],
        verify_on_serve: false,
    };
    let (svc, storage) = proxy_with_integrity("npm", reg, Some(policy));

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(
        matches!(resp, ProxyResponse::Stream(_)),
        "warn-only mismatch must still serve the artifact"
    );
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(storage.exists(&artifact_key).await.unwrap());
}

#[tokio::test]
async fn integrity_no_store_matching_checksum_serves() {
    let reg = Arc::new(NoStoreChecksumRegistry {
        checksum: Some(sha256_hex(BODY)),
        body: BODY,
    });
    let policy = crate::services::IntegrityPolicy {
        enabled: true,
        block_on_mismatch: true,
        require_metadata: false,
        bypass_roles: vec![],
        verify_on_serve: false,
    };
    let (svc, _storage) = proxy_with_integrity("npm", reg, Some(policy));

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(
        matches!(resp, ProxyResponse::Stream(_)),
        "a matching checksum on the no-store path must serve normally"
    );
}

#[tokio::test]
async fn integrity_no_store_mismatch_blocks() {
    let reg = Arc::new(NoStoreChecksumRegistry {
        checksum: Some(sha256_hex(b"some-other-bytes")),
        body: BODY,
    });
    let policy = crate::services::IntegrityPolicy {
        enabled: true,
        block_on_mismatch: true,
        require_metadata: false,
        bypass_roles: vec![],
        verify_on_serve: false,
    };
    let (svc, storage) = proxy_with_integrity("npm", reg, Some(policy));

    let result = svc.handle(req("npm")).await;
    assert!(
        matches!(result, Err(CoreError::IntegrityFailure(_))),
        "a checksum mismatch on the no-store path must block, same as the streaming path"
    );
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(
        !storage.exists(&artifact_key).await.unwrap(),
        "no-store artifacts are never written to storage regardless of outcome"
    );
}

#[tokio::test]
async fn integrity_unparseable_checksum_warns_and_serves() {
    let reg = Arc::new(ChecksumRegistry {
        // Not SRI and not a known-length hex string → Unparseable.
        checksum: Some("not-a-real-checksum".to_owned()),
        body: BODY,
    });
    // Default policy: an unverifiable checksum is treated like missing (serve).
    let (svc, storage) = proxy_with_integrity("npm", reg, None);

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(storage.exists(&artifact_key).await.unwrap());
}

#[tokio::test]
async fn integrity_require_metadata_blocks_an_unparseable_checksum() {
    let reg = Arc::new(ChecksumRegistry {
        checksum: Some("sha256:not-hex".to_owned()),
        body: BODY,
    });
    let policy = crate::services::IntegrityPolicy {
        enabled: true,
        block_on_mismatch: true,
        require_metadata: true,
        bypass_roles: vec![],
        verify_on_serve: false,
    };
    let (svc, storage) = proxy_with_integrity("npm", reg, Some(policy));

    let result = svc.handle(req("npm")).await;
    assert!(
        matches!(result, Err(CoreError::IntegrityFailure(_))),
        "a checksum that verifies nothing must not satisfy require_metadata"
    );
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(!storage.exists(&artifact_key).await.unwrap());
}

#[tokio::test]
async fn integrity_disabled_skips_verification_even_on_mismatch() {
    let reg = Arc::new(ChecksumRegistry {
        checksum: Some(sha256_hex(b"some-other-bytes")),
        body: BODY,
    });
    let policy = crate::services::IntegrityPolicy {
        enabled: false,
        block_on_mismatch: true,
        require_metadata: false,
        bypass_roles: vec![],
        verify_on_serve: false,
    };
    let (svc, storage) = proxy_with_integrity("npm", reg, Some(policy));

    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(
        matches!(resp, ProxyResponse::Stream(_)),
        "disabled integrity must not block a mismatching artifact"
    );
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    assert!(storage.exists(&artifact_key).await.unwrap());
}

// ── Re-serve verification (verify_on_serve) ────────────────────────────────

/// Build a ProxyService whose cached artifact (`storage`) and recorded checksum
/// (`spy_meta`) can be set up independently, so a test can simulate a cached
/// artifact whose stored bytes no longer match the checksum recorded at cache time.
fn reverify_proxy(
    verify_on_serve: bool,
    spy_meta: Arc<SpyArtifactMeta>,
    storage: Arc<MemStorage>,
) -> ProxyService {
    let mut registries: HashMap<String, Arc<dyn RegistryClient>> = HashMap::new();
    registries.insert("npm".to_owned(), Arc::new(FixedRegistry));
    let mut policies = HashMap::new();
    policies.insert(
        "npm".to_owned(),
        Arc::new(RegistryPolicy {
            metadata_ttl: None,
            firewall_only: false,
            serve_stale_metadata: false,
            artifact_ttl: Some(Duration::from_secs(3600)),
            rules: vec![],
        }),
    );
    let mut integrity_map = HashMap::new();
    integrity_map.insert(
        "npm".to_owned(),
        crate::services::IntegrityPolicy {
            enabled: true,
            block_on_mismatch: true,
            require_metadata: false,
            bypass_roles: vec![],
            verify_on_serve,
        },
    );
    let hot = new_hot_lock(HotConfig {
        registries,
        policies,
        integrity: integrity_map,
        ..Default::default()
    });
    ProxyService {
        hot,
        storage,
        cache: TestCacheStore::new(),
        repo: SpyRepo::new(),
        artifact_meta: spy_meta,
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    }
}

#[tokio::test]
async fn reverify_serves_when_stored_bytes_match() {
    let storage = MemStorage::new();
    let spy_meta = SpyArtifactMeta::new();
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    storage
        .store(
            &artifact_key,
            Bytes::from_static(BODY),
            StorageMeta::default(),
        )
        .await
        .unwrap();
    spy_meta
        .record_artifact(ArtifactMetaRecord {
            key: &artifact_key,
            registry: "npm",
            package_name: "test-pkg",
            version: "1.0.0",
            size: None,
            checksum: Some(&sha256_hex(BODY)),
        })
        .await
        .unwrap();

    let svc = reverify_proxy(true, spy_meta, storage);
    let resp = svc.handle(req("npm")).await.unwrap();
    let ProxyResponse::Stream(mut s) = resp else {
        panic!("matching stored bytes must be served on re-verify");
    };
    // Drain the re-opened stream: it must yield exactly the verified bytes.
    use futures::StreamExt as _;
    let mut served = Vec::new();
    while let Some(chunk) = s.next().await {
        served.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(
        served, BODY,
        "re-served bytes must match the verified content"
    );
}

#[tokio::test]
async fn reverify_blocks_and_evicts_corrupted_cache() {
    let storage = MemStorage::new();
    let spy_meta = SpyArtifactMeta::new();
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    // Stored bytes are corrupted, but the recorded checksum is for the real bytes.
    storage
        .store(
            &artifact_key,
            Bytes::from_static(b"corrupted!"),
            StorageMeta::default(),
        )
        .await
        .unwrap();
    spy_meta
        .record_artifact(ArtifactMetaRecord {
            key: &artifact_key,
            registry: "npm",
            package_name: "test-pkg",
            version: "1.0.0",
            size: None,
            checksum: Some(&sha256_hex(BODY)),
        })
        .await
        .unwrap();

    let svc = reverify_proxy(true, spy_meta, storage.clone());
    let result = svc.handle(req("npm")).await;
    assert!(
        matches!(result, Err(CoreError::IntegrityFailure(_))),
        "a corrupted cached artifact must fail re-serve verification"
    );
    assert!(
        !storage.exists(&artifact_key).await.unwrap(),
        "the corrupt cache entry must be evicted"
    );
}

#[tokio::test]
async fn reverify_off_serves_corrupted_bytes() {
    let storage = MemStorage::new();
    let spy_meta = SpyArtifactMeta::new();
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    storage
        .store(
            &artifact_key,
            Bytes::from_static(b"corrupted!"),
            StorageMeta::default(),
        )
        .await
        .unwrap();
    spy_meta
        .record_artifact(ArtifactMetaRecord {
            key: &artifact_key,
            registry: "npm",
            package_name: "test-pkg",
            version: "1.0.0",
            size: None,
            checksum: Some(&sha256_hex(BODY)),
        })
        .await
        .unwrap();

    // verify_on_serve = false → no re-check, the (corrupt) bytes are served as before.
    let svc = reverify_proxy(false, spy_meta, storage.clone());
    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(matches!(resp, ProxyResponse::Stream(_)));
    assert!(storage.exists(&artifact_key).await.unwrap());
}

#[tokio::test]
async fn reverify_fails_closed_on_checksum_lookup_error() {
    let storage = MemStorage::new();
    let spy_meta = SpyArtifactMeta::new();
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    // Bytes are fine and a checksum was recorded, but the lookup itself errors
    // (transient metadata-store failure). verify_on_serve must fail closed rather
    // than serve bytes it could not re-verify.
    storage
        .store(
            &artifact_key,
            Bytes::from_static(BODY),
            StorageMeta::default(),
        )
        .await
        .unwrap();
    spy_meta
        .record_artifact(ArtifactMetaRecord {
            key: &artifact_key,
            registry: "npm",
            package_name: "test-pkg",
            version: "1.0.0",
            size: None,
            checksum: Some(&sha256_hex(BODY)),
        })
        .await
        .unwrap();
    spy_meta.fail_checksum_lookups();

    let svc = reverify_proxy(true, spy_meta, storage.clone());
    let result = svc.handle(req("npm")).await;
    assert!(
        matches!(result, Err(CoreError::IntegrityFailure(_))),
        "a checksum-lookup error must fail closed, not serve unverified bytes"
    );
    // The cache entry is left intact — the bytes may be fine; we just couldn't check.
    assert!(storage.exists(&artifact_key).await.unwrap());
}

#[tokio::test]
async fn reverify_serves_when_no_checksum_recorded() {
    let storage = MemStorage::new();
    let spy_meta = SpyArtifactMeta::new();
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    storage
        .store(
            &artifact_key,
            Bytes::from_static(BODY),
            StorageMeta::default(),
        )
        .await
        .unwrap();
    // Recorded with no checksum (entry cached before verify_on_serve existed):
    // documented skip — serve as-is until the entry is next refreshed.
    spy_meta
        .record_artifact(ArtifactMetaRecord {
            key: &artifact_key,
            registry: "npm",
            package_name: "test-pkg",
            version: "1.0.0",
            size: None,
            checksum: None,
        })
        .await
        .unwrap();

    let svc = reverify_proxy(true, spy_meta, storage.clone());
    let resp = svc.handle(req("npm")).await.unwrap();
    assert!(
        matches!(resp, ProxyResponse::Stream(_)),
        "an entry with no recorded checksum is served (skip), not blocked"
    );
    assert!(storage.exists(&artifact_key).await.unwrap());
}

#[tokio::test]
async fn reverify_serves_oversized_artifact_via_reretrieve() {
    // A body larger than REVERIFY_BUFFER_LIMIT is hashed by streaming (its
    // bytes are not retained) and then served by re-opening a fresh stream from
    // storage — the bounded-memory fallback path.
    let body = vec![0xABu8; super::handle::REVERIFY_BUFFER_LIMIT + 1];
    let storage = MemStorage::new();
    let spy_meta = SpyArtifactMeta::new();
    let artifact_key = format!("artifact:{}", req("npm").package_id.cache_key());
    storage
        .store(
            &artifact_key,
            Bytes::from(body.clone()),
            StorageMeta::default(),
        )
        .await
        .unwrap();
    spy_meta
        .record_artifact(ArtifactMetaRecord {
            key: &artifact_key,
            registry: "npm",
            package_name: "test-pkg",
            version: "1.0.0",
            size: None,
            checksum: Some(&sha256_hex(&body)),
        })
        .await
        .unwrap();

    let svc = reverify_proxy(true, spy_meta, storage);
    let resp = svc.handle(req("npm")).await.unwrap();
    let ProxyResponse::Stream(mut s) = resp else {
        panic!("oversized verified artifact must be served");
    };
    use futures::StreamExt as _;
    let mut served_len = 0usize;
    let mut first = None;
    while let Some(chunk) = s.next().await {
        let chunk = chunk.unwrap();
        if first.is_none() {
            first = chunk.first().copied();
        }
        served_len += chunk.len();
    }
    // The re-retrieved stream must deliver the complete artifact.
    assert_eq!(
        served_len,
        body.len(),
        "oversized artifact must serve in full"
    );
    assert_eq!(
        first,
        Some(0xAB),
        "re-served bytes must match the stored content"
    );
}

// ── resolve_metadata_for (metadata-only entry point) ──────────────────────

/// Counts `resolve_metadata` calls so cache hits are observable.
struct CountingRegistry {
    calls: std::sync::atomic::AtomicUsize,
}

impl CountingRegistry {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl RegistryClient for CountingRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(PackageMetadata {
            id: pkg.clone(),
            published_at: Some(Utc::now() - chrono::Duration::days(30)),
            download_url: None,
            checksum: None,
            is_signed: None,
            extra: serde_json::json!({"marker": "from-upstream"}),
            cache_control: None,
        })
    }
    async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        Err(CoreError::Registry("metadata-only test".into()))
    }
}

#[tokio::test]
async fn resolve_metadata_for_miss_fetches_then_serves_from_cache() {
    let client = CountingRegistry::new();
    let svc = ProxyService {
        hot: make_hot(
            "jbm",
            client.clone(),
            RegistryPolicy {
                metadata_ttl: Some(Duration::from_secs(300)),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![],
            },
            None,
        ),
        storage: MemStorage::new(),
        cache: TestCacheStore::new(),
        repo: SpyRepo::new(),
        artifact_meta: NoopArtifactMeta::arc(),
        metrics: Arc::new(ProxyMetrics::new(&[])),
        sbom: None,
        readme: None,
        fills: Default::default(),
        discovery: Default::default(),
        explore_cache: None,
    };

    let meta = svc.resolve_metadata_for(&req("jbm")).await.unwrap();
    assert_eq!(meta.extra["marker"], "from-upstream");
    assert_eq!(client.calls(), 1);

    // Second resolution must come from the metadata cache, not upstream.
    let meta = svc.resolve_metadata_for(&req("jbm")).await.unwrap();
    assert_eq!(meta.extra["marker"], "from-upstream");
    assert_eq!(client.calls(), 1, "second call must be a cache hit");
}

#[tokio::test]
async fn resolve_metadata_for_serves_stale_on_upstream_error() {
    let cache = TestCacheStore::new();
    let pkg = PackageId::new("npm", "test-pkg", "1.0.0");
    let cache_key = format!("meta:{}", pkg.cache_key());
    cache.seed_expired(
        &cache_key,
        PackageMetadata {
            id: pkg.clone(),
            published_at: Some(Utc::now() - chrono::Duration::days(10)),
            download_url: None,
            checksum: None,
            is_signed: None,
            extra: serde_json::json!({"marker": "stale"}),
            cache_control: None,
        },
    );

    let svc = proxy_with_stale(Arc::new(UnavailableRegistry), SpyRepo::new(), cache, true);
    let meta = svc.resolve_metadata_for(&req("npm")).await.unwrap();
    assert_eq!(meta.extra["marker"], "stale");
}

#[tokio::test]
async fn resolve_metadata_for_upstream_error_without_stale_propagates() {
    let svc = proxy_with_stale(
        Arc::new(UnavailableRegistry),
        SpyRepo::new(),
        TestCacheStore::new(),
        false,
    );
    let result = svc.resolve_metadata_for(&req("npm")).await;
    assert!(matches!(result, Err(CoreError::Registry(_))));
}

#[tokio::test]
async fn resolve_metadata_for_denied_by_rules() {
    let svc = proxy(
        "npm",
        Arc::new(FixedRegistry),
        SpyRepo::new(),
        vec![Box::new(AlwaysDenyRule)],
    );
    let result = svc.resolve_metadata_for(&req("npm")).await;
    assert!(matches!(result, Err(CoreError::AccessDenied(_))));
}

#[tokio::test]
async fn resolve_metadata_for_rejects_traversal() {
    let svc = proxy("npm", Arc::new(FixedRegistry), SpyRepo::new(), vec![]);
    let bad = ProxyRequest {
        package_id: PackageId::new("npm", "../../etc/passwd", "1.0.0"),
        identity: Identity::anonymous(),
        action: Action::ReleasesRead,
        ip_address: None,
        user_agent: None,
    };
    assert!(matches!(
        svc.resolve_metadata_for(&bad).await,
        Err(CoreError::InvalidInput(_))
    ));
}

// ── Cached passthrough: the three rungs (RFC 0009 §4.2) ───────────────────────
//
// The endpoints that bypass `handle` — `npm audit`, the Go vulnerability
// database, the checksum log — used to make a bare outbound call with no cache
// at all, so each failed outright the moment its upstream went away. These pin
// the rungs that fixed it, and the two cases that must *not* fall back.

mod passthrough_rungs {
    use super::*;
    use crate::services::proxy::{FetchOutcome, Freshness, UpstreamBytes};
    use base64::Engine as _;

    /// Returns the service *and* the concrete cache, because only the concrete
    /// type can seed an already-expired entry — which is the whole point of the
    /// rung-3 tests.
    fn svc(serve_stale: bool) -> (ProxyService, Arc<TestCacheStore>) {
        let policy = RegistryPolicy {
            metadata_ttl: None,
            firewall_only: false,
            serve_stale_metadata: serve_stale,
            artifact_ttl: None,
            rules: vec![],
        };
        let cache = TestCacheStore::new();
        let svc = ProxyService {
            hot: make_hot("npm1", Arc::new(FixedRegistry), policy, None),
            storage: MemStorage::new(),
            cache: cache.clone(),
            repo: SpyRepo::new(),
            artifact_meta: NoopArtifactMeta::arc(),
            metrics: Arc::new(ProxyMetrics::new(&[])),
            sbom: None,
            readme: None,
            fills: Default::default(),
            discovery: Default::default(),
            explore_cache: None,
        };
        (svc, cache)
    }

    fn bytes(s: &str) -> UpstreamBytes {
        UpstreamBytes::json(s.as_bytes().to_vec())
    }

    fn stale_entry(key: &str, body: &str) -> PackageMetadata {
        PackageMetadata {
            id: PackageId::new("npm1", key, ""),
            published_at: None,
            download_url: None,
            checksum: None,
            is_signed: None,
            extra: serde_json::json!({
                "passthrough": {
                    "content_type": "application/json",
                    "body_b64": base64::engine::general_purpose::STANDARD.encode(body.as_bytes()),
                }
            }),
            cache_control: None,
        }
    }

    #[tokio::test]
    async fn rung_2_fetches_upstream_then_rung_1_serves_it_without_asking_again() {
        let (s, _cache) = svc(false);
        let first = s
            .cached_passthrough("npm1", "audit:npm1:abc", None, || async {
                Ok(FetchOutcome::Cacheable(bytes(r#"{"advisories":[]}"#)))
            })
            .await
            .unwrap();
        assert_eq!(first.freshness, Freshness::Fresh);

        // The closure now panics: if it runs, the cache did not answer.
        let second = s
            .cached_passthrough("npm1", "audit:npm1:abc", None, || async {
                panic!("upstream must not be asked twice for one cached question")
            })
            .await
            .unwrap();
        assert_eq!(second.freshness, Freshness::Cached);
        assert_eq!(second.bytes, bytes(r#"{"advisories":[]}"#));
    }

    /// The reason this exists: an unreachable advisory database must not stop
    /// the pipeline that is asking about it.
    #[tokio::test]
    async fn rung_3_answers_from_stale_when_upstream_is_unreachable() {
        let (s, cache) = svc(true);
        cache.seed_expired(
            "audit:npm1:abc",
            stale_entry("audit:npm1:abc", r#"{"advisories":["stale"]}"#),
        );

        let got = s
            .cached_passthrough("npm1", "audit:npm1:abc", None, || async {
                Err(CoreError::Registry("connection refused".into()))
            })
            .await
            .unwrap();
        assert_eq!(got.freshness, Freshness::Stale);
        assert_eq!(got.bytes, bytes(r#"{"advisories":["stale"]}"#));
    }

    /// `serve_stale = false` is a deliberate operator choice — for their estate
    /// a stale answer is worse than none — and it governs this path too, so
    /// nobody has to discover a second switch.
    #[tokio::test]
    async fn rung_3_is_declined_when_the_registry_disallows_stale() {
        let (s, cache) = svc(false);
        cache.seed_expired("audit:npm1:abc", stale_entry("audit:npm1:abc", "{}"));

        let got = s
            .cached_passthrough("npm1", "audit:npm1:abc", None, || async {
                Err(CoreError::Registry("connection refused".into()))
            })
            .await;
        assert!(
            got.is_err(),
            "stale must not be served when the registry's policy forbids it"
        );
    }

    /// An upstream that is up and says `404` has answered. Serving a stale
    /// `200` over it would be inventing data, not surviving an outage.
    #[tokio::test]
    async fn a_definite_non_success_is_forwarded_and_never_cached() {
        let (s, _cache) = svc(true);
        let got = s
            .cached_passthrough("npm1", "audit:npm1:missing", None, || async {
                Ok(FetchOutcome::Definite {
                    status: 404,
                    bytes: bytes(r#"{"error":"not found"}"#),
                })
            })
            .await
            .unwrap();
        assert_eq!(got.status, 404);
        assert_eq!(got.freshness, Freshness::Fresh);

        // Not cached: the next call reaches the closure again.
        let second = s
            .cached_passthrough("npm1", "audit:npm1:missing", None, || async {
                Ok(FetchOutcome::Cacheable(bytes(r#"{"advisories":[]}"#)))
            })
            .await
            .unwrap();
        assert_eq!(
            second.freshness,
            Freshness::Fresh,
            "a 404 must not have been stored as if it were an answer worth keeping"
        );
    }
}

// ── Search: the rung that answers when the upstream is gone (RFC 0009 §7.7) ──
//
// Rungs 1 and 2 are the ordinary cache. Rung 3b is the one that makes search
// defensible enough for NuGet's service index to keep advertising it: when the
// upstream cannot be reached, the answer is the packages this registry already
// holds — never an error, and never the empty list that shipped before.

mod search_rungs {
    use super::*;
    use crate::entities::{PackageStatus, PackageSummary};
    use crate::services::SearchMode;

    /// A repository that holds two packages, so rung 3b has something to say.
    struct HeldRepo;

    #[async_trait]
    impl PackageRepository for HeldRepo {
        async fn record_access(&self, _e: crate::entities::AccessEvent) -> Result<(), CoreError> {
            Ok(())
        }
        async fn get_status(&self, _pkg: &PackageId) -> Result<PackageStatus, CoreError> {
            Ok(PackageStatus::Available)
        }
        async fn set_status(
            &self,
            _pkg: &PackageId,
            _status: PackageStatus,
        ) -> Result<(), CoreError> {
            Ok(())
        }
        async fn count_packages(&self, _filter: PackageFilter) -> Result<u64, CoreError> {
            Ok(0)
        }
        async fn list_events(
            &self,
            _filter: EventFilter,
        ) -> Result<Vec<crate::entities::AccessEvent>, CoreError> {
            Ok(vec![])
        }
        async fn count_events(&self, _filter: EventFilter) -> Result<u64, CoreError> {
            Ok(0)
        }
        async fn delete_package(&self, _pkg: &PackageId) -> Result<bool, CoreError> {
            Ok(false)
        }
        async fn list_packages(
            &self,
            filter: PackageFilter,
        ) -> Result<Vec<PackageSummary>, CoreError> {
            // `blocked_only` matters: the default `blocked_in_registry` derives
            // the registry's blocked set from this very query, so a stub that
            // ignores the flag reports every held package as blocked — and the
            // search filter then correctly removes all of them.
            if filter.blocked_only {
                return Ok(vec![]);
            }
            let held = [("held-alpha", "1.0.0"), ("other-beta", "2.0.0")];
            Ok(held
                .iter()
                .filter(|(name, _)| {
                    filter
                        .name_contains
                        .as_deref()
                        .is_none_or(|q| name.contains(q))
                })
                .map(|(name, version)| PackageSummary {
                    id: uuid::Uuid::nil(),
                    package_id: PackageId::new("r1", *name, *version),
                    status: PackageStatus::Available,
                    last_accessed: None,
                    last_accessed_by: None,
                    access_count: 0,
                    access_count_capped: false,
                })
                .collect())
        }
    }

    fn svc_with_unreachable_upstream() -> ProxyService {
        let policy = RegistryPolicy {
            metadata_ttl: None,
            firewall_only: false,
            // Stale is allowed, but there is nothing stale cached — so the only
            // rung left is the held set.
            serve_stale_metadata: true,
            artifact_ttl: None,
            rules: vec![],
        };
        ProxyService {
            hot: make_hot("r1", Arc::new(UnavailableSearch), policy, None),
            storage: MemStorage::new(),
            cache: TestCacheStore::new(),
            repo: Arc::new(HeldRepo),
            artifact_meta: NoopArtifactMeta::arc(),
            metrics: Arc::new(ProxyMetrics::new(&[])),
            sbom: None,
            readme: None,
            fills: Default::default(),
            discovery: Default::default(),
            explore_cache: None,
        }
    }

    /// Like `UnavailableRegistry`, but the failure that matters here is search.
    struct UnavailableSearch;

    #[async_trait]
    impl RegistryClient for UnavailableSearch {
        fn registry_type(&self) -> &str {
            "npm"
        }
        async fn resolve_metadata(&self, _pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
            Err(CoreError::Registry("upstream down".into()))
        }
        async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
            Err(CoreError::Registry("upstream down".into()))
        }
        async fn search_packages(
            &self,
            _query: &str,
            _limit: usize,
        ) -> Result<Vec<crate::ports::UpstreamPackage>, CoreError> {
            Err(CoreError::Registry("search upstream unreachable".into()))
        }
    }

    #[tokio::test]
    async fn an_unreachable_upstream_answers_from_held_packages() {
        let svc = svc_with_unreachable_upstream();
        let results = svc
            .search(
                "r1",
                "held",
                20,
                SearchMode::Proxy,
                crate::services::search::LocalSearch::empty(),
            )
            .await
            .expect("search must not fail when the upstream is unreachable");

        let names: Vec<&str> = results.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            ["held-alpha"],
            "the answer must be what this registry holds, not an empty list"
        );
        assert_eq!(results.total, 1, "the total counts what survived");
        assert_eq!(
            results.freshness,
            Freshness::Stale,
            "a degraded answer must say so, or the UI shows a short list as complete"
        );
    }

    /// What a local registry has published. In production this comes from
    /// `LocalRegistryBackend` via the handler, not from `PackageRepository` —
    /// the two are different stores (see `ProxyService::search`).
    fn held_hits() -> crate::services::search::LocalSearch {
        let hits: Vec<crate::services::SearchHit> = ["held-alpha", "other-beta"]
            .iter()
            .map(|n| crate::services::SearchHit {
                name: (*n).to_owned(),
                version: "1.0.0".to_owned(),
                description: None,
            })
            .collect();
        crate::services::search::LocalSearch {
            all_names: hits.iter().map(|h| h.name.clone()).collect(),
            hits,
        }
    }

    /// Local mode has no upstream and nothing proxied through, so published
    /// packages are the whole answer.
    #[tokio::test]
    async fn local_mode_searches_only_what_is_held() {
        let svc = svc_with_unreachable_upstream();
        let results = svc
            .search("r1", "", 20, SearchMode::Local, held_hits())
            .await
            .unwrap();
        let mut names: Vec<&str> = results.hits.iter().map(|h| h.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["held-alpha", "other-beta"]);
    }

    /// An empty result set is a legitimate answer; what must never happen is an
    /// error reaching the client because the upstream was down.
    #[tokio::test]
    async fn a_query_matching_nothing_is_an_empty_answer_not_a_failure() {
        let svc = svc_with_unreachable_upstream();
        let results = svc
            .search(
                "r1",
                "no-such-package",
                20,
                SearchMode::Proxy,
                crate::services::search::LocalSearch::empty(),
            )
            .await
            .expect("still not an error");
        assert!(results.hits.is_empty());
        assert_eq!(results.total, 0);
    }
}

// ── README capture on the resolve path (RFC 0007 §5.1) ────────────────────────

mod readme_capture {
    use super::*;
    use crate::entities::{MetadataReadme, PackageReadme, ReadmeFormat, ReadmeSource};
    use crate::ports::ReadmeRepository;
    use crate::services::hot_config::ReadmeConfig;
    use crate::services::ReadmeService;
    use std::sync::Mutex;

    /// A registry whose metadata document carries a README, and one that
    /// carries only a link to one.
    struct ReadmeRegistry {
        linked: bool,
        /// How many times the linked README was actually read.
        linked_reads: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl RegistryClient for ReadmeRegistry {
        fn registry_type(&self) -> &str {
            "test"
        }

        async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
            let found = if self.linked {
                MetadataReadme::linked("https://upstream.invalid/README.md", ReadmeFormat::Markdown)
            } else {
                MetadataReadme::text("# from the packument", ReadmeFormat::Markdown)
            };
            Ok(PackageMetadata {
                id: pkg.clone(),
                published_at: Some(Utc::now() - chrono::Duration::days(30)),
                download_url: None,
                checksum: None,
                is_signed: None,
                extra: serde_json::json!({ "readme": found }),
                cache_control: None,
            })
        }

        async fn fetch_linked_readme(
            &self,
            _url: &str,
            _max_bytes: usize,
        ) -> Result<Option<String>, CoreError> {
            *self.linked_reads.lock().unwrap() += 1;
            Ok(Some("# fetched from the link".to_owned()))
        }

        async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
            let data = Bytes::from(format!("artifact:{}", pkg.cache_key()));
            Ok(FetchedArtifact {
                stream: Box::pin(stream::once(async move { Ok::<Bytes, CoreError>(data) })),
                cache_control: None,
            })
        }
    }

    #[derive(Default)]
    pub(super) struct RecordingRepo {
        pub(super) rows: Mutex<Vec<PackageReadme>>,
    }

    #[async_trait]
    impl ReadmeRepository for RecordingRepo {
        async fn upsert(&self, readme: PackageReadme) -> Result<(), CoreError> {
            self.rows.lock().unwrap().push(readme);
            Ok(())
        }
        async fn get(
            &self,
            registry: &str,
            name: &str,
            version: &str,
        ) -> Result<Option<PackageReadme>, CoreError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.registry == registry && r.name == name && r.version == version)
                .cloned())
        }
        async fn get_latest_with_readme(
            &self,
            _registry: &str,
            _name: &str,
            _exclude_versions: &[String],
        ) -> Result<Option<PackageReadme>, CoreError> {
            Ok(None)
        }
        async fn list_versions_with_readme(
            &self,
            _registry: &str,
            _name: &str,
        ) -> Result<Vec<String>, CoreError> {
            Ok(vec![])
        }
        async fn delete_for_version(
            &self,
            _registry: &str,
            _name: &str,
            _version: &str,
        ) -> Result<(), CoreError> {
            Ok(())
        }
        async fn delete_for_package(&self, _registry: &str, _name: &str) -> Result<(), CoreError> {
            Ok(())
        }
        async fn search(
            &self,
            _registries: &[String],
            _query: &str,
            _limit: u64,
        ) -> Result<Vec<crate::ports::ReadmeSearchHit>, CoreError> {
            Ok(vec![])
        }
    }

    fn proxy_with_readme(
        client: Arc<dyn RegistryClient>,
        repo: Arc<RecordingRepo>,
        cfg: Option<ReadmeConfig>,
    ) -> ProxyService {
        let mut hot = HotConfig {
            registries: HashMap::from([("r1".to_owned(), client)]),
            policies: HashMap::from([(
                "r1".to_owned(),
                Arc::new(RegistryPolicy {
                    metadata_ttl: None,
                    firewall_only: false,
                    serve_stale_metadata: false,
                    artifact_ttl: None,
                    rules: vec![],
                }),
            )]),
            ..Default::default()
        };
        if let Some(cfg) = cfg {
            hot.readme.insert("r1".to_owned(), cfg);
        }
        ProxyService {
            hot: new_hot_lock(hot),
            storage: MemStorage::new(),
            cache: TestCacheStore::new(),
            repo: SpyRepo::new(),
            artifact_meta: NoopArtifactMeta::arc(),
            metrics: Arc::new(ProxyMetrics::new(&["r1".to_owned()])),
            sbom: None,
            readme: Some(Arc::new(ReadmeService::new(
                repo as Arc<dyn ReadmeRepository>,
            ))),
            fills: Default::default(),
            discovery: Default::default(),
            explore_cache: None,
        }
    }

    /// Capture is a detached task, so a test has to wait for it. Bounded, and
    /// it fails the test rather than hanging if nothing ever lands.
    async fn wait_for_row(repo: &RecordingRepo) -> Option<PackageReadme> {
        for _ in 0..200 {
            if let Some(row) = repo.get("r1", "test-pkg", "1.0.0").await.unwrap() {
                return Some(row);
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        None
    }

    /// The document has just been parsed and the README is a field of it, so
    /// resolving a version stores it — without the package manager's request
    /// waiting on the write.
    #[tokio::test]
    async fn resolving_a_version_records_the_readme_its_metadata_carried() {
        let repo = Arc::new(RecordingRepo::default());
        let svc = proxy_with_readme(
            Arc::new(ReadmeRegistry {
                linked: false,
                linked_reads: Arc::new(Mutex::new(0)),
            }),
            Arc::clone(&repo),
            None,
        );

        svc.handle(req("r1")).await.unwrap();

        let row = wait_for_row(&repo).await.expect("README recorded");
        assert_eq!(row.content, "# from the packument");
        assert_eq!(row.source, ReadmeSource::UpstreamMetadata);
        assert_eq!(row.format, ReadmeFormat::Markdown);
    }

    /// A linked README is followed — but off the resolve path, in the same
    /// detached task, and it is recorded as having come from the upstream's own
    /// answer rather than from bytes we opened.
    #[tokio::test]
    async fn a_linked_readme_is_followed_off_the_resolve_path() {
        let reads = Arc::new(Mutex::new(0));
        let repo = Arc::new(RecordingRepo::default());
        let svc = proxy_with_readme(
            Arc::new(ReadmeRegistry {
                linked: true,
                linked_reads: Arc::clone(&reads),
            }),
            Arc::clone(&repo),
            None,
        );

        svc.handle(req("r1")).await.unwrap();

        let row = wait_for_row(&repo).await.expect("README recorded");
        assert_eq!(row.content, "# fetched from the link");
        assert_eq!(row.source, ReadmeSource::UpstreamMetadata);
        assert_eq!(*reads.lock().unwrap(), 1);
    }

    /// A Hub repository `private = "deny"` refuses: its model card is neither
    /// fetched nor recorded on the resolve that the refusal follows
    /// (RFC 0058 §5.5).
    #[tokio::test]
    async fn a_refused_private_repository_keeps_its_readme_unread() {
        struct PrivateRepo(Arc<Mutex<usize>>);
        #[async_trait]
        impl RegistryClient for PrivateRepo {
            fn registry_type(&self) -> &str {
                "huggingface"
            }
            async fn resolve_metadata(
                &self,
                pkg: &PackageId,
            ) -> Result<PackageMetadata, CoreError> {
                let found = MetadataReadme::linked(
                    "https://upstream.invalid/README.md",
                    ReadmeFormat::Markdown,
                );
                Ok(PackageMetadata::minimal(
                    pkg.clone(),
                    serde_json::json!({ "readme": found, "private": true, "gated": false }),
                ))
            }
            async fn fetch_linked_readme(
                &self,
                _url: &str,
                _max_bytes: usize,
            ) -> Result<Option<String>, CoreError> {
                *self.0.lock().unwrap() += 1;
                Ok(Some("# secret".to_owned()))
            }
            async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
                Err(CoreError::NotSupported("no bytes".to_owned()))
            }
        }
        let reads = Arc::new(Mutex::new(0));
        let repo = Arc::new(RecordingRepo::default());
        let svc = proxy_with_readme(
            Arc::new(PrivateRepo(Arc::clone(&reads))),
            Arc::clone(&repo),
            None,
        );
        svc.hot.write().await.huggingface.insert(
            "r1".to_owned(),
            crate::entities::HuggingfacePolicy {
                repo_types: vec![crate::entities::HuggingfaceRepoType::Model],
                gated: crate::entities::HuggingfaceAccess::Deny,
                private: crate::entities::HuggingfaceAccess::Deny,
                pickle: crate::entities::FormatAction::Deny,
                remote_code: crate::entities::FormatAction::Deny,
                xet_above_bytes: crate::entities::HuggingfacePolicy::HTTP_CEILING_BYTES,
                path_allow: vec![],
            },
        );

        svc.resolve_metadata_for(&req("r1")).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(repo.rows.lock().unwrap().is_empty());
        assert_eq!(*reads.lock().unwrap(), 0);
    }

    /// A registry with the feature turned off stores nothing and, for a linked
    /// README, makes no outbound request at all.
    #[tokio::test]
    async fn a_disabled_registry_records_nothing_and_fetches_nothing() {
        let reads = Arc::new(Mutex::new(0));
        let repo = Arc::new(RecordingRepo::default());
        let svc = proxy_with_readme(
            Arc::new(ReadmeRegistry {
                linked: true,
                linked_reads: Arc::clone(&reads),
            }),
            Arc::clone(&repo),
            Some(ReadmeConfig {
                enabled: false,
                ..ReadmeConfig::default()
            }),
        );

        svc.handle(req("r1")).await.unwrap();

        // Give the task that would have run a chance to run.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(repo.rows.lock().unwrap().is_empty());
        assert_eq!(*reads.lock().unwrap(), 0);
    }

    /// A cache hit returns before the capture, so a second request within the
    /// TTL neither re-reads the document nor rewrites the row.
    #[tokio::test]
    async fn a_metadata_cache_hit_does_not_re_record() {
        let repo = Arc::new(RecordingRepo::default());
        let svc = proxy_with_readme(
            Arc::new(ReadmeRegistry {
                linked: false,
                linked_reads: Arc::new(Mutex::new(0)),
            }),
            Arc::clone(&repo),
            None,
        );

        svc.handle(req("r1")).await.unwrap();
        wait_for_row(&repo).await.expect("README recorded");
        svc.handle(req("r1")).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        assert_eq!(
            repo.rows.lock().unwrap().len(),
            1,
            "the second request hit the metadata cache and must not have re-recorded"
        );
    }

    // ── The single introspection pass (RFC 0007 §5.2) ────────────────────────

    /// An extractor that finds a README and nothing else — the shape the five
    /// README-only registry kinds have.
    struct ReadmeOnlyExtractor;

    impl crate::ports::SbomExtractor for ReadmeOnlyExtractor {
        fn extract(&self, _data: &Bytes, _registry_type: &str) -> crate::ports::ExtractedManifest {
            crate::ports::ExtractedManifest {
                readme: Some(crate::ports::ExtractedReadme {
                    content: "# from the archive".to_owned(),
                    format: ReadmeFormat::Markdown,
                    path: "package/README.md".to_owned(),
                    truncated: false,
                }),
                ..Default::default()
            }
        }
    }

    struct NoopSbomRepo;

    #[async_trait]
    impl crate::ports::SbomRepository for NoopSbomRepo {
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
        async fn get_license_for_coordinate(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Option<String>, CoreError> {
            Ok(None)
        }
        async fn list_sboms_for_export(
            &self,
            _: Option<&str>,
            _: Option<chrono::DateTime<Utc>>,
            _: Option<chrono::DateTime<Utc>>,
            _: u64,
            _: u64,
        ) -> Result<Vec<crate::entities::ArtifactSbom>, CoreError> {
            Ok(vec![])
        }
    }

    /// The early return changed from *SBOM is off* to *SBOM is off **and**
    /// README-from-archive is off*. With SBOM disabled and README capture on,
    /// the artifact is still read — and this is the assertion that fails if the
    /// old early return comes back.
    #[tokio::test]
    async fn the_archive_is_read_for_the_readme_even_with_sbom_off() {
        let repo = Arc::new(RecordingRepo::default());
        let mut svc = proxy_with_readme(
            // A plain registry: nothing in its metadata carries a README, so
            // the archive is the only source.
            Arc::new(FixedRegistry),
            Arc::clone(&repo),
            None,
        );
        svc.sbom = Some(Arc::new(crate::services::SbomService::new(
            Arc::new(NoopSbomRepo),
            Some(Arc::new(ReadmeOnlyExtractor)),
            None,
        )));
        // `hot.sbom` has no entry for this registry, so SBOM generation is off.

        svc.handle(req("r1")).await.unwrap();

        let row = wait_for_row(&repo).await.expect("README recorded");
        assert_eq!(row.content, "# from the archive");
        assert_eq!(row.source, ReadmeSource::Archive);
    }

    /// `from_archive = false` is the operator saying "do not open the artifact
    /// for this", and it has to mean that even when the bytes are already being
    /// read for something else.
    #[tokio::test]
    async fn from_archive_false_stores_no_archive_readme() {
        let repo = Arc::new(RecordingRepo::default());
        let mut svc = proxy_with_readme(
            Arc::new(FixedRegistry),
            Arc::clone(&repo),
            Some(ReadmeConfig {
                from_archive: false,
                ..ReadmeConfig::default()
            }),
        );
        svc.sbom = Some(Arc::new(crate::services::SbomService::new(
            Arc::new(NoopSbomRepo),
            Some(Arc::new(ReadmeOnlyExtractor)),
            None,
        )));

        svc.handle(req("r1")).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(repo.rows.lock().unwrap().is_empty());
    }
}

// ── The discovery read (RFC 0007 §5.5) ────────────────────────────────────────

mod discovery {
    use super::*;
    use crate::entities::RegistryKind;
    use crate::ports::{DocumentKind, VersionDocument};
    use crate::services::hot_config::UpstreamDetailConfig;
    use crate::services::proxy::Freshness;
    use std::sync::Mutex;

    /// A registry whose listing document is whatever the test says, counting
    /// how many times it was actually asked.
    struct CountingRegistry {
        kind: &'static str,
        document: Mutex<Result<VersionDocument, CoreError>>,
        fetches: Arc<Mutex<usize>>,
        /// Milliseconds to hold the fetch open, so a second caller reaches the
        /// single-flight wait rather than racing past it.
        delay_ms: u64,
    }

    impl CountingRegistry {
        fn npm(document: VersionDocument, fetches: Arc<Mutex<usize>>) -> Arc<Self> {
            Arc::new(Self {
                kind: "npm",
                document: Mutex::new(Ok(document)),
                fetches,
                delay_ms: 0,
            })
        }
    }

    #[async_trait]
    impl RegistryClient for CountingRegistry {
        fn registry_type(&self) -> &str {
            self.kind
        }

        async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
            Ok(PackageMetadata {
                id: pkg.clone(),
                published_at: None,
                download_url: None,
                checksum: None,
                is_signed: None,
                extra: serde_json::json!({}),
                cache_control: None,
            })
        }

        async fn fetch_version_document(
            &self,
            _package: &str,
            _kind: DocumentKind,
        ) -> Result<VersionDocument, CoreError> {
            *self.fetches.lock().unwrap() += 1;
            if self.delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            }
            match &*self.document.lock().unwrap() {
                Ok(doc) => Ok(doc.clone()),
                Err(CoreError::NotFound(m)) => Err(CoreError::NotFound(m.clone())),
                Err(e) => Err(CoreError::Registry(e.to_string())),
            }
        }

        async fn list_versions(&self, _package: &str) -> Result<Vec<String>, CoreError> {
            *self.fetches.lock().unwrap() += 1;
            Ok(vec!["1.0.0".to_owned(), "2.0.0".to_owned()])
        }

        async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
            Err(CoreError::Registry("not used".into()))
        }
    }

    fn packument() -> VersionDocument {
        VersionDocument::json(serde_json::json!({
            "dist-tags": { "latest": "2.0.0" },
            "readme": "# express",
            "versions": { "1.0.0": {}, "2.0.0": {} }
        }))
    }

    fn svc_with(
        client: Arc<dyn RegistryClient>,
        cfg: Option<UpstreamDetailConfig>,
    ) -> ProxyService {
        let mut hot = HotConfig {
            registries: HashMap::from([("r1".to_owned(), client)]),
            policies: HashMap::from([(
                "r1".to_owned(),
                Arc::new(RegistryPolicy {
                    metadata_ttl: None,
                    firewall_only: false,
                    serve_stale_metadata: false,
                    artifact_ttl: None,
                    rules: vec![],
                }),
            )]),
            ..Default::default()
        };
        if let Some(cfg) = cfg {
            hot.upstream_detail.insert("r1".to_owned(), cfg);
        }
        ProxyService {
            hot: new_hot_lock(hot),
            storage: MemStorage::new(),
            cache: TestCacheStore::new(),
            repo: SpyRepo::new(),
            artifact_meta: NoopArtifactMeta::arc(),
            metrics: Arc::new(ProxyMetrics::new(&["r1".to_owned()])),
            sbom: None,
            fills: Default::default(),
            discovery: Default::default(),
            explore_cache: None,
            readme: None,
        }
    }

    /// A package this instance holds nothing of comes back with its versions
    /// and its README — the test that would have failed before this RFC, and
    /// the whole point of §2.3.
    #[tokio::test]
    async fn a_package_with_no_local_rows_comes_back_from_upstream() {
        let fetches = Arc::new(Mutex::new(0));
        let svc = svc_with(
            CountingRegistry::npm(packument(), Arc::clone(&fetches)),
            None,
        );

        let outcome = svc
            .upstream_detail("r1", "express", &Identity::anonymous())
            .await
            .unwrap()
            .expect("attempted");

        let mut versions: Vec<&str> = outcome
            .detail
            .versions
            .iter()
            .map(|v| v.version.as_str())
            .collect();
        versions.sort_unstable();
        assert_eq!(versions, ["1.0.0", "2.0.0"]);
        assert_eq!(outcome.freshness, Freshness::Fresh);
        assert!(!outcome.truncated);
        // The packument carries the README, so one fetch answered both halves.
        assert_eq!(
            outcome.detail.readmes["2.0.0"].content.as_deref(),
            Some("# express")
        );
        assert_eq!(*fetches.lock().unwrap(), 1);
    }

    /// A second read within the TTL makes no upstream call: the document is in
    /// the metadata cache, which is rung 1.
    #[tokio::test]
    async fn a_second_read_within_the_ttl_makes_no_upstream_call() {
        let fetches = Arc::new(Mutex::new(0));
        let svc = svc_with(
            CountingRegistry::npm(packument(), Arc::clone(&fetches)),
            None,
        );

        let first = svc
            .upstream_detail("r1", "express", &Identity::anonymous())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.freshness, Freshness::Fresh);

        let second = svc
            .upstream_detail("r1", "express", &Identity::anonymous())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.freshness, Freshness::Cached);
        assert_eq!(*fetches.lock().unwrap(), 1, "the cache was not consulted");
    }

    /// Ten operators opening the same new package must produce one upstream
    /// request. Without this the console amplifies requests under exactly the
    /// conditions that make a package interesting.
    #[tokio::test]
    async fn concurrent_readers_produce_exactly_one_upstream_request() {
        let fetches = Arc::new(Mutex::new(0));
        let client = Arc::new(CountingRegistry {
            kind: "npm",
            document: Mutex::new(Ok(packument())),
            fetches: Arc::clone(&fetches),
            delay_ms: 60,
        });
        let svc = Arc::new(svc_with(client, None));

        let readers: Vec<_> = (0..10)
            .map(|_| {
                let svc = Arc::clone(&svc);
                tokio::spawn(async move {
                    svc.upstream_detail("r1", "express", &Identity::anonymous())
                        .await
                        .unwrap()
                        .is_some()
                })
            })
            .collect();
        for reader in readers {
            assert!(reader.await.unwrap(), "every reader got an answer");
        }
        assert_eq!(*fetches.lock().unwrap(), 1);
    }

    /// A `404` is a fact — upstream *answered* — so it is remembered, and a
    /// reload loop or a crawler cannot turn every page view into a request.
    #[tokio::test]
    async fn an_upstream_404_is_remembered_for_the_negative_ttl() {
        let fetches = Arc::new(Mutex::new(0));
        let client = Arc::new(CountingRegistry {
            kind: "npm",
            document: Mutex::new(Err(CoreError::NotFound("no such package".into()))),
            fetches: Arc::clone(&fetches),
            delay_ms: 0,
        });
        let svc = svc_with(client, None);

        for _ in 0..3 {
            assert!(svc
                .upstream_detail("r1", "nope", &Identity::anonymous())
                .await
                .unwrap()
                .is_none());
        }
        assert_eq!(
            *fetches.lock().unwrap(),
            1,
            "the absence was not remembered"
        );
    }

    /// A connection failure is not a fact about the package, so it is not
    /// remembered — the next reader tries again, and the page meanwhile says
    /// the upstream could not be reached rather than that the package is gone.
    #[tokio::test]
    async fn a_connection_failure_is_not_cached_as_an_absence() {
        let fetches = Arc::new(Mutex::new(0));
        let client = Arc::new(CountingRegistry {
            kind: "npm",
            document: Mutex::new(Err(CoreError::Registry("connection refused".into()))),
            fetches: Arc::clone(&fetches),
            delay_ms: 0,
        });
        let svc = svc_with(client, None);

        for _ in 0..3 {
            assert!(svc
                .upstream_detail("r1", "express", &Identity::anonymous())
                .await
                .is_err());
        }
        assert_eq!(
            *fetches.lock().unwrap(),
            3,
            "a failure was cached as absence"
        );
    }

    /// `enabled = false` makes no upstream call at all — the switch an
    /// air-gapped estate sets, and the one an operator whose threat model is
    /// "this box talks upstream only when a build needs bytes" reaches for.
    #[tokio::test]
    async fn a_disabled_registry_is_never_asked() {
        let fetches = Arc::new(Mutex::new(0));
        let svc = svc_with(
            CountingRegistry::npm(packument(), Arc::clone(&fetches)),
            Some(UpstreamDetailConfig {
                enabled: false,
                ..UpstreamDetailConfig::default()
            }),
        );

        assert!(svc
            .upstream_detail("r1", "express", &Identity::anonymous())
            .await
            .unwrap()
            .is_none());
        assert_eq!(*fetches.lock().unwrap(), 0);
    }

    /// `max_versions` truncates newest-first and says so. A truncated list that
    /// dropped the *newest* versions would be worse than no list at all.
    #[tokio::test]
    async fn max_versions_truncates_newest_first_and_reports_it() {
        let doc = VersionDocument::json(serde_json::json!({
            "dist-tags": { "latest": "3.0.0" },
            "versions": { "1.0.0": {}, "2.0.0": {}, "3.0.0": {} }
        }));
        let svc = svc_with(
            CountingRegistry::npm(doc, Arc::new(Mutex::new(0))),
            Some(UpstreamDetailConfig {
                max_versions: 2,
                ..UpstreamDetailConfig::default()
            }),
        );

        let outcome = svc
            .upstream_detail("r1", "express", &Identity::anonymous())
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.truncated);
        let versions: Vec<&str> = outcome
            .detail
            .versions
            .iter()
            .map(|v| v.version.as_str())
            .collect();
        assert_eq!(versions, ["3.0.0", "2.0.0"]);
    }

    /// A kind with no listing document but a version list still answers — with
    /// rows carrying no publish times, which is honest and still the difference
    /// between a versions table and an empty state.
    #[tokio::test]
    async fn a_list_versions_kind_answers_with_bare_rows() {
        let fetches = Arc::new(Mutex::new(0));
        let client = Arc::new(CountingRegistry {
            kind: "openvsx",
            document: Mutex::new(Err(CoreError::NotSupported("no document".into()))),
            fetches: Arc::clone(&fetches),
            delay_ms: 0,
        });
        let svc = svc_with(client, None);

        let outcome = svc
            .upstream_detail("r1", "pub.ext", &Identity::anonymous())
            .await
            .unwrap()
            .expect("attempted");
        assert_eq!(outcome.detail.versions.len(), 2);
        assert!(outcome
            .detail
            .versions
            .iter()
            .all(|v| v.published_at.is_none()));
        assert_eq!(*fetches.lock().unwrap(), 1);
    }

    /// `list_versions` promises no order, so the listing sorts what it gets:
    /// oldest first, by version rather than by string (`1.10.0` after `1.9.0`).
    #[tokio::test]
    async fn a_list_versions_listing_is_sorted_oldest_first() {
        struct Unordered;
        #[async_trait]
        impl RegistryClient for Unordered {
            fn registry_type(&self) -> &str {
                "openvsx"
            }
            async fn resolve_metadata(
                &self,
                _pkg: &PackageId,
            ) -> Result<PackageMetadata, CoreError> {
                Err(CoreError::Registry("not used".into()))
            }
            async fn list_versions(&self, _package: &str) -> Result<Vec<String>, CoreError> {
                Ok(vec!["1.10.0".into(), "1.9.0".into(), "1.2.0".into()])
            }
            async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
                Err(CoreError::Registry("not used".into()))
            }
        }
        let svc = svc_with(Arc::new(Unordered), None);

        let outcome = svc
            .upstream_detail("r1", "pub.ext", &Identity::anonymous())
            .await
            .unwrap()
            .expect("attempted");
        let versions: Vec<&str> = outcome
            .detail
            .versions
            .iter()
            .map(|v| v.version.as_str())
            .collect();
        assert_eq!(versions, ["1.2.0", "1.9.0", "1.10.0"]);
    }

    /// A kind with nothing to ask is not asked. `generic` is path-addressed:
    /// there is no package identity to ask about.
    #[tokio::test]
    async fn a_kind_with_no_upstream_detail_is_not_asked() {
        assert!(matches!(
            RegistryKind::Generic.upstream_detail(),
            crate::entities::UpstreamDetailSupport::None(_)
        ));

        let fetches = Arc::new(Mutex::new(0));
        let client = Arc::new(CountingRegistry {
            kind: "generic",
            document: Mutex::new(Ok(packument())),
            fetches: Arc::clone(&fetches),
            delay_ms: 0,
        });
        let svc = svc_with(client, None);

        assert!(svc
            .upstream_detail("r1", "anything", &Identity::anonymous())
            .await
            .unwrap()
            .is_none());
        assert_eq!(*fetches.lock().unwrap(), 0);
    }

    /// The read writes nothing to the catalogue: no access event, and nothing
    /// that would make the package appear in `/api/v1/explore/packages`. A page
    /// view must not be able to change what the catalogue claims this instance
    /// has (§4.4).
    #[tokio::test]
    async fn a_discovery_read_records_no_access_event() {
        let repo = SpyRepo::new();
        let mut svc = svc_with(
            CountingRegistry::npm(packument(), Arc::new(Mutex::new(0))),
            None,
        );
        svc.repo = Arc::clone(&repo) as Arc<dyn PackageRepository>;

        svc.upstream_detail("r1", "express", &Identity::anonymous())
            .await
            .unwrap()
            .unwrap();

        assert!(
            repo.events().is_empty(),
            "the discovery read recorded an access event: {:?}",
            repo.events()
        );
    }
}

// ── The per-version README read (RFC 0007 §5.6, open question 7) ─────────────

mod version_readme {
    use super::*;
    use crate::entities::{MetadataReadme, ReadmeFormat};

    /// The invariant that makes the derived read safe: a page view resolves a
    /// version's metadata and **writes no `package_readmes` row**.
    ///
    /// A row created because somebody looked at a page has nothing that ever
    /// deletes it — deletion keys on a version being deleted, and a version
    /// never held here is never deleted. Asserted at the unit boundary as well
    /// as through the handler, because the recording hook and the resolve sit
    /// one line apart and a future edit could reunite them without any HTTP
    /// test noticing.
    #[tokio::test]
    async fn a_per_version_readme_read_records_nothing() {
        use crate::services::readme::ReadmeService;
        use std::sync::Mutex;

        struct PypiLike {
            resolves: Arc<Mutex<usize>>,
        }

        #[async_trait]
        impl RegistryClient for PypiLike {
            fn registry_type(&self) -> &str {
                "pypi"
            }
            async fn resolve_metadata(
                &self,
                pkg: &PackageId,
            ) -> Result<PackageMetadata, CoreError> {
                *self.resolves.lock().unwrap() += 1;
                Ok(PackageMetadata {
                    id: pkg.clone(),
                    published_at: None,
                    download_url: None,
                    checksum: None,
                    is_signed: None,
                    extra: serde_json::json!({
                        "readme": MetadataReadme::text("# requests", ReadmeFormat::Markdown),
                    }),
                    cache_control: None,
                })
            }
            async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
                Err(CoreError::Registry("not used".into()))
            }
        }

        let repo = Arc::new(super::readme_capture::RecordingRepo::default());
        let resolves = Arc::new(Mutex::new(0));
        let svc = ProxyService {
            hot: new_hot_lock(HotConfig {
                registries: HashMap::from([(
                    "r1".to_owned(),
                    Arc::new(PypiLike {
                        resolves: Arc::clone(&resolves),
                    }) as Arc<dyn RegistryClient>,
                )]),
                policies: HashMap::from([(
                    "r1".to_owned(),
                    Arc::new(RegistryPolicy {
                        metadata_ttl: None,
                        firewall_only: false,
                        serve_stale_metadata: false,
                        artifact_ttl: None,
                        rules: vec![],
                    }),
                )]),
                ..Default::default()
            }),
            storage: MemStorage::new(),
            cache: TestCacheStore::new(),
            repo: SpyRepo::new(),
            artifact_meta: NoopArtifactMeta::arc(),
            metrics: Arc::new(ProxyMetrics::new(&["r1".to_owned()])),
            sbom: None,
            fills: Default::default(),
            discovery: Default::default(),
            explore_cache: None,
            readme: Some(Arc::new(ReadmeService::new(
                Arc::clone(&repo) as Arc<dyn crate::ports::ReadmeRepository>
            ))),
        };

        let answer = svc
            .upstream_version_readme("r1", "requests", "2.31.0", &Identity::anonymous())
            .await
            .unwrap()
            .expect("a per-version README");
        assert_eq!(answer.0, "# requests");
        assert_eq!(answer.3, crate::services::proxy::Freshness::Fresh);

        // The capture path spawns, so give it every chance to have run.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            repo.rows.lock().unwrap().is_empty(),
            "a page view stored a README row: {:?}",
            repo.rows.lock().unwrap()
        );

        // Cache-first: a second reader of the same version costs no request,
        // and reports rung 1.
        let again = svc
            .upstream_version_readme("r1", "requests", "2.31.0", &Identity::anonymous())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.3, crate::services::proxy::Freshness::Cached);
        assert_eq!(*resolves.lock().unwrap(), 1);
    }

    /// An archive-borne kind is never asked: its text is inside bytes we do not
    /// hold, so resolving a version would be a request for nothing.
    #[tokio::test]
    async fn an_archive_borne_kind_is_not_resolved_for_a_readme() {
        let repo = Arc::new(super::readme_capture::RecordingRepo::default());
        let svc = proxy_for_kind("cargo", Arc::clone(&repo));
        assert!(svc
            .upstream_version_readme("r1", "mylib", "1.0.0", &Identity::anonymous())
            .await
            .unwrap()
            .is_none());
    }

    fn proxy_for_kind(
        kind: &'static str,
        repo: Arc<super::readme_capture::RecordingRepo>,
    ) -> ProxyService {
        use crate::services::readme::ReadmeService;

        struct Bare(&'static str);

        #[async_trait]
        impl RegistryClient for Bare {
            fn registry_type(&self) -> &str {
                self.0
            }
            async fn resolve_metadata(
                &self,
                _pkg: &PackageId,
            ) -> Result<PackageMetadata, CoreError> {
                panic!("an archive-borne kind must not be resolved for a README")
            }
            async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
                Err(CoreError::Registry("not used".into()))
            }
        }

        ProxyService {
            hot: new_hot_lock(HotConfig {
                registries: HashMap::from([(
                    "r1".to_owned(),
                    Arc::new(Bare(kind)) as Arc<dyn RegistryClient>,
                )]),
                policies: HashMap::from([(
                    "r1".to_owned(),
                    Arc::new(RegistryPolicy {
                        metadata_ttl: None,
                        firewall_only: false,
                        serve_stale_metadata: false,
                        artifact_ttl: None,
                        rules: vec![],
                    }),
                )]),
                ..Default::default()
            }),
            storage: MemStorage::new(),
            cache: TestCacheStore::new(),
            repo: SpyRepo::new(),
            artifact_meta: NoopArtifactMeta::arc(),
            metrics: Arc::new(ProxyMetrics::new(&["r1".to_owned()])),
            sbom: None,
            fills: Default::default(),
            discovery: Default::default(),
            explore_cache: None,
            readme: Some(Arc::new(ReadmeService::new(
                repo as Arc<dyn crate::ports::ReadmeRepository>,
            ))),
        }
    }
}

// ── RFC 0015 on the proxied read: namespace chains and gate exemptions ───────

/// A gate that always refuses, under the name the test gives it — so the
/// assertion is about which chain ran, not about a finding.
struct NamedDeny(&'static str);

#[async_trait]
impl crate::rules::Rule for NamedDeny {
    fn name(&self) -> &str {
        self.0
    }
    async fn evaluate(&self, _ctx: &crate::rules::RuleContext<'_>) -> crate::rules::RuleDecision {
        crate::rules::RuleDecision::Deny {
            reason: format!("{} refused", self.0),
        }
    }
}

fn chain(rules: Vec<Box<dyn crate::rules::Rule>>) -> Arc<RegistryPolicy> {
    Arc::new(RegistryPolicy {
        metadata_ttl: None,
        firewall_only: false,
        serve_stale_metadata: false,
        artifact_ttl: None,
        rules,
    })
}

/// An npm registry that grants reads to anyone, so the grant check passes and
/// the rule chain is what decides.
fn npm_grants() -> Arc<crate::entities::RegistryGrants> {
    use crate::entities::{GrantMap, Node, RegistryGrants, RegistryKind, SubjectMatcher, Tier};
    Arc::new(RegistryGrants {
        kind: RegistryKind::Npm,
        registry: Node::new(
            Tier::Registry,
            "registry:npm",
            Some(GrantMap::new().grant(SubjectMatcher::Anyone, vec![Action::ReleasesRead])),
        ),
        namespaces: Vec::new(),
    })
}

fn proxied_read(name: &str) -> ProxyRequest {
    ProxyRequest {
        package_id: PackageId::new("npm", name, "1.0.0"),
        ..req("npm")
    }
}

/// A namespace that overrides a gate judges a **proxied** package too. The
/// proxy used to take the registry's chain whatever the package, so a
/// namespace's gates reached only the packages published locally.
#[tokio::test]
async fn a_namespace_chain_judges_a_proxied_package() {
    let svc = proxy(
        "npm",
        Arc::new(FixedRegistry),
        SpyRepo::new(),
        vec![Box::new(NamedDeny("release_age_gate"))],
    );
    {
        let mut hot = svc.hot.write().await;
        hot.grants.insert("npm".to_owned(), npm_grants());
        hot.namespace_policies
            .insert("npm".to_owned(), vec![("@acme".to_owned(), chain(vec![]))]);
    }

    let inside = svc.handle(proxied_read("@acme/ci")).await.unwrap();
    assert!(
        matches!(inside, ProxyResponse::Stream(_)),
        "the namespace's empty chain must judge @acme/ci"
    );
    let outside = svc.handle(proxied_read("left-pad")).await.unwrap();
    assert!(
        matches!(&outside, ProxyResponse::Denied { reason, .. } if reason == "release_age_gate refused"),
        "a package outside the namespace keeps the registry's chain"
    );
}

/// A store holding one version-tier exemption, for the proxy's own funnel.
struct OneExemption(crate::ports::StoredPolicy);

#[async_trait]
impl crate::ports::PolicyRepository for OneExemption {
    async fn policy_for(
        &self,
        registry: &str,
        package: &str,
        version: Option<&str>,
    ) -> Result<Vec<crate::ports::StoredPolicy>, CoreError> {
        let key = version.map(|v| crate::ports::version_node_key(package, v));
        Ok(
            (self.0.registry == registry && key.as_deref() == Some(self.0.node_key.as_str()))
                .then(|| self.0.clone())
                .into_iter()
                .collect(),
        )
    }
    async fn put_policy(&self, _p: crate::ports::StoredPolicy) -> Result<(), CoreError> {
        Ok(())
    }
    async fn delete_policy(
        &self,
        _r: &str,
        _k: crate::ports::NodeKind,
        _n: &str,
    ) -> Result<(), CoreError> {
        Ok(())
    }
    async fn policy_on_node(
        &self,
        _r: &str,
        _k: crate::ports::NodeKind,
        _n: &str,
    ) -> Result<Option<crate::ports::StoredPolicy>, CoreError> {
        Ok(None)
    }
    async fn exemptions_in_registry(
        &self,
        _r: &str,
    ) -> Result<Vec<crate::ports::StoredPolicy>, CoreError> {
        Ok(Vec::new())
    }
    async fn delete_package_policy(&self, _r: &str, _p: &str) -> Result<(), CoreError> {
        Ok(())
    }
}

fn cve_exemption(name: &str, version: &str) -> crate::ports::StoredPolicy {
    use crate::entities::{GateExemption, RuleOverride};
    use crate::ports::{version_node_key, NodeKind, StoredPolicy};
    let mut policy = StoredPolicy::new("npm", NodeKind::Version, version_node_key(name, version));
    let exemption = GateExemption {
        exempt: true,
        gate: "cve_gate".to_owned(),
        exempt_until: Utc::now() + chrono::Duration::days(30),
        reason: "assessed: not reachable from our usage".to_owned(),
        granted_by: Some("sec".to_owned()),
        self_approved: false,
    };
    policy.rules.push(RuleOverride {
        gate: "cve_gate".to_owned(),
        settings: serde_json::to_value(&exemption).unwrap(),
    });
    policy
}

/// An exemption written on a version silences its gate on the **proxied**
/// download — and only its gate. The proxy used to run the chain unfiltered,
/// so the documented "this CVE does not apply to us" changed nothing for a
/// package nobody had published locally.
#[tokio::test]
async fn an_exemption_silences_its_gate_on_a_proxied_download() {
    let rules = || -> Vec<Box<dyn crate::rules::Rule>> { vec![Box::new(NamedDeny("cve_gate"))] };

    // Control: the gate refuses while no exemption exists.
    let svc = proxy("npm", Arc::new(FixedRegistry), SpyRepo::new(), rules());
    assert!(matches!(
        svc.handle(proxied_read("left-pad")).await.unwrap(),
        ProxyResponse::Denied { .. }
    ));

    let svc = proxy("npm", Arc::new(FixedRegistry), SpyRepo::new(), rules());
    svc.hot.write().await.policy_repo =
        Some(Arc::new(OneExemption(cve_exemption("left-pad", "1.0.0"))));
    assert!(
        matches!(
            svc.handle(proxied_read("left-pad")).await.unwrap(),
            ProxyResponse::Stream(_)
        ),
        "the exempted gate must not refuse the version it was written on"
    );
    assert!(
        matches!(
            svc.handle(proxied_read("other")).await.unwrap(),
            ProxyResponse::Denied { .. }
        ),
        "an exemption reaches the coordinate it names and no other"
    );

    let svc = proxy(
        "npm",
        Arc::new(FixedRegistry),
        SpyRepo::new(),
        vec![
            Box::new(NamedDeny("cve_gate")),
            Box::new(NamedDeny("version_gate")),
        ],
    );
    svc.hot.write().await.policy_repo =
        Some(Arc::new(OneExemption(cve_exemption("left-pad", "1.0.0"))));
    assert!(
        matches!(
            svc.handle(proxied_read("left-pad")).await.unwrap(),
            ProxyResponse::Denied { reason, .. } if reason == "version_gate refused"
        ),
        "a gate the exemption does not name keeps refusing"
    );
}

// ── RFC 0048 phase 1b: per-registry limit, `revalidate` ───────────────────

/// An upstream whose answer the test changes between requests, counting
/// every artifact fetch.
struct ScriptedRegistry {
    body: Mutex<Result<&'static str, &'static str>>,
    fetches: std::sync::atomic::AtomicUsize,
}

impl ScriptedRegistry {
    fn new(body: &'static str) -> Arc<Self> {
        Arc::new(Self {
            body: Mutex::new(Ok(body)),
            fetches: Default::default(),
        })
    }
    fn set(&self, next: Result<&'static str, &'static str>) {
        *self.body.lock().unwrap() = next;
    }
    fn fetches(&self) -> usize {
        self.fetches.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl RegistryClient for ScriptedRegistry {
    fn registry_type(&self) -> &str {
        "generic"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        FixedRegistry.resolve_metadata(pkg).await
    }
    async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        self.fetches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let body = (*self.body.lock().unwrap()).map_err(|e| CoreError::Registry(e.into()))?;
        Ok(FetchedArtifact {
            stream: Box::pin(stream::once(async move {
                Ok::<Bytes, CoreError>(Bytes::from_static(body.as_bytes()))
            })),
            cache_control: None,
        })
    }
}

fn generic_req(path: &str) -> ProxyRequest {
    ProxyRequest {
        package_id: PackageId::new("gen", "repo", "_").with_artifact(path),
        ..req("gen")
    }
}

async fn body_of(resp: ProxyResponse) -> String {
    use futures::StreamExt;
    let ProxyResponse::Stream(mut s) = resp else {
        panic!("not a stream")
    };
    let mut out = Vec::new();
    while let Some(chunk) = s.next().await {
        out.extend_from_slice(&chunk.unwrap());
    }
    String::from_utf8(out).unwrap()
}

async fn revalidating(client: Arc<ScriptedRegistry>) -> ProxyService {
    let svc = proxy("gen", client, SpyRepo::new(), vec![]);
    svc.hot.write().await.generic_revalidate.insert(
        "gen".into(),
        Arc::new(vec![glob::Pattern::new("release/*.txt").unwrap()]),
    );
    svc
}

#[tokio::test]
async fn a_revalidated_path_is_served_stale_on_upstream_error() {
    let client = ScriptedRegistry::new("v1");
    let svc = revalidating(client.clone()).await;
    let path = "release/stable.txt";
    assert_eq!(
        body_of(svc.handle(generic_req(path)).await.unwrap()).await,
        "v1"
    );

    // Cached, yet asked upstream again: the new answer is served and stored.
    client.set(Ok("v2"));
    assert_eq!(
        body_of(svc.handle(generic_req(path)).await.unwrap()).await,
        "v2"
    );
    assert_eq!(client.fetches(), 2);

    // Upstream down: the cached copy, not an error.
    client.set(Err("upstream down"));
    assert_eq!(
        body_of(svc.handle(generic_req(path)).await.unwrap()).await,
        "v2"
    );
    assert_eq!(client.fetches(), 3);
}

/// Under a shared lease the fill checks storage before fetching (R5); a
/// revalidating request found the copy there on purpose and still fetches.
#[tokio::test]
async fn a_revalidated_path_refetches_under_a_shared_lease() {
    let client = ScriptedRegistry::new("v1");
    let mut svc = revalidating(client.clone()).await;
    svc.fills = Arc::new(fill::FillCoordinator::new(
        Arc::new(crate::ports::InMemoryFillLeases::default().as_shared()),
        "a".into(),
    ));
    let path = "release/stable.txt";
    body_of(svc.handle(generic_req(path)).await.unwrap()).await;
    client.set(Ok("v2"));
    assert_eq!(
        body_of(svc.handle(generic_req(path)).await.unwrap()).await,
        "v2"
    );
    assert_eq!(client.fetches(), 2);
}

#[tokio::test]
async fn an_unlisted_path_is_not_revalidated() {
    let client = ScriptedRegistry::new("v1");
    let svc = revalidating(client.clone()).await;
    // `*` stays inside one segment, so a deeper path is not a match.
    for path in ["release/1.0/tool.tar.gz", "release/sub/stable.txt"] {
        body_of(svc.handle(generic_req(path)).await.unwrap()).await;
        client.set(Ok("v2"));
        assert_eq!(
            body_of(svc.handle(generic_req(path)).await.unwrap()).await,
            "v1",
            "{path}"
        );
        client.set(Ok("v1"));
    }
    assert_eq!(client.fetches(), 2, "each path fetched once, then cached");
}

#[tokio::test]
async fn a_registry_limit_overrides_the_instance_limit() {
    // FixedRegistry sends more than 5 bytes.
    let svc = proxy("npm", Arc::new(FixedRegistry), SpyRepo::new(), vec![]);
    {
        let mut hot = svc.hot.write().await;
        hot.max_artifact_size_bytes = Some(5);
        hot.registry_artifact_limits.insert("npm".into(), 1_000);
    }
    assert!(
        matches!(svc.handle(req("npm")).await, Ok(ProxyResponse::Stream(_))),
        "raised above the instance limit"
    );

    let svc = proxy("npm", Arc::new(FixedRegistry), SpyRepo::new(), vec![]);
    svc.hot
        .write()
        .await
        .registry_artifact_limits
        .insert("npm".into(), 5);
    assert!(
        matches!(
            svc.handle(req("npm")).await,
            Err(CoreError::PayloadTooLarge(_))
        ),
        "lowered below the 500 MiB default"
    );
}

// ── RFC 0048 phase 1b: the detached single-flight cold fill ───────────────

/// An upstream whose body the test feeds chunk by chunk, so a fill can be
/// observed half-way. A second fetch finds no body and fails, which is what
/// "fetched upstream once" is asserted against.
struct GatedRegistry {
    body: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Result<Bytes, CoreError>>>>,
    checksum: Option<String>,
    fetches: std::sync::atomic::AtomicUsize,
}

impl GatedRegistry {
    fn new(
        checksum: Option<String>,
    ) -> (
        Arc<Self>,
        tokio::sync::mpsc::UnboundedSender<Result<Bytes, CoreError>>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let reg = Arc::new(Self {
            body: Mutex::new(Some(rx)),
            checksum,
            fetches: Default::default(),
        });
        (reg, tx)
    }
    fn fetches(&self) -> usize {
        self.fetches.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl RegistryClient for GatedRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        let mut meta = FixedRegistry.resolve_metadata(pkg).await?;
        meta.checksum = self.checksum.clone();
        Ok(meta)
    }
    async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        self.fetches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let rx = self
            .body
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| CoreError::Registry("fetched upstream twice".into()))?;
        Ok(FetchedArtifact {
            stream: Box::pin(futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|c| (c, rx))
            })),
            cache_control: None,
        })
    }
}

async fn read_all(s: ByteStream) -> Result<Vec<u8>, CoreError> {
    use futures::StreamExt;
    let mut s = s;
    let mut out = Vec::new();
    while let Some(chunk) = s.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out)
}

fn stream_of(resp: ProxyResponse) -> ByteStream {
    match resp {
        ProxyResponse::Stream(s) => s,
        _ => panic!("not a stream"),
    }
}

#[tokio::test]
async fn concurrent_cold_misses_fetch_upstream_once() {
    let (client, tx) = GatedRegistry::new(None);
    let svc = proxy("npm", client.clone(), SpyRepo::new(), vec![]);
    let (a, b) = (svc.clone(), svc.clone());
    let first = tokio::spawn(async move { read_all(stream_of(a.handle(req("npm")).await?)).await });
    let second =
        tokio::spawn(async move { read_all(stream_of(b.handle(req("npm")).await?)).await });
    for part in ["one-", "two-", "three"] {
        tx.send(Ok(Bytes::from_static(part.as_bytes()))).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(tx);
    assert_eq!(first.await.unwrap().unwrap(), b"one-two-three");
    assert_eq!(second.await.unwrap().unwrap(), b"one-two-three");
    assert_eq!(client.fetches(), 1, "the second miss joined the first fill");
}

#[tokio::test]
async fn a_client_disconnect_does_not_cancel_the_fill() {
    let (client, tx) = GatedRegistry::new(None);
    let svc = proxy("npm", client.clone(), SpyRepo::new(), vec![]);
    tx.send(Ok(Bytes::from_static(b"one-"))).unwrap();
    tx.send(Ok(Bytes::from_static(b"two-"))).unwrap();
    // Two chunks in: the first is readable, so the answer starts streaming.
    let stream = stream_of(svc.handle(req("npm")).await.unwrap());
    drop(stream); // the client goes away mid-body
    tx.send(Ok(Bytes::from_static(b"three"))).unwrap();
    drop(tx);
    let key = proxy_artifact_key(&req("npm").package_id);
    for _ in 0..100 {
        if svc.storage.exists(&key).await.unwrap() && svc.fills.is_idle() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The retry is a cache hit with the whole body, not a second fetch.
    let body = read_all(stream_of(svc.handle(req("npm")).await.unwrap()))
        .await
        .unwrap();
    assert_eq!(body, b"one-two-three");
    assert_eq!(client.fetches(), 1);
}

#[tokio::test]
async fn a_streamed_mismatch_resets_and_caches_nothing() {
    // The advertised digest is of other bytes: blocked on mismatch by default.
    let wrong = crate::services::integrity::sha256_hex(b"not these bytes");
    let (client, tx) = GatedRegistry::new(Some(wrong));
    let svc = proxy("npm", client, SpyRepo::new(), vec![]);
    tx.send(Ok(Bytes::from_static(b"one-"))).unwrap();
    tx.send(Ok(Bytes::from_static(b"two-"))).unwrap();
    let stream = stream_of(svc.handle(req("npm")).await.unwrap());
    tx.send(Ok(Bytes::from_static(b"three"))).unwrap();
    drop(tx);
    let err = read_all(stream)
        .await
        .expect_err("a mismatched body must not end cleanly");
    assert!(matches!(err, CoreError::IntegrityFailure(_)), "{err:?}");
    let key = proxy_artifact_key(&req("npm").package_id);
    assert!(!svc.storage.exists(&key).await.unwrap(), "nothing promoted");
}

// ── RFC 0048-bis phase 2: the fill's bytes as segments in storage ─────────

fn staging_keys(svc: &ProxyService) -> Vec<String> {
    futures::executor::block_on(svc.storage.list_keys(crate::ports::STAGING_PREFIX)).unwrap()
}

/// A body of two segments and a bit: streamed whole to the client, promoted
/// onto the artifact key, and no segment left behind.
#[tokio::test]
async fn a_multi_segment_fill_is_served_whole_and_promoted() {
    let (client, tx) = GatedRegistry::new(None);
    let svc = proxy("npm", client.clone(), SpyRepo::new(), vec![]);
    let seg = crate::ports::FILL_SEGMENT_BYTES;
    let mut body = vec![b'a'; seg];
    body.extend(vec![b'b'; seg]);
    body.extend_from_slice(b"tail");
    // Uneven chunks, so segment boundaries fall inside them.
    for part in body.chunks(3 * 1024 * 1024 + 7) {
        tx.send(Ok(Bytes::copy_from_slice(part))).unwrap();
    }
    drop(tx);
    let got = read_all(stream_of(svc.handle(req("npm")).await.unwrap()))
        .await
        .unwrap();
    assert_eq!(got.len(), body.len());
    assert!(got == body);
    let key = proxy_artifact_key(&req("npm").package_id);
    for _ in 0..100 {
        if svc.fills.is_idle() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(svc.storage.exists(&key).await.unwrap(), "promoted");
    assert!(
        staging_keys(&svc).is_empty(),
        "segments deleted after promotion"
    );
    assert_eq!(client.fetches(), 1);
}

/// T3: what another replica reads — the lease's committed count and the
/// segments in storage — never reaches the end of a body whose digest
/// failed; the fill ends `Failed` and its segments are deleted.
#[tokio::test]
async fn a_remote_reader_never_completes_an_unverified_body() {
    use crate::ports::{FillLeases, InMemoryFillLeases, Phase, Taken};
    use futures::StreamExt;

    let wrong = crate::services::integrity::sha256_hex(b"not these bytes");
    let (client, tx) = GatedRegistry::new(Some(wrong));
    let leases = Arc::new(InMemoryFillLeases::default());
    let mut svc = proxy("npm", client, SpyRepo::new(), vec![]);
    svc.fills = Arc::new(fill::FillCoordinator::new(leases.clone(), "a".into()));
    let key = proxy_artifact_key(&req("npm").package_id);
    let seg = crate::ports::FILL_SEGMENT_BYTES;

    let local = {
        let svc = svc.clone();
        tokio::spawn(async move { read_all(stream_of(svc.handle(req("npm")).await?)).await })
    };
    tx.send(Ok(Bytes::from(vec![b'a'; seg]))).unwrap();
    tx.send(Ok(Bytes::from_static(b"b"))).unwrap();
    // `expired(0)` lists every lease without taking one: wait for the fill's.
    while leases.expired(Duration::ZERO).await.unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Segment 0 is committed once segment 1 has a byte.
    let state = loop {
        match leases.take(&key, "b").await.unwrap() {
            Taken::Running(s) if s.committed == 1 => break s,
            Taken::Running(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            Taken::Started { .. } => panic!("the fill holds the lease"),
        }
    };
    let mut follow = leases.follow(&key, state.fill);
    let staged = crate::ports::fill_staging_key(state.fill, &key);
    let segment0 = svc.storage.get_segment(&staged, 0).await.unwrap().unwrap();
    assert_eq!(read_all(segment0).await.unwrap().len(), seg);
    assert!(
        svc.storage.get_segment(&staged, 1).await.unwrap().is_none(),
        "the open segment is not in storage"
    );

    tx.send(Ok(Bytes::from_static(b"c"))).unwrap();
    drop(tx);
    let mut last = None;
    while let Some(s) = follow.next().await {
        let s = s.unwrap();
        assert!(
            !matches!(s.phase, Phase::Verified { .. } | Phase::Done),
            "an unverified body is never released: {s:?}"
        );
        assert!(s.committed <= 1, "the last segment is never committed");
        last = Some(s.phase);
    }
    assert!(matches!(last, Some(Phase::Failed(_))), "{last:?}");
    let err = local
        .await
        .unwrap()
        .expect_err("the local reader is reset too");
    assert!(matches!(err, CoreError::IntegrityFailure(_)), "{err:?}");
    for _ in 0..100 {
        if staging_keys(&svc).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        staging_keys(&svc).is_empty(),
        "the failed fill's segments are deleted"
    );
    assert!(!svc.storage.exists(&key).await.unwrap(), "nothing promoted");
}

// ── RFC 0048-bis phase 3: two replicas on one lease and one storage ───────

/// Replica B of `a`: its own coordinator (its own per-process map), the same
/// storage and the same lease, as two servers on one database and bucket.
fn second_replica(a: &ProxyService, leases: Arc<dyn crate::ports::FillLeases>) -> ProxyService {
    let mut b = a.clone();
    b.fills = Arc::new(fill::FillCoordinator::new(leases, "b".into()));
    b
}

/// §6.P obs. 1 and 2, in process: B follows A's fill instead of fetching,
/// is served the committed segment while A is still filling, and both get
/// the whole body from one upstream fetch.
#[tokio::test]
async fn two_replicas_fetch_a_cold_artifact_once() {
    use crate::ports::FillLeases;
    let (client, tx) = GatedRegistry::new(None);
    let leases = Arc::new(crate::ports::InMemoryFillLeases::default());
    let mut a = proxy("npm", client.clone(), SpyRepo::new(), vec![]);
    a.fills = Arc::new(fill::FillCoordinator::new(leases.clone(), "a".into()));
    let b = second_replica(&a, leases.clone());
    let seg = crate::ports::FILL_SEGMENT_BYTES;

    let on_a = {
        let a = a.clone();
        tokio::spawn(async move { read_all(stream_of(a.handle(req("npm")).await?)).await })
    };
    tx.send(Ok(Bytes::from(vec![b'a'; seg]))).unwrap();
    tx.send(Ok(Bytes::from_static(b"b"))).unwrap();
    while leases.expired(Duration::ZERO).await.unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let Some(mut on_b) = (async {
        for _ in 0..200 {
            if let Ok(ProxyResponse::Stream(s)) = b.handle(req("npm")).await {
                return Some(s);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        None
    })
    .await
    else {
        panic!("B joins A's fill")
    };
    let mut got = Vec::new();
    while got.len() < seg {
        use futures::StreamExt;
        got.extend_from_slice(&on_b.next().await.unwrap().unwrap());
    }
    assert_eq!(
        got.len(),
        seg,
        "B read the committed segment before the end"
    );
    assert_eq!(client.fetches(), 1, "B made no upstream request");
    tx.send(Ok(Bytes::from_static(b"cd"))).unwrap();
    drop(tx);
    got.extend(read_all(on_b).await.unwrap());
    let mut want = vec![b'a'; seg];
    want.extend_from_slice(b"bcd");
    assert!(got == want, "B's body is whole");
    assert!(on_a.await.unwrap().unwrap() == want);
    assert_eq!(client.fetches(), 1);
    for _ in 0..200 {
        if a.fills.is_idle() && b.fills.is_idle() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(b.fills.is_idle(), "the follower ended with the fill");
}

/// R4 and R7: a holder that stops without a word is followed until its lease
/// expires, the follower's client is reset, and its retry takes the lease
/// over, deletes the dead fill's segments and fills from zero.
#[tokio::test]
async fn a_takeover_after_expiry_refetches_and_deletes_the_old_segments() {
    use crate::ports::{FillLeases, Taken};
    let (client, tx) = GatedRegistry::new(None);
    let ttl = Duration::from_millis(150);
    let leases = Arc::new(crate::ports::InMemoryFillLeases::with_ttl(ttl));
    let a = proxy("npm", client.clone(), SpyRepo::new(), vec![]);
    let b = second_replica(&a, leases.clone());
    let key = proxy_artifact_key(&req("npm").package_id);
    let seg = crate::ports::FILL_SEGMENT_BYTES;

    // A dead holder: it took the lease, committed one segment and was killed.
    let Taken::Started { fill: dead, .. } = leases.take(&key, "a").await.unwrap() else {
        panic!("the first take starts")
    };
    let dead_staged = crate::ports::fill_staging_key(dead, &key);
    b.storage
        .put_segment(&dead_staged, 0, Bytes::from(vec![b'x'; seg]))
        .await
        .unwrap();
    assert!(leases.commit(&key, dead, 1).await.unwrap());

    let err = read_all(stream_of(b.handle(req("npm")).await.unwrap()))
        .await
        .expect_err("a follower of a dead fill is reset");
    assert!(err.to_string().contains("stopped"), "{err}");
    assert_eq!(client.fetches(), 0, "following fetches nothing");

    tx.send(Ok(Bytes::from_static(b"fresh"))).unwrap();
    drop(tx);
    let got = read_all(stream_of(b.handle(req("npm")).await.unwrap()))
        .await
        .unwrap();
    assert_eq!(
        got, b"fresh",
        "restart, not resume: no byte of the dead fill"
    );
    assert_eq!(client.fetches(), 1);
    assert!(
        b.storage
            .get_segment(&dead_staged, 0)
            .await
            .unwrap()
            .is_none(),
        "the takeover deleted the dead fill's segments"
    );
}

/// R5: a shared lease taken after another replica's fill ended serves the
/// artifact from storage instead of fetching it again.
#[tokio::test]
async fn a_lease_taken_after_the_fill_ended_elsewhere_serves_from_storage() {
    let (client, _tx) = GatedRegistry::new(None);
    let leases = Arc::new(crate::ports::InMemoryFillLeases::default().as_shared());
    let mut svc = proxy("npm", client.clone(), SpyRepo::new(), vec![]);
    svc.fills = Arc::new(fill::FillCoordinator::new(leases, "a".into()));
    let key = proxy_artifact_key(&req("npm").package_id);
    let (fill::Joined::Started(mut writer), storage) = (
        svc.fills.join_or_start(&key, &svc.storage),
        svc.storage.clone(),
    ) else {
        panic!("the first request starts")
    };
    // The other replica promoted while this request was between its miss and
    // its lease.
    storage
        .store(&key, Bytes::from_static(b"cached"), Default::default())
        .await
        .unwrap();
    assert!(matches!(
        writer.start(Arc::from("npm"), false).await,
        fill::Start::Cached
    ));
    assert_eq!(client.fetches(), 0);
}

/// R9: a `no-store` answer is not shared across replicas: each replica
/// fetches and serves its own copy, and none is stored.
#[tokio::test]
async fn no_store_is_never_shared_across_replicas() {
    let leases = Arc::new(crate::ports::InMemoryFillLeases::default().as_shared());
    let mut a = proxy(
        "npm",
        Arc::new(NoStoreArtifactRegistry::default()),
        SpyRepo::new(),
        vec![],
    );
    a.fills = Arc::new(fill::FillCoordinator::new(leases.clone(), "a".into()));
    let b = second_replica(&a, leases);
    let key = format!("artifact:{}", req("npm").package_id.cache_key());
    for replica in [&a, &b] {
        let body = read_all(stream_of(replica.handle(req("npm")).await.unwrap()))
            .await
            .unwrap();
        assert!(!body.is_empty(), "each replica serves its own fetch");
    }
    assert!(!a.storage.exists(&key).await.unwrap(), "nothing stored");
}

/// T7: an upstream that stalls until its read timeout errors the body; the
/// fill fails, its reader is reset, and the lease is free for a retry.
#[tokio::test]
async fn a_stalled_upstream_ends_the_fill_and_its_lease() {
    use crate::ports::{FillLeases, Taken};
    let (client, tx) = GatedRegistry::new(None);
    let leases = Arc::new(crate::ports::InMemoryFillLeases::default());
    let mut svc = proxy("npm", client, SpyRepo::new(), vec![]);
    svc.fills = Arc::new(fill::FillCoordinator::new(leases.clone(), "a".into()));
    // Two chunks: the newest is withheld, so the response starts on the first.
    tx.send(Ok(Bytes::from_static(b"some-"))).unwrap();
    tx.send(Ok(Bytes::from_static(b"more-"))).unwrap();
    let stream = stream_of(svc.handle(req("npm")).await.unwrap());
    tx.send(Err(CoreError::Registry("upstream read timed out".into())))
        .unwrap();
    drop(tx); // the timed-out connection is gone
    tokio::time::timeout(Duration::from_secs(5), read_all(stream))
        .await
        .expect("the reader is not stranded")
        .expect_err("a stalled body never ends cleanly");
    let key = proxy_artifact_key(&req("npm").package_id);
    for _ in 0..100 {
        if svc.fills.is_idle() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        matches!(
            leases.take(&key, "b").await.unwrap(),
            Taken::Started { previous: None, .. }
        ),
        "the failed fill released its lease"
    );
    assert!(!svc.storage.exists(&key).await.unwrap(), "nothing stored");
}

/// Answers `latest` with whatever `latest` currently is; serves bytes named
/// after the version asked for.
struct MovingLatestRegistry {
    latest: Mutex<String>,
}

#[async_trait]
impl RegistryClient for MovingLatestRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        let mut id = pkg.clone();
        if id.version == "latest" {
            id.version = self.latest.lock().unwrap().clone();
        }
        Ok(PackageMetadata {
            id,
            published_at: Some(Utc::now() - chrono::Duration::days(30)),
            download_url: None,
            checksum: None,
            is_signed: None,
            extra: serde_json::json!({}),
            cache_control: None,
        })
    }
    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        let version = if pkg.version == "latest" {
            self.latest.lock().unwrap().clone()
        } else {
            pkg.version.clone()
        };
        let data = Bytes::from(format!("bytes-{version}"));
        Ok(FetchedArtifact {
            stream: Box::pin(stream::once(async move { Ok::<Bytes, CoreError>(data) })),
            cache_control: None,
        })
    }
}

/// Denies the one version named in `blocked`, judged on the resolved id.
struct BlockVersionRule(Arc<Mutex<Option<String>>>);

#[async_trait]
impl crate::rules::Rule for BlockVersionRule {
    fn name(&self) -> &str {
        "block_version"
    }
    async fn evaluate(&self, ctx: &crate::rules::RuleContext<'_>) -> crate::rules::RuleDecision {
        if self.0.lock().unwrap().as_deref() == Some(ctx.package.id.version.as_str()) {
            crate::rules::RuleDecision::Deny {
                reason: "blocked".to_owned(),
            }
        } else {
            crate::rules::RuleDecision::Allow
        }
    }
}

#[tokio::test]
async fn latest_never_serves_a_version_blocked_after_it_was_cached() {
    let client = Arc::new(MovingLatestRegistry {
        latest: Mutex::new("1.0.0".into()),
    });
    let blocked = Arc::new(Mutex::new(None));
    let svc = proxy(
        "crates",
        client.clone(),
        SpyRepo::new(),
        vec![Box::new(BlockVersionRule(Arc::clone(&blocked)))],
    );
    let latest = || ProxyRequest {
        package_id: PackageId::new("crates", "serde", "latest").with_artifact("dl"),
        ..req("crates")
    };

    assert_eq!(
        body_of(svc.handle(latest()).await.unwrap()).await,
        "bytes-1.0.0"
    );

    // 1.0.0 is blocked, upstream moves on, the metadata entry expires.
    *blocked.lock().unwrap() = Some("1.0.0".into());
    *client.latest.lock().unwrap() = "1.0.1".into();
    svc.cache
        .invalidate(&super::proxy_meta_key(&latest().package_id))
        .await
        .unwrap();

    assert_eq!(
        body_of(svc.handle(latest()).await.unwrap()).await,
        "bytes-1.0.1",
        "`latest` resolved to 1.0.1 must not be answered with the cached 1.0.0 bytes"
    );
}

/// Counts upstream resolves; each one takes long enough for the others to pile up.
struct SlowCountingRegistry(std::sync::atomic::AtomicUsize);

#[async_trait]
impl RegistryClient for SlowCountingRegistry {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        FixedRegistry.resolve_metadata(pkg).await
    }
    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        FixedRegistry.fetch_artifact(pkg).await
    }
}

#[tokio::test]
async fn concurrent_metadata_misses_resolve_upstream_once() {
    let client = Arc::new(SlowCountingRegistry(Default::default()));
    let svc = proxy("npm", client.clone(), SpyRepo::new(), vec![]);
    let results = futures::future::join_all((0..10).map(|_| svc.handle(req("npm")))).await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(client.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

// ── RFC 0058 §5.3 L5 / L7: the memory controls ─────────────────────────────

/// `inner` under another kind's name: the budget is drawn by kind.
struct AsKind(&'static str, Arc<dyn RegistryClient>);

#[async_trait]
impl RegistryClient for AsKind {
    fn registry_type(&self) -> &str {
        self.0
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        self.1.resolve_metadata(pkg).await
    }
    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        self.1.fetch_artifact(pkg).await
    }
}

/// A proxy for `kind` whose fills draw from a budget of `permits`.
fn budgeted(
    kind: &'static str,
    client: Arc<dyn RegistryClient>,
    permits: u32,
) -> (
    ProxyService,
    Arc<crate::services::transfer_budget::TransferBudget>,
) {
    let budget = crate::services::transfer_budget::TransferBudget::new(permits);
    let mut svc = proxy(
        "reg",
        Arc::new(AsKind(kind, client)),
        SpyRepo::new(),
        vec![],
    );
    svc.fills = Arc::new(super::FillCoordinator::default().with_budget(Arc::clone(&budget)));
    (svc, budget)
}

#[tokio::test(start_paused = true)]
async fn a_huggingface_fill_waits_for_a_permit_and_is_refused_after_the_wait() {
    use crate::services::transfer_budget::TransferClass;
    let (client, _tx) = GatedRegistry::new(None);
    let (svc, budget) = budgeted("huggingface", client.clone(), 1);
    let _other = budget
        .acquire(TransferClass::Download, "someone else")
        .await
        .unwrap();
    let start = tokio::time::Instant::now();
    let refused = svc.handle(req("reg")).await;
    assert!(
        matches!(refused, Err(CoreError::TransferBusy(_))),
        "{:?}",
        refused.err()
    );
    assert_eq!(
        start.elapsed(),
        crate::services::transfer_budget::DOWNLOAD_WAIT
    );
    assert_eq!(client.fetches(), 0, "refused before the upstream was asked");
    // Its own kind, so a reader of a lease row never takes it for a failure.
    let busy = crate::ports::FillError::from(&CoreError::TransferBusy("x".into()));
    assert!(matches!(busy.to_core(), CoreError::TransferBusy(_)));
}

#[tokio::test]
async fn a_joiner_takes_no_permit_and_the_fill_returns_its_own() {
    let (client, tx) = GatedRegistry::new(None);
    let (svc, budget) = budgeted("huggingface", client.clone(), 1);
    let (a, b) = (svc.clone(), svc.clone());
    let first = tokio::spawn(async move { read_all(stream_of(a.handle(req("reg")).await?)).await });
    tx.send(Ok(Bytes::from_static(b"one-"))).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(budget.held(), 1, "the fill holds the only permit");
    // The budget is full: a joiner that asked for a permit would wait and be
    // refused, so its whole body is the proof it asked for none.
    let second =
        tokio::spawn(async move { read_all(stream_of(b.handle(req("reg")).await?)).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(budget.held(), 1, "the joiner took none");
    tx.send(Ok(Bytes::from_static(b"two"))).unwrap();
    drop(tx);
    assert_eq!(first.await.unwrap().unwrap(), b"one-two");
    assert_eq!(second.await.unwrap().unwrap(), b"one-two");
    assert_eq!(client.fetches(), 1);
    assert_eq!(budget.held(), 0, "returned once the fill sealed");
}

#[tokio::test]
async fn an_npm_fill_takes_no_permit() {
    use crate::services::transfer_budget::TransferClass;
    let (svc, budget) = budgeted("npm", Arc::new(FixedRegistry), 1);
    let _all = budget
        .acquire(TransferClass::Download, "someone else")
        .await
        .unwrap();
    let body = read_all(stream_of(svc.handle(req("reg")).await.unwrap()))
        .await
        .unwrap();
    assert!(!body.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_trickling_upstream_is_cut_at_120_s_and_returns_its_permit() {
    let (client, tx) = GatedRegistry::new(None);
    let (svc, budget) = budgeted("huggingface", client, 4);
    let reading =
        tokio::spawn(async move { read_all(stream_of(svc.handle(req("reg")).await?)).await });
    tx.send(Ok(Bytes::from_static(b"a trickle"))).unwrap();
    let start = tokio::time::Instant::now();
    let read = reading.await.unwrap();
    assert!(read.is_err(), "the cut fill is no complete body");
    assert!(start.elapsed() >= Duration::from_secs(120));
    assert!(start.elapsed() < Duration::from_secs(121));
    assert_eq!(budget.held(), 0);
    drop(tx);
}

/// A body of `chunk`-sized pieces, `total` bytes long or endless, that
/// fails the test when it is read past `fail_past`, and declares
/// `declared` bytes through its size hint.
struct Counting {
    chunk: Bytes,
    total: Option<u64>,
    fail_past: u64,
    declared: Option<usize>,
    pulled: Arc<std::sync::atomic::AtomicU64>,
}

impl futures::Stream for Counting {
    type Item = Result<Bytes, CoreError>;
    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::sync::atomic::Ordering;
        let pulled = self.pulled.load(Ordering::SeqCst);
        if self.total.is_some_and(|t| pulled >= t) {
            return std::task::Poll::Ready(None);
        }
        let now = pulled + self.chunk.len() as u64;
        assert!(now <= self.fail_past, "read {now} bytes, past the cap");
        self.pulled.store(now, Ordering::SeqCst);
        std::task::Poll::Ready(Some(Ok(self.chunk.clone())))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.declared.unwrap_or(0), self.declared)
    }
}

const MIB: u64 = 1024 * 1024;

fn counting(
    total: Option<u64>,
    fail_past: u64,
    declared: Option<usize>,
) -> (Counting, Arc<std::sync::atomic::AtomicU64>) {
    let pulled = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let body = Counting {
        chunk: Bytes::from(vec![0u8; MIB as usize]),
        total,
        fail_past,
        declared,
        pulled: Arc::clone(&pulled),
    };
    (body, pulled)
}

/// An endless `no-store` body.
struct EndlessNoStore(Mutex<Option<Counting>>);

#[async_trait]
impl RegistryClient for EndlessNoStore {
    fn registry_type(&self) -> &str {
        "test"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        FixedRegistry.resolve_metadata(pkg).await
    }
    async fn fetch_artifact(&self, _: &PackageId) -> Result<FetchedArtifact, CoreError> {
        let body = self.0.lock().unwrap().take().unwrap();
        Ok(FetchedArtifact {
            stream: Box::pin(body),
            cache_control: Some("no-store".to_owned()),
        })
    }
}

#[tokio::test]
async fn a_no_store_body_is_cut_at_the_buffer_cap_declared_size_or_not() {
    for declared in [None, Some(1024)] {
        let cap = 4 * MIB;
        // One chunk past the cap is what it takes to know it is past it.
        let (body, pulled) = counting(None, cap + MIB, declared);
        let svc = proxy(
            "npm",
            Arc::new(EndlessNoStore(Mutex::new(Some(body)))),
            SpyRepo::new(),
            vec![],
        );
        svc.hot.write().await.no_store_buffer_bytes = cap;
        let refused = svc.handle(req("npm")).await.err();
        assert!(
            matches!(&refused, Some(CoreError::Registry(m)) if m.contains("no_store_buffer_bytes")),
            "{refused:?}"
        );
        assert_eq!(
            pulled.load(std::sync::atomic::Ordering::SeqCst),
            cap + MIB,
            "declared {declared:?}"
        );
    }
}

/// One stored artifact, its body [`Counting`], its size as recorded.
struct OneStored(Mutex<Option<Counting>>, Option<u64>);

#[async_trait]
impl StorageBackend for OneStored {
    async fn store(&self, _: &str, _: Bytes, _: StorageMeta) -> Result<(), CoreError> {
        Ok(())
    }
    async fn retrieve(&self, _: &str) -> Result<Option<StoredArtifact>, CoreError> {
        Ok(self.0.lock().unwrap().take().map(|body| StoredArtifact {
            stream: Box::pin(body),
            meta: StorageMeta {
                size: self.1,
                ..StorageMeta::default()
            },
        }))
    }
    async fn exists(&self, _: &str) -> Result<bool, CoreError> {
        Ok(true)
    }
    async fn delete(&self, _: &str) -> Result<bool, CoreError> {
        Ok(false)
    }
    async fn delete_by_prefix(&self, _: &str) -> Result<usize, CoreError> {
        Ok(0)
    }
    async fn stat_by_prefix(&self, _: &str) -> Result<(u64, u64), CoreError> {
        Ok((0, 0))
    }
    async fn list_keys(&self, _: &str) -> Result<Vec<String>, CoreError> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn introspection_reads_at_most_the_scan_cap_stored_size_or_not() {
    let read = |body: Counting, size: Option<u64>, cap: u64| async move {
        let storage: Arc<dyn StorageBackend> = Arc::new(OneStored(Mutex::new(Some(body)), size));
        super::resolve::read_cached_artifact(&storage, "artifact:k", cap, "reg").await
    };
    let cap = 4 * MIB;
    // A recorded size above the cap: not a byte read.
    let (body, pulled) = counting(Some(100 * MIB), 0, None);
    assert!(read(body, Some(100 * MIB), cap).await.is_none());
    assert_eq!(pulled.load(std::sync::atomic::Ordering::SeqCst), 0);
    // No recorded size: stops one chunk past the cap.
    let (body, pulled) = counting(None, cap + MIB, None);
    assert!(read(body, None, cap).await.is_none());
    assert_eq!(pulled.load(std::sync::atomic::Ordering::SeqCst), cap + MIB);
    // Under the cap: read whole.
    let (body, _) = counting(Some(2 * MIB), 2 * MIB, None);
    let (data, turn) = read(body, None, cap).await.unwrap();
    assert_eq!(data.len() as u64, 2 * MIB);
    // The next buffer waits until the bytes in hand are let go.
    let (body, pulled) = counting(Some(2 * MIB), 2 * MIB, None);
    let next = tokio::spawn(read(body, None, cap));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(pulled.load(std::sync::atomic::Ordering::SeqCst), 0);
    drop((data, turn));
    assert!(next.await.unwrap().is_some());
}

// ── RFC 0058 §5.3 L4: content already held is linked, not fetched ──────────

/// A content-addressed store: `link_content` points a key at `blob/<hash>`
/// when that blob is there.
struct Linking(Arc<MemStorage>);

#[async_trait]
impl StorageBackend for Linking {
    async fn store(&self, key: &str, data: Bytes, meta: StorageMeta) -> Result<(), CoreError> {
        self.0.store(key, data, meta).await
    }
    async fn link_content(&self, key: &str, hash: &str, _size: u64) -> Result<bool, CoreError> {
        let blob = self
            .0
            .data
            .lock()
            .unwrap()
            .get(&format!("blob/{hash}"))
            .cloned();
        let Some(blob) = blob else { return Ok(false) };
        self.0.data.lock().unwrap().insert(key.to_owned(), blob);
        Ok(true)
    }
    async fn retrieve(&self, key: &str) -> Result<Option<StoredArtifact>, CoreError> {
        self.0.retrieve(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool, CoreError> {
        self.0.exists(key).await
    }
    async fn delete(&self, key: &str) -> Result<bool, CoreError> {
        self.0.delete(key).await
    }
    async fn delete_by_prefix(&self, prefix: &str) -> Result<usize, CoreError> {
        self.0.delete_by_prefix(prefix).await
    }
    async fn stat_by_prefix(&self, prefix: &str) -> Result<(u64, u64), CoreError> {
        self.0.stat_by_prefix(prefix).await
    }
    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, CoreError> {
        self.0.list_keys(prefix).await
    }
}

/// A Hub file whose `lfs.oid` is `sha256(BODY)`; fetching it is the bug.
struct LfsFile;

#[async_trait]
impl RegistryClient for LfsFile {
    fn registry_type(&self) -> &str {
        "huggingface"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        let mut meta = PackageMetadata::minimal(
            pkg.clone(),
            serde_json::json!({ "size": BODY.len(), "lfs": true }),
        );
        meta.checksum = Some(sha256_hex(BODY));
        Ok(meta)
    }
    async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        Err(CoreError::Registry(
            "fetched although the content is held".into(),
        ))
    }
}

fn linking_proxy(blob_held: bool) -> (ProxyService, Arc<MemStorage>, Arc<SpyArtifactMeta>) {
    let mem = MemStorage::new();
    if blob_held {
        mem.data.lock().unwrap().insert(
            format!("blob/{}", sha256_hex(BODY)),
            Bytes::from_static(BODY),
        );
    }
    let meta = SpyArtifactMeta::new();
    let mut svc = proxy("hf", Arc::new(LfsFile), SpyRepo::new(), vec![]);
    svc.storage = Arc::new(Linking(Arc::clone(&mem)));
    svc.artifact_meta = meta.clone();
    (svc, mem, meta)
}

#[tokio::test]
async fn an_lfs_file_already_held_is_linked_and_served_without_a_fetch() {
    let (svc, mem, meta) = linking_proxy(true);
    let Ok(ProxyResponse::Stream(stream)) = svc.handle(req("hf")).await else {
        panic!("served from the held blob");
    };
    let served = crate::ports::collect_byte_stream(stream).await.unwrap();
    assert_eq!(&served[..], BODY);
    let key = format!("artifact:{}", req("hf").package_id.cache_key());
    assert!(mem.data.lock().unwrap().contains_key(&key));
    assert_eq!(meta.recorded_keys(), vec![key]);
}

#[tokio::test]
async fn an_lfs_file_not_held_is_fetched() {
    let (svc, _, _) = linking_proxy(false);
    let err = svc
        .handle(req("hf"))
        .await
        .err()
        .expect("the fetch is reached");
    assert!(err.to_string().contains("fetched although"), "{err}");
}

/// Records the net value of every gauge.
#[derive(Default)]
struct GaugeSum(Arc<Mutex<f64>>);

struct SumFn(Arc<Mutex<f64>>);

impl metrics::GaugeFn for SumFn {
    fn increment(&self, v: f64) {
        *self.0.lock().unwrap() += v;
    }
    fn decrement(&self, v: f64) {
        *self.0.lock().unwrap() -= v;
    }
    fn set(&self, v: f64) {
        *self.0.lock().unwrap() = v;
    }
}

impl metrics::Recorder for GaugeSum {
    fn describe_counter(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_gauge(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn describe_histogram(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    fn register_counter(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        metrics::Counter::noop()
    }
    fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        assert_eq!(key.name(), "batlehub_proxy_fill_bytes_in_flight");
        metrics::Gauge::from_arc(Arc::new(SumFn(Arc::clone(&self.0))))
    }
    fn register_histogram(
        &self,
        _: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::noop()
    }
}

#[test]
fn bytes_in_flight_are_given_back_when_the_fill_ends() {
    let rec = GaugeSum::default();
    let during = metrics::with_local_recorder(&rec, || {
        let mut guard = super::cache::BytesInFlight {
            registry: Arc::from("reg"),
            bytes: 0,
        };
        guard.add(5);
        guard.add(7);
        let during = *rec.0.lock().unwrap();
        drop(guard);
        during
    });
    assert_eq!(during, 12.0);
    assert_eq!(*rec.0.lock().unwrap(), 0.0);
}

// ── RFC 0058 §5.3 L3: `Range` during a fill ────────────────────────────────

/// A Hub file whose upstream body arrives as the test sends it, and whose
/// ranged fetches are recorded.
struct GatedFile {
    body: Mutex<Option<tokio::sync::mpsc::Receiver<Result<Bytes, CoreError>>>>,
    from: Mutex<Vec<u64>>,
}

#[async_trait]
impl RegistryClient for GatedFile {
    fn registry_type(&self) -> &str {
        "huggingface"
    }
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        let mut meta = PackageMetadata::minimal(pkg.clone(), serde_json::json!({}));
        meta.checksum = Some(sha256_hex(BODY));
        Ok(meta)
    }
    async fn fetch_artifact(&self, _pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        let rx = self.body.lock().unwrap().take().expect("fetched once");
        Ok(FetchedArtifact {
            stream: Box::pin(stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|c| (c, rx))
            })),
            cache_control: None,
        })
    }
    async fn fetch_artifact_from(
        &self,
        _pkg: &PackageId,
        offset: u64,
    ) -> Result<FetchedArtifact, CoreError> {
        self.from.lock().unwrap().push(offset);
        Ok(FetchedArtifact {
            stream: Box::pin(stream::once(async { Ok(Bytes::from_static(b"tail")) })),
            cache_control: None,
        })
    }
}

fn gated_proxy() -> (
    Arc<ProxyService>,
    Arc<GatedFile>,
    tokio::sync::mpsc::Sender<Result<Bytes, CoreError>>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let client = Arc::new(GatedFile {
        body: Mutex::new(Some(rx)),
        from: Mutex::default(),
    });
    let svc = proxy("hf", client.clone(), SpyRepo::new(), vec![]);
    (Arc::new(svc), client, tx)
}

/// q21: a closed range during a fill is answered only once the fill is
/// verified and stored, never from bytes the digest has not covered.
#[tokio::test]
async fn a_closed_range_during_a_fill_waits_for_the_end() {
    let (svc, _, tx) = gated_proxy();
    let range = ByteRange {
        start: 4,
        end: Some(7),
    };
    let asked = tokio::spawn({
        let svc = Arc::clone(&svc);
        async move { svc.handle_range(req("hf"), range).await }
    });
    for b in BODY.chunks(5) {
        tx.send(Ok(Bytes::copy_from_slice(b))).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!asked.is_finished(), "answered before the fill ended");
    drop(tx);
    let (response, ranged) = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("answered once the fill ends")
        .unwrap()
        .unwrap();
    assert!(ranged);
    let body = crate::ports::collect_byte_stream(response.into_stream().ok().unwrap())
        .await
        .unwrap();
    assert_eq!(&body[..], &BODY[4..=7]);
}

/// q58: `bytes=N-` more than a segment past what the fill has received is
/// fetched from `N` for this request, not parked behind the fill.
#[tokio::test]
async fn a_range_beyond_the_fill_is_fetched_uncached_from_its_offset() {
    let (svc, client, _tx) = gated_proxy();
    let start = crate::ports::FILL_SEGMENT_BYTES as u64 + 10;
    let (response, ranged) = tokio::time::timeout(
        Duration::from_secs(5),
        svc.handle_range(req("hf"), ByteRange { start, end: None }),
    )
    .await
    .expect("not parked behind the fill")
    .unwrap();
    assert!(ranged);
    let body = crate::ports::collect_byte_stream(response.into_stream().ok().unwrap())
        .await
        .unwrap();
    assert_eq!(&body[..], b"tail");
    assert_eq!(*client.from.lock().unwrap(), vec![start]);
}

#[tokio::test(start_paused = true)]
async fn a_range_beyond_the_fill_unread_by_its_client_returns_its_permit_at_120_s() {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let client = Arc::new(GatedFile {
        body: Mutex::new(Some(rx)),
        from: Mutex::default(),
    });
    let budget = crate::services::transfer_budget::TransferBudget::new(8);
    let mut svc = proxy("hf", client, SpyRepo::new(), vec![]);
    svc.fills = Arc::new(super::FillCoordinator::default().with_budget(Arc::clone(&budget)));
    let start = crate::ports::FILL_SEGMENT_BYTES as u64 + 10;
    let (response, _) = svc
        .handle_range(req("hf"), ByteRange { start, end: None })
        .await
        .unwrap();
    drop(tx);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(budget.held(), 1, "only the unread ranged read holds one");
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(budget.held(), 0);
    let body = crate::ports::collect_byte_stream(response.into_stream().ok().unwrap()).await;
    assert!(body.is_err(), "the cut read is no complete body");
}
