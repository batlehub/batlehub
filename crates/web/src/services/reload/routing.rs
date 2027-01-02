//! The per-registry routing tables a reload swaps, and the lock they share.

use std::collections::HashMap;
use std::sync::Arc;

use batlehub_config::schema::RegistryMode;
use batlehub_core::entities::RegistryKind;

use crate::{middleware, mise_wire, CargoIndexProxy};

/// A registry-name-keyed `HashMap` behind `Arc<RwLock<>>`, reused by every
/// lookup table below so hot-reload can swap entries without restarting actix
/// workers. `Clone` shares the same lock (all clones see the same data).
///
/// `RepoSignerMap`, `ApkSignerMap` and `CargoIndexMap` are plain aliases of it;
/// the others (`RegistryMap`, `RegistryModeMap`, `UpstreamMap`, `VulnDbMap`, …)
/// wrap one or more of these to add a domain accessor (`type_of`,
/// `upstream_for`, a defaulted `get`).
#[derive(Clone)]
pub struct LockedMap<V>(Arc<std::sync::RwLock<HashMap<String, V>>>);

impl<V: Clone> LockedMap<V> {
    pub fn new(map: HashMap<String, V>) -> Self {
        Self(Arc::new(std::sync::RwLock::new(map)))
    }

    pub fn get(&self, key: &str) -> Option<V> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    fn contains(&self, key: &str) -> bool {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(key)
    }

    fn keys(&self) -> Vec<String> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Emptiness without materialising the keys — this runs on the request hot
    /// path (see `RegistryHostMap::is_empty`), where cloning every key just to
    /// throw the `Vec` away costs one allocation per configured host per request.
    fn is_empty(&self) -> bool {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    fn insert(&self, key: String, value: V) {
        self.0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, value);
    }

    /// A cloned snapshot of every `(key, value)` pair.
    fn entries(&self) -> Vec<(String, V)> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Replace this map's contents with a snapshot of `other`'s, under both
    /// locks in turn. Used by the hot-reload applier to swap in a pending
    /// map's contents without replacing the `Arc` (and therefore without
    /// invalidating any clone already held by an in-flight request).
    ///
    /// This map's `replace_from` call is independent of every other hot-reload
    /// map's — see `ConfigReloadApplier::apply`'s doc comment (`services/reload/
    /// applier.rs`) for the resulting request-scoped skew window and what to do
    /// if a handler ever needs two of these maps to agree within one request.
    pub fn replace_from(&self, other: &Self) {
        let snapshot = other
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
    }
}

impl<V: Clone> Default for LockedMap<V> {
    fn default() -> Self {
        Self::new(HashMap::new())
    }
}

impl<V: Clone> From<HashMap<String, V>> for LockedMap<V> {
    fn from(map: HashMap<String, V>) -> Self {
        Self::new(map)
    }
}

/// Maps registry name → registry type (e.g. `"github1"` → `"github"`).
#[derive(Clone, Default)]
pub struct RegistryMap(LockedMap<RegistryKind>);

impl RegistryMap {
    pub fn new(map: HashMap<String, RegistryKind>) -> Self {
        Self(LockedMap::new(map))
    }

    pub fn type_of(&self, name: &str) -> Option<RegistryKind> {
        self.0.get(name)
    }

    pub fn is_type(&self, name: &str, expected: RegistryKind) -> bool {
        self.type_of(name) == Some(expected)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    pub fn keys(&self) -> Vec<String> {
        self.0.keys()
    }

    /// A cloned snapshot of every `(registry name, registry type)` pair.
    pub fn entries(&self) -> Vec<(String, RegistryKind)> {
        self.0.entries()
    }

    /// Replace this map's contents with `other`'s (called by the hot-reload applier).
    pub fn replace_from(&self, other: &Self) {
        self.0.replace_from(&other.0);
    }
}

impl From<HashMap<String, RegistryKind>> for RegistryMap {
    fn from(map: HashMap<String, RegistryKind>) -> Self {
        Self::new(map)
    }
}

/// Maps registry name → configured `RegistryMode` (proxy / local / hybrid).
#[derive(Clone, Default)]
pub struct RegistryModeMap(LockedMap<RegistryMode>);

impl RegistryModeMap {
    pub fn new(map: HashMap<String, RegistryMode>) -> Self {
        Self(LockedMap::new(map))
    }

    pub fn get(&self, name: &str) -> RegistryMode {
        self.0.get(name).unwrap_or_default()
    }

