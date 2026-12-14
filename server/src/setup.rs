use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use tracing::info;

use batlehub_adapters::{
    auth::{
        ActionsOidcAuthProvider, KubernetesAuthProvider, OidcAuthProvider, OidcSsoFlow,
        StaticTokenAuthProvider, UserTokenAuthProvider,
    },
    storage::{FilesystemStorageBackend, StorageRouter},
};
use batlehub_config::schema::{AuthConfig, RegistryMode, StorageBackendConfig, StoragesConfig};
use batlehub_core::entities::RegistryKind;
use batlehub_core::ports::{AuthProvider, StorageBackend, UserTokenRepository};

use crate::builders::parse_role;

// ── Storage ───────────────────────────────────────────────────────────────────

pub(super) async fn initialize_storage(
    config: &batlehub_config::schema::AppConfig,
    repo: &Arc<batlehub_adapters::db::PgPackageRepository>,
) -> Result<Arc<dyn StorageBackend>> {
    let pool = repo.pool();
    let storage: Arc<dyn StorageBackend> = match &config.storage {
        StoragesConfig::Single(backend_cfg) => {
            let backend = build_single_backend(backend_cfg).await?;
            let mut backends = HashMap::new();
            backends.insert("default".to_string(), backend);
            Arc::new(
                StorageRouter::new(backends, "default".to_string(), HashMap::new(), pool)
                    .with_read_caches(repo.read_caches()),
            )
        }
        StoragesConfig::Multi(multi) => {
            let mut backends = HashMap::new();
            for named in &multi.backends {
                let backend = build_single_backend(&named.config).await?;
                backends.insert(named.name.clone(), backend);
            }
            if !backends.contains_key(&multi.default) {
                anyhow::bail!(
                    "storage default '{}' does not match any backend name in [[storage.backends]]",
                    multi.default
                );
            }
            let registry_assignments: HashMap<String, String> = config
                .registries
                .iter()
                .filter_map(|r| r.storage.as_ref().map(|s| (r.name.clone(), s.clone())))
                .collect();
            Arc::new(
                StorageRouter::new(backends, multi.default.clone(), registry_assignments, pool)
                    .with_read_caches(repo.read_caches()),
            )
        }
    };
    Ok(storage)
}

pub(super) async fn build_single_backend(
    cfg: &StorageBackendConfig,
) -> Result<Arc<dyn StorageBackend>> {
    match cfg {
        StorageBackendConfig::Filesystem(fs) => {
            let backend = FilesystemStorageBackend::new(&fs.path)
                .await
                .with_context(|| format!("initialising filesystem storage at '{}'", fs.path))?;
            Ok(Arc::new(backend))
        }
        StorageBackendConfig::S3(_s3) => {
            #[cfg(feature = "storage-s3")]
            {
                use batlehub_adapters::storage::S3StorageBackend;
                let backend = S3StorageBackend::new(_s3).await.with_context(|| {
                    format!("initialising S3 storage for bucket '{}'", _s3.bucket)
                })?;
                Ok(Arc::new(backend))
            }
            // Reachable only in a `--no-default-features` build: `storage-s3`
            // is on by default and every published image carries it. So the
            // message names the build, not the config — the operator who sees
            // this compiled the binary themselves, and nothing they can write
            // in the TOML will fix it.
            #[cfg(not(feature = "storage-s3"))]
            anyhow::bail!(
                "S3 storage requires the 'storage-s3' feature flag at compile time, and this \
                 binary was built without it — it is a default feature, so this is a \
                 `--no-default-features` build. Rebuild with `--features storage-s3`, or use a \
                 published image. `batlehub --version` lists this build's features."
            );
        }
    }
}

// ── Auth providers ─────────────────────────────────────────────────────────────

pub(super) struct AuthSetup {
    pub providers: Vec<Arc<dyn AuthProvider>>,
    pub sso_flows: Vec<OidcSsoFlow>,
    /// Every OIDC provider that was *configured*, whether or not it also has a
    /// browser SSO flow. `POST /api/v1/auth/tokens` checks the caller against
    /// this set, so an OIDC provider without `redirect_uri` still counts as an
    /// OIDC session.
    ///
    /// Deliberately populated from the config rather than from the providers
    /// that came up: a provider whose IdP was unreachable at startup is skipped
    /// (see the `warn` below), and its users would otherwise get an unexplained
    /// 403 on token creation instead of the "authenticate first" they deserve.
    pub oidc_provider_names: batlehub_web::OidcProviderNames,
}

