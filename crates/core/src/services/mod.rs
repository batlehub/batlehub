pub mod admin;
pub mod audit_stream;
pub mod audit_trail;
pub mod authz;
pub mod blocking;
pub mod bounded_map;
pub mod bundle;
pub mod cache_control;
pub mod caffeine;
pub mod csv;
pub mod document_cache;
pub mod escaping;
pub mod eviction;
pub mod explore_cache;
pub mod flags;
pub mod forge;
pub mod git;
pub mod grants_admin;
pub mod hot_config;
pub mod integrity;
pub mod listing_synthesis;
pub mod local_registry;
pub mod metrics;
pub mod mise_wire;
pub mod nexus_components;
pub mod nexus_ids;
pub mod nexus_layout;
pub mod openpgp;
pub mod org_grants;
pub mod organisation;
pub mod ownership_grants;
pub mod package_group;
pub mod protocols;
pub mod proxy;
pub mod pulls;
pub mod quota;
pub mod readme;
pub mod release_import;
pub mod retention;
pub mod sbom;
pub mod search;
pub mod security;
pub mod shadow;
pub mod signature;
pub mod signed_url;
pub mod stats_rollup;
pub mod svg;
pub mod transfer_budget;
pub mod upgrade_counts;
pub mod upstream_audit;
pub mod upstream_detail;
pub mod verdict;
pub mod version_order;
pub mod vsx_signature;
pub mod vulnerability;
pub mod warming;

pub use admin::{AdminService, BulkActionResult, BulkBlockItem};
pub use blocking::{BlockedVersions, ListingContext};
pub use bundle::{
    verify_manifest_signature, BundleEntry, BundleManifest, BundleRef, BUNDLE_VERSION,
};
pub use cache_control::{parse_cache_control, CacheControlDirectives};
pub use escaping::{escape_html, percent_encode_path_segment};
pub use eviction::{CoherenceReport, EvictionConfig, EvictionReport, EvictionService};
pub use explore_cache::ExploreCache;
pub use flags::{FlagPushError, FlagService, FlagSourceLimits, MAX_BATCH as MAX_FLAG_BATCH};
pub use grants_admin::{
    BackendVersions, GrantAdminService, GrantTarget, GrantWarning, VersionLookup,
};
pub use hot_config::{
    new_hot_lock, FeatureFlags, HotConfig, HotConfigLock, IntegrityPolicy,
    ReadmeConfig as HotReadmeConfig, RegistryPolicy, RemoteImagePolicy, RetentionPolicy,
    SbomConfig as HotSbomConfig, SigningConfig, UpstreamDetailConfig as HotUpstreamDetailConfig,
    VersioningPolicy, DEFAULT_CONSOLE_FETCH, DEFAULT_README_IMAGE_MAX_BYTES,
    DEFAULT_README_MAX_BYTES, DEFAULT_UPSTREAM_MAX_VERSIONS, DEFAULT_UPSTREAM_NEGATIVE_TTL_SECS,
};
pub use integrity::{sha1_hex, verify as verify_checksum, ChecksumAlgo, IntegrityOutcome};
pub use local_registry::{
    artifact_storage_key, build_in_range, has_traversal_after_decoding, hf_content_key,
    maven_artifact_storage_key, nix_nar_storage_key, nix_narinfo_storage_key,
    reject_url_delimiters, stores_files_under_version, terraform_provider_binary_storage_key,
    terraform_provider_shasums_storage_key, validate_caffeine_coordinate, validate_coordinate,
    validate_package_name, validate_path_safe, validate_path_segment, validate_publish_coordinate,
    validate_ref_name, validate_terraform_platform, CaffeineGitPolicy, CaffeineHold, CaffeinePack,
    CaffeineSearchHit, CaffeineValidator, CaffeineVersion, HfBatchAnswer, HfCommitError,
    HfCommitHeader, HfCommitOp, HfCommitSession, HfHostedCommit, HfHostedEntry, HfPartPlan,
    HfPartWrite, HfUploadMode, JetbrainsPluginVersion, LocalRegistryService, NixPublishRequest,
    OpenVsxExtensionVersion, PublishPolicyRequest, PublishRequest, PypiFileUpload, PypiLocalFile,
    TerraformPlatform, TerraformShasumsFile, COMPOSER_DIST_SHA1, HF_COMMIT_LINE_MAX,
    HF_SWEEP_LEADER_KEY, HF_UNREFERENCED_AFTER, SIGNATURE_SUFFIX, VERSION_SIBLING_SUFFIXES,
};
pub use metrics::ProxyMetrics;

