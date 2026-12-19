//! Non-fatal configuration problems.
//!
//! Some config states are wrong enough to be worth telling an operator about but
//! not wrong enough to refuse to start: a registry name that cannot become a DNS
//! label, a deprecated key that is being shadowed, a security setting left at its
//! permissive default. A `tracing::warn!` at startup is not good enough for any
//! of them — they are noticed months later, when a hostname mysteriously does not
//! resolve to a registry.
//!
//! [`ConfigWarning`] is the machine-readable form of one such problem, produced
//! by [`AppConfig::warnings`](super::AppConfig::warnings). Warnings are logged at
//! startup *and* on every reload, and served from
//! `GET /api/v1/admin/config/warnings` so the admin UI can render them.

use serde::Serialize;
use utoipa::ToSchema;

/// One non-fatal configuration problem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ConfigWarning {
    /// Stable slug identifying the *kind* of problem, e.g.
    /// `"subdomain.invalid-dns-label"`. Safe to match on; the `message` is not.
    pub code: String,
    /// Human-readable explanation, including what the server did instead.
    pub message: String,
    /// Where in the config the problem is, in a form that can be searched for in
    /// the TOML: `"server.trusted_proxies"`, `"registries[3].name"`.
    pub path: String,
    /// Whether the console offers to hide it for the session. `false` for a
    /// warning that must stay in view while it applies (RFC 0045
    /// `mise.overlay.forced-shadow`).
    pub dismissible: bool,
    /// Named in `[console].accepted` as `warning:<code>`: the operator has read
    /// it and keeps the state. Still listed; no longer counted as attention.
    pub accepted: bool,
}

impl ConfigWarning {
    pub fn new(
        code: impl Into<String>,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            path: path.into(),
            dismissible: true,
            accepted: false,
        }
    }

    /// The same warning, kept in view while it applies.
    #[must_use]
    pub fn not_dismissible(mut self) -> Self {
        self.dismissible = false;
        self
    }
}

// ── Warning codes ─────────────────────────────────────────────────────────────

/// RFC 0045: two registries claim the same wired `(host, prefix)`.
pub const MISE_WIRE_PREFIX_CLAIMED: &str = "mise.wire.prefix-claimed";
/// RFC 0045: an overlay `backends` entry names a host the wire does not route.
pub const MISE_OVERLAY_BACKEND_UNWIRED: &str = "mise.overlay.backend-unwired";
/// RFC 0045 §15 Q16: the overlay names reach readers who cannot read the source.
pub const MISE_OVERLAY_READERS_WIDER: &str = "mise.overlay.readers-wider";
/// RFC 0045: `overlay = true` while `enabled = false`.
pub const MISE_OVERLAY_INERT: &str = "mise.overlay.inert";
/// RFC 0045 †: an overlay name collides with the upstream archive.
pub const MISE_OVERLAY_COLLISION: &str = "mise.overlay.collision";
/// RFC 0045 †: `on_collision = "overlay"` shadows a public tool.
pub const MISE_OVERLAY_FORCED_SHADOW: &str = "mise.overlay.forced-shadow";
/// RFC 0045 †: the last upstream archive failed mise's checks.
pub const MISE_OVERLAY_UPSTREAM_INVALID: &str = "mise.overlay.upstream-invalid";

/// No `[audit]` block: nothing in the audit trail ever expires (RFC 0036 §4.3).
pub const AUDIT_NO_RETENTION: &str = "audit.no-retention";

/// Access rows keep full IPs for more than 90 days, or forever.
pub const AUDIT_FULL_IPS_KEPT: &str = "audit.full-ips-kept";

/// Sealing on, stream off: no copy of the chain's head leaves the host.
pub const AUDIT_SEALING_WITHOUT_STREAM: &str = "audit.sealing-without-stream";

/// Both `[server].trusted_proxies` and the deprecated
/// `[ip_blocking].trusted_proxies` carry a list; `[server]` wins.
pub const PROXY_TRUST_SHADOWED_DEPRECATED_KEY: &str = "proxy-trust.shadowed-deprecated-key";

/// No trusted-proxy list anywhere, and no host-based routing to force the issue.
/// Forwarded host and scheme are believed unconditionally — today's default, but
/// worth stating explicitly.
pub const PROXY_TRUST_UNCONFIGURED: &str = "proxy-trust.unconfigured";

/// Host-based routing is configured and the trust policy comes only from the
/// deprecated `[ip_blocking].trusted_proxies`.
pub const PROXY_TRUST_DEPRECATED_KEY_ONLY: &str = "proxy-trust.deprecated-key-only";

/// An entry of the deprecated `[ip_blocking].trusted_proxies` is not an IP or a
/// CIDR range. It was silently dropped before this key gained a validator, so it
/// is still dropped (with this warning) rather than refusing to start.
pub const PROXY_TRUST_INVALID_DEPRECATED_ENTRY: &str = "proxy-trust.invalid-deprecated-entry";

