//! An in-process tier in front of a shared metadata cache (`[cache]
//! memory_tier_ttl_seconds`): a hit answers without a round trip to Postgres
//! or Redis. Off by default, because it trades memory for latency.
//!
//! What another replica writes or invalidates is seen here at most one TTL
//! late; what this replica writes or invalidates is seen at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use batlehub_core::error::CoreError;
use batlehub_core::ports::{CacheEntry, CacheStore};

pub struct MemoryTierCacheStore {
    inner: Arc<dyn CacheStore>,
    ttl: Duration,
    max_entries: usize,
    hot: Mutex<HashMap<String, (CacheEntry, Instant)>>,
}

impl MemoryTierCacheStore {
    pub fn new(inner: Arc<dyn CacheStore>, ttl: Duration, max_entries: usize) -> Self {
        Self {
            inner,
            ttl,
            max_entries,
            hot: Mutex::new(HashMap::new()),
        }
    }

    fn hot(&self) -> std::sync::MutexGuard<'_, HashMap<String, (CacheEntry, Instant)>> {
        self.hot.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl CacheStore for MemoryTierCacheStore {
    async fn get(&self, key: &str) -> Result<Option<CacheEntry>, CoreError> {
        if let Some((entry, at)) = self.hot().get(key) {
            if at.elapsed() < self.ttl && !entry.is_expired() {
                metrics::counter!("batlehub_cache_memory_tier_total", "result" => "hit")
                    .increment(1);
                return Ok(Some(entry.clone()));
            }
        }
        metrics::counter!("batlehub_cache_memory_tier_total", "result" => "miss").increment(1);
        let found = self.inner.get(key).await?;
        if let Some(entry) = &found {
            let mut hot = self.hot();
            batlehub_core::services::bounded_map::make_room(
                &mut hot,
                self.max_entries,
                |(_, at)| *at,
                Some(self.ttl),
            );
            hot.insert(key.to_owned(), (entry.clone(), Instant::now()));
        }
        Ok(found)
    }

    /// The shared store computes the expiry; the next `get` reads it back.
    async fn set(
        &self,
        key: &str,
        entry: CacheEntry,
        ttl: Option<Duration>,
    ) -> Result<(), CoreError> {
        self.hot().remove(key);
        self.inner.set(key, entry, ttl).await
    }

    async fn invalidate(&self, key: &str) -> Result<(), CoreError> {
        self.hot().remove(key);
        self.inner.invalidate(key).await
    }

    async fn get_stale(&self, key: &str) -> Result<Option<CacheEntry>, CoreError> {
        self.inner.get_stale(key).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::InMemoryCacheStore;
    use batlehub_core::entities::{PackageId, PackageMetadata};
    use chrono::Utc;

    fn entry(version: &str) -> CacheEntry {
        CacheEntry {
            metadata: PackageMetadata {
                id: PackageId::new("npm", "pkg", version),
                published_at: None,
                download_url: None,
                checksum: None,
                is_signed: None,
                extra: serde_json::json!({}),
                cache_control: None,
            },
            cached_at: Utc::now(),
            expires_at: None,
        }
    }

    fn version(e: Option<CacheEntry>) -> Option<String> {
        e.map(|e| e.metadata.id.version)
    }

    #[tokio::test]
    async fn a_hit_is_served_from_memory_until_the_ttl() {
        let shared = Arc::new(InMemoryCacheStore::new());
        let tier = MemoryTierCacheStore::new(shared.clone(), Duration::from_millis(200), 10);
        shared.set("k", entry("1"), None).await.unwrap();
        assert_eq!(version(tier.get("k").await.unwrap()).as_deref(), Some("1"));

        // Another replica rewrites the shared entry: this one keeps its copy
        // for at most the TTL.
        shared.set("k", entry("2"), None).await.unwrap();
        assert_eq!(version(tier.get("k").await.unwrap()).as_deref(), Some("1"));
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(version(tier.get("k").await.unwrap()).as_deref(), Some("2"));
    }

    #[tokio::test]
    async fn its_own_writes_and_invalidations_are_seen_at_once() {
        let shared = Arc::new(InMemoryCacheStore::new());
        let tier = MemoryTierCacheStore::new(shared, Duration::from_secs(60), 10);
        tier.set("k", entry("1"), None).await.unwrap();
        assert_eq!(version(tier.get("k").await.unwrap()).as_deref(), Some("1"));
        tier.set("k", entry("2"), None).await.unwrap();
        assert_eq!(version(tier.get("k").await.unwrap()).as_deref(), Some("2"));
        tier.invalidate("k").await.unwrap();
        assert!(tier.get("k").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_expired_entry_is_not_served_from_memory() {
        let shared = Arc::new(InMemoryCacheStore::new());
        let tier = MemoryTierCacheStore::new(shared, Duration::from_secs(60), 10);
        tier.set("k", entry("1"), Some(Duration::from_millis(100)))
            .await
            .unwrap();
        assert!(tier.get("k").await.unwrap().is_some());
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(tier.get("k").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn memory_stays_under_its_bound() {
        let shared = Arc::new(InMemoryCacheStore::new());
        let tier = MemoryTierCacheStore::new(shared.clone(), Duration::from_secs(60), 4);
        for i in 0..20 {
            let k = format!("k{i}");
            shared.set(&k, entry("1"), None).await.unwrap();
            tier.get(&k).await.unwrap();
        }
        assert!(tier.hot().len() <= 4);
    }
}
