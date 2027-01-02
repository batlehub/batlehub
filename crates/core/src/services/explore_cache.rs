use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::RwLock;

use crate::entities::{ExploreEntry, ExploreFilter, ExploreSortBy, RegistryStat};
use crate::ports::ClusterStatePort;

const TTL: Duration = Duration::from_secs(600);

/// The key carries the free-text search term and the page, so a crawler (or a
/// search-as-you-type box) mints keys with no end, and only a publish ever
/// removes one.
/// Past it, the oldest half goes (`bounded_map::make_room`); stale entries are
/// kept as fallbacks, so age alone decides.
const PACKAGES_CAP: usize = 10_000;

/// The [`ClusterStatePort`] topics an invalidation advances: `explore:{registry}`,
/// and `explore:*` for the whole cache.
pub const TOPIC_PREFIX: &str = "explore:";

struct PackageEntry {
    items: Vec<ExploreEntry>,
    count: u64,
    /// Registries covered by this query (for registry-scoped invalidation).
    registries: Vec<String>,
    cached_at: Instant,
}

struct StatsEntry {
    stats: Vec<RegistryStat>,
    registries: Vec<String>,
    cached_at: Instant,
}

/// In-memory cache for explore query results (package list + registry stats).
///
/// TTL is 10 minutes. Expired entries are kept as stale shadows so they can be
/// served when the upstream DB is unreachable. Entries are removed only by an
/// explicit `invalidate` call.
pub struct ExploreCache {
    packages: Arc<RwLock<HashMap<String, PackageEntry>>>,
    stats: Arc<RwLock<HashMap<String, StatsEntry>>>,
    ttl: Duration,
    /// Where an invalidation is announced to the other replicas, once
    /// [`Self::share_with`] has been called. Unset — a single process, a test —
    /// the cache is this process's alone, as it always was.
    cluster: OnceLock<Arc<dyn ClusterStatePort>>,
    /// The counters [`Self::apply_generations`] last saw. `None` until the
    /// first read, which only records them: there is nothing to drop yet.
    seen: tokio::sync::Mutex<Option<HashMap<String, i64>>>,
}