/// The trusted-proxy list in force holds `0.0.0.0/0` or `::/0`: every peer may
/// forge `X-Forwarded-For` and pick the client IP the rate limiter and the IP
/// blocks see, and the host and scheme the server advertises.
pub const PROXY_TRUST_ANY_PEER: &str = "proxy-trust.any-peer";

/// `[subdomain_routing]` is enabled but a registry name is not a valid DNS
/// label, so no wildcard host is derived for it.
pub const SUBDOMAIN_INVALID_DNS_LABEL: &str = "subdomain.invalid-dns-label";

/// `[registries.vsx_signing]` on a registry in `proxy` mode: nothing is ever
/// published there, so the key signs nothing; the upstream's signature is
/// relayed regardless (RFC 0020 §4.3).
pub const VSX_SIGNING_PROXY_MODE: &str = "vsx-signing.proxy-mode";

/// `oci_entries = "relay"` on a helm registry: some listed charts install past
/// this instance (RFC 0029 §4.5).
pub const HELM_OCI_RELAY: &str = "helm.oci-relay";

/// The replicas that reported recently do not all serve the same configuration
/// — a reload reached only the replica that handled it. Raised at request
/// time, not by `AppConfig::warnings`: it is a fact about the cluster, not
/// about a config file.
pub const CONFIG_REPLICA_DRIFT: &str = "config.replica-drift";

/// A `hybrid` helm registry with no `hybrid_merge`: the admin has not said
/// whether a local chart hides the upstream one of its name.
pub const HELM_HYBRID_MERGE_UNSET: &str = "helm.hybrid-merge-unset";

/// `[registries.nix_signing]` on a `nix` registry in `proxy` mode: a relayed
/// narinfo keeps the upstream's `Sig:` byte-exact and is never re-signed, so
/// the key signs nothing (RFC 0028 §4.1).
pub const NIX_SIGNING_PROXY_MODE: &str = "nix-signing.proxy-mode";

/// A `nix` registry in `local`/`hybrid` mode with **no** `[registries.nix_signing]`
/// key. Uploads are accepted and served unsigned, and every stock client runs
/// with `require-sigs = true` and refuses them — *"cannot add path '…' because
/// it lacks a signature by a trusted key"*. Not refused, because a fleet with
/// `require-sigs = false` is a legitimate lab (RFC 0028 §4.5).
pub const NIX_LOCAL_UNSIGNED: &str = "nix-signing.local-unsigned";

/// A `nix` staging limit set low enough to refuse a legitimate publish: a TTL
/// under a minute, or a cap under the 25 connections `nix copy` opens by
/// default. Not refused — an operator may know their fleet — but it is the
/// shape of a limit that will read as a broken server (RFC 0028 §4.4).
pub const NIX_STAGING_TIGHT: &str = "nix-staging.tight";

/// A `[[release_imports]]` target is a gallery registry with no
/// `[registries.vsx_signing]` key: the extensions it imports install nowhere
/// with a current editor (RFC 0021 §4.4).
pub const RELEASE_IMPORT_UNSIGNED_GALLERY: &str = "release-import.unsigned-gallery";

/// A `[[release_imports]]` asset glob matches nothing a release carries. Not an
/// error — the release this runs against may not exist yet — but a renamed
/// artifact is otherwise an import that silently does nothing.
pub const RELEASE_IMPORT_NO_INTERVAL: &str = "release-import.no-interval";

/// `[server].cors_allowed_origins` contains `"*"`, so any website may issue
/// cross-origin requests to this server and read the responses. Legitimate for a
/// public mirror, rarely what an internal deployment wants — and since 1.1.0 it
/// only happens when someone wrote it down, which is the point of the warning.
pub const CORS_ANY_ORIGIN: &str = "cors.any-origin";

/// A `[[auth.tokens]]` value without an `$argon2` prefix: accepted, and said
/// by config path only — never the value, never the user id (RFC 0050 §4.3).
pub const AUTH_PLAIN_STATIC_TOKEN: &str = "auth.plain-static-token";

/// `[stats] security_history_retention_days` over 365, or `0` (RFC 0050 §4.3).
pub const STATS_SECURITY_HISTORY_LONG: &str = "stats.security-history-long";

/// A registry has `signed_downloads = true` *and* still grants the anonymous
/// read that signing exists to remove. Legal — belt and braces — but almost
/// certainly a migration someone stopped halfway: the signed URLs are minted
/// and verified, and the registry is open to everyone anyway, so nothing is
/// actually closed (RFC 0012 §7).
pub const SIGNED_URLS_ANONYMOUS_STILL_GRANTED: &str = "signed-urls.anonymous-still-granted";