/// What to do when a JWT provider cannot be built at startup.
///
/// The old behaviour was always to warn and carry on, which is a quiet way to
/// come up in a state that looks healthy and is not: with the provider missing,
/// every request that would have carried an identity resolves to anonymous, so
/// the symptom reads as a permissions problem rather than an outage — and the
/// one line saying otherwise scrolls past at boot.
///
/// `required` (true by default for `type = "oidc"`) turns that into a refusal to
/// start. The degraded path stays available for deployments that genuinely
/// prefer it, and marks itself in `batlehub_auth_provider_down` so it is
/// alertable rather than only greppable.
fn provider_unavailable(
    kind: &str,
    name: &str,
    issuer_url: &str,
    required: bool,
    err: anyhow::Error,
) -> Result<()> {
    if required {
        return Err(err).with_context(|| {
            format!(
                "{kind} auth provider '{name}' ({issuer_url}) could not be initialised. \
                 Starting without it would silently downgrade every one of its users to \
                 anonymous. Set `required = false` on this [[auth]] entry to start anyway."
            )
        });
    }
    metrics::gauge!("batlehub_auth_provider_down", "provider" => name.to_owned()).set(1.0);
    tracing::warn!(
        provider = %name,
        issuer = %issuer_url,
        error = %err,
        "{kind} provider unreachable at startup — continuing without it, so its users \
         will authenticate as anonymous until the next restart"
    );
    Ok(())
}