impl Default for ExploreCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ExploreCache {
    pub fn new() -> Self {
        Self::with_ttl(TTL)
    }

    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            packages: Arc::new(RwLock::new(HashMap::new())),
            stats: Arc::new(RwLock::new(HashMap::new())),
            ttl,
            cluster: OnceLock::new(),
            seen: tokio::sync::Mutex::new(None),
        }
    }

    // ── package list ──────────────────────────────────────────────────────────

    /// Return fresh (within TTL) package list + count, if cached.
    pub async fn get_packages(&self, key: &str) -> Option<(Vec<ExploreEntry>, u64)> {
        let map = self.packages.read().await;
        let e = map.get(key)?;
        if e.cached_at.elapsed() < self.ttl {
            Some((e.items.clone(), e.count))
        } else {
            None
        }
    }

    /// Return stale package data regardless of TTL.
    /// Returns `None` only if the key was never written or was explicitly invalidated.
    pub async fn get_stale_packages(&self, key: &str) -> Option<(Vec<ExploreEntry>, u64)> {
        let map = self.packages.read().await;
        map.get(key).map(|e| (e.items.clone(), e.count))
    }

    pub async fn set_packages(
        &self,
        key: &str,
        items: Vec<ExploreEntry>,
        count: u64,
        registries: Vec<String>,
    ) {
        let mut map = self.packages.write().await;
        if !map.contains_key(key) {
            super::bounded_map::make_room(&mut map, PACKAGES_CAP, |e| e.cached_at, None);
        }
        map.insert(
            key.to_owned(),
            PackageEntry {
                items,
                count,
                registries,
                cached_at: Instant::now(),
            },
        );
    }

    // ── registry stats ────────────────────────────────────────────────────────

    pub async fn get_stats(&self, key: &str) -> Option<Vec<RegistryStat>> {
        let map = self.stats.read().await;
        let e = map.get(key)?;
        if e.cached_at.elapsed() < self.ttl {
            Some(e.stats.clone())
        } else {
            None
        }
    }

    pub async fn get_stale_stats(&self, key: &str) -> Option<Vec<RegistryStat>> {
        let map = self.stats.read().await;
        map.get(key).map(|e| e.stats.clone())
    }

    pub async fn set_stats(&self, key: &str, stats: Vec<RegistryStat>, registries: Vec<String>) {
        let mut map = self.stats.write().await;
        map.insert(
            key.to_owned(),
            StatsEntry {
                stats,
                registries,
                cached_at: Instant::now(),
            },
        );
    }

    // ── invalidation ──────────────────────────────────────────────────────────

    /// Announce this cache's invalidations to the other replicas, and follow
    /// theirs through [`Self::apply_generations`]. Called once at startup; a
    /// second call is ignored.
    pub fn share_with(&self, cluster: Arc<dyn ClusterStatePort>) {
        let _ = self.cluster.set(cluster);
    }

    /// Invalidate cache entries, here and — once shared — on every replica.
    ///
    /// `registry = None` clears the entire cache. `registry = Some("npm")` removes
    /// only entries whose query touched that registry. Called on a local publish,
    /// a delete, the console's fetch and an artifact's first caching.
    ///
    /// A replica that handled none of those requests holds the same stale
    /// listing; the counter advanced here is what its next
    /// heartbeat reads. A failure to advance it leaves the
    /// others on their TTL, which is what they had before, so it is logged and
    /// not returned.
    pub async fn invalidate(&self, registry: Option<&str>) {
        self.invalidate_local(registry).await;
        if let Some(cluster) = self.cluster.get() {
            let topic = format!("{TOPIC_PREFIX}{}", registry.unwrap_or("*"));
            if let Err(e) = cluster.bump(&topic).await {
                tracing::warn!(topic, error = %e, "explore cache: could not announce the invalidation to other replicas");
            }
        }
    }

    /// Drop what every other replica invalidated since `now` was last read:
    /// the counters under [`TOPIC_PREFIX`], as the periodic heartbeat returns
    /// them. The first call only records them — there is nothing to drop yet.
    pub async fn apply_generations(&self, now: Vec<(String, i64)>) {
        let now: HashMap<String, i64> = now.into_iter().collect();
        let mut seen = self.seen.lock().await;
        if let Some(previous) = seen.as_ref() {
            for (topic, generation) in &now {
                if previous.get(topic) == Some(generation) {
                    continue;
                }
                // This replica's own invalidations come back here too, and
                // clearing twice is harmless.
                match topic.strip_prefix(TOPIC_PREFIX) {
                    Some("*") => self.invalidate_local(None).await,
                    Some(registry) => self.invalidate_local(Some(registry)).await,
                    None => {}
                }
            }
        }
        *seen = Some(now);
    }

    /// [`Self::invalidate`] without the announcement: for a caller every
    /// replica runs anyway (the organisation snapshot rebuild).
    pub(crate) async fn invalidate_local(&self, registry: Option<&str>) {
        match registry {
            None => {
                self.packages.write().await.clear();
                self.stats.write().await.clear();
            }
            Some(reg) => {
                self.packages
                    .write()
                    .await
                    .retain(|_, e| !e.registries.iter().any(|r| r == reg));
                self.stats
                    .write()
                    .await
                    .retain(|_, e| !e.registries.iter().any(|r| r == reg));
            }
        }
    }
}

// ── cache key helpers ─────────────────────────────────────────────────────────

pub fn packages_cache_key(filter: &ExploreFilter) -> String {
    let mut regs = filter.registries.clone();
    regs.sort();
    let sort = match filter.sort_by {
        ExploreSortBy::Downloads => "dl",
        ExploreSortBy::Name => "name",
        ExploreSortBy::Recent => "recent",
        ExploreSortBy::Fetched => "fetched",
    };
    // The name restriction is part of the key, and not optional to include: two
    // queries differing only in which packages they name would otherwise share
    // an entry, and one of them would be served the other's rows. Sorted, so a
    // search returning the same packages in a different rank order still hits.
    let mut names: Vec<String> = filter
        .name_in
        .iter()
        .map(|(r, n)| format!("{r}/{n}"))
        .collect();
    names.sort();
    // The group filter is load-bearing in the key for the same reason, and
    // `None` (no filter) must not collide with `Some(empty)` (matches nothing).
    let groups = filter.group_prefixes.as_ref().map_or_else(
        || "-".to_owned(),
        |prefixes| {
            let mut p = prefixes.clone();
            p.sort();
            format!("[{}]", p.join(","))
        },
    );
    format!(
        "exp:pkg:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}",
        filter.registry.as_deref().unwrap_or(""),
        filter.name_contains.as_deref().unwrap_or(""),
        sort,
        filter.limit,
        filter.offset,
        regs.join(","),
        viewer_key_part(&filter.viewer),
        names.join(","),
        readable_key_part(&filter.readable),
        groups,
    )
}