/// An `sdkman` registry's `upstreams` entry does not end in `/2`. SDKMAN
/// versions its candidates API in the path; the URL is served as given, but a
/// missing version segment is more likely a typo than a choice (RFC 0010 §4.5).
pub const SDKMAN_UPSTREAM_WITHOUT_API_VERSION: &str = "sdkman.upstream-without-api-version";

/// A `devfile` registry has no host binding. `registry-library` (and `odo`)
/// build the OCI reference from the host alone, so a registry served under a
/// path prefix answers the index and 404s every pull (RFC 0035 §5.3).
pub const DEVFILE_WITHOUT_HOST: &str = "devfile.without-host";

/// A `devfile` registry does not grant anonymous reads. Neither client sends a
/// credential, so every read would be refused (RFC 0035 §4.5).
pub const DEVFILE_NOT_ANONYMOUS: &str = "devfile.not-anonymous";

/// A `local`/`hybrid` `devfile` registry reads anonymously but publishes
/// non-public by default. Che sends no credential, so every published version
/// would be missing from *Get Started* (RFC 0039 §4.6).
pub const DEVFILE_PUBLISHED_NOT_PUBLIC: &str = "devfile.published-not-public";

/// `[server.signed_urls]` is configured and no registry sets
/// `signed_downloads = true`, so the secret signs nothing. Harmless, and worth
/// saying: it is the shape of a feature enabled on the wrong side.
pub const SIGNED_URLS_UNUSED: &str = "signed-urls.unused";

/// A `license_gate` rule is configured on a registry whose type has no manifest
/// parser, so the licence of every version is permanently unknown and the gate
/// can never observe what it claims to govern.
///
/// This is the warning RFC 0004-bis §13.1 owes: licence extraction covers five
/// of the twenty-one registry types, and on the other sixteen a `license_gate`
/// with the default `allow_unknown = true` never fires. An operator who wrote
/// an allow list and saw no errors would reasonably believe they had a licence
/// policy. They have an inert rule.
pub const LICENSE_GATE_NO_EXTRACTOR: &str = "license-gate.no-extractor";

/// A `license_gate` on a registry whose `[registries.sbom]` block is absent or
/// `enabled = false`.
///
/// The licence is recorded as a side effect of SBOM generation
/// (`ProxyService::maybe_trigger_sbom` returns early when SBOM is off for the
/// registry), so with SBOM disabled *nothing is ever extracted* and the gate
/// sees an unknown licence for every version — no matter how good the parser
/// for that registry type is. Found by running the thing rather than reading
/// it: the parser worked, the rule was loaded, and no licence was ever stored.
pub const LICENSE_GATE_SBOM_DISABLED: &str = "license-gate.sbom-disabled";

/// A `package_allowlist` gives version ranges on a kind whose versions are
/// mostly not semver, so most of them are refused (RFC 0051 §4.3).
pub const ALLOWLIST_RANGE_ON_NON_SEMVER_KIND: &str = "allowlist.range-on-non-semver-kind";

/// A `package_allowlist` version reads like a wildcard (`4.x`) but is matched
/// as that exact text, which no version equals (RFC 0051 §4.3).
pub const ALLOWLIST_LITERAL_WILDCARD: &str = "allowlist.literal-wildcard";

/// A registry has both a `package_allowlist` and a `version_gate` with
/// `allow`; a version must pass both (RFC 0051 §4.3).
pub const ALLOWLIST_OVERLAPS_VERSION_GATE: &str = "allowlist.overlaps-version-gate";

/// A `cache.warm_packages` entry the registry's `package_allowlist` does not
/// serve: warming fetches it, every read refuses it (RFC 0051 §4.3).
pub const ALLOWLIST_WARMS_UNLISTED: &str = "allowlist.warms-unlisted";

/// `require_signed_release` is configured on a registry that also *publishes*,
/// while `[registries.signing] required` is not set.
///
/// The rule reads `PackageMetadata::is_signed`. For a proxied artifact the
/// adapter fills that in (a `.asc` asset on GitHub, a signature blob in an
/// OpenVSX extension), and a type with no such signal leaves it `None`, which
/// the rule skips by default. A **locally published** row is different: it
/// reports `Some(false)` whenever it carries no signature bytes, and
/// `RequireSignedReleaseRule` denies `Some(false)` outright —
/// `deny_missing_signature` governs only the `None` case.
///
/// So on a hybrid registry, enabling this rule to gate the *proxied* half also
/// makes every locally published artifact `403 this release is not signed`, at
/// **download** time, for the consumer rather than the publisher. Pairing it
/// with `signing.required = true` moves that refusal to the publish request,
/// where the person who can act on it is the one who sees it.
pub const REQUIRE_SIGNED_RELEASE_UNSIGNED_PUBLISHES: &str =
    "require-signed-release.unsigned-publishes";