pub(super) async fn initialize_auth_providers(
    config: &batlehub_config::schema::AppConfig,
) -> Result<AuthSetup> {
    let mut auth_providers: Vec<Arc<dyn AuthProvider>> = Vec::new();
    let mut oidc_sso_flows: Vec<OidcSsoFlow> = Vec::new();
    let mut oidc_names: Vec<String> = Vec::new();

    for auth_cfg in &config.auth {
        match auth_cfg {
            AuthConfig::Token(tok) => {
                let entries = tok
                    .tokens
                    .iter()
                    .map(|t| {
                        Ok::<_, anyhow::Error>((
                            t.value.clone(),
                            t.user_id.clone(),
                            parse_role(&t.role)?,
                        ))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                auth_providers.push(Arc::new(StaticTokenAuthProvider::new(entries)));
                info!("configured static token auth provider");
            }
            AuthConfig::Oidc(oidc_cfg) => {
                oidc_names.push(oidc_cfg.name.clone());
                match OidcAuthProvider::new(oidc_cfg).await {
                    Ok(provider) => {
                        if let Some(flow) = provider.sso_flow().cloned() {
                            oidc_sso_flows.push(flow);
                        }
                        auth_providers.push(Arc::new(provider));
                        tracing::info!(issuer = %oidc_cfg.issuer_url, "OIDC auth provider ready");
                    }
                    Err(e) => provider_unavailable(
                        "OIDC",
                        &oidc_cfg.name,
                        &oidc_cfg.issuer_url,
                        oidc_cfg.required,
                        e,
                    )?,
                }
            }
            AuthConfig::Kubernetes(k8s_cfg) => {
                let provider = KubernetesAuthProvider::new(k8s_cfg)
                    .await
                    .context("initialising Kubernetes auth provider")?;
                auth_providers.push(Arc::new(provider));
                info!(
                    "configured Kubernetes auth provider for service account '{}'",
                    k8s_cfg.audiences.join(", ")
                );
            }
            AuthConfig::ActionsOidc(cfg) => match ActionsOidcAuthProvider::new(cfg).await {
                Ok(provider) => {
                    auth_providers.push(Arc::new(provider));
                    tracing::info!(
                        name = %cfg.name,
                        issuer = %cfg.issuer_url,
                        rules = cfg.rules.len(),
                        "Actions OIDC auth provider ready"
                    );
                }
                Err(e) => provider_unavailable(
                    "Actions OIDC",
                    &cfg.name,
                    &cfg.issuer_url,
                    cfg.required,
                    e,
                )?,
            },
        }
    }
    Ok(AuthSetup {
        providers: auth_providers,
        sso_flows: oidc_sso_flows,
        oidc_provider_names: batlehub_web::OidcProviderNames::new(oidc_names),
    })
}

// ── Cargo index map ───────────────────────────────────────────────────────────

pub(super) fn build_initial_cargo_index_map(
    config: &batlehub_config::schema::AppConfig,
) -> Result<batlehub_web::CargoIndexMap> {
    let mut map: HashMap<String, batlehub_web::CargoIndexProxy> = HashMap::new();
    for reg in &config.registries {
        if reg.registry_type == RegistryKind::Cargo && !matches!(reg.mode, RegistryMode::Local) {
            let index = crate::builders::build_cargo_index(reg, config.proxy.as_ref())
                .with_context(|| format!("building cargo index client for '{}'", reg.name))?;
            map.insert(reg.name.clone(), index);
        }
    }
    Ok(batlehub_web::CargoIndexMap::new(map))
}

// ── Warming map ───────────────────────────────────────────────────────────────

/// The `[[release_imports]]` block, as one service per import (RFC 0021 §6.4).
///
/// Keyed by the **target** registry, because that is what the admin route names
/// and what an operator is looking at when they ask for one. A block whose
/// principal `AppConfig::validate()` would have refused never reaches here; the
/// constructor is asked again anyway, and an import it rejects is dropped with a
/// log line rather than silently running as something else.
pub(super) fn build_release_import_map(
    config: &batlehub_config::schema::AppConfig,
    clients: &HashMap<String, Arc<dyn batlehub_core::ports::RegistryClient>>,
    local_svc: &Arc<batlehub_core::services::LocalRegistryService>,
) -> batlehub_web::handlers::back_office::ops::release_import::ReleaseImportMap {
    use batlehub_core::services::{
        CoordinateReader, FilenameCoordinates, ImportPrincipal, ReleaseImportService,
        ReleaseSelector,
    };
    use batlehub_web::handlers::proxy::vsx::import::{SignAfterPublish, VsixCoordinates};

    let mut map: batlehub_web::handlers::back_office::ops::release_import::ReleaseImportMap =
        HashMap::new();
    for (index, imp) in config.release_imports.iter().enumerate() {
        let Some(client) = clients.get(&imp.from) else {
            tracing::warn!(
                index,
                from = %imp.from,
                "release import: the source registry has no client; import disabled"
            );
            continue;
        };
        let principal = match ImportPrincipal::new(
            imp.principal.user_id.clone(),
            imp.principal.groups.clone(),
        ) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(index, error = %e, "release import: principal refused; import disabled");
                continue;
            }
        };
        // How the artifact names itself, and the kind decides which: an
        // extension carries its coordinate in the archive, everything else in
        // the file name its own tooling produced. A target kind neither reader
        // covers — Maven, whose coordinate needs a `groupId` no file name
        // carries — publishes nothing rather than guessing (RFC 0021 §11 q8).
        let target_type = config
            .registries
            .iter()
            .find(|r| r.name == imp.into)
            .map(|r| r.registry_type.as_str())
            .unwrap_or_default();
        let coordinates: Arc<dyn CoordinateReader> = match target_type {
            "openvsx" | "vscode-marketplace" => Arc::new(VsixCoordinates),
            other => Arc::new(FilenameCoordinates {
                registry_type: other.to_owned(),
            }),
        };
        let svc = Arc::new(ReleaseImportService {
            local: Arc::clone(local_svc),
            client: Arc::clone(client),
            coordinates,
            into: imp.into.clone(),
            from: imp.from.clone(),
            repo: imp.repo.clone(),
            assets: imp.assets.clone(),
            select: ReleaseSelector::parse(&imp.releases),
            principal,
            // The same signing the `PUT …/vsix` route runs, so an imported
            // entry installs where a published one does. A no-op on a target
            // that is not a gallery, and on one with no
            // `[registries.vsx_signing]` key.
            after_publish: Some(Arc::new(SignAfterPublish {
                local: Arc::clone(local_svc),
            })),
        });
        map.entry(imp.into.clone()).or_default().push(svc);
    }
    map
}