/// The grant tier's contribution to the key, load-bearing like the viewer's:
/// two callers a seal treats differently get different pages, and one must
/// never be served the other's. A digest, since a scope can list many names.
fn readable_key_part(scopes: &[crate::entities::ReadableScope]) -> String {
    use sha2::{Digest, Sha256};
    if scopes.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<&crate::entities::ReadableScope> = scopes.iter().collect();
    sorted.sort_by(|a, b| a.registry.cmp(&b.registry));
    let json = serde_json::to_vec(&sorted).unwrap_or_default();
    hex::encode(&Sha256::digest(json)[..12])
}

/// The viewer's contribution to the package-list cache key.
///
/// **Load-bearing for correctness, not just hit rate.** Since the result set is
/// filtered by per-package visibility, two callers with different privileges get
/// legitimately different answers to the same query. A key that ignored the
/// viewer would serve whichever of them populated the entry first to the other —
/// handing an anonymous visitor a team member's cached view of a private package
/// listing, which is precisely the leak the visibility filter exists to stop.
///
/// Groups are sorted so membership order (which varies between tokens from the
/// same provider) does not fragment the cache.
fn viewer_key_part(viewer: &crate::entities::ExploreViewer) -> String {
    if viewer.is_admin {
        // Admins bypass visibility entirely, so every admin shares one entry
        // regardless of group membership.
        return "admin".to_owned();
    }
    if !viewer.is_authenticated && viewer.groups.is_empty() {
        return "anon".to_owned();
    }
    // Raw spellings, not `member_subjects()`: those strip group spaces (org
    // membership), while RFC 0015 grants on the same listing stay exact.
    let mut groups: Vec<String> = viewer.user.iter().map(|u| format!("user:{u}")).collect();
    groups.extend(viewer.groups.iter().map(|g| format!("group:{g}")));
    groups.sort();
    groups.dedup();
    format!("u:{}", groups.join(","))
}

/// Registries that a package-list query touches (used for invalidation tracking).
pub fn packages_entry_registries(filter: &ExploreFilter) -> Vec<String> {
    let mut regs = filter.registries.clone();
    if let Some(ref r) = filter.registry {
        if !regs.contains(r) {
            regs.push(r.clone());
        }
    }
    regs
}