/// The advisory lock of the replica that runs one batch of the RPM epoch
/// migration (RFC 0054 §6.3), one key for every registry.
pub const RPM_EPOCH_MIGRATION_LEADER_KEY: i64 = 0x0054_e90c_0000;
pub use proxy::{
    ByteRange, HfCommit, HfPresence, HfWarning, ProxyRequest, ProxyResponse, ProxyService,
    StreamedIndex, XetError, XetToken,
};
pub use pulls::pullers::{pullers_for, refused_for, Puller};
pub use pulls::{pulls_for, Pull};
pub use quota::{
    QuotaCheck, QuotaEnforcement, QuotaService, QuotaState, RegistryQuotaConfig,
    RegistryQuotaStatus,
};
pub use readme::{truncate_to, ReadmeCapture, ReadmeService, RecordOutcome};
pub use release_import::{
    coordinate_from_filename, CoordinateReader, FilenameCoordinate, FilenameCoordinates,
    ImportFailure, ImportPrincipal, ImportReport, PostPublish, ReleaseImportService,
    ReleaseSelector, CONFIG_GROUP_PREFIX,
};
pub use retention::{
    KeepReason, RetentionDecision, RetentionPolicy as RetentionRunPolicy, RetentionReport,
    RetentionService, DEFAULT_DOWNLOAD_SIGNAL_FLOOR, MAX_REPORTED_DECISIONS,
};
pub use sbom::{SbomProxiedOptions, SbomPublishOptions, SbomService};
pub use search::{SearchHit, SearchMode, SearchResults};
pub use security::rescan::{RescanReport, RescanScheduler, RESCAN_LEADER_KEY, RESCAN_TICK};
pub use security::scan_worker::{PassReport, ScanWorker, WorkerConfig};
pub use security::scanners::{
    BlockListScanner, FlagsScanner, ForgeProvenanceScanner, NamedScanner,
    RecordedVulnerabilityScanner, RuleAsScanner, UpstreamPresenceScanner, FORGE_PROVENANCE_SCANNER,
    UPSTREAM_PRESENCE_SCANNER, WRAPPED_GATES,
};
pub use security::security_rollup::{
    RollupOutcome, SecurityRollupService, SECURITY_ROLLUP_LEADER_KEY,
};
pub use signed_url::{
    Coordinate as SignedUrlCoordinate, SignedUrlError, SignedUrlService,
    DEFAULT_TTL_SECONDS as SIGNED_URL_DEFAULT_TTL_SECONDS,
    MAX_TTL_SECONDS as SIGNED_URL_MAX_TTL_SECONDS, MIN_SECRET_BYTES as SIGNED_URL_MIN_SECRET_BYTES,
    QUERY_PARAM as SIGNED_URL_QUERY_PARAM,
};
pub use stats_rollup::{hour_start, StatsRollupService};
pub use upstream_audit::{
    OnConfirmed, ProbeOutcome, RegistryReport, SweepReport, Transition, UpstreamAuditPolicy,
    UpstreamAuditService, MAX_VERSION_PROBES_PER_PACKAGE, MIN_PROBED_FOR_RATIO, SYSTEM_ACTOR,
};
pub use upstream_detail::{UpstreamDetail, UpstreamDetailCoordinator, UpstreamVersion};
pub use verdict::{VerdictService, VERDICT_EXEMPTION_GATE};
pub use version_order::newest_first;
pub use vulnerability::{ScanReport, VulnerabilityScanService};
pub use warming::{WarmFailure, WarmingReport, WarmingService};

/// A named step of a request, for the profiler's wait report: the server's
/// `profiling` build adds each stage span's open-to-close time to
/// `stage.<name>_ns` in `/debug/wait`, which is how `perf:profile` splits a
/// path's awaited time into the steps that spent it. Without that build it is
/// an ordinary INFO span, visible in a trace like any other.
pub fn stage(name: &'static str) -> tracing::Span {
    tracing::info_span!(target: "batlehub::stage", "stage", stage = name)
}