pub(super) fn build_warming_map(
    config: &batlehub_config::schema::AppConfig,
    warming_clients: &HashMap<String, Arc<dyn batlehub_core::ports::RegistryClient>>,
    storage: Arc<dyn StorageBackend>,
    pool: sqlx::PgPool,
    coordinator: Arc<dyn batlehub_core::ports::WarmCoordinator>,
    proxy_metrics: Arc<batlehub_core::services::ProxyMetrics>,
    proxy: &Arc<batlehub_core::services::ProxyService>,
) -> batlehub_web::handlers::back_office::ops::warming::WarmingServiceMap {
    use batlehub_adapters::db::PgArtifactMetaRepository;
    use batlehub_core::services::WarmingService;
    use std::collections::HashMap as HM;

    let mut warming_map: batlehub_web::handlers::back_office::ops::warming::WarmingServiceMap =
        HM::new();
    for reg in &config.registries {
        if let Some(client) = warming_clients.get(&reg.name) {
            let warming_svc = Arc::new(WarmingService {
                client: Arc::clone(client),
                storage: storage.clone(),
                artifact_meta: Arc::new(PgArtifactMetaRepository::new(pool.clone()))
                    as Arc<dyn batlehub_core::ports::ArtifactCacheMeta>,
                registry_name: reg.name.clone(),
                latest_n: reg.cache.warm_latest_n,
                concurrency: reg.cache.warm_concurrency,
                coordinator: Arc::clone(&coordinator),
                metrics: Arc::clone(&proxy_metrics),
                platforms: reg.cache.warm_platforms.clone(),
                proxy: Some(Arc::clone(proxy)),
            });
            warming_map.insert(reg.name.clone(), warming_svc);
        }
    }
    warming_map
}

// ── Eviction map ──────────────────────────────────────────────────────────────

pub(super) fn build_eviction_map(
    config: &batlehub_config::schema::AppConfig,
    storage: Arc<dyn StorageBackend>,
    pool: sqlx::PgPool,
    packages: Arc<dyn batlehub_core::ports::PackageRepository>,
    // RFC 0014 §5.3: the eviction hold, when `[upstream_audit]` is enabled
    // with `retain_disappeared`. `None` is byte-identical to before.
    upstream_status: Option<Arc<dyn batlehub_core::ports::UpstreamStatusPort>>,
    // RFC 0058 §14 q57: a `huggingface` registry's idle pass also forgets its
    // idle tree-index commits.
    hf_tree_index: Option<
        Arc<batlehub_core::services::protocols::huggingface::tree_index::TreeIndex>,
    >,
) -> batlehub_web::handlers::back_office::ops::eviction::EvictionServiceMap {
    use batlehub_adapters::db::PgArtifactMetaRepository;
    use batlehub_core::services::{EvictionConfig, EvictionService};
    use std::collections::HashMap as HM;

    let mut eviction_map: batlehub_web::handlers::back_office::ops::eviction::EvictionServiceMap =
        HM::new();
    // **Every registry, configured or not.** The map used to hold only the
    // registries with an eviction strategy, which is the right rule for the
    // strategies and the wrong one for the coherence sweep that lives on the
    // same service: an orphaned blob does not wait for a policy to be
    // configured. `evict_registry` asks `evicts_anything()` for its 404 instead
    // of reading absence from this map.
    for reg in &config.registries {
        let cache = &reg.cache;
        let mut eviction_svc = EvictionService::new(
            Arc::new(PgArtifactMetaRepository::new(pool.clone()))
                as Arc<dyn batlehub_core::ports::ArtifactMetaRepository>,
            storage.clone(),
            EvictionConfig {
                artifact_ttl_secs: cache.artifact_ttl_secs,
                idle_days: cache.idle_days,
                max_size_bytes: cache.max_size_bytes,
                keep_latest_n: cache.keep_latest_n,
                registry: reg.name.clone(),
            },
        )
        // Without this the sweep runs and records nothing — the state every
        // one of these services was in before RFC 0016's trail was extended
        // to the cache.
        .with_audit(packages.clone());
        // RFC 0014 §5.3: a local registry has no upstream, so nothing of its
        // can be held.
        if let Some(status) = &upstream_status {
            if reg.mode != batlehub_config::schema::RegistryMode::Local {
                eviction_svc = eviction_svc.with_upstream_status(Arc::clone(status));
            }
        }
        if let Some(index) = hf_tree_index
            .as_ref()
            .filter(|_| reg.registry_type == batlehub_core::entities::RegistryKind::Huggingface)
        {
            eviction_svc = eviction_svc.with_huggingface_tree_index(Arc::clone(index));
        }
        let eviction_svc = Arc::new(eviction_svc);
        eviction_map.insert(reg.name.clone(), eviction_svc);
    }
    eviction_map
}

