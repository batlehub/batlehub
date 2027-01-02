use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;

use batlehub_config::schema::{AppConfig, RegistryConfig, RegistryMode};
use batlehub_core::entities::RegistryKind;
use batlehub_core::ports::{
    BetaChannelPort, PackageRepository, SbomRepository, VulnerabilityRepository,
};
use batlehub_core::services::{
    FeatureFlags, HotConfig, HotReadmeConfig, HotSbomConfig, HotUpstreamDetailConfig,
    IntegrityPolicy, RemoteImagePolicy, RetentionPolicy, SignedUrlService,
    SigningConfig as CoreSigningConfig, VersioningPolicy,
};

use crate::builders::parse_role;
use batlehub_web::{
    AccessConfig, RegistryHostMap, RegistryMap, RegistryModeMap, SumDbMap, UpstreamMap, VulnDbMap,
};

/// Shared shape for the `build_*_map` functions below: an optional per-registry
/// config sub-block (`extract`) becomes one map entry keyed by registry name
/// (`build`), with registries where `extract` returns `None` simply absent
/// from the result. Field-by-field mapping stays inline in each `build`
/// closure rather than being hidden behind the helper.
fn map_registries<T, U>(
    registries: &[RegistryConfig],
    extract: impl Fn(&RegistryConfig) -> Option<&T>,
    build: impl Fn(&RegistryConfig, &T) -> U,
) -> HashMap<String, U> {
    registries
        .iter()
        .filter_map(|reg| extract(reg).map(|v| (reg.name.clone(), build(reg, v))))
        .collect()
}

fn build_versioning_map(registries: &[RegistryConfig]) -> HashMap<String, VersioningPolicy> {
    map_registries(
        registries,
        |reg| reg.versioning.as_ref(),
        |reg, v| {
            let pattern =
                v.version_pattern
                    .as_deref()
                    .and_then(|pat| match regex::Regex::new(pat) {
                        Ok(re) => Some(re),
                        Err(e) => {
                            tracing::warn!(
                                "invalid version_pattern for registry '{}': {e}",
                                reg.name
                            );
                            None
                        }
                    });
            VersioningPolicy {
                enforce_semver: v.enforce_semver,
                allow_prerelease: v.allow_prerelease,
                version_pattern: pattern,
            }
        },
    )
}

/// RFC 0048 §15 Q12 — each registry's `revalidate` globs, compiled once.
/// Validation already refused an invalid one, so a pattern that fails here is
/// skipped rather than taking the reload down.
fn build_revalidate_map(registries: &[RegistryConfig]) -> HashMap<String, Arc<Vec<glob::Pattern>>> {
    registries
        .iter()
        .filter(|r| !r.revalidate.is_empty())
        .map(|r| {
            let globs = r
                .revalidate
                .iter()
                .filter_map(|g| glob::Pattern::new(g).ok())
                .collect();
            (r.name.clone(), Arc::new(globs))
        })
        .collect()
}

/// Build the per-registry integrity policy map. Only registries with an explicit
/// `[registries.integrity]` block get an entry; the proxy applies
/// [`IntegrityPolicy::default`] (verify + block-on-mismatch) to the rest.
fn build_integrity_map(registries: &[RegistryConfig]) -> HashMap<String, IntegrityPolicy> {
    map_registries(
        registries,
        |reg| reg.integrity.as_ref(),
        |reg, i| IntegrityPolicy {
            enabled: i.enabled,
            block_on_mismatch: i.block_on_mismatch,
            require_metadata: i.require_metadata,
            // `map_registries`'s per-field builder can't fail the whole reload over
            // one bad role, so — like `build_versioning_map`'s regex handling above
            // — an unrecognized entry is dropped with a warning rather than
            // silently coerced to `anonymous`.
            bypass_roles: i
                .bypass_roles
                .iter()
                .filter_map(|r| match parse_role(r) {
                    Ok(role) => Some(role),
                    Err(e) => {
                        tracing::warn!(
                            "invalid integrity bypass_roles entry for registry '{}': {e}",
                            reg.name
                        );
                        None
                    }
                })
                .collect(),
            verify_on_serve: i.verify_on_serve,
        },
    )
}

/// RFC 0020 §4.1: the VSIX signing key per registry that configured one. A
/// seed `validate()` let through and this cannot read is a bug, not a
/// configuration error, and is reported as one.
fn build_vsx_signing_map(
    registries: &[RegistryConfig],
) -> anyhow::Result<HashMap<String, Arc<batlehub_core::services::signature::VsxSigningKey>>> {
    let mut out = HashMap::new();
    for reg in registries {
        if let Some(cfg) = &reg.vsx_signing {
            let key = batlehub_core::services::signature::VsxSigningKey::from_seed_hex(
                &cfg.seed_hex,
                cfg.key_id.as_deref(),
            )
            .map_err(|e| {
                anyhow::anyhow!("building the VSIX signing key for '{}': {e}", reg.name)
            })?;
            out.insert(reg.name.clone(), Arc::new(key));
        }
    }
    Ok(out)
}

fn build_nix_signing_map(
    registries: &[RegistryConfig],
) -> anyhow::Result<HashMap<String, Arc<batlehub_core::services::protocols::nix::NixSigningKey>>> {
    let mut out = HashMap::new();
    for reg in registries {
        if let Some(cfg) = &reg.nix_signing {
            // The name, not an id: Nix looks a `Sig:` up in
            // `trusted-public-keys` by the half before the colon, so this
            // string is what every client has to list. The default carries the
            // registry's own name so two registries on one instance cannot sign
            // under the same identity.
            let key = batlehub_core::services::protocols::nix::NixSigningKey::from_seed_hex(
                &cfg.seed_hex,
                cfg.resolved_key_name(&reg.name),
            )
            .map_err(|e| {
                anyhow::anyhow!("building the narinfo signing key for '{}': {e}", reg.name)
            })?;
            out.insert(reg.name.clone(), Arc::new(key));
        }
    }
    Ok(out)
}

fn build_signing_map(registries: &[RegistryConfig]) -> HashMap<String, CoreSigningConfig> {
    map_registries(
        registries,
        |reg| reg.signing.as_ref(),
        |_reg, s| CoreSigningConfig {
            required: s.required,
            allowed_types: s.allowed_types.clone(),
            verify_on_download: s.verify_on_download,
            trusted_keys: s.trusted_keys.clone(),
        },
    )
}

/// Only the registries that wrote a `[registries.retention]` block, the same way
/// `build_sbom_map` works and the opposite of `build_readme_map`: an absent entry
/// means keep everything forever, which is the default and needs no row.
fn build_retention_map(registries: &[RegistryConfig]) -> HashMap<String, RetentionPolicy> {
    map_registries(
        registries,
        |reg| reg.retention.as_ref(),
        |_reg, r| RetentionPolicy {
            keep_versions: r.keep_versions,
            keep_for: r.keep_for_days.map(days),
            keep_if_pulled: r.keep_if_pulled_days.map(days),
            keep_yanked: r.keep_yanked,
            // Expressed in config as days-before-now and resolved once here, at
            // load. A floor recomputed per run would creep forward with the
            // clock, so a version protected by it today would be reclaimable
            // tomorrow — the opposite of a floor.
            download_signal_floor:
                batlehub_core::services::hot_config::resolve_download_signal_floor(
                    r.download_signal_floor_days,
                ),
            reclaim_delay: Duration::from_millis(r.reclaim_delay_ms),
            // `validate()` has already refused 0 and anything under the 30-day
            // floor, so this multiplication cannot produce a window that strips
            // detail the moment it is written.
            tombstone_detail_for: r.tombstone_detail_for_days.map(days),
            dry_run: r.dry_run,
        },
    )
}

fn days(d: u32) -> Duration {
    Duration::from_secs(u64::from(d) * 24 * 60 * 60)
}

fn build_sbom_map(registries: &[RegistryConfig]) -> HashMap<String, HotSbomConfig> {
    map_registries(
        registries,
        |reg| reg.sbom.as_ref(),
        |reg, s| HotSbomConfig {
            enabled: s.enabled,
            formats: s.formats.clone(),
            required: s.required,
            fetch_upstream: s.fetch_upstream,
            registry_type: reg.registry_type.as_str().to_owned(),
        },
    )
}

/// Populate every registry, because the absence of a `[registries.readme]`
/// block means **on** (RFC 0007 §4.1) — the opposite of `[registries.sbom]`.
/// A map keyed only by the registries that wrote the block down would make the
/// default "off" for everyone else, which is the wrong default and would be
/// invisible.
/// The two stores RFC 0019 §5.2 keeps in the database, as one handle so the
/// builder's parameter list names one thing rather than two more.
#[derive(Clone, Default)]
pub(super) struct ForgeStores {
    pub ref_resolutions: Option<Arc<dyn batlehub_core::ports::RefResolutionRepository>>,
    pub rate_limit_budget: Option<Arc<dyn batlehub_core::ports::RateLimitBudget>>,
    /// RFC 0019 phase 2 — the digest of the bytes already cached under a
    /// coordinate, which is what `ASSET_REPLACED` compares the forge's
    /// advertised digest against. `None` disables that one detection.
    pub artifact_meta: Option<Arc<dyn batlehub_core::ports::ArtifactCacheMeta>>,
    /// RFC 0058 §5.2 — the proxied tree index's walker, one per process:
    /// every reload carries the same one. `None` gives each build a fresh
    /// in-memory index, which only a fixture wants.
    pub huggingface_tree_index:
        Option<Arc<batlehub_core::services::protocols::huggingface::tree_index::TreeIndex>>,
    /// RFC 0058 §5.6 — the hosted repositories of `local` registries.
    /// `None` keeps them in memory, which only a fixture wants.
    pub huggingface_hosted: Option<Arc<dyn batlehub_core::ports::HuggingfaceRepoStore>>,
}