/// A `[registries.readme]` block written down on a registry type that has no
/// README to give — `maven`, the source-hosting kinds, the path-addressed kinds.
///
/// Accepted and inert. Only raised when the operator wrote the block: the
/// feature is on by default, so warning about every absent block would put a
/// notice on the admin panel for every `maven` registry in every deployment,
/// which is noise rather than information. Written down, it is a belief about
/// what the server will do, and it is wrong.
pub const README_UNSUPPORTED_TYPE: &str = "readme.unsupported-type";

/// `from_archive = true` on a registry kind whose README is metadata-borne only.
///
/// The artifact is never opened for it, so the setting does nothing. Distinct
/// from [`README_UNSUPPORTED_TYPE`]: READMEs *are* stored for this registry, and
/// an operator who set this to control cost should know it was already free.
pub const README_FROM_ARCHIVE_INERT: &str = "readme.from-archive-inert";

/// `from_archive = true` on a `firewall_only` registry.
///
/// `firewall_only` streams without buffering, so no artifact is ever cached to
/// extract from. Metadata-borne sources still work; archive-borne ones never
/// will — which on an archive-only kind (cargo, NuGet, Go, …) means this
/// registry stores no README at all, however the block is written.
pub const README_FROM_ARCHIVE_FIREWALL_ONLY: &str = "readme.from-archive-firewall-only";

/// `[registries.upstream_detail]` enabled on a `local`-mode registry.
///
/// Accepted and inert: there is no upstream to ask, and the package page is
/// already complete from local rows.
pub const UPSTREAM_DETAIL_LOCAL_MODE: &str = "upstream-detail.local-mode";

/// `[registries.upstream_detail]` enabled on a kind that cannot be asked.
///
/// The path-addressed kinds have no package identity to ask about, and the
/// source-hosting kinds' release listings are not what a package page shows.
/// Accepted and inert; the detail page answers from local rows only.
pub const UPSTREAM_DETAIL_UNSUPPORTED_KIND: &str = "upstream-detail.unsupported-kind";

/// `[registries.upstream_detail]` enabled on a registry with no reachable
/// upstream configured.
///
/// Warned rather than rejected because an air-gapped estate is a supported
/// deployment (RFC 0008), and its operator should be told the setting will
/// produce one failed attempt per TTL rather than have the server refuse to
/// start.
pub const UPSTREAM_DETAIL_NO_UPSTREAM: &str = "upstream-detail.no-upstream";

/// The same missing parser, but with `allow_unknown = false` and `block = true`
/// — so instead of never firing, the gate refuses **every** download from that
/// registry. Separate code from [`LICENSE_GATE_NO_EXTRACTOR`] because the
/// consequence is the opposite one and an operator triaging an outage needs to
/// find this by name.
pub const LICENSE_GATE_DENIES_EVERYTHING: &str = "license-gate.denies-everything";

/// `[registries.retention]` has `tombstone_detail_for_days` set with
/// `dry_run = false`, so compaction will actually strip detail on the next run.
///
/// Legal, and the only way the feature ever does anything — but it is the one
/// configuration in this block that destroys something, and RFC 0016 §4.6 asks
/// for it to be said loudly on **every** reload rather than once at the edit
/// that introduced it. What is lost is a deleted version's checksum, publisher
/// and metadata; what is kept, always and with no setting that changes it, is
/// the coordinate claim.
pub const RETENTION_COMPACTION_LIVE: &str = "retention.compaction-live";

/// `[registries.retention]` will reclaim versions on its next run — `dry_run` is
/// off and at least one keep condition is set.
///
/// Legal, and the only way reclamation ever happens. Said loudly on every reload
/// because unlike cache eviction it destroys the only copy: an evicted cache
/// entry is re-fetchable from upstream, a reclaimed local version is frequently
/// the only copy in existence.
pub const RETENTION_RECLAMATION_LIVE: &str = "retention.reclamation-live";

/// `[registries.retention]` reclaims on a policy that does not consult the
/// download signal — `dry_run = false` with no `keep_if_pulled_days`.
///
/// **The mistake this feature exists to make hard** (RFC 0016 §4.6). Without it,
/// `keep_versions = 10` throws away the version half the estate is pinned to
/// because it happens to be eleventh by date, and the first anyone hears of it
/// is a build failing against a lockfile that resolved yesterday. With it,
/// whatever anyone is actually using stays, regardless of age or count.
pub const RETENTION_NO_PULL_VETO: &str = "retention.no-pull-veto";

/// `[search] readmes = true` while every registry has README capture off.
///
/// Accepted. The index will exist and stay empty, because nothing is ever stored
/// to put in it — so the search box grows an option that can only ever answer
/// "no package here says that" (RFC 0007-bis §4.5).
pub const SEARCH_READMES_NOTHING_STORED: &str = "search.readmes-nothing-stored";