// ── OIDC login states ─────────────────────────────────────────────────────────

/// How often expired in-flight logins are swept.
///
/// Only housekeeping: `LoginStateStore::take` enforces expiry on read, so a
/// prune that never ran cannot let a stale login through — it would only leave
/// dead rows behind.
const LOGIN_STATE_PRUNE_INTERVAL_SECS: u64 = 900;

pub(super) fn spawn_login_state_prune(store: Arc<dyn batlehub_core::ports::LoginStateStore>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(
            LOGIN_STATE_PRUNE_INTERVAL_SECS,
        ));
        loop {
            ticker.tick().await;
            match store.prune_expired().await {
                Ok(0) => {}
                Ok(n) => tracing::debug!(pruned = n, "oidc login states: pruned expired entries"),
                Err(e) => tracing::warn!(error = %e, "oidc login states: periodic prune failed"),
            }
        }
    });
}

// ── User token provider ───────────────────────────────────────────────────────

pub(super) fn add_user_token_provider(
    auth_providers: &mut Vec<Arc<dyn AuthProvider>>,
    token_repo: Arc<dyn UserTokenRepository>,
    audit: Arc<dyn batlehub_core::ports::PackageRepository>,
) {
    auth_providers.push(Arc::new(
        UserTokenAuthProvider::new(token_repo).with_audit(audit),
    ));
    info!("configured user-token auth provider");
}

/// The scanners a worker runs, from `[scanners]` plus the implicit `osv`
/// (RFC 0018 §4.1: *"already implicit today; now named"*).
///
/// Only the types this build can run are built; validation has already
/// refused a registry that lists any other, so a declared-but-unavailable
/// scanner here is one nobody uses, and is skipped with a note rather than
/// refused.
/// What `[scanners]` builds: the scanners by name, and the enrichers by
/// name (RFC 0018 §6.3 — `mlab` runs after the others over their findings).
pub(super) struct BuiltScanners {
    pub scanners: HashMap<String, Arc<dyn batlehub_core::ports::ArtifactScanner>>,
    pub enrichers: HashMap<String, Arc<dyn batlehub_core::ports::FindingEnricher>>,
}

pub(super) fn build_scanners(config: &batlehub_config::schema::AppConfig) -> Result<BuiltScanners> {
    build_scanners_with(config, true)
}

/// The kinds each `[scanners]` entry can scan, for the console (RFC 0050
/// §4.2). Built without the worker's command checks: a proxy-only process
/// has no scanner binaries, and `supports` reads none of them.
pub(super) fn scanner_kinds(
    config: &batlehub_config::schema::AppConfig,
) -> HashMap<String, Vec<RegistryKind>> {
    let built = match build_scanners_with(config, false) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(error = %e, "could not list the scanners' kinds; the console counts every profile scanner");
            return HashMap::new();
        }
    };
    built
        .scanners
        .into_iter()
        .map(|(name, s)| {
            let kinds = RegistryKind::ALL
                .iter()
                .copied()
                .filter(|k| s.supports(*k))
                .collect();
            (name, kinds)
        })
        .collect()
}