/// The store RFC 0008 keeps in the database: what this instance was asked
/// for and did not hold.
#[derive(Clone, Default)]
pub(super) struct AirGapStores {
    pub miss_recorder: Option<Arc<dyn batlehub_core::ports::MissRecorder>>,
    pub bundle_history: Option<Arc<dyn batlehub_core::ports::BundleHistory>>,
}

/// The stores RFC 0018 keeps in the database: verdicts, the scan queue and
/// the worker heartbeats.
#[derive(Clone, Default)]
pub(super) struct SecurityStores {
    pub verdicts: Option<Arc<dyn batlehub_core::ports::VerdictRepository>>,
    pub queue: Option<Arc<dyn batlehub_core::ports::ScanQueue>>,
    pub workers: Option<Arc<dyn batlehub_core::ports::WorkerRegistry>>,
    /// RFC 0050: the worker's per-scanner outcomes and the daily rollup.
    pub scanner_status: Option<Arc<dyn batlehub_core::ports::ScannerStatusRepository>>,
    pub security_daily: Option<Arc<dyn batlehub_core::ports::SecurityDailyRepository>>,
    /// RFC 0014's rows, when `[upstream_audit]` is enabled: the
    /// `upstream-presence` scanner reads them on a `[security]` registry.
    pub upstream_status: Option<Arc<dyn batlehub_core::ports::UpstreamStatusPort>>,
    /// RFC 0002 (recast): the pushed flags — the `flags` scanner on a
    /// `[security]` registry, `FlagsRule` on every other.
    pub advisories: Option<Arc<dyn batlehub_core::ports::AdvisoryRepository>>,
    /// RFC 0050 §4.3: the clear `[[auth.tokens]]` of the config the auth
    /// providers were built from. Fixed at startup, as the providers are
    /// (`[auth]` is restart-only): a reload must not hide a token that still
    /// authenticates.
    pub plain_static_tokens: Arc<Vec<(String, Option<String>)>>,
    /// The kinds each `[scanners]` entry can scan, fixed at startup as the
    /// worker's scanners are: the console does not count a scanner against a
    /// registry it cannot scan.
    pub scanner_kinds: Arc<HashMap<String, Vec<RegistryKind>>>,
}

impl SecurityStores {
    /// The read-side service, when both stores exist.
    pub fn service(&self) -> Option<Arc<batlehub_core::services::VerdictService>> {
        match (&self.verdicts, &self.queue) {
            (Some(v), Some(q)) => Some(Arc::new(batlehub_core::services::VerdictService::new(
                Arc::clone(v),
                Arc::clone(q),
            ))),
            _ => None,
        }
    }
}

/// `[registries.refs]` per forge registry (RFC 0019 §4.1). Only registries
/// that wrote the block get an entry; the rest take the defaults on read.
fn build_forge_refs_map(
    registries: &[RegistryConfig],
) -> HashMap<String, batlehub_core::entities::ForgeRefsPolicy> {
    registries
        .iter()
        .filter_map(|reg| {
            reg.refs
                .as_ref()
                .map(|_| (reg.name.clone(), crate::builders::forge_refs_policy(reg)))
        })
        .collect()
}

/// `[registries.raw]` per forge registry (RFC 0019 §4.1, phase 3).
///
/// Only registries that wrote the block get an entry; every other forge
/// registry takes the default, which is **off**. `scripts` defaults to
/// `deny` when the registry also has `[registries.security]` (§11 q2).
fn build_forge_raw_map(
    registries: &[RegistryConfig],
) -> HashMap<String, batlehub_core::entities::RawPolicy> {
    registries
        .iter()
        .filter_map(|reg| {
            reg.raw
                .as_ref()
                .map(|raw| (reg.name.clone(), raw.policy(reg.security.is_some())))
        })
        .collect()
}

/// `[registries.api_reads]` per forge registry (RFC 0019 §4.1, phase 3).
/// Validation has already refused an unknown family, so an unparsable one
/// here is dropped rather than guessed at.
fn build_api_reads_map(
    registries: &[RegistryConfig],
) -> HashMap<String, Vec<batlehub_core::entities::ApiReadFamily>> {
    registries
        .iter()
        .filter_map(|reg| {
            reg.api_reads.as_ref().map(|a| {
                (
                    reg.name.clone(),
                    a.families
                        .iter()
                        .filter_map(|f| batlehub_core::entities::ApiReadFamily::parse(f))
                        .collect(),
                )
            })
        })
        .collect()
}

fn build_readme_map(registries: &[RegistryConfig]) -> HashMap<String, HotReadmeConfig> {
    registries
        .iter()
        .map(|reg| {
            let cfg = reg.readme.as_ref().map_or_else(
                || HotReadmeConfig {
                    registry_type: reg.registry_type.as_str().to_owned(),
                    ..HotReadmeConfig::default()
                },
                |r| HotReadmeConfig {
                    enabled: r.enabled,
                    from_archive: r.from_archive,
                    max_bytes: r.max_bytes,
                    // `validate()` has already refused an unrecognised value, so
                    // this cannot silently become the default on a running
                    // server — the process would not have started.
                    remote_images: RemoteImagePolicy::parse(&r.remote_images).unwrap_or_default(),
                    remote_image_hosts: r.remote_image_hosts.clone(),
                    image_max_bytes: r.image_max_bytes,
                    registry_type: reg.registry_type.as_str().to_owned(),
                },
            );
            (reg.name.clone(), cfg)
        })
        .collect()
}

/// Populate every registry, for the same reason `build_readme_map` does: the
/// absence of a `[registries.upstream_detail]` block means **on**.
fn build_upstream_detail_map(
    registries: &[RegistryConfig],
) -> HashMap<String, HotUpstreamDetailConfig> {
    registries
        .iter()
        .map(|reg| {
            let cfg =
                reg.upstream_detail
                    .as_ref()
                    .map_or_else(HotUpstreamDetailConfig::default, |d| {
                        HotUpstreamDetailConfig {
                            enabled: d.enabled,
                            max_versions: d.max_versions,
                            negative_ttl: std::time::Duration::from_secs(d.negative_ttl_secs),
                        }
                    });
            (reg.name.clone(), cfg)
        })
        .collect()
}

fn build_feature_flags_map(registries: &[RegistryConfig]) -> HashMap<String, FeatureFlags> {
    // Populate every registry: flags default to "on", so a registry without a
    // `[registries.feature_flags]` block still gets the default (badge shown).
    registries
        .iter()
        .map(|reg| {
            let flags = reg
                .feature_flags
                .as_ref()
                .map_or_else(FeatureFlags::default, |f| FeatureFlags {
                    socket_badge: f.socket_badge,
                });
            (reg.name.clone(), flags)
        })
        .collect()
}

fn build_beta_channel_map(
    store: Arc<dyn BetaChannelPort>,
    registries: &[RegistryConfig],
) -> HashMap<String, Arc<dyn BetaChannelPort>> {
    registries
        .iter()
        .filter(|reg| reg.beta_channel.as_ref().is_some_and(|bc| bc.enabled))
        .map(|reg| (reg.name.clone(), Arc::clone(&store)))
        .collect()
}

pub(super) fn upstream_url_for(reg: &RegistryConfig) -> Option<String> {
    let kind = reg.registry_type;
    let default_url = match kind {
        RegistryKind::Npm => "https://registry.npmjs.org",
        RegistryKind::Terraform => "https://registry.terraform.io",
        RegistryKind::Pypi => "https://pypi.org",
        RegistryKind::Conda => "https://conda.anaconda.org/conda-forge",
        RegistryKind::Nuget => "https://api.nuget.org",
        RegistryKind::Composer => "https://packagist.org",
        RegistryKind::JetbrainsMarketplace => "https://plugins.jetbrains.com",
        // The nodedist handlers read it to name the package: `iojs` on the
        // io.js tree, `node` everywhere else (RFC 0010 §4.3).
        RegistryKind::Nodedist => "https://nodejs.org/dist",
        RegistryKind::Godist => "https://dl.google.com/go",
        RegistryKind::MiseJava => batlehub_core::services::protocols::mise_java::DEFAULT_UPSTREAM,
        // `batlehub-cli setup apply` writes mise rules for these only when
        // the registry proxies the public host (RFC 0038 §6.4); the values
        // match `builders::default_upstreams`.
        RegistryKind::Github => "https://api.github.com",
        RegistryKind::Forgejo => "https://codeberg.org",
        RegistryKind::Cargo => "https://crates.io",
        RegistryKind::Openvsx => "https://open-vsx.org",
        _ => return None,
    };
    Some(
        reg.upstreams
            .first()
            .cloned()
            .unwrap_or_else(|| default_url.to_owned()),
    )
}

/// Every configured upstream of a path-addressed registry (`generic`, `deb`,
/// …): a 1:1 mirror whose client rule is `^{upstream}/(.+)` → `{proxy}/$1`,
/// which `batlehub-cli setup apply` can only write knowing them all.
fn path_addressed_upstreams(registries: &[RegistryConfig]) -> HashMap<String, Vec<String>> {
    registries
        .iter()
        .filter(|r| r.registry_type.is_path_addressed() && !r.upstreams.is_empty())
        .map(|r| (r.name.clone(), r.upstreams.clone()))
        .collect()
}