    pub fn insert(&self, name: String, mode: RegistryMode) {
        self.0.insert(name, mode);
    }

    /// Replace this map's contents with `other`'s (called by the hot-reload applier).
    pub fn replace_from(&self, other: &Self) {
        self.0.replace_from(&other.0);
    }
}

impl From<HashMap<String, RegistryMode>> for RegistryModeMap {
    fn from(map: HashMap<String, RegistryMode>) -> Self {
        Self::new(map)
    }
}

/// Maps a `deb`/`rpm` registry name → its repository-metadata signing key, when
/// configured. Registries absent from the map host **unsigned** repositories
/// (clients must use `[trusted=yes]` / `gpgcheck=0`).
pub type RepoSignerMap = LockedMap<Arc<batlehub_adapters::repo::OpenPgpSigner>>;

/// The RSA signers of `apk` registries, by registry name.
///
/// A separate map from [`RepoSignerMap`] rather than a variant inside it: they
/// hold different key types for different algorithms, and the three OpenPGP
/// kinds and `apk` never consult each other's. `deb`/`rpm`/`pacman` sign with
/// Ed25519 OpenPGP; `apk` signs with RSA through `aws-lc-rs`, because no
/// shipping apk reads anything else (RFC 0026 §2.4).
pub type ApkSignerMap = LockedMap<Arc<batlehub_adapters::repo::ApkSigner>>;

/// Maps npm/terraform/pypi/conda registry name → first upstream base URL (for audit pass-through),
/// and a path-addressed registry (`generic`, `deb`, …) → every upstream it mirrors.
#[derive(Clone, Default)]
pub struct UpstreamMap {
    first: LockedMap<String>,
    all: LockedMap<Vec<String>>,
    /// A `mise-java` registry → its `(vendor_hosts, redirect_hosts)`.
    mise_java: LockedMap<(Vec<String>, Vec<String>)>,
}

impl UpstreamMap {
    pub fn new(map: HashMap<String, String>) -> Self {
        Self {
            first: LockedMap::new(map),
            all: LockedMap::default(),
            mise_java: LockedMap::default(),
        }
    }

    /// The `vendor_hosts` and `redirect_hosts` of each `mise-java` registry,
    /// defaults applied: `setup` writes one mise rule per vendor host
    /// (RFC 0048 §4.4).
    pub fn with_mise_java(mut self, hosts: HashMap<String, (Vec<String>, Vec<String>)>) -> Self {
        self.mise_java = LockedMap::new(hosts);
        self
    }

    pub fn mise_java_for(&self, name: &str) -> (Vec<String>, Vec<String>) {
        self.mise_java.get(name).unwrap_or_default()
    }

    /// Every configured upstream of the path-addressed registries: the
    /// registry list hands them to `batlehub-cli setup apply`, whose mise
    /// rules rewrite each one onto the mirror (RFC 0038 §6.4).
    pub fn with_all(mut self, all: HashMap<String, Vec<String>>) -> Self {
        self.all = LockedMap::new(all);
        self
    }

    pub fn upstream_for(&self, name: &str) -> Option<String> {
        self.first.get(name)
    }

    pub fn upstreams_for(&self, name: &str) -> Vec<String> {
        self.all.get(name).unwrap_or_default()
    }

    /// Replace this map's contents with `other`'s (called by the hot-reload applier).
    pub fn replace_from(&self, other: &Self) {
        self.first.replace_from(&other.first);
        self.all.replace_from(&other.all);
        self.mise_java.replace_from(&other.mise_java);
    }
}

impl From<HashMap<String, String>> for UpstreamMap {
    fn from(map: HashMap<String, String>) -> Self {
        Self::new(map)
    }
}

/// Maps a `goproxy` registry name → the base URL of its upstream Go Vulnerability
/// Database (default `https://vuln.go.dev`). Registries absent from the map have
/// the vuln DB passthrough disabled (`vuln_db_url = ""`).
///
/// Holds a shared `reqwest::Client` so all registries reuse one connection pool.
#[derive(Clone)]
pub struct VulnDbMap {
    pub http: reqwest::Client,
    urls: LockedMap<String>,
}

impl VulnDbMap {
    pub fn new(urls: HashMap<String, String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("batlehub/0.1")
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .expect("building vuln DB HTTP client");
        Self {
            http,
            urls: LockedMap::new(urls),
        }
    }

    pub fn url_for(&self, registry: &str) -> Option<String> {
        self.urls.get(registry)
    }