fn build_scanners_with(
    config: &batlehub_config::schema::AppConfig,
    check: bool,
) -> Result<BuiltScanners> {
    use batlehub_adapters::scanners::OsvArtifactScanner;
    use batlehub_adapters::vulnerability::OsvScanner;
    use batlehub_config::schema::ScannerConfig;

    let osv_client = |timeout: u64| {
        reqwest::Client::builder()
            .user_agent("batlehub/0.1")
            .connect_timeout(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(timeout))
            .build()
            .context("building OSV HTTP client")
    };
    // The sigstore scanner's own client, and the one difference that matters:
    // redirects are disabled. It is the one scanner that dials a URL taken from
    // a *response* (`dist.attestations.url` in the packument) rather than from
    // config, so it fetches through `registry::ssrf`, which follows hops itself
    // in order to check each against the private and link-local ranges. A
    // client that followed them too would take the unchecked path first.
    let no_redirect_client = |timeout: u64| {
        reqwest::Client::builder()
            .user_agent("batlehub/0.1")
            .connect_timeout(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(timeout))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building the sigstore HTTP client")
    };
    // The sandbox every binary scanner runs under (RFC 0018 §6.3), from
    // `[worker.sandbox]`; validation has already refused `runtime = "none"`
    // outside the escape hatch.
    let sandbox = batlehub_adapters::scanners::Sandbox {
        runtime: config.worker.sandbox.runtime.clone(),
        bwrap: std::path::PathBuf::from("bwrap"),
        memory_limit_mb: config.worker.sandbox.memory_limit_mb,
        cpu_seconds: config.worker.sandbox.cpu_seconds,
    };
    let extract = batlehub_adapters::scanners::ExtractPolicy {
        max_entries: config.worker.sandbox.max_entries,
        max_extracted_bytes: config.worker.sandbox.max_extracted_mb * 1024 * 1024,
        max_ratio: 100,
    };
    let job_timeout = std::time::Duration::from_secs(config.worker.job_timeout_secs);
    let require_command = |name: &str, command: &str| -> Result<std::path::PathBuf> {
        let path = std::path::PathBuf::from(command);
        if check && !batlehub_adapters::scanners::subprocess::command_exists(&path) {
            anyhow::bail!(
                "[scanners.{name}] command '{command}' is not an executable file (or on PATH); \
                 the worker image is where the scanner toolchains live (RFC 0018 §5.4), \
                 and GuardDog only on its `-guarddog` variant"
            );
        }
        Ok(path)
    };
    let mut out: HashMap<String, Arc<dyn batlehub_core::ports::ArtifactScanner>> = HashMap::new();
    let mut enrichers: HashMap<String, Arc<dyn batlehub_core::ports::FindingEnricher>> =
        HashMap::new();
    for (name, cfg) in &config.scanners {
        match cfg {
            ScannerConfig::Osv { api_url, .. } => {
                let inner = Arc::new(OsvScanner::new(osv_client(60)?, api_url.clone()));
                out.insert(name.clone(), Arc::new(OsvArtifactScanner::new(inner)));
            }
            ScannerConfig::Postmortem {
                command,
                online,
                timeline,
                endpoints,
                github_token,
                cache_dir,
                severity_caps,
                directory_caps,
                ignore,
                ..
            } => {
                let cache_dir = cache_dir.as_deref().map(std::path::PathBuf::from);
                if let Some(dir) = &cache_dir {
                    std::fs::create_dir_all(dir).map_err(|e| {
                        anyhow::anyhow!("[scanners.{name}] cache_dir '{}': {e}", dir.display())
                    })?;
                }
                out.insert(
                    name.clone(),
                    Arc::new(batlehub_adapters::scanners::PostmortemScanner {
                        reads_crate_code: check
                            && batlehub_adapters::scanners::postmortem::reads_crate_code(
                                std::path::Path::new(command),
                            ),
                        command: require_command(name, command)?,
                        sandbox: sandbox.clone(),
                        extract: extract.clone(),
                        online: *online,
                        timeline: *timeline,
                        timeout: job_timeout,
                        endpoints: endpoints.clone(),
                        github_token: github_token.clone().filter(|t| !t.is_empty()),
                        cache_dir,
                        // Validated at load.
                        severity_caps: severity_caps
                            .iter()
                            .filter_map(|(c, s)| {
                                Some((c.clone(), batlehub_core::entities::Severity::parse(s)?))
                            })
                            .collect(),
                        directory_caps: directory_caps
                            .iter()
                            .filter_map(|(d, s)| {
                                Some((d.clone(), batlehub_core::entities::Severity::parse(s)?))
                            })
                            .collect(),
                        ignore: ignore
                            .iter()
                            .map(|r| batlehub_adapters::scanners::PostmortemIgnoreRule {
                                dependency: r.dependency.clone(),
                                category: r.category.clone(),
                                path: r.path.clone(),
                                reason: r.reason.clone(),
                                expires: r.expires.clone(),
                            })
                            .collect(),
                    }),
                );
            }
            ScannerConfig::Guarddog {
                command,
                ecosystems,
                ..
            } => {
                out.insert(
                    name.clone(),
                    Arc::new(batlehub_adapters::scanners::GuarddogScanner {
                        command: require_command(name, command)?,
                        ecosystems: ecosystems.clone(),
                        sandbox: sandbox.clone(),
                        extract: extract.clone(),
                        timeout: job_timeout,
                    }),
                );
            }
            ScannerConfig::Yara {
                command, rules_dir, ..
            } => {
                let rules_dir = std::path::PathBuf::from(rules_dir);
                // An empty directory compiles to no rules and every scan is
                // clean: a typo in the path would read as "nothing found".
                if check && !batlehub_adapters::scanners::YaraScanner::has_rules(&rules_dir) {
                    anyhow::bail!(
                        "[scanners.{name}] rules_dir '{}' holds no .yar or .yara file; \
                         a YARA scanner with no rules answers clean for every artifact",
                        rules_dir.display()
                    );
                }
                out.insert(
                    name.clone(),
                    Arc::new(batlehub_adapters::scanners::YaraScanner {
                        command: require_command(name, command)?,
                        rules_dir,
                        sandbox: sandbox.clone(),
                        extract: extract.clone(),
                        timeout: job_timeout,
                    }),
                );
            }
            ScannerConfig::Trivy {
                endpoint,
                timeout_secs,
                ..
            } => {
                out.insert(
                    name.clone(),
                    Arc::new(batlehub_adapters::scanners::TrivyScanner {
                        command: require_command(name, "trivy")?,
                        endpoint: endpoint.clone(),
                        sandbox: sandbox.clone(),
                        extract: extract.clone(),
                        timeout: std::time::Duration::from_secs(*timeout_secs).max(job_timeout),
                    }),
                );
            }
            ScannerConfig::Sigstore {
                rekor_url,
                require_for,
                ..
            } => {
                let require_for = require_for
                    .iter()
                    .filter_map(|k| k.parse::<batlehub_core::entities::RegistryKind>().ok())
                    .collect();
                out.insert(
                    name.clone(),
                    Arc::new(batlehub_adapters::scanners::SigstoreScanner {
                        http: no_redirect_client(30)?,
                        rekor_url: rekor_url.clone().unwrap_or_else(|| {
                            batlehub_adapters::scanners::sigstore::DEFAULT_REKOR.to_owned()
                        }),
                        require_for,
                        timeout: std::time::Duration::from_secs(30),
                    }),
                );
            }
            ScannerConfig::Socket {
                api_key, api_url, ..
            } => {
                out.insert(
                    name.clone(),
                    Arc::new(batlehub_adapters::scanners::SocketScanner {
                        http: osv_client(30)?,
                        api_url: api_url.clone().unwrap_or_else(|| {
                            batlehub_adapters::scanners::socket::DEFAULT_API.to_owned()
                        }),
                        // Validation refused an absent key; an empty one is
                        // the same refusal's job.
                        api_key: api_key.clone().unwrap_or_default(),
                        timeout: std::time::Duration::from_secs(30),
                    }),
                );
            }
            ScannerConfig::Mlab {
                api_key, api_url, ..
            } => {
                enrichers.insert(
                    name.clone(),
                    Arc::new(batlehub_adapters::scanners::MlabEnricher {
                        http: osv_client(30)?,
                        api_url: api_url.clone().unwrap_or_else(|| {
                            batlehub_adapters::scanners::mlab::DEFAULT_API.to_owned()
                        }),
                        api_key: api_key.clone().filter(|k| !k.is_empty()),
                        timeout: std::time::Duration::from_secs(30),
                    }),
                );
            }
            #[allow(unreachable_patterns)]
            other => {
                info!(
                    scanner = %name,
                    kind = other.type_name(),
                    ships_in = other.ships_in(),
                    "scanner declared but not runnable in this build; skipped"
                );
            }
        }
    }
    if !out.contains_key("osv") {
        let api_url = config
            .vulnerability_scan
            .as_ref()
            .and_then(|v| v.osv_api_url.clone());
        let inner = Arc::new(OsvScanner::new(osv_client(60)?, api_url));
        out.insert("osv".to_owned(), Arc::new(OsvArtifactScanner::new(inner)));
    }
    // `required_scanners` and `scanners_done` speak in config keys, and an
    // adapter answers its type: a second `osv` under another key, or a
    // postmortem-shaped probe under its own, must be "done" under the key.
    let out: HashMap<String, Arc<dyn batlehub_core::ports::ArtifactScanner>> = out
        .into_iter()
        .map(|(name, scanner)| {
            let named = batlehub_core::services::NamedScanner::wrap(&name, scanner);
            (name, named)
        })
        .collect();
    if check {
        warn_uncovered_required(config, &out);
    }
    Ok(BuiltScanners {
        scanners: out,
        enrichers,
    })
}