/// Each `mise-java` registry's vendor and redirect hosts, defaults applied.
fn mise_java_hosts(registries: &[RegistryConfig]) -> HashMap<String, (Vec<String>, Vec<String>)> {
    registries
        .iter()
        .filter(|r| r.registry_type == RegistryKind::MiseJava)
        .map(|r| {
            let o = batlehub_adapters::registry::MiseJavaOptions::from_config(
                r.vendor_hosts.as_deref(),
                r.redirect_hosts.as_deref(),
                None,
            );
            (r.name.clone(), (o.vendor_hosts, o.redirect_hosts))
        })
        .collect()
}

fn build_vuln_db_map(registries: &[RegistryConfig]) -> VulnDbMap {
    const DEFAULT: &str = "https://vuln.go.dev";
    let urls = registries
        .iter()
        .filter(|r| r.registry_type == RegistryKind::Goproxy)
        .filter_map(|r| match r.vuln_db_url.as_deref() {
            Some("") => None,
            Some(url) => Some((r.name.clone(), url.trim_end_matches('/').to_owned())),
            None => Some((r.name.clone(), DEFAULT.to_owned())),
        })
        .collect();
    VulnDbMap::new(urls)
}

/// Per-registry Go checksum database URLs (RFC 0009 §7.4).
///
/// Same absence-means-disabled contract as `build_vuln_db_map`, and the same
/// three cases: unset defaults to the public log, `""` disables the route, and
/// an explicit value points at a private mirror.
fn build_sumdb_map(registries: &[RegistryConfig]) -> SumDbMap {
    const DEFAULT: &str = "https://sum.golang.org";
    let urls = registries
        .iter()
        .filter(|r| r.registry_type == RegistryKind::Goproxy)
        .filter_map(|r| match r.sumdb_url.as_deref() {
            Some("") => None,
            Some(url) => Some((r.name.clone(), url.trim_end_matches('/').to_owned())),
            None => Some((r.name.clone(), DEFAULT.to_owned())),
        })
        .collect();
    SumDbMap::new(urls)
}