// ── RFC 0015 §4.9 — tiered policy ─────────────────────────────────────────────

/// `immutable = "always"` on a node that also grants `releases:overwrite`.
///
/// Not a contradiction and not an error: §4.5 is explicit that immutability is a
/// property of the *resource* while the verb is a property of the *subject*, and
/// a replace needs both. So the grant is simply inert here — which is exactly
/// what makes it worth saying. An operator who wrote both believes one of them
/// is doing something, and the one that is not doing anything is the permission.
pub const IMMUTABLE_ALWAYS_WITH_OVERWRITE_GRANT: &str =
    "versioning.immutable-always-with-overwrite";

/// A namespace with `grants` but no `visibility`, on a registry whose default is
/// `public`.
///
/// The shape of an operator who has carefully decided *who* may reach a
/// namespace and has not noticed that its packages are readable by everyone
/// regardless — grants widen, and the audience is still the registry's. §4.5's
/// two directions, met one at a time.
pub const NAMESPACE_GRANTS_WITHOUT_VISIBILITY: &str = "namespace.grants-without-visibility";

/// `allow_prerelease = false` beside `immutable = "released"`.
///
/// Legal and inert: `released` means "a release is immutable, a pre-release may
/// be replaced", and a namespace that refuses to publish pre-releases at all can
/// never take the second branch. The operator has written `always` in two words.
pub const IMMUTABLE_RELEASED_WITHOUT_PRERELEASES: &str =
    "versioning.immutable-released-no-prereleases";

/// `prerelease_visibility` on a proxy-mode registry, which publishes nothing.
///
/// A **warning rather than a rejection**, and §4.9 spends a paragraph on why.
/// `[registries.beta_channel]` carries no mode restriction today, so a
/// proxy-mode registry with a beta-channel block starts now, and §10 rule 6
/// translates that block into exactly this setting. Rejecting would stop such an
/// instance from booting on upgrade, which is the one thing §10 forbids.
pub const PRERELEASE_VISIBILITY_PROXY_MODE: &str = "visibility.prerelease-proxy-mode";

/// `prerelease_visibility` **wider** than the `visibility` beside it.
///
/// Legal — nothing in the model forbids showing pre-releases to a wider audience
/// than releases — and almost always a typo, since the setting exists to do the
/// opposite.
pub const PRERELEASE_VISIBILITY_WIDER: &str = "visibility.prerelease-wider-than-release";

/// A node's grants are in **shadow**: they resolve, the would-have-been is
/// recorded, and nothing is refused because of them (RFC 0015 §4.7).
///
/// **The most dangerous setting in RFC 0015**, and the reason §4.7 asks for this
/// warning on *every* reload rather than once at the edit that introduced it:
/// dry run on grants means a request that would be refused is **served**. It is
/// what makes §10's migration survivable — enable the new model in shadow, watch
/// a week of real traffic, then enforce — and it is also, if forgotten, an
/// authorization bypass configured on purpose.
///
/// The expiry is named in the message because the countdown is the point. A
/// shadow that cannot be forgotten is what the required `until` buys, and a
/// warning that did not say when it lapses would be one more thing to go and
/// look up.
pub const GRANTS_IN_SHADOW: &str = "grants.shadow-active";

/// `[…versioning] dry_run = true` — a badly-named or duplicate version is
/// accepted (RFC 0015 §4.7).
///
/// Quieter than [`GRANTS_IN_SHADOW`] because the direction is different: §4.7's
/// table calls this one **mixed** rather than fail-open. Bad data lands, nothing
/// leaks. It still warns, because the operator who set it during an import is
/// the operator who forgets to unset it afterwards.
pub const VERSIONING_IN_DRY_RUN: &str = "versioning.dry-run-active";

/// `[cache_coherence] interval_secs` short enough to narrow the grace window
/// the sweep's safety rests on.
///
/// The sweep deletes a blob only if the *previous* run also saw it orphaned, and
/// the gap between the two runs is the interval. That gap is the margin a cache
/// write in flight gets: the bytes are stored, then the row is recorded, and a
/// blob caught between them looks exactly like an orphan. Milliseconds against a
/// daily sweep is not a race; milliseconds against a sweep every few seconds,
/// on a slow storage backend under load, is one.
///
/// Not an error, because a small estate with fast storage can reasonably want a
/// tighter loop — and because the fresh point-lookup before each delete is a
/// second guard. But it is the one setting here that trades away the margin on
/// data this must never delete, so it says so.
pub const COHERENCE_INTERVAL_TOO_SHORT: &str = "cache-coherence.interval-too-short";