    /// Replace the URL map in place (called by the hot-reload applier).
    pub fn update(&self, urls: HashMap<String, String>) {
        *self
            .urls
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = urls;
    }

    /// Replace this map's contents with `other`'s (called by the hot-reload applier).
    pub fn replace_from(&self, other: &Self) {
        self.urls.replace_from(&other.urls);
    }
}

/// Per-registry Go checksum database base URLs (RFC 0009 §7.4).
///
/// Same absence-means-disabled contract as [`VulnDbMap`]: a registry missing
/// from this map answers `404` on `/sumdb/{path}` rather than proxying a lookup
/// that would leak private module paths to a public log.
#[derive(Clone, Default)]
pub struct SumDbMap {
    urls: LockedMap<String>,
}

impl SumDbMap {
    pub fn new(urls: HashMap<String, String>) -> Self {
        Self {
            urls: LockedMap::new(urls),
        }
    }

    pub fn url_for(&self, registry: &str) -> Option<String> {
        self.urls.get(registry)
    }

    pub fn replace_from(&self, other: &Self) {
        self.urls.replace_from(&other.urls);
    }
}

impl Default for VulnDbMap {
    fn default() -> Self {
        Self::new(HashMap::new())
    }
}

/// Host-based registry routing tables (RFC 0001).
///
/// Three registry-scoped maps that always change together, materialised at
/// config-load time so a request-time lookup is one hash lookup with no suffix
/// parsing and no "does this registry exist" check:
///
/// * `by_host` — the routing table the middleware consults;
/// * `public` — the *preferred* public URL per registry (first explicit host,
///   else the wildcard host, prefixed with the configured scheme). This is what
///   the API and UI advertise, and what `registry_public_base` returns for a
///   host-only registry reached from somewhere else;
/// * `host_only` — registries whose `/proxy/{name}/…` ingress is switched off.
///
/// Empty by default, which is the whole feature turned off: the middleware
/// passes every request through untouched.
#[derive(Clone, Default)]
pub struct RegistryHostMap {
    /// `"npm.acme.io"` | `"npm1.hub.example.com"` → `"npm1"`. Keys are normalised
    /// (see `batlehub_config::schema::normalise_host`).
    by_host: LockedMap<String>,
    /// `"npm1"` → `"https://npm.acme.io"`.
    public: LockedMap<String>,
    /// `"npm1"` → `true` when `path_routing = false`.
    host_only: LockedMap<bool>,
    /// The mise wire (RFC 0045), `None` when off. It lives here rather than
    /// in a holder of its own because it changes with this table: on reload
    /// it is swapped last, after the router's `RegistryMap` and the host map,
    /// so a rewrite never names a registry the router does not have yet.
    wire: mise_wire::MiseWireSlot,
    /// `"npm-group"` → where `/repository/npm-group/…` goes (RFC 0059).
    /// Empty while `[compat.nexus]` is off.
    nexus: LockedMap<NexusRoute>,
}

/// The registry a Nexus repository name answers as, and its kind, which
/// picks the path layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NexusRoute {
    pub registry: String,
    pub kind: RegistryKind,
}

impl RegistryHostMap {
    /// Build from resolved config bindings. `bindings` is in preference order
    /// (explicit hosts first), so a same-registry duplicate keeps the explicit
    /// entry. Cross-registry conflicts are already rejected by
    /// `AppConfig::validate`.
    pub fn new(
        by_host: HashMap<String, String>,
        public: HashMap<String, String>,
        host_only: HashMap<String, bool>,
    ) -> Self {
        Self {
            by_host: LockedMap::new(by_host),
            public: LockedMap::new(public),
            host_only: LockedMap::new(host_only),
            wire: mise_wire::MiseWireSlot::default(),
            nexus: LockedMap::default(),
        }
    }

    /// The same table answering the Nexus names `nexus` (RFC 0059).
    #[must_use]
    pub fn with_nexus(self, nexus: HashMap<String, NexusRoute>) -> Self {
        self.nexus.replace_from(&LockedMap::new(nexus));
        self
    }

    /// Where the Nexus repository `name` goes, if it is declared.
    pub fn nexus_route(&self, name: &str) -> Option<NexusRoute> {
        self.nexus.get(name)
    }

    /// True when no Nexus name is served, so `/repository/` is not reserved.
    /// Every Nexus name, sorted, with what it routes to.
    pub fn nexus_routes(&self) -> Vec<(String, NexusRoute)> {
        let mut names = self.nexus.keys();
        names.sort();
        names
            .into_iter()
            .filter_map(|n| self.nexus.get(&n).map(|r| (n, r)))
            .collect()
    }