// Eight stores, one per thing `HotConfig` holds a handle to. A bundle struct
// whose only purpose is to satisfy an arity lint would move the same eight
// names one indirection away, and this function's whole job is to name them.
#[allow(clippy::too_many_arguments)]
fn build_hot_bundle(
    cfg: &AppConfig,
    beta_channel_store: &Arc<dyn BetaChannelPort>,
    repo: &Arc<dyn PackageRepository>,
    vuln_repo: &Arc<dyn VulnerabilityRepository>,
    sbom_repo: &Arc<dyn SbomRepository>,
    // The package and version tiers (RFC 0015 §6.3). Threaded through rather
    // than defaulted: a `None` here on the reload path would silently drop those
    // two tiers on every config change, and the symptom would be a grant that
    // worked until someone edited an unrelated setting.
    grant_repo: &Option<Arc<dyn batlehub_core::ports::GrantRepository>>,
    policy_repo: &Option<Arc<dyn batlehub_core::ports::PolicyRepository>>,
    signing_keys: &Option<Arc<dyn batlehub_core::ports::SigningKeyPort>>,
    // RFC 0019 §5.2 — the two forge stores. Threaded for the same reason as
    // `grant_repo`: a `None` on the reload path would silently forget every
    // recorded resolution and unshare the budget on every config change.
    forge_stores: &ForgeStores,
    // RFC 0018 §6.5 — the verdict store and the scan queue. A registry with
    // `[security]` and no store is refused here: serving it would mean serving
    // unscanned, which is the one thing the section promises not to do.
    security_stores: &SecurityStores,
    // RFC 0008 §6.3 — where a miss is written. Threaded like the other
    // stores: a `None` on the reload path would silently stop recording on
    // every config change.
    air_gap_stores: &AirGapStores,
) -> anyhow::Result<batlehub_web::services::BuiltHotState> {
    let mut reg_clients: HashMap<String, Arc<dyn batlehub_core::ports::RegistryClient>> =
        HashMap::new();
    let mut ns_policies: HashMap<
        String,
        Vec<(String, Arc<batlehub_core::services::RegistryPolicy>)>,
    > = HashMap::new();
    let mut reg_policies: HashMap<String, Arc<batlehub_core::services::RegistryPolicy>> =
        HashMap::new();
    let mut reg_type_map: HashMap<String, RegistryKind> = HashMap::new();
    let mut reg_mode_map: HashMap<String, RegistryMode> = HashMap::new();
    let mut upstream_map: HashMap<String, String> = HashMap::new();
    let mut reg_resolution: HashMap<String, batlehub_core::entities::ResolutionPolicy> =
        HashMap::new();
    let mut reg_grants: HashMap<String, Arc<batlehub_core::entities::RegistryGrants>> =
        HashMap::new();
    let mut reg_policy: HashMap<String, Arc<batlehub_core::entities::RegistryPolicyTiers>> =
        HashMap::new();

    let mut reg_security: HashMap<String, batlehub_core::entities::SecurityPolicy> = HashMap::new();
    let mut reg_internal_scanners: HashMap<
        String,
        Vec<Arc<dyn batlehub_core::ports::ArtifactScanner>>,
    > = HashMap::new();
    let verdict_service = security_stores.service();
    // RFC 0008 §13 decision 1 — one read of the switch, applied to every
    // client, so "never dials" is a property of construction rather than a
    // check each of the seven dial-out paths has to remember.
    let air_gapped = cfg.air_gap.as_ref().is_some_and(|a| a.enabled);

    for reg in &cfg.registries {
        let client = crate::builders::build_registry_client(
            reg,
            cfg.proxy.as_ref(),
            forge_stores.rate_limit_budget.as_ref(),
            air_gapped,
        )
        .with_context(|| format!("building registry client for '{}'", reg.name))?;
        reg_clients.insert(reg.name.clone(), client);
        // The optional stores the newer gates read: RFC 0002's pushed flags
        // and RFC 0019's artifact digests.
        let gate_stores = crate::builders::GateStores {
            advisories: security_stores.advisories.clone(),
            artifact_meta: forge_stores.artifact_meta.clone(),
        };
        // RFC 0018 §6.5: a `[security]` registry gets the verdict gate first
        // and its five covered gates as scanners; every other registry keeps
        // the chain it always had.
        let wiring = match &reg.security {
            Some(sec) => {
                let Some(service) = verdict_service.clone() else {
                    anyhow::bail!(
                        "registry '{}' has [registries.security] but this process has no verdict \
                         store: a quarantine without a database would serve unscanned, which is \
                         the one thing the section promises not to do",
                        reg.name
                    );
                };
                let policy = sec.to_policy(&reg.name, &cfg.scanners);
                reg_security.insert(reg.name.clone(), policy.clone());
                reg_internal_scanners.insert(
                    reg.name.clone(),
                    crate::builders::build_internal_scanners(
                        reg,
                        Arc::clone(repo),
                        Arc::clone(vuln_repo),
                        Arc::clone(sbom_repo),
                        security_stores.upstream_status.as_ref().map(|s| {
                            // RFC 0014 §13 O6: the registry's own row first.
                            let policy = reg
                                .on_confirmed
                                .as_deref()
                                .unwrap_or(&cfg.upstream_audit.on_confirmed);
                            (Arc::clone(s), policy == "block")
                        }),
                        security_stores.advisories.clone(),
                        reg_clients.get(&reg.name).map(Arc::clone),
                    )
                    .with_context(|| format!("building internal scanners for '{}'", reg.name))?,
                );
                Some(crate::builders::SecurityWiring {
                    service,
                    policy,
                    policy_repo: policy_repo.clone(),
                })
            }
            None => None,
        };
        let policy = match wiring.clone() {
            Some(w) => crate::builders::build_security_policy(
                reg,
                Arc::clone(repo),
                Arc::clone(vuln_repo),
                Arc::clone(sbom_repo),
                gate_stores.clone(),
                w,
            ),
            None => crate::builders::build_policy(
                reg,
                Arc::clone(repo),
                Arc::clone(vuln_repo),
                Arc::clone(sbom_repo),
                gate_stores.clone(),
            ),
        }
        .with_context(|| format!("building policy for '{}'", reg.name))?;
        reg_policies.insert(reg.name.clone(), Arc::new(policy));
        // RFC 0015 §4.1 — one chain per namespace that overrides a gate. Empty
        // for a registry whose namespaces override none, which is every registry
        // before phase 4 and most of them after it.
        let ns = crate::builders::build_namespace_policies(
            reg,
            Arc::clone(repo),
            Arc::clone(vuln_repo),
            Arc::clone(sbom_repo),
            gate_stores.clone(),
            wiring,
        )
        .with_context(|| format!("building namespace rule overrides for '{}'", reg.name))?;
        if !ns.is_empty() {
            ns_policies.insert(reg.name.clone(), ns);
        }
        // Built in the same pass as the policy, from the same `reg`, so a
        // registry can never end up with a rule chain and no grant hierarchy —
        // which under §4.3's "absence is not everything" would refuse every
        // request to it.
        reg_grants.insert(
            reg.name.clone(),
            Arc::new(
                crate::grants::build_registry_grants(reg)
                    .with_context(|| format!("building grants for '{}'", reg.name))?,
            ),
        );
        // No `?`: the validation that could fail ran in `build_registry_grants`
        // just above, for both halves. A second fallible builder over the same
        // config would be a second opinion on whether it is legal.
        reg_policy.insert(
            reg.name.clone(),
            Arc::new(crate::grants::build_policy_tiers(reg)),
        );
        // Built from the same `reg` in the same pass as the policy above, so a
        // registry can never end up with a rule the catalog cannot see.
        reg_resolution.insert(
            reg.name.clone(),
            crate::builders::build_resolution_policy(reg)
                .with_context(|| format!("building resolution policy for '{}'", reg.name))?,
        );
        reg_type_map.insert(reg.name.clone(), reg.registry_type);
        reg_mode_map.insert(reg.name.clone(), reg.mode.clone());
        if let Some(url) = upstream_url_for(reg) {
            upstream_map.insert(reg.name.clone(), url);
        }
    }

    // A top-level `[grants]` block, parsed into the instance tier's map.
    let instance_grants = crate::grants::build_instance_grants(cfg)?;

    let hot = HotConfig {
        // RFC 0015 §4.1's tier above every registry — where the control-surface
        // verbs live (§4.2's deferred `require_admin` split). Built from rule 5's
        // translation, plus any top-level `[grants]` block, so an admin reaches
        // exactly what they reached before and the verbs become delegable.
        instance: Some(std::sync::Arc::new(
            batlehub_core::services::authz::translate::instance_node(instance_grants.as_ref()),
        )),
        grants: reg_grants,
        policy_tiers: reg_policy,
        // rustup only, and read on every manifest request so a reload takes
        // effect before the cached upstream document expires (RFC 0024 §6.5).
        deny_components: cfg
            .registries
            .iter()
            .filter(|r| !r.deny_components.is_empty())
            .map(|r| (r.name.clone(), r.deny_components.clone()))
            .collect(),
        // galaxy only, and read on every role request for the same reason
        // (RFC 0031 §6.3).
        galaxy_roles: cfg
            .registries
            .iter()
            .filter_map(|r| r.roles.map(|roles| (r.name.clone(), roles)))
            .collect(),
        // helm only, read on every index request for the same reason
        // (RFC 0029 §4.4).
        helm_oci_entries: cfg
            .registries
            .iter()
            .filter_map(|r| r.oci_entries.map(|o| (r.name.clone(), o)))
            .collect(),
        helm_hybrid_merge: cfg
            .registries
            .iter()
            .filter_map(|r| r.hybrid_merge.map(|m| (r.name.clone(), m)))
            .collect(),
        // nix only, read on every narinfo relay for the same reason
        // (RFC 0028 §6.3).
        nix_require_upstream_sigs: cfg
            .registries
            .iter()
            .filter(|r| r.require_upstream_sigs)
            .map(|r| r.name.clone())
            .collect(),
        // nix only, read on every NAR upload: what the staging area a NAR waits
        // in will hold (RFC 0028 §4.4). Only the registries that say something
        // are here — an absent entry is the documented default pair, and a map
        // holding every nix registry at its defaults would make a reload look
        // like a change.
        nix_staging: cfg
            .registries
            .iter()
            .filter(|r| r.pending_nar_ttl_secs.is_some() || r.max_pending_nars.is_some())
            .map(|r| {
                let d = batlehub_core::services::local_registry::NixStagingLimits::default();
                (
                    r.name.clone(),
                    batlehub_core::services::local_registry::NixStagingLimits {
                        ttl_secs: r.pending_nar_ttl_secs.map_or(d.ttl_secs, i64::from),
                        max_pending: r.max_pending_nars.map_or(d.max_pending, |m| m as usize),
                    },
                )
            })
            .collect(),
        // caffeine only, read on every `-/policy` request (RFC 0055 §4.3).
        caffeine_policy: cfg
            .registries
            .iter()
            .filter_map(|r| {
                let c = r.caffeine.as_ref()?;
                Some((
                    r.name.clone(),
                    batlehub_core::services::local_registry::CaffeineGitPolicy {
                        deny_direct_git: c.direct_git == batlehub_config::schema::DirectGit::Deny,
                        allowed_git_hosts: c.allowed_git_hosts.clone(),
                    },
                ))
            })
            .collect(),
        caffeine_imports: cfg
            .registries
            .iter()
            .filter_map(|r| {
                let c = r.caffeine.as_ref().filter(|c| c.imports())?;
                Some((
                    r.name.clone(),
                    batlehub_core::services::caffeine::CaffeineImportConfig {
                        import_from: c.import_from.clone(),
                        import_repos: c.import_repos.clone(),
                    },
                ))
            })
            .collect(),
        // huggingface only, read per request (RFC 0058 §6.1); every registry
        // of the kind gets its resolved defaults, table or not.
        huggingface: cfg
            .registries
            .iter()
            .filter(|r| r.registry_type == batlehub_core::entities::RegistryKind::Huggingface)
            .map(|r| {
                let policy = r
                    .huggingface
                    .clone()
                    .unwrap_or_default()
                    .resolve(r.security.is_some(), &r.path_allow);
                (r.name.clone(), policy)
            })
            .collect(),
        huggingface_tree_index: forge_stores
            .huggingface_tree_index
            .clone()
            .unwrap_or_else(|| HotConfig::default().huggingface_tree_index),
        huggingface_hosted: forge_stores
            .huggingface_hosted
            .clone()
            .unwrap_or_else(|| HotConfig::default().huggingface_hosted),
        huggingface_hybrid: cfg
            .registries
            .iter()
            .filter(|r| {
                r.registry_type == batlehub_core::entities::RegistryKind::Huggingface
                    && r.mode == batlehub_config::schema::RegistryMode::Hybrid
            })
            .map(|r| r.name.clone())
            .collect(),
        grant_repo: grant_repo.clone(),
        user_providers: cfg.user_id_providers(),
        static_token_principals: cfg.static_token_principals(),
        policy_repo: policy_repo.clone(),
        signing_keys: signing_keys.clone(),
        ref_resolutions: forge_stores.ref_resolutions.clone(),
        rate_limit_budget: forge_stores.rate_limit_budget.clone(),
        forge_refs: build_forge_refs_map(&cfg.registries),
        forge_raw: build_forge_raw_map(&cfg.registries),
        forge_api_reads: build_api_reads_map(&cfg.registries),
        air_gap: cfg
            .air_gap
            .as_ref()
            .map(|a| batlehub_core::entities::AirGapPolicy {
                enabled: a.enabled,
                record_misses: a.record_misses,
                miss_retention_days: a.miss_retention_days,
                bundle_trusted_keys: a.bundle_trusted_keys.clone(),
                synthesise_listings: a.synthesises_listings(),
            })
            .unwrap_or_default(),
        miss_recorder: air_gap_stores.miss_recorder.clone(),
        security: reg_security,
        accepted_unprotected: cfg.console.accepted_coverage().map(str::to_owned).collect(),
        accepted_warnings: cfg
            .console
            .accepted
            .iter()
            .filter_map(|a| a.strip_prefix("warning:").map(str::to_owned))
            .collect(),
        internal_scanners: reg_internal_scanners,
        verdicts: security_stores.verdicts.clone(),
        scan_queue: security_stores.queue.clone(),
        worker_registry: security_stores.workers.clone(),
        scanner_status: security_stores.scanner_status.clone(),
        security_daily: security_stores.security_daily.clone(),
        plain_static_tokens: Arc::clone(&security_stores.plain_static_tokens),
        scanner_kinds: Arc::clone(&security_stores.scanner_kinds),
        // A fresh cache per reload. Config that changes what a grant resolves to
        // must not be answered from documents built under the old one — and a
        // reload is rare enough that rebuilding a handful of documents costs
        // nothing next to reasoning about which entries survived.
        document_cache: Some(batlehub_core::services::document_cache::DocumentCache::new()),
        registries: reg_clients,
        policies: reg_policies,
        // One buffer for the whole instance, replaced on reload with the config
        // that produced it. A shadow's would-have-beens describe the config that
        // was in force, so carrying them across a reload that changed the
        // grants would show an operator entries a node no longer produces.
        shadow_log: Some(Arc::new(batlehub_core::services::shadow::ShadowLog::new())),
        namespace_policies: ns_policies,
        versioning: build_versioning_map(&cfg.registries),
        signing: build_signing_map(&cfg.registries),
        vsx_signing: build_vsx_signing_map(&cfg.registries)?,
        nix_signing: build_nix_signing_map(&cfg.registries)?,
        sbom: build_sbom_map(&cfg.registries),
        readme: build_readme_map(&cfg.registries),
        upstream_detail: build_upstream_detail_map(&cfg.registries),
        console_fetch: cfg
            .registries
            .iter()
            .map(|r| (r.name.clone(), r.console_fetch))
            .collect(),
        feature_flags: build_feature_flags_map(&cfg.registries),
        integrity: build_integrity_map(&cfg.registries),
        registry_artifact_limits: cfg
            .registries
            .iter()
            .filter_map(|r| r.max_artifact_size_bytes.map(|l| (r.name.clone(), l)))
            .collect(),
        generic_revalidate: build_revalidate_map(&cfg.registries),
        beta_channel: build_beta_channel_map(Arc::clone(beta_channel_store), &cfg.registries),
        retention: build_retention_map(&cfg.registries),
        resolution: reg_resolution,
        signed_downloads: cfg
            .registries
            .iter()
            .map(|r| (r.name.clone(), r.signed_downloads))
            .collect(),
        attestation_registries: cfg
            .registries
            .iter()
            .filter(|r| {
                r.registry_type == batlehub_core::entities::RegistryKind::Github
                    && r.upstream_auth.is_some()
            })
            .map(|r| r.name.clone())
            .collect(),
        cargo_auth_required: cfg
            .registries
            .iter()
            .filter_map(|r| r.cargo_auth_required.map(|v| (r.name.clone(), v)))
            .collect(),
        signed_url: build_signed_url_service(cfg),
        max_artifact_size_bytes: cfg.limits.max_artifact_size_bytes,
        s3_registries: cfg
            .registries
            .iter()
            .filter(|r| cfg.registry_routes_to_s3(r))
            .map(|r| r.name.clone())
            .collect(),
        no_store_buffer_bytes: cfg.limits.no_store_buffer_bytes,
        scan_max_bytes: cfg.effective_scan_max_bytes(),
        versions_per_page: cfg.limits.versions_per_page,
        packages_per_page: cfg.limits.packages_per_page,
        ..Default::default()
    };

    let upstream_map = UpstreamMap::from(upstream_map)
        .with_all(path_addressed_upstreams(&cfg.registries))
        .with_mise_java(mise_java_hosts(&cfg.registries));
    let mise_wire = batlehub_web::mise_wire::MiseWire::build(cfg, &upstream_map)?;
    Ok(batlehub_web::services::BuiltHotState {
        hot,
        access: build_access_config(cfg),
        search_readmes: cfg.search.readmes,
        routing: batlehub_web::RoutingMaps {
            registry_map: RegistryMap::from(reg_type_map),
            registry_mode_map: RegistryModeMap::from(reg_mode_map),
            cargo_index_map: crate::setup::build_initial_cargo_index_map(cfg)?,
            repo_signer_map: crate::builders::build_repo_signer_map(cfg)?,
            apk_signer_map: crate::builders::build_apk_signer_map(cfg)?,
            vuln_db_map: build_vuln_db_map(&cfg.registries),
            sumdb_map: build_sumdb_map(&cfg.registries),
            registry_host_map: RegistryHostMap::from_app_config(cfg).with_wire(mise_wire),
            upstream_map,
            // The reload service derives the candidate's own; startup uses the
            // live handle main.rs builds.
            proxy_trust: Default::default(),
        },
        // Only the builder knows the text configuration in force; it sets this.
        text_config_owed: false,
    })
}