/// A `github`, `gitlab` or `forgejo` registry with no `[registries.upstream_auth]`
/// (RFC 0019 §4.3). Anonymous GitHub is 60 requests an hour, and ref resolution
/// spends one or two per new ref.
/// `[air_gap]` is on and a registry is hybrid: its fall-through can never
/// reach upstream, so it behaves as local (RFC 0008 §4.5).
pub const AIR_GAP_HYBRID_REGISTRY: &str = "air-gap.hybrid-registry";

/// Bundle keys configured on a connected instance: legitimate — that is how
/// a bundle is staged — and worth saying they authorise imports only.
pub const AIR_GAP_KEYS_UNUSED: &str = "air-gap.keys-unused";

/// `[air_gap]` is on with listings synthesised, and a registry is of a kind
/// whose index this instance cannot compose (RFC 0008-bis §4.3).
pub const AIR_GAP_LISTING_NOT_SYNTHESISED: &str = "air-gap.listing-not-synthesised";

pub const FORGE_ANONYMOUS_UPSTREAM: &str = "forge.anonymous-upstream";

/// RFC 0056 §4.3: `[git] repos` holds `"*/*"`.
pub const GIT_ANY_REPOSITORY: &str = "git.any-repository";
/// RFC 0056 §4.3: `[git] enabled` with `[cache] serve_stale = false`.
pub const GIT_NO_STALE: &str = "git.no-stale";
/// RFC 0056 §14 q24: a glob, an upstream credential and anonymous reads.
pub const GIT_GLOB_PRIVATE_EXPOSURE: &str = "git.glob-private-exposure";

/// A forge registry serves no raw content while the setup snippet it hands
/// out rewrites the forge's raw host at it (RFC 0019 §4.1, phase 3).
pub const FORGE_RAW_DISABLED_BUT_LINKED: &str = "forge.raw-disabled-but-linked";

/// `[registries.security]` with `mode = "warn"` and no `required_scanners`:
/// nothing can ever hold a version (RFC 0018 §4.3).
pub const SECURITY_UNPROTECTED: &str = "security.unprotected";

/// A `[[flag_sources]]` entry may push `hard_block` (RFC 0002 §4.3).
pub const FLAG_SOURCE_CAN_HARD_BLOCK: &str = "flag-source.can-hard-block";

/// A `required_scanners` entry that only enriches other findings and never
/// creates one (RFC 0018 §6.3, `mlab`).
pub const SECURITY_ENRICHMENT_REQUIRED: &str = "security.enrichment-required";

/// A `[registries.security]` registry declares a `cve_gate`, `license_gate`,
/// `require_signed_release` or `trusted_publisher` setting the verdict does not
/// read: those four run as internal scanners there, judged by the profile's
/// `max_severity` and `mode`, with no bypass role — and a namespace override of
/// one of them is not built at all (RFC 0018 §4.1).
pub const SECURITY_RULE_SETTINGS_IGNORED: &str = "security.rule-settings-ignored";

/// `[registries.security]` with `hold_missing_timestamp = true` on a kind that
/// structurally has no publish date — the path-proxy family — so every version
/// is held open-ended (RFC 0018 §4.3, decision 27).
pub const SECURITY_TIMESTAMP_HOLD_UNAVAILABLE: &str = "security.timestamp-hold-unavailable";

/// `[registries.security]` in `mode = "block"` with `scanner_error = "warn"`
/// or `"ignore"`: a scanner that cannot answer — OSV down, OSV throttling —
/// serves the version. Until RFC 0041 the OSV client did that silently; now
/// it is an explicit choice, so it is named (RFC 0041 §6.8, T14).
pub const SECURITY_SCANNER_ERROR_OPEN: &str = "security.scanner-error-open";

/// `[registries.security]` in `mode = "block"` with an `unknown_severity`
/// *set* below `max_severity`: unrated advisories, `MAL-` aside, are served
/// (RFC 0041 §4.5). The default `high` under `max_severity = "critical"`
/// warns about nothing, since nobody chose it.
pub const SECURITY_UNKNOWN_SERVED: &str = "security.unknown-served";

/// `[upstream_audit]` enabled with no registry in `proxy`/`hybrid` mode
/// (RFC 0014 §4.4): a config in transition is legitimate, so a warning.
pub const UPSTREAM_AUDIT_NOTHING_TO_AUDIT: &str = "upstream-audit.nothing-to-audit";

/// `[upstream_audit]` enabled on a process without the `worker` role (RFC
/// 0014 §13): the sweep runs on a worker, and this one is not it.
pub const UPSTREAM_AUDIT_NO_WORKER: &str = "upstream-audit.no-worker-role";

/// `on_confirmed = "block"` with `retain_disappeared = false` (RFC 0014
/// §4.4): a blocked package is never read, so idle eviction deletes the
/// bytes the block was keeping.
pub const UPSTREAM_AUDIT_BLOCK_WITHOUT_HOLD: &str = "upstream-audit.block-without-hold";