    pub fn nexus_is_empty(&self) -> bool {
        self.nexus.is_empty()
    }

    /// The same table with the mise wire `wire` (RFC 0045).
    #[must_use]
    pub fn with_wire(self, wire: Option<mise_wire::MiseWire>) -> Self {
        *self
            .wire
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = wire.map(Arc::new);
        self
    }

    /// The mise wire in force, if any.
    pub fn wire(&self) -> Option<Arc<mise_wire::MiseWire>> {
        self.wire
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The registry bound to `normalised_host`, if any. The caller must have
    /// normalised the host already.
    pub fn registry_for(&self, normalised_host: &str) -> Option<String> {
        self.by_host.get(normalised_host)
    }

    /// The advertised public URL of `registry` (scheme included, no trailing
    /// slash), when it has a host.
    pub fn public_url_for(&self, registry: &str) -> Option<String> {
        self.public.get(registry)
    }

    /// Whether `registry` has opted out of `/proxy/{name}/…` (RFC 0001 §4.6).
    pub fn is_host_only(&self, registry: &str) -> bool {
        self.host_only.get(registry).unwrap_or(false)
    }

    /// True when no host is bound at all — the feature is off and the middleware
    /// can skip every lookup.
    pub fn is_empty(&self) -> bool {
        self.by_host.is_empty()
    }

    /// Materialise the tables from a validated `AppConfig`.
    ///
    /// Assumes `AppConfig::validate` has already run: cross-registry host
    /// conflicts are rejected there, so the first binding for a host wins here
    /// rather than being detected as an error.
    pub fn from_app_config(config: &batlehub_config::schema::AppConfig) -> Self {
        let mut by_host = HashMap::new();
        for binding in config.registry_host_bindings() {
            by_host.entry(binding.host).or_insert(binding.registry);
        }
        Self::new(
            by_host,
            config.registry_public_urls().into_iter().collect(),
            config
                .host_only_registries()
                .into_iter()
                .map(|name| (name, true))
                .collect(),
        )
        .with_nexus(
            config
                .nexus_bindings()
                .into_iter()
                .map(|b| {
                    (
                        b.name,
                        NexusRoute {
                            registry: b.registry,
                            kind: b.kind,
                        },
                    )
                })
                .collect(),
        )
    }

    /// Replace this map's contents with `other`'s (called by the hot-reload applier).
    ///
    /// The three inner maps swap one after another, like every other hot-reload
    /// map — see `LockedMap::replace_from`.
    pub fn replace_from(&self, other: &Self) {
        self.by_host.replace_from(&other.by_host);
        self.public.replace_from(&other.public);
        self.host_only.replace_from(&other.host_only);
        self.nexus.replace_from(&other.nexus);
        let wire = other.wire();
        *self
            .wire
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = wire;
    }
}

/// Maps Cargo registry name → [`CargoIndexProxy`] (sparse-index HTTP client + URL).
pub type CargoIndexMap = LockedMap<CargoIndexProxy>;

/// Every per-registry routing table a reload swaps, as one value.
///
/// `Clone` shares every lock, so the copy registered as `app_data` and the one
/// the reload service holds are the same tables.
#[derive(Clone, Default)]
pub struct RoutingMaps {
    pub registry_map: RegistryMap,
    pub registry_mode_map: RegistryModeMap,
    pub upstream_map: UpstreamMap,
    pub cargo_index_map: CargoIndexMap,
    pub repo_signer_map: RepoSignerMap,
    pub apk_signer_map: ApkSignerMap,
    pub vuln_db_map: VulnDbMap,
    /// Go checksum database URLs (RFC 0009 §7.4).
    pub sumdb_map: SumDbMap,
    /// Who may set the forwarded headers `registry_host_map` routes on. Every
    /// clone shares one lock, so this must be the app's live handle — a
    /// `ProxyTrust::default()` here would make every reload of it a no-op.
    pub proxy_trust: middleware::ProxyTrust,
    pub registry_host_map: RegistryHostMap,
}

impl RoutingMaps {
    /// Swap in `other`'s contents, table by table.
    ///
    /// Each table takes its own lock, so a request landing mid-swap can see a
    /// mix of old and new tables; handlers snapshot what they need once. The
    /// order is load-bearing in one place: proxy trust is swapped *before* the
    /// host table it guards. Trust first means a request landing mid-swap sees
    /// the new, stricter policy against the old table — at worst a forwarded
    /// host is ignored for a few microseconds. Table first would put the new
    /// host bindings under the old permissive verdict, which is the
    /// header-spoofing window `validate_host_routing` exists to close.
    pub fn replace_from(&self, other: &Self) {
        self.registry_map.replace_from(&other.registry_map);
        self.registry_mode_map
            .replace_from(&other.registry_mode_map);
        self.upstream_map.replace_from(&other.upstream_map);
        self.cargo_index_map.replace_from(&other.cargo_index_map);
        self.repo_signer_map.replace_from(&other.repo_signer_map);
        self.apk_signer_map.replace_from(&other.apk_signer_map);
        self.vuln_db_map.replace_from(&other.vuln_db_map);
        self.sumdb_map.replace_from(&other.sumdb_map);
        self.proxy_trust.replace_from(&other.proxy_trust);
        self.registry_host_map
            .replace_from(&other.registry_host_map);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thread that panicked holding the lock must not turn every later
    /// request into a panic on the routing table until the process restarts.
    #[test]
    fn a_poisoned_map_still_routes_and_reloads() {
        let map = LockedMap::new(HashMap::from([("a".to_owned(), 1)]));
        let held = map.clone();
        let _ = std::thread::spawn(move || {
            let _guard = held
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            panic!("poison the routing lock");
        })
        .join();
        assert!(map.0.is_poisoned());
        assert_eq!(map.get("a"), Some(1));
        map.replace_from(&LockedMap::new(HashMap::from([("b".to_owned(), 2)])));
        assert_eq!(map.get("b"), Some(2));
    }

    // ── RegistryHostMap ───────────────────────────────────────────────────────

    /// A validated `AppConfig` with `extra` appended. `[server]` comes last so
    /// `extra` may start with bare keys that land in it.
    fn config(extra: &str) -> batlehub_config::schema::AppConfig {
        let raw = format!(
            r#"
            [database]
            type = "postgresql"
            url = "postgresql://localhost/test"

            [storage]
            type = "filesystem"
            path = "/tmp/batlehub-test"

            [server]
            trusted_proxies = ["10.0.0.0/8"]
{extra}
            "#
        );
        let cfg: batlehub_config::schema::AppConfig = toml::from_str(&raw).expect("parses");
        cfg.validate().expect("valid config");
        cfg
    }

    const WILDCARD: &str = r#"
            [subdomain_routing]
            enabled = true
            base_domain = "hub.example.com"
"#;

    fn npm(name: &str, extra: &str) -> String {
        format!(
            "
            [[registries]]
            type = \"npm\"
            name = \"{name}\"
{extra}"
        )
    }

    #[test]
    fn an_unconfigured_map_is_empty_and_routes_nothing() {
        let map = RegistryHostMap::from_app_config(&config(&npm("npm1", "")));
        assert!(map.is_empty());
        assert_eq!(map.registry_for("npm1.hub.example.com"), None);
        assert_eq!(map.public_url_for("npm1"), None);
        assert!(!map.is_host_only("npm1"));
    }

    #[test]
    fn wildcard_hosts_are_materialised_for_every_registry() {
        let map = RegistryHostMap::from_app_config(&config(&format!(
            "{WILDCARD}{}{}",
            npm("npm1", ""),
            npm("npm2", "")
        )));
        assert!(!map.is_empty());
        assert_eq!(
            map.registry_for("npm1.hub.example.com").as_deref(),
            Some("npm1")
        );
        assert_eq!(
            map.registry_for("npm2.hub.example.com").as_deref(),
            Some("npm2")
        );
    }

    #[test]
    fn explicit_and_wildcard_hosts_both_resolve_to_the_same_registry() {
        let map = RegistryHostMap::from_app_config(&config(&format!(
            "{WILDCARD}{}",
            npm("npm1", "            hosts = [\"npm.acme.io\"]")
        )));
        assert_eq!(map.registry_for("npm.acme.io").as_deref(), Some("npm1"));
        assert_eq!(
            map.registry_for("npm1.hub.example.com").as_deref(),
            Some("npm1")
        );
    }

    #[test]
    fn the_explicit_host_is_the_advertised_public_url() {
        let map = RegistryHostMap::from_app_config(&config(&format!(
            "{WILDCARD}{}",
            npm(
                "npm1",
                "            hosts = [\"npm.acme.io\", \"npm2.acme.io\"]"
            )
        )));
        assert_eq!(
            map.public_url_for("npm1").as_deref(),
            Some("https://npm.acme.io"),
            "the first explicit host wins over the wildcard"
        );
    }

    #[test]
    fn the_wildcard_host_is_advertised_when_there_is_no_explicit_one() {
        let map =
            RegistryHostMap::from_app_config(&config(&format!("{WILDCARD}{}", npm("npm1", ""))));
        assert_eq!(
            map.public_url_for("npm1").as_deref(),
            Some("https://npm1.hub.example.com")
        );
    }

    #[test]
    fn lookups_are_by_normalised_host() {
        let map = RegistryHostMap::from_app_config(&config(&npm(
            "npm1",
            "            hosts = [\"NPM.Acme.io\"]",
        )));
        assert_eq!(map.registry_for("npm.acme.io").as_deref(), Some("npm1"));
        // The caller normalises; a raw header value is deliberately not matched.
        assert_eq!(map.registry_for("NPM.Acme.io:8443"), None);
    }

    #[test]
    fn an_unknown_host_misses() {
        let map =
            RegistryHostMap::from_app_config(&config(&format!("{WILDCARD}{}", npm("npm1", ""))));
        assert_eq!(map.registry_for("hub.example.com"), None);
        assert_eq!(map.registry_for("evil.example.com"), None);
    }

    #[test]
    fn host_only_registries_are_flagged() {
        let map = RegistryHostMap::from_app_config(&config(&format!(
            "{}{}",
            npm(
                "npm1",
                "            hosts = [\"npm.acme.io\"]\n            path_routing = false"
            ),
            npm("npm2", "            hosts = [\"npm2.acme.io\"]")
        )));
        assert!(map.is_host_only("npm1"));
        assert!(!map.is_host_only("npm2"), "path_routing defaults to true");
        assert!(!map.is_host_only("nonexistent"));
    }

    #[test]
    fn replace_from_swaps_every_table() {
        let live = RegistryHostMap::from_app_config(&config(&npm(
            "npm1",
            "            hosts = [\"npm.acme.io\"]",
        )));
        let pending = RegistryHostMap::from_app_config(&config(&npm(
            "npm2",
            "            hosts = [\"npm2.acme.io\"]\n            path_routing = false",
        )));

        live.replace_from(&pending);

        assert_eq!(live.registry_for("npm.acme.io"), None, "old host is gone");
        assert_eq!(live.registry_for("npm2.acme.io").as_deref(), Some("npm2"));
        assert_eq!(
            live.public_url_for("npm2").as_deref(),
            Some("https://npm2.acme.io")
        );
        assert!(live.is_host_only("npm2"));
        assert!(!live.is_host_only("npm1"));
    }

    #[test]
    fn routing_maps_replace_from_reaches_every_clone() {
        let live = RoutingMaps::default();
        let held_by_a_handler = live.clone();
        let pending = RoutingMaps {
            registry_map: RegistryMap::new(HashMap::from([(
                "npm2".to_owned(),
                batlehub_core::entities::RegistryKind::Npm,
            )])),
            registry_mode_map: RegistryModeMap::new(HashMap::from([(
                "npm2".into(),
                RegistryMode::Local,
            )])),
            upstream_map: UpstreamMap::new(HashMap::from([(
                "npm2".into(),
                "https://registry.npmjs.org".into(),
            )])),
            sumdb_map: SumDbMap::new(HashMap::from([(
                "go".into(),
                "https://sum.golang.org".into(),
            )])),
            proxy_trust: middleware::ProxyTrust::from_config(Some(&["10.0.0.0/8".to_owned()])),
            registry_host_map: RegistryHostMap::from_app_config(&config(&npm(
                "npm2",
                "            hosts = [\"npm2.acme.io\"]",
            ))),
            ..Default::default()
        };

        live.replace_from(&pending);

        let seen = held_by_a_handler;
        assert!(seen
            .registry_map
            .is_type("npm2", batlehub_core::entities::RegistryKind::Npm));
        assert_eq!(seen.registry_mode_map.get("npm2"), RegistryMode::Local);
        assert!(seen.upstream_map.upstream_for("npm2").is_some());
        assert!(seen.sumdb_map.url_for("go").is_some());
        assert!(seen.proxy_trust.is_configured());
        assert_eq!(
            seen.registry_host_map
                .registry_for("npm2.acme.io")
                .as_deref(),
            Some("npm2")
        );
    }
}