/// The instance signer for RFC 0012 download URLs, when one is configured.
///
/// Built here rather than once at startup so a config reload rotates the secret
/// without a restart — which is the whole point of `previous_secrets`, and it
/// would be a strange rotation story if adding the new key needed a bounce.
///
/// `AppConfig::validate()` has already rejected a secret that is absent, empty,
/// short, or paired with a registry that signs; anything reaching here is
/// well-formed, so there is no error to return.
fn build_signed_url_service(cfg: &AppConfig) -> Option<Arc<SignedUrlService>> {
    let block = cfg.server.signed_urls.as_ref()?;
    Some(Arc::new(SignedUrlService::new(
        block.secret.trim().as_bytes().to_vec(),
        block
            .active_previous_secrets()
            .into_iter()
            .map(|s| s.into_bytes())
            .collect(),
        block.ttl_seconds,
    )))
}

/// Which role tiers one registry's `rbac` block reaches, cumulatively.
///
/// Admin implies user implies anonymous — an admin-only registry is still
/// "admin accessible" even with an empty `rbac.anonymous`/`rbac.user`.
struct RegistryTiers {
    anonymous: bool,
    user: bool,
    admin: bool,
    /// A registry reachable *only* through `[registries.rbac.groups]` — a
    /// team-only registry — has all three role tiers empty. Its proxy access
    /// is granted per-caller by `accessible_registries_for`, which unions the
    /// group grants in, so gating the explore sets on the role tiers alone
    /// left it out of every one of them: `explore_accessible_registries_for`
    /// intersects proxy access with the explore set, so a team member's
    /// explore set came back empty for the one registry they can pull from.
    ///
    /// Harmless while the set was only a listing filter (an empty vector
    /// reads as "no restriction" in `ExploreFilter`); a hard `404` on the
    /// detail, README and image endpoints once those refuse on the set
    /// itself. `rbac.explore.*` documents itself as defaulting to "any role
    /// that has proxy access", and a group member has proxy access.
    ///
    /// Safe to widen with because the intersection still applies: naming a
    /// group-only registry in `explore_user` grants nothing to a caller whose
    /// `accessible_registries_for` does not already contain it, and
    /// `r.rbac.explore.*` is still honoured.
    group: bool,
}

impl RegistryTiers {
    fn of(r: &batlehub_config::schema::RegistryConfig) -> Self {
        let anonymous = !r.rbac.anonymous.is_empty();
        let user = anonymous || !r.rbac.user.is_empty();
        let admin = user || !r.rbac.admin.is_empty();
        Self {
            anonymous,
            user,
            admin,
            group: !r.rbac.groups.is_empty(),
        }
    }
}

fn insert_if(condition: bool, set: &mut HashSet<String>, name: &str) {
    if condition {
        set.insert(name.to_owned());
    }
}

pub(super) fn build_access_config(config: &AppConfig) -> AccessConfig {
    let mut group_access: HashMap<String, HashSet<String>> = HashMap::new();
    let mut anonymous = HashSet::new();
    let mut user = HashSet::new();
    let mut admin = HashSet::new();
    let mut explore_anonymous = HashSet::new();
    let mut explore_user = HashSet::new();
    let mut explore_admin = HashSet::new();

    // Each registry's proxy-access tier is cumulative (admin implies user implies
    // anonymous — an admin-only registry is still "admin accessible" even with an
    // empty `rbac.anonymous`/`rbac.user`), and explore access is gated by both the
    // matching proxy tier and its own `rbac.explore.*` flag. Computed once per
    // registry in a single pass instead of six independent filter/map/collect
    // passes each restating the same cumulative conditions.
    for r in &config.registries {
        for group_name in r.rbac.groups.keys() {
            group_access
                .entry(group_name.clone())
                .or_default()
                .insert(r.name.clone());
        }

        let tiers = RegistryTiers::of(r);
        // `insert_if` rather than six `if` blocks: the conditions are the whole
        // content of this loop, and stated as expressions they sit next to each
        // other where they can be compared.
        insert_if(tiers.anonymous, &mut anonymous, &r.name);
        insert_if(tiers.user, &mut user, &r.name);
        insert_if(tiers.admin, &mut admin, &r.name);
        insert_if(
            (tiers.anonymous || tiers.group) && r.rbac.explore.anonymous,
            &mut explore_anonymous,
            &r.name,
        );
        insert_if(
            (tiers.user || tiers.group) && r.rbac.explore.user,
            &mut explore_user,
            &r.name,
        );
        insert_if(
            (tiers.admin || tiers.group) && r.rbac.explore.admin,
            &mut explore_admin,
            &r.name,
        );
    }

    AccessConfig {
        anonymous,
        user,
        admin,
        groups: group_access,
        explore_anonymous,
        explore_user,
        explore_admin,
    }
}

/// What startup settled about `[search] text_config`, so a *reload* can be told
/// no.
///
/// `[search] readmes` is hot-reloadable and `text_config` is not — the index is
/// a generated column, and changing the configuration means dropping and
/// re-adding it, which rewrites every stored README under a lock. Two things
/// followed from that being unchecked on the reload path:
///
/// - a **typo** reloaded green. `validate()` only checks the value is non-empty,
///   nothing else on that path talks to Postgres, and the name is only resolved
///   at boot — so the server kept running and refused to start the next time it
///   was restarted, hours or weeks later;
/// - a reload that turned prose search **on** ran queries with the configured
///   name against a column built with a different one, which matches almost
///   nothing and reports it as a `200` with an empty list.
///
/// [`settle_text_config`] closes the second at its root — what the repository
/// queries with is what the column actually has — and this closes the first.
#[derive(Clone)]
pub(super) struct SettledTextConfig {
    /// Every name `pg_ts_config` listed at boot.
    known: Arc<HashSet<String>>,
    /// The configuration the FTS column is built with, i.e. the one every query
    /// uses for as long as this process runs.
    in_force: String,
}

impl SettledTextConfig {
    /// The configuration to query with — the column's own, never merely the
    /// configured one.
    pub(super) fn in_force(&self) -> &str {
        &self.in_force
    }

    /// Refuse a candidate config whose `[search] text_config` this Postgres has
    /// never heard of.
    ///
    /// A real configuration that is not the one in force goes through: the
    /// change is legitimate and needs the rebuild a restart does, and the
    /// builder reports it as `text_config_owed`, which the reload diff lists
    /// under `restart_required` (RFC 0037 §6.5). Refusing it would leave an operator who set it before enabling
    /// search unable to reload *anything* until they restarted.
    fn check(&self, search: &batlehub_config::schema::SearchConfig) -> anyhow::Result<()> {
        if !self.known.contains(&search.text_config) {
            let mut known: Vec<&str> = self.known.iter().map(String::as_str).collect();
            known.sort_unstable();
            anyhow::bail!(
                "[search] text_config = '{}' is not a text search configuration on this Postgres \
                 server (known: {}); refusing the reload rather than accepting a value that would \
                 only fail on the next restart",
                search.text_config,
                known.join(", ")
            );
        }
        Ok(())
    }
}