/// `[stats]` monitoring link over `http` (RFC 0044 §4.3).
pub const STATS_MONITORING_URL_HTTP: &str = "stats.monitoring-url-http";

/// A caffeine registry that imports leaves `direct_git = "allow"` with no host
/// list: clients may bypass the imports by installing from git (RFC 0055 §4.4).
pub const CAFFEINE_GIT_OPEN_WITH_IMPORTS: &str = "caffeine.git-open-with-imports";

/// A caffeine registry without `[registries.security]`: published packs are
/// served with no first-sight hold (RFC 0055 §4.4).
pub const CAFFEINE_NO_SECURITY: &str = "caffeine.no-security";

/// A `huggingface` registry with no `upstream_auth`: gated and private
/// repositories answer `401`, and the anonymous budget is the site's
/// (RFC 0058 §4.3).
pub const HUGGINGFACE_ANONYMOUS_UPSTREAM: &str = "huggingface.anonymous-upstream";

/// `max_artifact_size_bytes` above `xet_above_bytes` on a `huggingface`
/// registry: the files between them reach only clients with `hf_xet`
/// (RFC 0058 §4.3).
pub const HUGGINGFACE_XET_ONLY_ABOVE_CEILING: &str = "huggingface.xet-only-above-ceiling";

/// A `huggingface` registry with neither `cache.max_size_bytes` nor
/// `cache.idle_days`: the cache grows until the disk is full (RFC 0058 §4.3).
pub const HUGGINGFACE_UNBOUNDED_CACHE: &str = "huggingface.unbounded-cache";

/// `warm_packages` on a `huggingface` registry with no `path_allow`: every
/// file of each repository is warmed (RFC 0058 §4.3).
pub const HUGGINGFACE_UNBOUNDED_WARM: &str = "huggingface.unbounded-warm";

/// `private = "allow"`: every read grant reads what the upstream token can
/// (RFC 0058 §4.3).
pub const HUGGINGFACE_PRIVATE_REDISTRIBUTION: &str = "huggingface.private-redistribution";

/// `gated = "allow"`: gated models redistributed under the token's terms
/// (RFC 0058 §4.3, §7.2).
pub const HUGGINGFACE_GATED_REDISTRIBUTION: &str = "huggingface.gated-redistribution";

/// A `local` or `hybrid` `huggingface` registry with no quota on the registry
/// or any of its namespaces: one `upload_folder` of a large checkpoint is
/// hundreds of GB (RFC 0058 §4.3).
pub const HUGGINGFACE_PUBLISH_WITHOUT_QUOTA: &str = "huggingface.publish-without-quota";

/// A byte-reading scanner in a worker process whose `scan_max_bytes` ×
/// `max_concurrent` is above a quarter of the memory limit (RFC 0058 §4.3).
pub const SECURITY_SCAN_BUFFER: &str = "security.scan-buffer";

/// A `huggingface` registry with no cgroup limit and no `[server]
/// memory_limit_bytes`: the transfer budget assumes 1 GiB (RFC 0058 §4.3).
pub const SERVER_MEMORY_LIMIT_UNKNOWN: &str = "server.memory-limit-unknown";

/// An effective `max_artifact_size_bytes` above S3's 10 000-part ceiling on
/// a registry stored on S3 (RFC 0058 §4.3). An error from the next release.
pub const STORAGE_S3_PART_CEILING: &str = "storage.s3-part-ceiling";

/// A `warning:<code>` in `[console].accepted` names no code of this release.
/// Not refused: during a rolling upgrade or a rollback the shared config may
/// name a code only the other release raises.
pub const CONSOLE_UNKNOWN_WARNING: &str = "console.unknown-warning";