/// The key a per-registry stats entry is cached under.
///
/// **The viewer is part of it**, exactly as it is for `packages_cache_key`, and
/// for the reason RFC 0015 §4.4 rule 3 gives: these numbers are computed over the
/// packages this caller may see, so an identity-blind key replays one caller's
/// view to the next. That is survey finding 11 — *"the search cache held merged
/// local hits under a key that named no identity"* — arriving on the surface
/// §4.4 warns is easiest to forget, because a tile reads as presentation.
pub fn stats_cache_key(
    accessible_registries: &[String],
    viewer: &crate::entities::ExploreViewer,
) -> String {
    let mut regs = accessible_registries.to_vec();
    regs.sort();
    format!("exp:stats:{}:{}", regs.join(","), viewer_key_part(viewer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::{
        ExploreEntry, ExploreFilter, ExploreSortBy, ExploreViewer, PackageSource, RegistryStat,
    };

    fn sample_entries() -> Vec<ExploreEntry> {
        vec![ExploreEntry {
            registry: "npm".into(),
            name: "lodash".into(),
            version_count: 3,
            total_downloads: 100,
            last_accessed: None,
            source: PackageSource::Proxied,
            has_blocked: false,
            ..Default::default()
        }]
    }

    fn sample_stats() -> Vec<RegistryStat> {
        vec![RegistryStat {
            registry: "npm".into(),
            package_count: 5,
            total_downloads: 200,
            ..Default::default()
        }]
    }

    // ── package list ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn packages_fresh_hit_returns_data() {
        let cache = ExploreCache::new();
        cache
            .set_packages("k", sample_entries(), 1, vec!["npm".into()])
            .await;
        let result = cache.get_packages("k").await;
        assert!(result.is_some());
        let (items, count) = result.unwrap();
        assert_eq!(items[0].name, "lodash");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn packages_miss_on_unknown_key() {
        let cache = ExploreCache::new();
        assert!(cache.get_packages("missing").await.is_none());
    }

    #[tokio::test]
    async fn packages_expired_returns_none() {
        let cache = ExploreCache::with_ttl(Duration::from_nanos(1));
        cache
            .set_packages("k", sample_entries(), 1, vec!["npm".into()])
            .await;
        // 1 ns has elapsed by the time we get here
        assert!(cache.get_packages("k").await.is_none());
    }

    #[tokio::test]
    async fn packages_expired_stale_still_returns_data() {
        let cache = ExploreCache::with_ttl(Duration::from_nanos(1));
        cache
            .set_packages("k", sample_entries(), 1, vec!["npm".into()])
            .await;
        let result = cache.get_stale_packages("k").await;
        assert!(result.is_some());
        let (items, _) = result.unwrap();
        assert_eq!(items[0].name, "lodash");
    }

    #[tokio::test]
    async fn packages_stale_returns_none_when_never_set() {
        let cache = ExploreCache::new();
        assert!(cache.get_stale_packages("never").await.is_none());
    }

    // ── registry stats ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn stats_fresh_hit_returns_data() {
        let cache = ExploreCache::new();
        cache
            .set_stats("k", sample_stats(), vec!["npm".into()])
            .await;
        let result = cache.get_stats("k").await;
        assert!(result.is_some());
        assert_eq!(result.unwrap()[0].registry, "npm");
    }

    #[tokio::test]
    async fn stats_expired_returns_none() {
        let cache = ExploreCache::with_ttl(Duration::from_nanos(1));
        cache
            .set_stats("k", sample_stats(), vec!["npm".into()])
            .await;
        assert!(cache.get_stats("k").await.is_none());
    }

    #[tokio::test]
    async fn stats_expired_stale_still_returns_data() {
        let cache = ExploreCache::with_ttl(Duration::from_nanos(1));
        cache
            .set_stats("k", sample_stats(), vec!["npm".into()])
            .await;
        let result = cache.get_stale_stats("k").await;
        assert!(result.is_some());
        assert_eq!(result.unwrap()[0].registry, "npm");
    }

    // ── invalidation ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn invalidate_all_clears_packages_and_stats() {
        let cache = ExploreCache::new();
        cache
            .set_packages("pk", sample_entries(), 1, vec!["npm".into()])
            .await;
        cache
            .set_stats("sk", sample_stats(), vec!["npm".into()])
            .await;

        cache.invalidate(None).await;

        assert!(cache.get_stale_packages("pk").await.is_none());
        assert!(cache.get_stale_stats("sk").await.is_none());
    }

    #[tokio::test]
    async fn invalidate_by_registry_removes_only_matching_entries() {
        let cache = ExploreCache::new();
        cache
            .set_packages("npm-k", sample_entries(), 1, vec!["npm".into()])
            .await;
        cache
            .set_packages("cargo-k", vec![], 0, vec!["cargo".into()])
            .await;
        cache
            .set_stats("npm-s", sample_stats(), vec!["npm".into()])
            .await;
        cache
            .set_stats("cargo-s", vec![], vec!["cargo".into()])
            .await;

        cache.invalidate(Some("npm")).await;

        assert!(
            cache.get_stale_packages("npm-k").await.is_none(),
            "npm entry should be gone"
        );
        assert!(
            cache.get_stale_packages("cargo-k").await.is_some(),
            "cargo entry should remain"
        );
        assert!(
            cache.get_stale_stats("npm-s").await.is_none(),
            "npm stats should be gone"
        );
        assert!(
            cache.get_stale_stats("cargo-s").await.is_some(),
            "cargo stats should remain"
        );
    }

    #[tokio::test]
    async fn the_package_map_never_outgrows_its_cap() {
        let cache = ExploreCache::new();
        for i in 0..=PACKAGES_CAP {
            cache
                .set_packages(&format!("exp:pkg:q{i}"), Vec::new(), 0, Vec::new())
                .await;
        }
        assert!(cache.packages.read().await.len() <= PACKAGES_CAP);
    }

    #[tokio::test]
    async fn invalidate_unknown_registry_leaves_cache_intact() {
        let cache = ExploreCache::new();
        cache
            .set_packages("k", sample_entries(), 1, vec!["npm".into()])
            .await;
        cache.invalidate(Some("pypi")).await;
        assert!(cache.get_stale_packages("k").await.is_some());
    }

    #[tokio::test]
    async fn invalidate_entry_covering_multiple_registries() {
        let cache = ExploreCache::new();
        // An "all registries" query covers both npm and cargo
        cache
            .set_packages("k", sample_entries(), 1, vec!["npm".into(), "cargo".into()])
            .await;

        // Invalidating npm should also remove this cross-registry entry
        cache.invalidate(Some("npm")).await;
        assert!(cache.get_stale_packages("k").await.is_none());
    }

    // ── cache key helpers ─────────────────────────────────────────────────────

    #[test]
    fn packages_cache_key_is_deterministic_regardless_of_registries_order() {
        let f1 = ExploreFilter {
            registry: None,
            registries: vec!["cargo".into(), "npm".into()],
            name_contains: None,
            name_in: vec![],
            group_prefixes: None,
            sort_by: ExploreSortBy::Downloads,
            limit: 20,
            offset: 0,
            viewer: ExploreViewer::default(),
            readable: vec![],
        };
        let f2 = ExploreFilter {
            registries: vec!["npm".into(), "cargo".into()], // reversed
            ..f1.clone()
        };
        assert_eq!(packages_cache_key(&f1), packages_cache_key(&f2));
    }

    /// Two callers a seal treats differently never share a page.
    #[test]
    fn the_readable_scope_is_part_of_the_key() {
        let open = ExploreFilter::default();
        let sealed = ExploreFilter {
            readable: vec![crate::entities::ReadableScope::nothing("npm")],
            ..ExploreFilter::default()
        };
        assert_ne!(packages_cache_key(&open), packages_cache_key(&sealed));
    }

    #[test]
    fn packages_cache_key_differs_across_filter_fields() {
        let base = ExploreFilter {
            registry: None,
            registries: vec!["npm".into()],
            name_contains: None,
            name_in: vec![],
            group_prefixes: None,
            sort_by: ExploreSortBy::Downloads,
            limit: 20,
            offset: 0,
            viewer: ExploreViewer::default(),
            readable: vec![],
        };

        let with_name = ExploreFilter {
            name_contains: Some("lodash".into()),
            name_in: vec![],
            group_prefixes: None,
            ..base.clone()
        };
        let with_sort = ExploreFilter {
            sort_by: ExploreSortBy::Name,
            ..base.clone()
        };
        let with_page = ExploreFilter {
            offset: 20,
            ..base.clone()
        };
        let with_registry = ExploreFilter {
            registry: Some("npm".into()),
            registries: vec![],
            ..base.clone()
        };
        let with_group = ExploreFilter {
            group_prefixes: Some(vec!["npm/@acme/".into()]),
            ..base.clone()
        };
        let with_no_group = ExploreFilter {
            group_prefixes: Some(vec![]),
            ..base.clone()
        };

        let keys: Vec<_> = [
            base,
            with_name,
            with_sort,
            with_page,
            with_registry,
            with_group,
            with_no_group,
        ]
        .iter()
        .map(packages_cache_key)
        .collect();

        // Every key must be distinct
        for i in 0..keys.len() {
            for j in (i + 1)..keys.len() {
                assert_ne!(keys[i], keys[j], "keys[{i}] == keys[{j}]: {}", keys[i]);
            }
        }
    }

    #[test]
    fn stats_cache_key_sorts_registries() {
        let k1 = stats_cache_key(&["npm".into(), "cargo".into()], &Default::default());
        let k2 = stats_cache_key(&["cargo".into(), "npm".into()], &Default::default());
        assert_eq!(k1, k2);
    }

    #[test]
    fn packages_entry_registries_includes_registry_field() {
        let filter = ExploreFilter {
            registry: Some("npm".into()),
            registries: vec!["cargo".into()],
            ..ExploreFilter::default()
        };
        let regs = packages_entry_registries(&filter);
        assert!(regs.contains(&"npm".to_string()));
        assert!(regs.contains(&"cargo".to_string()));
    }

    #[test]
    fn packages_entry_registries_no_duplicates_when_registry_in_registries() {
        let filter = ExploreFilter {
            registry: Some("npm".into()),
            registries: vec!["npm".into()],
            ..ExploreFilter::default()
        };
        let regs = packages_entry_registries(&filter);
        assert_eq!(regs.iter().filter(|r| r.as_str() == "npm").count(), 1);
    }
}