/// Resolve `[search] text_config` against the database at startup.
///
/// Always validates the name, whether or not prose search is on: the whole point
/// is that a value which cannot work is refused when it is written rather than
/// at the next restart.
///
/// The column is only *rebuilt* when search is on — that rewrites every stored
/// README and holds a lock, which is not a thing to do for a feature that is
/// switched off. With search off, what comes back is what the column actually
/// has, so a reload that turns search on cannot end up searching `english`
/// against a `french` column.
pub(super) async fn settle_text_config(
    pool: &sqlx::PgPool,
    search: &batlehub_config::schema::SearchConfig,
) -> anyhow::Result<SettledTextConfig> {
    let known: HashSet<String> = batlehub_adapters::db::text_config_names(pool)
        .await?
        .into_iter()
        .collect();
    if !known.contains(&search.text_config) {
        let mut names: Vec<&str> = known.iter().map(String::as_str).collect();
        names.sort_unstable();
        anyhow::bail!(
            "[search] text_config = '{}' is not a text search configuration on this Postgres \
             server; known: {}",
            search.text_config,
            names.join(", ")
        );
    }

    let in_force = if search.readmes {
        batlehub_adapters::db::ensure_readme_text_config(pool, &search.text_config).await?
    } else {
        let current = batlehub_adapters::db::column_text_config(pool)
            .await?
            .unwrap_or_else(|| batlehub_adapters::db::DEFAULT_TEXT_CONFIG.to_owned());
        if current != search.text_config {
            tracing::warn!(
                configured = %search.text_config,
                in_force = %current,
                "search: [search] readmes is off, so the README full-text column was not rebuilt \
                 for the configured text_config — enabling prose search by reload will query with \
                 the configuration the column already has; restart with readmes = true to rebuild"
            );
        }
        current
    };

    Ok(SettledTextConfig {
        known: Arc::new(known),
        in_force,
    })
}