/// Every code: what `[console].accepted`'s `warning:<code>` is checked
/// against, so a typo is said rather than accepting nothing in silence.
pub const ALL: &[&str] = &[
    MISE_WIRE_PREFIX_CLAIMED,
    MISE_OVERLAY_BACKEND_UNWIRED,
    MISE_OVERLAY_READERS_WIDER,
    MISE_OVERLAY_INERT,
    MISE_OVERLAY_COLLISION,
    MISE_OVERLAY_FORCED_SHADOW,
    MISE_OVERLAY_UPSTREAM_INVALID,
    AUDIT_NO_RETENTION,
    AUDIT_FULL_IPS_KEPT,
    AUDIT_SEALING_WITHOUT_STREAM,
    PROXY_TRUST_SHADOWED_DEPRECATED_KEY,
    PROXY_TRUST_UNCONFIGURED,
    PROXY_TRUST_DEPRECATED_KEY_ONLY,
    PROXY_TRUST_INVALID_DEPRECATED_ENTRY,
    PROXY_TRUST_ANY_PEER,
    SUBDOMAIN_INVALID_DNS_LABEL,
    VSX_SIGNING_PROXY_MODE,
    HELM_OCI_RELAY,
    CONFIG_REPLICA_DRIFT,
    HELM_HYBRID_MERGE_UNSET,
    NIX_SIGNING_PROXY_MODE,
    NIX_LOCAL_UNSIGNED,
    NIX_STAGING_TIGHT,
    RELEASE_IMPORT_UNSIGNED_GALLERY,
    RELEASE_IMPORT_NO_INTERVAL,
    CORS_ANY_ORIGIN,
    AUTH_PLAIN_STATIC_TOKEN,
    STATS_SECURITY_HISTORY_LONG,
    SIGNED_URLS_ANONYMOUS_STILL_GRANTED,
    SDKMAN_UPSTREAM_WITHOUT_API_VERSION,
    DEVFILE_WITHOUT_HOST,
    DEVFILE_NOT_ANONYMOUS,
    DEVFILE_PUBLISHED_NOT_PUBLIC,
    SIGNED_URLS_UNUSED,
    LICENSE_GATE_NO_EXTRACTOR,
    LICENSE_GATE_SBOM_DISABLED,
    ALLOWLIST_RANGE_ON_NON_SEMVER_KIND,
    ALLOWLIST_LITERAL_WILDCARD,
    ALLOWLIST_OVERLAPS_VERSION_GATE,
    ALLOWLIST_WARMS_UNLISTED,
    REQUIRE_SIGNED_RELEASE_UNSIGNED_PUBLISHES,
    README_UNSUPPORTED_TYPE,
    README_FROM_ARCHIVE_INERT,
    README_FROM_ARCHIVE_FIREWALL_ONLY,
    UPSTREAM_DETAIL_LOCAL_MODE,
    UPSTREAM_DETAIL_UNSUPPORTED_KIND,
    UPSTREAM_DETAIL_NO_UPSTREAM,
    LICENSE_GATE_DENIES_EVERYTHING,
    RETENTION_COMPACTION_LIVE,
    RETENTION_RECLAMATION_LIVE,
    RETENTION_NO_PULL_VETO,
    SEARCH_READMES_NOTHING_STORED,
    IMMUTABLE_ALWAYS_WITH_OVERWRITE_GRANT,
    NAMESPACE_GRANTS_WITHOUT_VISIBILITY,
    IMMUTABLE_RELEASED_WITHOUT_PRERELEASES,
    PRERELEASE_VISIBILITY_PROXY_MODE,
    PRERELEASE_VISIBILITY_WIDER,
    GRANTS_IN_SHADOW,
    VERSIONING_IN_DRY_RUN,
    COHERENCE_INTERVAL_TOO_SHORT,
    AIR_GAP_HYBRID_REGISTRY,
    AIR_GAP_KEYS_UNUSED,
    AIR_GAP_LISTING_NOT_SYNTHESISED,
    FORGE_ANONYMOUS_UPSTREAM,
    FORGE_RAW_DISABLED_BUT_LINKED,
    GIT_ANY_REPOSITORY,
    GIT_NO_STALE,
    GIT_GLOB_PRIVATE_EXPOSURE,
    SECURITY_UNPROTECTED,
    FLAG_SOURCE_CAN_HARD_BLOCK,
    SECURITY_ENRICHMENT_REQUIRED,
    SECURITY_RULE_SETTINGS_IGNORED,
    SECURITY_TIMESTAMP_HOLD_UNAVAILABLE,
    SECURITY_SCANNER_ERROR_OPEN,
    SECURITY_UNKNOWN_SERVED,
    UPSTREAM_AUDIT_NOTHING_TO_AUDIT,
    UPSTREAM_AUDIT_NO_WORKER,
    UPSTREAM_AUDIT_BLOCK_WITHOUT_HOLD,
    STATS_MONITORING_URL_HTTP,
    CAFFEINE_GIT_OPEN_WITH_IMPORTS,
    CAFFEINE_NO_SECURITY,
    HUGGINGFACE_ANONYMOUS_UPSTREAM,
    HUGGINGFACE_XET_ONLY_ABOVE_CEILING,
    HUGGINGFACE_UNBOUNDED_CACHE,
    HUGGINGFACE_UNBOUNDED_WARM,
    HUGGINGFACE_PRIVATE_REDISTRIBUTION,
    HUGGINGFACE_GATED_REDISTRIBUTION,
    HUGGINGFACE_PUBLISH_WITHOUT_QUOTA,
    SECURITY_SCAN_BUFFER,
    SERVER_MEMORY_LIMIT_UNKNOWN,
    STORAGE_S3_PART_CEILING,
    CONSOLE_UNKNOWN_WARNING,
];