/// A required scanner that does not cover the registry's kind can never
/// answer there; the worker counts it as answered (`scan_worker::run_job`),
/// so the profile is judged by the others. Said once at startup, since the
/// operator asked for a scan this kind does not get.
fn warn_uncovered_required(
    config: &batlehub_config::schema::AppConfig,
    scanners: &HashMap<String, Arc<dyn batlehub_core::ports::ArtifactScanner>>,
) {
    for reg in &config.registries {
        let Some(sec) = reg.security.as_ref() else {
            continue;
        };
        let kind = reg.registry_type;
        for name in &sec.required_scanners {
            if scanners.get(name).is_some_and(|s| !s.supports(kind)) {
                tracing::warn!(
                    registry = %reg.name,
                    kind = %kind.as_str(),
                    scanner = %name,
                    "security.required_scanners names a scanner that does not cover this kind; \
                     it is counted as answered and versions are judged by the other scanners only"
                );
            }
        }
    }
}

// ── The audit trail (RFC 0036 §6.3–6.4) ──────────────────────────────────────

/// The audit-trail service, from `[audit]`. Built whatever the config says:
/// without `[audit]` it seals nothing and expires nothing, and still answers
/// the purge (class-restricted), the export and — with an `erasure_key` — the
/// erasure.
pub(super) fn build_audit_trail(
    config: &batlehub_config::schema::AppConfig,
    repo: &Arc<batlehub_adapters::db::PgPackageRepository>,
) -> anyhow::Result<batlehub_core::services::audit_trail::AuditTrailService> {
    use batlehub_core::services::audit_trail::{AuditPolicy, AuditTrailService, AUDIT_LEADER_KEY};
    let policy = match &config.audit {
        None => AuditPolicy::default(),
        Some(a) => {
            let mut policy = AuditPolicy::from_days(
                a.access_retention_days,
                a.security_retention_days,
                a.pseudonymise_after_days,
            );
            if a.sealing() {
                let seed = a.seal_signing_key.as_deref().unwrap_or_default();
                let key =
                    batlehub_core::services::signature::VsxSigningKey::from_seed_hex(seed, None)
                        .map_err(|e| anyhow::anyhow!("[audit] seal_signing_key: {e}"))?;
                policy.sealing = Some((std::time::Duration::from_secs(a.seal_interval_secs), key));
            }
            policy.erasure_key = a.erasure_key.clone();
            policy
        }
    };
    Ok(AuditTrailService::new(
        repo.clone(),
        repo.clone(),
        Arc::new(batlehub_adapters::db::PgAdvisoryLeader::new(
            repo.pool(),
            AUDIT_LEADER_KEY,
        )),
        policy,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(scanners: &str) -> batlehub_config::schema::AppConfig {
        batlehub_config::load_from_str(&format!(
            r#"
            [database]
            type = "postgresql"
            url = "postgresql://localhost/test"

            [storage]
            type = "filesystem"
            path = "/tmp/batlehub-test"

            [server]
            host = "127.0.0.1"
            port = 8080
            {scanners}
            "#
        ))
        .expect("the config loads: a scanner's command is the worker's to check")
    }

    /// The checks config validation no longer makes (it runs on proxy-only
    /// processes too) are the worker's, here, before any job is leased.
    #[test]
    fn the_worker_refuses_a_command_it_cannot_run_and_a_yara_dir_with_no_rules() {
        let err = build_scanners(&config(
            "[scanners.pm]\ntype = \"postmortem\"\ncommand = \"/nonexistent/postmortem\"",
        ))
        .err()
        .expect("a missing postmortem must not start the worker")
        .to_string();
        assert!(err.contains("not an executable file"), "{err}");

        let rules = tempfile::tempdir().unwrap();
        let yara = format!(
            "[scanners.y]\ntype = \"yara\"\ncommand = \"/bin/sh\"\nrules_dir = \"{}\"",
            rules.path().display()
        );
        let err = build_scanners(&config(&yara))
            .err()
            .expect("an empty rules dir must not start the worker")
            .to_string();
        assert!(err.contains("holds no .yar"), "{err}");

        std::fs::write(rules.path().join("r.yar"), "rule r { condition: true }").unwrap();
        let built = build_scanners(&config(&yara)).expect("rules and a command: the worker starts");
        assert!(built.scanners.contains_key("y"));
    }
}