// Eight stores, one per thing `HotConfig` holds a handle to. A bundle struct
// whose only purpose is to satisfy an arity lint would move the same eight
// names one indirection away, and this function's whole job is to name them.
#[allow(clippy::too_many_arguments)]
pub(super) fn make_hot_builder(
    beta_channel_store: Arc<dyn BetaChannelPort>,
    repo: Arc<dyn PackageRepository>,
    vuln_repo: Arc<dyn VulnerabilityRepository>,
    sbom_repo: Arc<dyn SbomRepository>,
    grant_repo: Option<Arc<dyn batlehub_core::ports::GrantRepository>>,
    policy_repo: Option<Arc<dyn batlehub_core::ports::PolicyRepository>>,
    signing_keys: Option<Arc<dyn batlehub_core::ports::SigningKeyPort>>,
    forge_stores: ForgeStores,
    security_stores: SecurityStores,
    air_gap_stores: AirGapStores,
    text_config: SettledTextConfig,
    org_store: Arc<dyn batlehub_core::ports::OrganisationPort>,
    org_grants: Arc<batlehub_core::services::org_grants::OrgGrants>,
    // RFC 0056: `None` only where nothing serves git (unit tests); a
    // `[git] enabled` registry is then refused rather than served unmirrored.
    git: Option<crate::git::GitStores>,
) -> batlehub_web::services::HotConfigBuilder {
    let git_refreshes = Arc::new(batlehub_core::services::git::GitRefreshes::default());
    let git_warm_jobs: Arc<dyn batlehub_core::ports::GitWarmJobs> = match &git {
        Some(git) => git.warm_jobs(),
        None => Arc::new(batlehub_core::ports::InProcessGitWarmJobs::default()),
    };
    Arc::new(move |cfg: &AppConfig| {
        // Before anything is built: a reload carrying a text search
        // configuration this server does not have is refused here, on the same
        // path the config editor's "validate" button takes.
        text_config.check(&cfg.search)?;
        let mut built = build_hot_bundle(
            cfg,
            &beta_channel_store,
            &repo,
            &vuln_repo,
            &sbom_repo,
            &grant_repo,
            &policy_repo,
            &signing_keys,
            &forge_stores,
            &security_stores,
            &air_gap_stores,
        )?;
        built.text_config_owed = cfg.search.text_config != text_config.in_force();
        // RFC 0015-bis §6.1: the store and the snapshot handle are carried across
        // reloads, so a reload can never overwrite a newer membership.
        built.hot.org_store = Some(Arc::clone(&org_store));
        built.hot.org_grants = Arc::clone(&org_grants);
        built.hot.git = match &git {
            Some(git) => git.build(cfg)?,
            None if cfg
                .registries
                .iter()
                .any(|r| r.git.as_ref().is_some_and(|g| g.enabled)) =>
            {
                anyhow::bail!(
                    "[registries.git] needs the git mirror stores, which this build has not wired"
                )
            }
            None => HashMap::new(),
        };
        built.hot.git_refreshes = Arc::clone(&git_refreshes);
        built.hot.git_warm_jobs = Arc::clone(&git_warm_jobs);
        Ok(built)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use batlehub_adapters::in_memory::InMemoryBetaChannelStore;

    fn make_registry(reg_type: &str, name: &str, extra: &str) -> RegistryConfig {
        #[derive(serde::Deserialize)]
        struct Wrapper {
            registries: Vec<RegistryConfig>,
        }
        let toml_str = format!(
            r#"
            [[registries]]
            type = "{reg_type}"
            name = "{name}"
            {extra}
            "#
        );
        let w: Wrapper = toml::from_str(&toml_str).expect("valid registry toml");
        w.registries.into_iter().next().unwrap()
    }

    fn make_app_config(registries_toml: &str) -> AppConfig {
        let toml_str = format!(
            r#"
            [server]
            host = "127.0.0.1"
            port = 8080

            [database]
            type = "postgresql"
            url = "postgresql://user:pass@localhost/db"

            [storage]
            type = "filesystem"
            path = "./tmp"

            {registries_toml}
            "#
        );
        toml::from_str(&toml_str).expect("valid app config toml")
    }

    // ── [search] text_config on the reload path ──────────────────────────────

    fn settled(in_force: &str, known: &[&str]) -> SettledTextConfig {
        SettledTextConfig {
            known: Arc::new(known.iter().map(|s| (*s).to_owned()).collect()),
            in_force: in_force.to_owned(),
        }
    }

    fn search(text_config: &str) -> batlehub_config::schema::SearchConfig {
        batlehub_config::schema::SearchConfig {
            readmes: true,
            text_config: text_config.to_owned(),
        }
    }

    /// The typo case. `validate()` only checks the value is non-empty, so before
    /// this the reload was accepted, ran on with the old configuration, and the
    /// server refused to start the next time it was restarted — which is where
    /// an operator finds out, hours later, from a server that will not come back.
    #[test]
    fn a_reload_naming_an_unknown_text_configuration_is_refused() {
        let s = settled("english", &["english", "french", "simple"]);
        let err = s
            .check(&search("englsh"))
            .expect_err("an unknown configuration must be refused");
        let msg = err.to_string();
        assert!(msg.contains("englsh"), "{msg}");
        // And it says which ones exist, so the fix does not need a psql session.
        assert!(msg.contains("english, french, simple"), "{msg}");
    }

    /// A real configuration that is not the one the column was built with is a
    /// legitimate change that simply needs a restart. Refusing it would leave an
    /// operator who set it *before* enabling search unable to reload anything at
    /// all until they restarted.
    #[test]
    fn a_known_text_configuration_that_is_not_in_force_is_allowed_through() {
        let s = settled("english", &["english", "french"]);
        assert!(s.check(&search("french")).is_ok());
        assert!(s.check(&search("english")).is_ok());
    }

    #[test]
    fn build_versioning_map_valid_pattern() {
        let r = make_registry(
            "npm",
            "test-reg",
            r#"
            [registries.versioning]
            enforce_semver = true
            allow_prerelease = false
            version_pattern = "^[0-9]+\\.[0-9]+\\.[0-9]+$"
            "#,
        );
        let map = build_versioning_map(&[r]);
        let policy = map.get("test-reg").expect("entry present");
        assert!(policy.enforce_semver);
        assert!(!policy.allow_prerelease);
        assert!(policy.version_pattern.is_some());
    }

    #[test]
    fn build_versioning_map_invalid_pattern_becomes_none() {
        let r = make_registry(
            "npm",
            "test-reg",
            r#"
            [registries.versioning]
            version_pattern = "[invalid("
            "#,
        );
        let map = build_versioning_map(&[r]);
        let policy = map.get("test-reg").expect("entry present");
        assert!(policy.version_pattern.is_none());
    }

    #[test]
    fn build_versioning_map_absent_for_unconfigured_registry() {
        let r = make_registry("npm", "test-reg", "");
        assert!(build_versioning_map(&[r]).is_empty());
    }

    #[test]
    fn build_integrity_map_present_parses_bypass_roles() {
        let r = make_registry(
            "cargo",
            "test-reg",
            r#"
            [registries.integrity]
            enabled = true
            block_on_mismatch = false
            require_metadata = true
            bypass_roles = ["admin"]
            "#,
        );
        let map = build_integrity_map(&[r]);
        let cfg = map.get("test-reg").expect("entry present");
        assert!(cfg.enabled);
        assert!(!cfg.block_on_mismatch);
        assert!(cfg.require_metadata);
        assert_eq!(cfg.bypass_roles, vec![batlehub_core::entities::Role::Admin]);
    }

    #[test]
    fn build_integrity_map_absent_for_unconfigured_registry() {
        // No [registries.integrity] block → no entry; the proxy applies the
        // default policy (verify + block-on-mismatch) via unwrap_or_default().
        let r = make_registry("npm", "test-reg", "");
        assert!(build_integrity_map(&[r]).is_empty());
    }

    #[test]
    fn build_signing_map_present() {
        let r = make_registry(
            "npm",
            "test-reg",
            r#"
            [registries.signing]
            required = true
            allowed_types = ["pgp", "ed25519"]
            "#,
        );
        let map = build_signing_map(&[r]);
        let cfg = map.get("test-reg").expect("entry present");
        assert!(cfg.required);
        assert_eq!(
            cfg.allowed_types,
            vec!["pgp".to_owned(), "ed25519".to_owned()]
        );
    }

    #[test]
    fn build_signing_map_absent_for_unconfigured_registry() {
        let r = make_registry("npm", "test-reg", "");
        assert!(build_signing_map(&[r]).is_empty());
    }

    #[test]
    fn build_sbom_map_present_carries_registry_type() {
        let r = make_registry(
            "maven",
            "test-reg",
            r#"
            [registries.sbom]
            enabled = true
            formats = ["spdx"]
            required = true
            fetch_upstream = false
            "#,
        );
        let map = build_sbom_map(&[r]);
        let cfg = map.get("test-reg").expect("entry present");
        assert!(cfg.enabled);
        assert_eq!(cfg.formats, vec!["spdx".to_owned()]);
        assert!(cfg.required);
        assert!(!cfg.fetch_upstream);
        assert_eq!(cfg.registry_type, "maven");
    }

    #[test]
    fn build_sbom_map_absent_for_unconfigured_registry() {
        let r = make_registry("npm", "test-reg", "");
        assert!(build_sbom_map(&[r]).is_empty());
    }

    #[test]
    fn build_feature_flags_map_defaults_on_and_respects_override() {
        let default_reg = make_registry("npm", "default-reg", "");
        let disabled_reg = make_registry(
            "cargo",
            "disabled-reg",
            "[registries.feature_flags]\nsocket_badge = false",
        );
        let map = build_feature_flags_map(&[default_reg, disabled_reg]);
        // Every registry gets an entry (default-on when the block is absent).
        assert_eq!(map.len(), 2);
        assert!(map["default-reg"].socket_badge);
        assert!(!map["disabled-reg"].socket_badge);
    }

    #[test]
    fn build_beta_channel_map_only_includes_enabled_registries() {
        let store: Arc<dyn BetaChannelPort> = InMemoryBetaChannelStore::new();
        let enabled = make_registry(
            "npm",
            "enabled-reg",
            "[registries.beta_channel]\nenabled = true",
        );
        let disabled = make_registry(
            "npm",
            "disabled-reg",
            "[registries.beta_channel]\nenabled = false",
        );
        let absent = make_registry("npm", "absent-reg", "");

        let map = build_beta_channel_map(store, &[enabled, disabled, absent]);
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("enabled-reg"));
    }

    #[test]
    fn upstream_url_for_known_type_default() {
        let r = make_registry("npm", "npm-reg", "");
        assert_eq!(
            upstream_url_for(&r),
            Some("https://registry.npmjs.org".to_owned())
        );
    }

    #[test]
    fn upstream_url_for_names_the_hosts_setup_apply_rewrites() {
        for (ty, want) in [
            ("github", "https://api.github.com"),
            ("forgejo", "https://codeberg.org"),
            ("cargo", "https://crates.io"),
            ("openvsx", "https://open-vsx.org"),
        ] {
            let r = make_registry(ty, "r", "");
            assert_eq!(upstream_url_for(&r).as_deref(), Some(want), "{ty}");
        }
        let r = make_registry(
            "forgejo",
            "r",
            r#"upstreams = ["https://git.corp.example"]"#,
        );
        assert_eq!(
            upstream_url_for(&r).as_deref(),
            Some("https://git.corp.example")
        );
    }

    #[test]
    fn path_addressed_upstreams_are_every_configured_one() {
        let g = make_registry(
            "generic",
            "g",
            r#"upstreams = ["https://releases.hashicorp.com", "https://dl.k8s.io"]"#,
        );
        let n = make_registry("npm", "n", r#"upstreams = ["https://npm.example.com"]"#);
        let map = path_addressed_upstreams(&[g, n]);
        assert_eq!(
            map.get("g").map(Vec::as_slice),
            Some(
                [
                    "https://releases.hashicorp.com".to_owned(),
                    "https://dl.k8s.io".to_owned()
                ]
                .as_slice()
            )
        );
        assert!(!map.contains_key("n"), "npm is not path-addressed");
    }

    #[test]
    fn upstream_url_for_configured_override() {
        let r = make_registry(
            "npm",
            "npm-reg",
            r#"upstreams = ["https://npm.example.com"]"#,
        );
        assert_eq!(
            upstream_url_for(&r),
            Some("https://npm.example.com".to_owned())
        );
    }

    #[test]
    fn upstream_url_for_composer_default() {
        let r = make_registry("composer", "composer-reg", "");
        assert_eq!(
            upstream_url_for(&r),
            Some("https://packagist.org".to_owned())
        );
    }

    #[test]
    fn upstream_url_for_jetbrains_marketplace_default() {
        let r = make_registry("jetbrains-marketplace", "jbm-reg", "");
        assert_eq!(
            upstream_url_for(&r),
            Some("https://plugins.jetbrains.com".to_owned())
        );
    }

    #[test]
    fn upstream_url_for_a_kind_without_one_returns_none() {
        let r = make_registry("generic", "g-reg", "");
        assert_eq!(upstream_url_for(&r), None);
    }

    #[test]
    fn build_access_config_table_driven() {
        let cfg = make_app_config(
            r#"
            [[registries]]
            type = "npm"
            name = "anon-reg"
            [registries.rbac]
            anonymous = ["read"]

            [[registries]]
            type = "npm"
            name = "user-reg"
            [registries.rbac]
            user = ["read"]

            [[registries]]
            type = "npm"
            name = "admin-reg"
            [registries.rbac]
            admin = ["read"]

            [[registries]]
            type = "npm"
            name = "no-access-reg"

            [[registries]]
            type = "npm"
            name = "group-reg"
            [registries.rbac.groups]
            ci-bots = ["read"]

            [[registries]]
            type = "npm"
            name = "explore-reg"
            [registries.rbac]
            anonymous = ["read"]
            user = ["read"]
            admin = ["read"]
            [registries.rbac.explore]
            anonymous = false
            user = true
            admin = false
            "#,
        );

        let access = build_access_config(&cfg);

        assert!(access.anonymous.contains("anon-reg"));
        assert!(!access.anonymous.contains("user-reg"));

        assert!(access.user.contains("anon-reg"));
        assert!(access.user.contains("user-reg"));
        assert!(!access.user.contains("admin-reg"));

        assert!(access.admin.contains("anon-reg"));
        assert!(access.admin.contains("user-reg"));
        assert!(access.admin.contains("admin-reg"));
        assert!(!access.admin.contains("no-access-reg"));

        assert_eq!(
            access.groups.get("ci-bots"),
            Some(&HashSet::from(["group-reg".to_owned()]))
        );

        assert!(!access.explore_anonymous.contains("explore-reg"));
        assert!(access.explore_user.contains("explore-reg"));
        assert!(!access.explore_admin.contains("explore-reg"));

        // A team-only registry is browsable by its team. `group-reg` names no
        // role tier at all, so gating the explore sets on the tiers alone left
        // it out of every one of them — and once the detail, README and image
        // endpoints began refusing on `explore_accessible_registries_for`, that
        // was a `404` for the only people who can pull from it.
        assert!(access.explore_anonymous.contains("group-reg"));
        assert!(access.explore_user.contains("group-reg"));
        assert!(access.explore_admin.contains("group-reg"));
    }

    /// The end of that: a `ci-bots` member browses `group-reg`, and nobody else
    /// does. The set is still an *intersection* with proxy access, so naming a
    /// group-only registry in every explore tier grants nothing on its own.
    #[test]
    fn a_group_only_registry_is_browsable_by_its_group_and_nobody_else() {
        use batlehub_core::entities::{Identity, Role};

        let cfg = make_app_config(
            r#"
            [[registries]]
            type = "npm"
            name = "group-reg"
            [registries.rbac.groups]
            ci-bots = ["read"]
            "#,
        );
        let access = build_access_config(&cfg);

        let member = Identity {
            user_id: None,
            role: Role::User,
            auth_provider: None,
            groups: vec!["ci-bots".to_owned()],
        };
        let outsider = Identity {
            user_id: None,
            role: Role::Admin,
            auth_provider: None,
            groups: vec![],
        };

        assert!(access
            .explore_accessible_registries_for(&member)
            .contains("group-reg"));
        assert!(access
            .explore_accessible_registries_for(&outsider)
            .is_empty());
    }

    /// RFC 0037 §10: every *hot* and *partial* row of `RELOAD_KEYS` is a
    /// claim that the reload builder reads the key. Each case builds the
    /// bundle twice with the real builder and observes the difference, and a
    /// row with neither a case here nor a named reader elsewhere fails — a row
    /// nobody checked is how the table goes wrong.
    #[test]
    fn every_hot_and_partial_row_is_read_by_the_reload_builder() {
        use batlehub_adapters::in_memory::{
            InMemoryPackageRepository, InMemoryScanQueue, InMemoryVerdictRepository,
            InMemoryVulnerabilityRepository, InMemoryWorkerRegistry, NoopSbomRepository,
        };
        use batlehub_config::reload_keys::{classify, Tier, RELOAD_KEYS};
        use batlehub_web::services::BuiltHotState;

        type Observe = fn(&BuiltHotState) -> String;
        const BASE: &str = r#"
[server]
host = "127.0.0.1"
port = 8080
trusted_proxies = []
[database]
type = "postgresql"
url = "postgresql://u:p@localhost/db"
[storage]
type = "filesystem"
path = "./tmp"
[scanners.osv]
type = "osv"
[[registries]]
type = "npm"
name = "npm"
upstreams = ["https://one.example"]
[registries.security]
scanners = ["osv"]
"#;
        // (row, text appended before, text appended after, what differs)
        let cases: &[(&str, &str, &str, Observe)] = &[
            (
                "server.signed_urls",
                "",
                "[server.signed_urls]\nsecret = \"0123456789abcdef0123456789abcdef\"\n",
                |b| b.hot.signed_url.is_some().to_string(),
            ),
            (
                "grants",
                "",
                "[grants]\n\"role:user\" = [\"config:read\"]\n",
                |b| format!("{:?}", b.hot.instance),
            ),
            (
                "limits.versions_per_page",
                "",
                "[limits]\nversions_per_page = 7\n",
                |b| b.hot.versions_per_page.to_string(),
            ),
            (
                "limits.packages_per_page",
                "",
                "[limits]\npackages_per_page = 7\n",
                |b| b.hot.packages_per_page.to_string(),
            ),
            (
                "limits.max_artifact_size_bytes",
                "",
                "[limits]\nmax_artifact_size_bytes = 7\n",
                |b| format!("{:?}", b.hot.max_artifact_size_bytes),
            ),
            (
                "subdomain_routing",
                "",
                "[subdomain_routing]\nenabled = true\nbase_domain = \"pkg.example\"\n",
                |b| format!("{:?}", b.routing.registry_host_map.public_url_for("npm")),
            ),
            (
                "search.readmes",
                "",
                "[search]\nreadmes = true\n",
                |b| b.search_readmes.to_string(),
            ),
            (
                "scanners.*.escalation",
                "",
                "[scanners.osv.escalation]\nkinds = [\"vulnerability\"]\ncount = 2\nfrom = \"low\"\nto = \"high\"\n",
                |b| format!("{:?}", b.hot.security["npm"].escalation),
            ),
            (
                "air_gap",
                "",
                "[air_gap]\nenabled = true\nbundle_trusted_keys = [\"0000000000000000000000000000000000000000000000000000000000000000\"]\n",
                |b| format!("{:?}", b.hot.air_gap),
            ),
            (
                "registries[*]",
                "",
                "", // the upstream is swapped in BASE itself, below
                |b| format!("{:?}", b.routing.upstream_map.upstream_for("npm")),
            ),
            (
                "registries[*].rbac",
                "",
                "[registries.rbac]\nanonymous = []\nuser = []\nadmin = [\"*\"]\n",
                |b| format!("{:?}", b.hot.grants["npm"]),
            ),
            (
                "registries[*].grants",
                "",
                "[registries.grants]\n\"user:alice\" = [\"source:read\"]\n",
                |b| format!("{:?}", b.hot.grants["npm"]),
            ),
            (
                "registries[*].rules",
                "",
                "[[registries.rules]]\nkind = \"deny_latest\"\n",
                |b| b.hot.policies["npm"].rules.len().to_string(),
            ),
            (
                "registries[*].hosts",
                "",
                "+hosts = [\"npm.pkg.example\"]\n",
                |b| format!("{:?}", b.routing.registry_host_map.registry_for("npm.pkg.example")),
            ),
            (
                "compat.nexus",
                "",
                "[compat.nexus]\nenabled = true\n[registries.compat]\nnexus = [\"npm-group\"]\n",
                |b| format!("{:?}", b.routing.registry_host_map.nexus_route("npm-group")),
            ),
            (
                "registries[*].compat",
                "[compat.nexus]\nenabled = true\n",
                "[compat.nexus]\nenabled = true\n[registries.compat]\nnexus = [\"npm-group\"]\n",
                |b| format!("{:?}", b.routing.registry_host_map.nexus_route("npm-group")),
            ),
            (
                "registries[*].path_routing",
                "+hosts = [\"npm.pkg.example\"]\n",
                "+hosts = [\"npm.pkg.example\"]\npath_routing = false\n",
                |b| b.routing.registry_host_map.is_host_only("npm").to_string(),
            ),
            (
                "registries[*].auto_wire",
                "[[registries]]\ntype = \"mise-versions\"\nname = \"mv\"\n",
                "[[registries]]\ntype = \"mise-versions\"\nname = \"mv\"\n[registries.auto_wire]\nenabled = true\n",
                |b| b.routing.registry_host_map.wire().is_some().to_string(),
            ),
            (
                "registries[*].auto_wire.registry_upstream",
                "[[registries]]\ntype = \"mise-versions\"\nname = \"mv\"\n[registries.auto_wire]\nenabled = true\n",
                "[[registries]]\ntype = \"mise-versions\"\nname = \"mv\"\n[registries.auto_wire]\nenabled = true\nregistry_upstream = \"https://mirror.example\"\n",
                |b| {
                    b.routing.registry_host_map
                        .wire()
                        .map(|w| w.auto_wire.registry_upstream().to_owned())
                        .unwrap_or_default()
                },
            ),
            (
                "registries[*].cache.serve_stale",
                "",
                "[registries.cache]\nserve_stale = false\n",
                |b| b.hot.policies["npm"].serve_stale_metadata.to_string(),
            ),
            (
                "registries[*].cache.artifact_ttl_secs",
                "",
                "[registries.cache]\nartifact_ttl_secs = 7\n",
                |b| format!("{:?}", b.hot.policies["npm"].artifact_ttl),
            ),
            (
                "registries[*].cache.metadata_ttl_secs",
                "",
                "[registries.cache]\nmetadata_ttl_secs = 7\n",
                |b| format!("{:?}", b.hot.policies["npm"].metadata_ttl),
            ),
        ];
        // Read by `build_pending`, not the builder, and observed swapped by
        // `apply_success_swaps_hot_config` in `batlehub-web`.
        // The `[stats]` links likewise: `build_pending` projects them and
        // `apply_swaps_the_registry_views` observes the swap.
        let elsewhere = [
            "server.trusted_proxies",
            "ip_blocking.trusted_proxies",
            "stats.dashboard_url",
            "stats.registry_dashboard_url",
        ];
        // Read by the builder into opaque values — the clients' proxy settings
        // and the internal scanners — so no field shows them; the heavy suite
        // (RFC 0037 §6.6) is their observation (ADR-0001 §8).
        let opaque = ["proxy"];

        let builder = make_hot_builder(
            InMemoryBetaChannelStore::new(),
            InMemoryPackageRepository::new(),
            Arc::new(InMemoryVulnerabilityRepository::new()),
            Arc::new(NoopSbomRepository),
            None,
            None,
            None,
            ForgeStores::default(),
            SecurityStores {
                verdicts: Some(InMemoryVerdictRepository::new()),
                queue: Some(InMemoryScanQueue::new()),
                workers: Some(InMemoryWorkerRegistry::new()),
                ..Default::default()
            },
            AirGapStores::default(),
            settled("english", &["english"]),
            batlehub_adapters::in_memory::InMemoryOrganisationStore::new(),
            batlehub_core::services::org_grants::OrgGrants::new(),
            None,
        );
        let build = |toml: &str| {
            let cfg =
                batlehub_config::load_from_str(toml).unwrap_or_else(|e| panic!("{e:#}\n{toml}"));
            builder(&cfg).unwrap_or_else(|e| panic!("{e:#}\n{toml}"))
        };

        for (row, tier, _) in RELOAD_KEYS {
            if *tier == Tier::Restart || elsewhere.contains(row) || opaque.contains(row) {
                continue;
            }
            let (_, before, after, observe) = cases
                .iter()
                .find(|c| c.0 == *row)
                .unwrap_or_else(|| panic!("`{row}` is {tier:?} and nothing here observes it"));
            // A leading `+` is a key of the registry itself, spliced into
            // its table rather than appended after the sub-tables.
            let with = |extra: &str| match extra.strip_prefix('+') {
                Some(key) => BASE.replace("name = \"npm\"\n", &format!("name = \"npm\"\n{key}")),
                None => format!("{BASE}{extra}"),
            };
            let before = with(before);
            let mut after = with(after);
            if *row == "registries[*]" {
                after = after.replace("one.example", "two.example");
            }
            let verdict = classify(&before, &after).unwrap();
            let listed = match tier {
                Tier::Hot => &verdict.hot,
                _ => &verdict.partial,
            };
            assert!(
                !listed.is_empty() && verdict.restart.is_empty(),
                "{row}: {verdict:?}"
            );
            assert_ne!(
                observe(&build(&before)),
                observe(&build(&after)),
                "`{row}` changed and the reload builder did not see it"
            );
        }
    }

    /// `[auth]` is built once: a reload that drops a clear token from the
    /// file leaves it authenticating, so the console still names it.
    #[test]
    fn a_reload_keeps_the_startup_plain_tokens() {
        use batlehub_adapters::in_memory::{
            InMemoryPackageRepository, InMemoryVulnerabilityRepository, NoopSbomRepository,
        };
        let base = r#"
[server]
host = "127.0.0.1"
port = 8080
[database]
type = "postgresql"
url = "postgresql://u:p@localhost/db"
[storage]
type = "filesystem"
path = "./tmp"
"#;
        let startup = batlehub_config::load_from_str(&format!(
            "{base}[[auth]]\ntype = \"token\"\n[[auth.tokens]]\nvalue = \"clear\"\nrole = \"admin\"\n"
        ))
        .unwrap();
        let builder = make_hot_builder(
            InMemoryBetaChannelStore::new(),
            InMemoryPackageRepository::new(),
            Arc::new(InMemoryVulnerabilityRepository::new()),
            Arc::new(NoopSbomRepository),
            None,
            None,
            None,
            ForgeStores::default(),
            SecurityStores {
                plain_static_tokens: Arc::new(startup.plain_static_tokens()),
                ..Default::default()
            },
            AirGapStores::default(),
            settled("english", &["english"]),
            batlehub_adapters::in_memory::InMemoryOrganisationStore::new(),
            batlehub_core::services::org_grants::OrgGrants::new(),
            None,
        );
        let reloaded = builder(&batlehub_config::load_from_str(base).unwrap()).unwrap();
        assert_eq!(
            *reloaded.hot.plain_static_tokens,
            vec![("auth[0].tokens[0]".to_owned(), None)]
        );
    }
}
