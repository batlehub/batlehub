use std::sync::Arc;
use std::time::Instant;

use crate::entities::AccessEvent;
use crate::entities::MissKind;
use crate::error::CoreError;
use crate::ports::{DocumentKind, VersionDocument};
use crate::rules::{RuleContext, RuleDecision};
use crate::services::authz::evaluate_chain;

use super::{ProxyRequest, ProxyResponse, ProxyService, RequestTiming, StreamedIndex};

/// The largest artifact `registry` fills: its own limit, else the instance's
/// (RFC 0048 §15 Q11), capped on S3 where a fill above 10 000 segments
/// cannot be assembled (RFC 0058 §4.3).
pub(crate) fn artifact_limit(hot: &crate::services::HotConfig, registry: &str) -> u64 {
    let limit = configured_artifact_limit(hot, registry);
    match hot.s3_registries.contains(registry) {
        true => limit.min(crate::services::hot_config::S3_PART_CEILING_BYTES),
        false => limit,
    }
}

/// [`artifact_limit`] before the S3 ceiling: what a file never assembled
/// whole (a Hub file read over Xet, stored as xorb ranges) is held to.
pub(crate) fn configured_artifact_limit(hot: &crate::services::HotConfig, registry: &str) -> u64 {
    hot.registry_artifact_limits
        .get(registry)
        .copied()
        .or(hot.max_artifact_size_bytes)
        .unwrap_or(500 * 1024 * 1024)
}
use crate::entities::Action;

/// Largest artifact that re-serve verification (`verify_on_serve`) will retain in
/// memory so it can be hashed and served from the same buffer in a single read.
/// Artifacts above this size are hashed by streaming (memory stays bounded) and
/// then re-opened from storage to serve. 32 MiB comfortably covers typical
/// package artifacts (npm tarballs, wheels, crates) while capping per-request
/// memory for pathologically large ones.
pub(crate) const REVERIFY_BUFFER_LIMIT: usize = 32 * 1024 * 1024;

/// Everything `handle` (and the metadata-only entry point) derives from a
/// `ProxyRequest` before any I/O: the hot-config snapshot for the registry plus
/// the metadata cache key/TTL. Extracted so `resolve_metadata_for` shares the
/// exact same validation, lock discipline, and key derivation as `handle`.
pub(super) struct RequestPrelude {
    pub(super) client: Arc<dyn crate::ports::RegistryClient>,
    pub(super) policy: Option<Arc<crate::services::hot_config::RegistryPolicy>>,
    pub(super) integrity: crate::services::hot_config::IntegrityPolicy,
    pub(super) limit: u64,
    /// RFC 0048 §15 Q12: a cached copy of this path is revalidated upstream.
    pub(super) revalidate: bool,
    pub(super) cache_key: String,
    pub(super) ttl: Option<std::time::Duration>,
    pub(super) registry_label: Arc<str>,
}

/// Whether the coordinate names a raw file — the one forge kind with its own
/// size ceiling and its own script policy.
fn is_raw_coordinate(pkg: &crate::entities::PackageId) -> bool {
    matches!(
        crate::entities::ForgeCoordinate::from_package_id(pkg).map(|c| c.kind),
        Some(crate::entities::ForgeKind::Raw { .. })
    )
}

/// Merge a ref resolution into the metadata the rules and the cache see
/// (RFC 0019 §4.2 *Metadata contract*), under `extra.forge`.
///
/// `published_at` is filled only when the client left it empty — a release
/// keeps its release date, which is the better answer — from the tagger or
/// committer date the resolution carried. Keys the client already wrote under
/// `forge` (a commit's `committed_at`, its `committer`) are kept; the
/// resolution adds the ref kind and the two SHAs beside them.
pub(super) fn overlay_forge_metadata(
    mut metadata: crate::entities::PackageMetadata,
    resolved: &crate::entities::ResolvedRef,
) -> crate::entities::PackageMetadata {
    use crate::entities::FORGE_EXTRA_KEY;
    if metadata.published_at.is_none() {
        metadata.published_at = resolved.object_date;
    }
    let mut forge = match metadata.extra.get(FORGE_EXTRA_KEY) {
        Some(serde_json::Value::Object(existing)) => existing.clone(),
        _ => serde_json::Map::new(),
    };
    forge.insert("ref_kind".into(), resolved.kind.as_str().into());
    forge.insert("requested_ref".into(), resolved.requested.clone().into());
    forge.insert("resolved_commit".into(), resolved.sha.clone().into());
    forge.insert(
        "previous_commit".into(),
        resolved
            .previous
            .clone()
            .map(serde_json::Value::from)
            .unwrap_or(serde_json::Value::Null),
    );
    if let Some(p) = &resolved.publisher {
        forge.entry("publisher").or_insert_with(|| p.clone().into());
    }
    match &mut metadata.extra {
        serde_json::Value::Object(map) => {
            map.insert(FORGE_EXTRA_KEY.into(), serde_json::Value::Object(forge));
        }
        other => {
            // `minimal()` metadata carries `Null`; a listing carries an array.
            // Neither has room for a key, so the object is built around it
            // rather than lost: the previous value moves under `upstream`.
            let previous = std::mem::take(other);
            let mut map = serde_json::Map::new();
            if !previous.is_null() {
                map.insert("upstream".into(), previous);
            }
            map.insert(FORGE_EXTRA_KEY.into(), serde_json::Value::Object(forge));
            *other = serde_json::Value::Object(map);
        }
    }
    metadata
}

impl ProxyService {
    /// Validate the coordinate, snapshot the registry's hot config (one brief
    /// read lock, released before any async I/O), and derive the metadata
    /// cache key + TTL.
    pub(super) async fn request_prelude(
        &self,
        req: &ProxyRequest,
    ) -> Result<RequestPrelude, CoreError> {
        // Edge chokepoint: reject any package coordinate that would escape the
        // storage root once interpolated into the cache key, before it reaches the
        // metadata cache or the storage backend. Covers every registry that proxies
        // through here, regardless of per-adapter input validation.
        crate::services::validate_coordinate(
            &req.package_id.name,
            &req.package_id.version,
            req.package_id.artifact.as_deref(),
        )?;

        let registry_name: &str = req.package_id.registry.as_str();
        // Arc<str> instead of String: every downstream metrics call clones this
        // cheaply (atomic refcount bump) instead of copying the registry name's
        // bytes on every `counter!`/`histogram!` invocation.
        let registry_label: Arc<str> = Arc::from(registry_name);

        let (client, policy, integrity, limit, raw_limit, revalidate) = {
            let hot = self.hot.read().await;
            let client = hot
                .registries
                .get(registry_name)
                .ok_or_else(|| CoreError::UnknownRegistry(registry_name.to_owned()))?
                .clone();
            crate::services::reject_url_delimiters(
                client.registry_type(),
                &req.package_id.name,
                &req.package_id.version,
                req.package_id.artifact.as_deref(),
            )?;
            // RFC 0015 §4.1 — the deepest namespace that overrides a gate
            // judges the package, on a proxied read as on a local one.
            let policy = crate::services::authz::policy_in(
                &hot,
                registry_name,
                req.package_id.name.as_str(),
            );
            // Registries without an explicit `[registries.integrity]` block get the
            // default policy: verify against any advertised checksum, block on mismatch.
            let integrity = hot
                .integrity
                .get(registry_name)
                .cloned()
                .unwrap_or_default();
            let limit = artifact_limit(&hot, registry_name);
            let revalidate = hot
                .generic_revalidate
                .get(registry_name)
                .is_some_and(|globs| {
                    let path = req.package_id.artifact.as_deref().unwrap_or_default();
                    let opts = glob::MatchOptions {
                        require_literal_separator: true,
                        ..glob::MatchOptions::new()
                    };
                    globs.iter().any(|g| g.matches_with(path, opts))
                });
            // RFC 0019 §4.2 *Raw content*: a raw file has its own, lower
            // ceiling. Applied here rather than in the client so it is the
            // *stream* that stops — the file is refused, never truncated —
            // and so every forge gets it from one place. `min` because the
            // global limit still wins if it is the smaller of the two, which
            // validation makes impossible for a written policy and possible
            // for the default one.
            let raw_limit = hot
                .forge_raw
                .get(registry_name)
                .filter(|p| p.enabled)
                .map(|p| p.max_size_bytes);
            (client, policy, integrity, limit, raw_limit, revalidate)
        };
        let limit = match (raw_limit, is_raw_coordinate(&req.package_id)) {
            (Some(raw), true) => limit.min(raw),
            _ => limit,
        };

        let cache_key = super::proxy_meta_key(&req.package_id);
        let ttl = policy.as_ref().and_then(|p| p.metadata_ttl);

        Ok(RequestPrelude {
            client,
            policy,
            integrity,
            limit,
            revalidate,
            cache_key,
            ttl,
            registry_label,
        })
    }

    /// The metadata for a coordinate **if it is already cached**, never fetching.
    ///
    /// The sibling of [`Self::resolve_metadata_for`] for callers that must not
    /// cause egress. The console's package page is the motivating one: it renders
    /// on a page view, and `explore_upstream_detail.rs` asserts it performs
    /// **zero** per-version resolves — "filling it for every row would be N
    /// upstream requests per page view". A cache-*first* read still fetches on a
    /// cold cache, which is the same defect one request at a time.
    ///
    /// So this answers only from what a legitimate resolve already put there: a
    /// download, a README read, a package manager's request. `None` means *we
    /// have not looked*, which the caller renders as absence rather than as a
    /// claim.
    ///
    /// No rule evaluation, deliberately. There is no upstream call to authorise
    /// and nothing is served from it but display metadata the caller has already
    /// gated by its own visibility check — this returns what is in the cache, and
    /// deciding who may see the page is the caller's job, as it is for every
    /// other field on it.
    pub async fn cached_metadata_for(
        &self,
        package_id: &crate::entities::PackageId,
    ) -> Option<crate::entities::PackageMetadata> {
        // The same edge chokepoint `request_prelude` applies, for the same
        // reason: this interpolates the coordinate into a cache key.
        crate::services::validate_coordinate(
            &package_id.name,
            &package_id.version,
            package_id.artifact.as_deref(),
        )
        .ok()?;
        // The same helper `request_prelude` writes through — the two must not
        // drift, or this reads a key nothing ever writes and silently answers
        // `None`.
        let cache_key = super::proxy_meta_key(package_id);
        Some(self.cache.get(&cache_key).await.ok()??.metadata)
    }

    /// Resolve a package's metadata through the cache-first / stale-on-error
    /// pipeline **without** streaming an artifact, enforcing the registry's
    /// policy rules against the resolved metadata (`AccessDenied` on deny).
    ///
    /// This is the metadata-only sibling of [`Self::handle`] — same coordinate
    /// validation, same hot-config snapshot, same `meta:` cache key and TTL —
    /// for handlers that render responses from `PackageMetadata.extra` (e.g.
    /// the JetBrains Marketplace per-plugin endpoints). Because it goes through
    /// `resolve_metadata_cached`, anything resolved once keeps resolving from
    /// cache (or stale cache, when `serve_stale` allows) after upstream loss.
    pub async fn resolve_metadata_for(
        &self,
        req: &ProxyRequest,
    ) -> Result<crate::entities::PackageMetadata, CoreError> {
        self.resolve_metadata_for_inner(req, true).await
    }

    /// [`Self::resolve_metadata_for`] for a handler that answers a **listing**
    /// from the metadata — the JetBrains Marketplace plugin documents and the
    /// VS Code gallery entries — counted and timed as [`Self::timed_listing`]
    /// counts every other listing.
    ///
    /// Those handlers render from `PackageMetadata.extra` rather than going
    /// through `proxy_document`, so until this they recorded no
    /// `batlehub_requests_total` at all and ranked as costing nothing. A path
    /// that resolves metadata on its way to a download keeps
    /// `resolve_metadata_for`: the download already counts itself.
    pub async fn resolve_listing_for(
        &self,
        req: &ProxyRequest,
    ) -> Result<crate::entities::PackageMetadata, CoreError> {
        let meta = self
            .timed_listing(&req.package_id.registry, self.resolve_metadata_for(req))
            .await?;
        self.metrics.record_listing_read(&req.package_id.registry);
        Ok(meta)
    }

    /// [`Self::resolve_metadata_for`] without the README capture.
    ///
    /// For the console: a **page view** must write nothing. `resolve_metadata_for`
    /// runs `maybe_record_readme`, which stores whatever README the upstream
    /// document carried without checking that this instance holds the version —
    /// so the package page's homepage/repository lookup left a `package_readmes`
    /// row for a version nothing here has bytes for, which nothing ever deletes
    /// (deletion keys on a version being deleted, and a version never held here
    /// is never deleted). It also flipped that version's `readme_state` from
    /// `unknown` to `available` on the next load, claiming a stored README for
    /// bytes we never had.
    ///
    /// Everything else is identical, the cache included: N readers of the same
    /// version during one TTL still produce one upstream request.
    pub async fn resolve_metadata_uncaptured_for(
        &self,
        req: &ProxyRequest,
    ) -> Result<crate::entities::PackageMetadata, CoreError> {
        self.resolve_metadata_for_inner(req, false).await
    }

    /// The inputs a pullability answer judges (RFC 0040 §6.1): the metadata
    /// the download would resolve — uncaptured, so no README row is written,
    /// though a miss fills the metadata cache as the install would (decision
    /// 35) — and the policy the download would judge it by. No grant check
    /// and no chain: the caller has done the first and runs every rule of the
    /// second itself.
    pub async fn explain_inputs(
        &self,
        req: &ProxyRequest,
    ) -> Result<
        (
            crate::entities::PackageMetadata,
            Option<Arc<crate::services::hot_config::RegistryPolicy>>,
        ),
        CoreError,
    > {
        // The ref facts the `forge_ref` rule judges, as `handle` gathers them:
        // without them a moved tag the download refuses read as pullable.
        let mut req = ProxyRequest {
            package_id: req.package_id.clone(),
            identity: req.identity.clone(),
            action: req.action,
            ip_address: req.ip_address.clone(),
            user_agent: req.user_agent.clone(),
        };
        // A ref is resolved against the forge: never under the batch's
        // cache-only answer, which judges the coordinate as written.
        let resolved = if crate::services::pulls::pullability::cache_only() {
            None
        } else {
            self.resolve_forge_ref(&mut req).await?
        };
        let prelude = self.request_prelude(&req).await?;
        let metadata = self
            .resolve_metadata_uncaptured(
                &prelude.client,
                &prelude.policy,
                &req,
                &prelude.cache_key,
                prelude.ttl,
                &prelude.registry_label,
            )
            .await?;
        let metadata = match &resolved {
            Some(r) => overlay_forge_metadata(metadata, r),
            None => metadata,
        };
        Ok((metadata, prelude.policy))
    }

    async fn resolve_metadata_for_inner(
        &self,
        req: &ProxyRequest,
        capture_readme: bool,
    ) -> Result<crate::entities::PackageMetadata, CoreError> {
        let prelude = self.request_prelude(req).await?;

        // Grants first, then the fetch, then the gates — RFC 0015 §5.1 and
        // §5.2. The proxy path has to resolve them itself: `RbacRule` is no
        // longer in the chain, so the rules below judge only the artifact, and
        // a route that reaches this without going through a `chain::*` funnel
        // would otherwise be ungated. Two were, until the authorization matrix
        // said so — the RubyGems gemspec route and the `generic` path mirror,
        // both of which have no local branch at all.
        //
        // Before the resolve rather than after it, for the reason spelled out
        // in `handle_resolved`: this check reads only the coordinate, the
        // identity and the action, so running it second bought nothing and cost
        // an upstream metadata fetch on every refusal.
        crate::services::authz::authorize_grants_public(
            &self.hot,
            &req.package_id,
            &req.identity,
            req.action,
        )
        .await?;
        // RFC 0051 §5.1 — the allowlist's name half, before the fetch.
        crate::services::authz::judge_name_in(
            prelude.policy.as_deref(),
            &req.package_id,
            &req.identity,
            req.action,
        )?;

        let mut metadata = if capture_readme {
            self.resolve_metadata_cached(
                &prelude.client,
                &prelude.policy,
                req,
                &prelude.cache_key,
                prelude.ttl,
                &prelude.registry_label,
            )
            .await?
        } else {
            self.resolve_metadata_uncaptured(
                &prelude.client,
                &prelude.policy,
                req,
                &prelude.cache_key,
                prelude.ttl,
                &prelude.registry_label,
            )
            .await?
        };
        metadata.id.role = req.package_id.role;

        let empty: Vec<Box<dyn crate::rules::Rule>> = vec![];
        let rules = prelude
            .policy
            .as_ref()
            .map(|p| p.rules.as_slice())
            .unwrap_or(empty.as_slice());
        let ctx = RuleContext {
            identity: &req.identity,
            package: &metadata,
            action: req.action,
            cache_entry: None,
            requested_version: Some(&req.package_id.version),
        };
        if let (RuleDecision::Deny { reason }, _) =
            evaluate_chain(&self.hot, rules, &metadata.id, &ctx).await
        {
            return Err(CoreError::access_denied(reason));
        }

        Ok(metadata)
    }

    pub async fn handle(&self, mut req: ProxyRequest) -> Result<ProxyResponse, CoreError> {
        // RFC 0019 §4.2: on a forge, the ref is resolved to a commit *before*
        // anything else, and an archive or raw coordinate is rewritten onto
        // that commit so the cache, the metadata and the rules all see the
        // SHA. Everything below this line is unchanged for every other kind.
        let coordinate = req.package_id.clone();
        // Kept past the move below for the one path that answers after the
        // resolved request has failed: a forge release composed from the
        // held assets (RFC 0008-bis), which still has to be authorised.
        let identity = req.identity.clone();
        let action = req.action;
        let resolved = match self.resolve_forge_ref(&mut req).await {
            Ok(r) => r,
            Err(e) => return Err(self.record_if_missing(e, &coordinate, MissKind::Ref).await),
        };
        // The coordinate the bytes are stored under, captured after the ref
        // rewrite and before `req` is consumed. RFC 0008's export reads it
        // back off the response so a bundle names the key this instance
        // serves from rather than one the client derived from a URL.
        let served = req.package_id.clone();
        let response = match self.handle_resolved(req, resolved.as_ref()).await {
            Ok(r) => r,
            // RFC 0008 §5.3: the record is written *here*, above the rule
            // chain's own exits, so a coordinate a rule denied is never
            // proposed for the next bundle — a blocked package is not a gap
            // in the mirror. Only the offline client's refusal reaches this
            // arm; every other error passes through untouched.
            Err(e) => {
                // RFC 0051 §4.2 — on an air-gapped instance the offline client
                // refuses the resolve before the chain runs, so an out-of-range
                // version of a listed package would otherwise answer `503` and
                // be filed as "the next bundle needs this". Judged here, where
                // the identity (and so the bypass) is still in hand.
                if matches!(e, CoreError::ContentUnavailable { .. }) {
                    if let Some(reason) = self
                        .allowlist_version_refusal(&coordinate, &identity, action)
                        .await
                    {
                        return Err(CoreError::access_denied(reason));
                    }
                }
                if let Some(answer) = self
                    .synthesised_artifact_document(&coordinate, &identity, action, &e)
                    .await
                {
                    return Ok(answer);
                }
                // A forge release by tag, Go's `.info`: a document about one
                // version, served through this route; its miss is filed as
                // one, under the package, naming the version (RFC 0008-bis
                // §4.4) — not as an artifact under a key nothing will ever
                // be stored at.
                if let Some(key) = self.document_by_version_key(&coordinate).await {
                    return Err(self
                        .record_miss(
                            e,
                            &coordinate,
                            MissKind::Document,
                            Some(key),
                            Some(coordinate.version.clone()),
                        )
                        .await);
                }
                return Err(self
                    .record_if_missing(e, &coordinate, MissKind::Artifact)
                    .await);
            }
        };
        Ok(match (response, resolved) {
            (ProxyResponse::Stream(stream), Some(resolved)) => ProxyResponse::ForgeStream {
                stream,
                resolved: Box::new(resolved),
                keyed: Box::new(served),
            },
            // A warned forge artifact carries both: the ref it resolved to
            // and the verdict it was served under.
            (ProxyResponse::Warned { response, verdict }, Some(resolved)) => {
                ProxyResponse::Warned {
                    response: Box::new(match *response {
                        ProxyResponse::Stream(stream) => ProxyResponse::ForgeStream {
                            stream,
                            resolved: Box::new(resolved),
                            keyed: Box::new(served),
                        },
                        other => other,
                    }),
                    verdict,
                }
            }
            (other, _) => other,
        })
    }

    /// Record a `ContentUnavailable` and hand the error back unchanged.
    ///
    /// Fire-and-forget by design (RFC 0008 §6.2): a recorder that cannot
    /// write must never turn a `503` into a `500`. The estate loses one line
    /// of its next bundle list, which is worth strictly less than the
    /// request it would otherwise break.
    pub(super) async fn record_if_missing(
        &self,
        error: CoreError,
        coordinate: &crate::entities::PackageId,
        kind: MissKind,
    ) -> CoreError {
        // An artifact, a ref or a checksum request names its version; a
        // listing does not, and a placeholder version (`__simple__`,
        // `releases`) is not one.
        let requested = match kind {
            MissKind::Artifact | MissKind::Ref | MissKind::Checksum => {
                Some(coordinate.version.clone())
                    .filter(|v| !v.is_empty() && !v.starts_with("__") && v != "releases")
            }
            MissKind::Document | MissKind::UnmirroredHost => None,
        };
        self.record_miss(error, coordinate, kind, None, requested)
            .await
    }

    /// [`Self::record_if_missing`] with the row's shape chosen by the caller:
    /// the storage key to file it under (the error's own when `None`) and
    /// the version the request named. The held set of the package is read
    /// under synthesis, so the row says what the listing the client saw
    /// had offered (RFC 0008-bis §4.4).
    async fn record_miss(
        &self,
        error: CoreError,
        coordinate: &crate::entities::PackageId,
        kind: MissKind,
        storage_key: Option<String>,
        requested_version: Option<String>,
    ) -> CoreError {
        let CoreError::ContentUnavailable { registry, key } = &error else {
            return error;
        };
        // RFC 0008 §5.3 and decision 7: *a blocked package is not a gap in
        // the mirror.* The RFC put this after the rule chain, and on an
        // air-gapped instance the chain never runs: the offline client
        // refuses metadata resolution first, so the block list is never
        // consulted and an administrator's own refusal would arrive as
        // "the next bundle needs this". The check is therefore made here,
        // on the miss path only, where it costs one lookup on a request
        // that has already failed — and it changes the *answer* too, which
        // is the half that matters to the operator reading the `503`.
        if let Some(reason) = self.blocked_reason(coordinate).await {
            return CoreError::access_denied(reason);
        }
        let recorder = {
            let hot = self.hot.read().await;
            hot.air_gap
                .record_misses
                .then(|| hot.miss_recorder.clone())
                .flatten()
        };
        let Some(recorder) = recorder else {
            return error;
        };
        let held_versions = self
            .held_version_names(&coordinate.registry, &coordinate.name)
            .await;
        let miss = crate::entities::ContentMiss {
            registry: registry.clone(),
            storage_key: storage_key.unwrap_or_else(|| key.clone()),
            kind,
            coordinate: Some(coordinate.cache_key()),
            requested_version,
            held_versions,
        };
        if let Err(e) = recorder.record(&miss, chrono::Utc::now()).await {
            tracing::warn!(key = %key, error = %e, "air gap: could not record the miss");
        }
        error
    }

    /// The distinct versions this instance holds of a package, newest first —
    /// what a synthesised listing named — or nothing when listings are not
    /// synthesised, in which case the client saw no listing to compare with.
    async fn held_version_names(&self, registry: &str, name: &str) -> Vec<String> {
        let scheme = {
            let hot = self.hot.read().await;
            if !hot.air_gap.synthesises_listings() {
                return Vec::new();
            }
            hot.registries.get(registry).map_or(
                crate::services::version_order::VersionScheme::Generic,
                |client| {
                    crate::services::version_order::VersionScheme::of_type(client.registry_type())
                },
            )
        };
        let mut versions: Vec<String> = crate::services::listing_synthesis::held_versions(
            self.artifact_meta.as_ref(),
            self.cache.as_ref(),
            registry,
            name,
        )
        .await
        .into_iter()
        .map(|h| h.version)
        .collect();
        versions.sort_by(|a, b| scheme.newest_first(a, b));
        versions.dedup();
        versions
    }

    /// The miss key of a by-version document — a forge release by tag,
    /// Go's `.info` — when the coordinate is one, else `None`
    /// (`listing_synthesis::is_document_by_version`).
    async fn document_by_version_key(
        &self,
        coordinate: &crate::entities::PackageId,
    ) -> Option<String> {
        let kind = {
            let hot = self.hot.read().await;
            let client = hot.registries.get(&coordinate.registry)?;
            client
                .registry_type()
                .parse::<crate::entities::RegistryKind>()
                .ok()?
        };
        crate::services::listing_synthesis::is_document_by_version(
            kind,
            &coordinate.version,
            coordinate.artifact.as_deref(),
        )
        .then(|| {
            crate::services::listing_synthesis::document_by_version_key(kind, &coordinate.name)
        })
    }

    /// The administrator's reason for blocking this coordinate, if they did.
    ///
    /// The same widening `BlockListRule` does — the requested coordinate,
    /// then the bare version — because a block on a version covers every
    /// file of it, and a download addresses a file.
    ///
    /// Fails **open**, as the rule does: an unreadable store must not turn a
    /// miss into a refusal that names a block nobody wrote.
    async fn blocked_reason(&self, id: &crate::entities::PackageId) -> Option<String> {
        self.repo.covering_block(id).await.ok().flatten()
    }

    /// The `package_allowlist_version` refusal for a coordinate whose metadata
    /// could not be resolved (RFC 0051 §4.2): the requested version is judged
    /// as written, which is exact for every coordinate that names one.
    async fn allowlist_version_refusal(
        &self,
        id: &crate::entities::PackageId,
        identity: &crate::entities::Identity,
        action: crate::entities::Action,
    ) -> Option<String> {
        let policy = {
            let hot = self.hot.read().await;
            crate::services::authz::policy_in(&hot, &id.registry, &id.name)
        }?;
        let metadata = crate::services::authz::synthetic_metadata(id);
        let ctx = RuleContext {
            identity,
            package: &metadata,
            action,
            cache_entry: None,
            requested_version: Some(&id.version),
        };
        for rule in policy
            .rules
            .iter()
            .filter(|r| r.name() == crate::rules::PACKAGE_ALLOWLIST_VERSION_GATE)
        {
            if let RuleDecision::Deny { reason } = rule.evaluate(&ctx).await {
                return Some(reason);
            }
        }
        None
    }

    /// Resolve a forge coordinate's ref and rewrite the request onto the
    /// commit (RFC 0019 §4.2 *Cache key*). `None` for anything that is not a
    /// forge read of a ref — every package registry, a release listing, the
    /// Forgejo packages passthrough — and for a forge client that does not
    /// answer [`crate::ports::RegistryClient::forge`] (a fan-out over several
    /// upstreams, today).
    ///
    /// Releases and assets are resolved but **not** rewritten: their bytes are
    /// identified by the upload, not the commit, so the tag stays the key. The
    /// resolution is still recorded, which is what makes a moved tag
    /// detectable.
    async fn resolve_forge_ref(
        &self,
        req: &mut ProxyRequest,
    ) -> Result<Option<crate::entities::ResolvedRef>, CoreError> {
        let Some(coord) = crate::entities::ForgeCoordinate::from_package_id(&req.package_id) else {
            return Ok(None);
        };
        let Some(git_ref) = coord.git_ref().map(str::to_owned) else {
            return Ok(None);
        };
        let registry = req.package_id.registry.clone();
        let (client, store, policy) = {
            let hot = self.hot.read().await;
            let Some(client) = hot.registries.get(&registry) else {
                // Unknown registry: the prelude answers that with the right
                // error, so nothing is said here.
                return Ok(None);
            };
            (Arc::clone(client), hot.ref_resolutions.clone(), {
                let mut p = hot.forge_refs.get(&registry).copied().unwrap_or_default();
                // RFC 0008 §13.3: an air-gapped instance re-resolves
                // nothing, because there is nothing to re-resolve
                // against.
                p.frozen = hot.air_gap.enabled;
                p
            })
        };
        // A huggingface file path is not a forge selector (`raw/…`,
        // `tarball/…` would be read as one), and its handler resolved the ref
        // and pinned the commit before calling (RFC 0058 §5.2).
        if client.registry_type() == crate::entities::RegistryKind::Huggingface.as_str() {
            return Ok(None);
        }
        let Some(forge) = client.forge() else {
            return Ok(None);
        };
        // Everything past this point is an authenticated upstream call with the
        // operator's forge token plus a `ref_resolutions` write, and `handle`
        // calls this *before* the prelude and the grant check. So both run here
        // first: without them an anonymous caller could ask about a tag in a
        // repository they may not read and tell "no such tag" (the 404
        // `resolve_ref` returns) from "not yours" (the 403 the grant check
        // returns later) — an existence oracle over the proxy's credential, and
        // an unauthenticated way to spend the shared rate-limit budget — while
        // an unvalidated `owner/repo` or ref reached the upstream URL and the
        // store before the edge chokepoint saw it.
        //
        // A denial is deliberately *not* returned as an error: `handle_resolved`
        // owns the audit record and the `Denied` response for it, and taking the
        // exit here would lose both. The ref is left unresolved instead, and the
        // request is denied where it always was.
        if crate::services::validate_coordinate(
            &req.package_id.name,
            &req.package_id.version,
            req.package_id.artifact.as_deref(),
        )
        .is_err()
            || crate::services::authz::authorize_grants_public(
                &self.hot,
                &req.package_id,
                &req.identity,
                req.action,
            )
            .await
            .is_err()
            // RFC 0051 §5.1 point 4 — an unlisted repository costs no forge
            // call either; `handle_resolved` answers the refusal.
            || crate::services::authz::authorize_name(
                &self.hot,
                &req.package_id,
                &req.identity,
                req.action,
            )
            .await
            .is_err()
        {
            return Ok(None);
        }
        let resolved = crate::services::forge::forge_refs::resolve_ref(
            &registry,
            forge,
            store.as_ref(),
            policy,
            &coord.owner_repo,
            &git_ref,
        )
        .await?;
        if coord.keyed_by_commit() {
            req.package_id = coord.rewrite_onto(&req.package_id, &resolved.sha);
        }
        Ok(Some(resolved))
    }

    /// Every refusal's exit: the audit record, the `denied` metric and
    /// `ProxyResponse::Denied` rather than an error, so the caller's 403 always
    /// has its row in the access log.
    async fn deny(
        &self,
        req: ProxyRequest,
        refusal: Refusal,
        registry_label: &std::sync::Arc<str>,
        start: Instant,
    ) -> ProxyResponse {
        super::warn_if_audit_failed(
            self.repo
                .record_access(
                    AccessEvent::denied_download(
                        req.package_id,
                        req.identity.user_id,
                        req.identity.role,
                        refusal.reason.clone(),
                    )
                    .with_ip_ua(req.ip_address, req.user_agent)
                    .with_reason_code(refusal.code),
                )
                .await,
            "denied download",
        );
        super::finish_request(registry_label, "denied", start);
        ProxyResponse::Denied {
            reason: refusal.reason,
            verdict: refusal.verdict,
            credential: refusal.credential,
        }
    }

    async fn handle_resolved(
        &self,
        req: ProxyRequest,
        resolved: Option<&crate::entities::ResolvedRef>,
    ) -> Result<ProxyResponse, CoreError> {
        let start = Instant::now();
        let RequestPrelude {
            client,
            policy,
            integrity,
            limit,
            revalidate,
            cache_key,
            ttl,
            registry_label,
        } = self.request_prelude(&req).await?;

        // ── 1. Evaluate grants, before anything is fetched ────────────────────
        //
        // **Grants need no metadata, and must not wait for it.**
        // `authorize_grants_public` takes the request coordinate, the identity
        // and the action; it reads `hot.grants` and nothing else, and says so
        // itself — "the answer is the same whether or not any package or
        // version row exists". Evaluating it *after* the resolve meant every
        // refused request first fetched the artifact's metadata from upstream
        // and filled the cache with it: an unauthenticated caller naming
        // coordinates nobody has asked for could spend the upstream's rate
        // limit and this instance's bandwidth, one refusal at a time. The forge
        // ref path already refused to do that (see `authorize_grants_public`
        // before `resolve_ref` in `handle`); this is the same rule applied to
        // the rest of the funnel.
        //
        // Nothing about *what* is evaluated changes: `req.package_id` is not
        // touched between `request_prelude` and here — `resolve_metadata_cached`
        // takes `&req`, and the forge overlay works on the metadata — so the
        // check sees the same coordinate at either position. What changes is
        // that a denial now costs no upstream request.
        //
        // The rule chain stays below the resolve, because it genuinely needs
        // what the resolve produces: `RuleContext.package` is the metadata, and
        // the release-age gate reads `published_at` off it. A `latest` request
        // is only known to be blocked once it has resolved to a version, which
        // is why the block list cannot move up here with the grants.
        //
        // A grant denial is a denial, so it takes the same exit as a rule
        // denial: the audit record, the `denied` metric, and `ProxyResponse::Denied`
        // rather than an error. Returning `?` here instead skipped all three —
        // the caller still got a 403, and the access log had no row for it,
        // which is precisely the state `audit:read` exists to make readable.
        if let Err(e) = crate::services::authz::authorize_grants_public(
            &self.hot,
            &req.package_id,
            &req.identity,
            req.action,
        )
        .await
        {
            let refusal = Refusal {
                credential: matches!(&e, CoreError::AccessDenied(d) if d.credential),
                reason: e.to_string(),
                code: None,
                verdict: None,
            };
            return Ok(self.deny(req, refusal, &registry_label, start).await);
        }
        // ── 1b. The package allowlist's name half (RFC 0051 §5.1) ─────────────
        //
        // Same reasoning as the grants: it reads the coordinate and nothing
        // else, so it runs before the first line that can dial upstream, and
        // against the policy this request already snapshotted. The rule is in
        // the chain below as well, so this is the early exit, not the control.
        if let Err(CoreError::AccessDenied(denial)) = crate::services::authz::judge_name_in(
            policy.as_deref(),
            &req.package_id,
            &req.identity,
            req.action,
        ) {
            let refusal = Refusal {
                reason: denial.to_string(),
                code: Some(crate::rules::PACKAGE_NOT_ALLOWED.to_owned()),
                verdict: None,
                credential: false,
            };
            return Ok(self.deny(req, refusal, &registry_label, start).await);
        }
        // ── 2. Resolve metadata (cache-first) ─────────────────────────────────
        //
        // After the grants, which is the whole point of the ordering above:
        // this is the first line in the funnel that can dial upstream.
        let mut metadata = self
            .resolve_metadata_cached(&client, &policy, &req, &cache_key, ttl, &registry_label)
            .await?;
        // The handler said what this coordinate addresses (RFC 0051 §15
        // decision 8); the adapter built `metadata.id` without knowing.
        metadata.id.role = req.package_id.role;
        // RFC 0019 §4.2 *Metadata contract*: what the ref resolved to rides in
        // `extra.forge`, and a coordinate the client could not date takes the
        // object's date from the resolution. Per request rather than cached:
        // the same commit reached through a tag and through a branch is one
        // cached entry and two ref kinds.
        let metadata = match resolved {
            Some(r) => overlay_forge_metadata(metadata, r),
            None => metadata,
        };

        let empty: Vec<Box<dyn crate::rules::Rule>> = vec![];
        let rules = policy
            .as_ref()
            .map(|p| p.rules.as_slice())
            .unwrap_or(empty.as_slice());

        let ctx = RuleContext {
            identity: &req.identity,
            package: &metadata,
            action: req.action,
            cache_entry: None,
            requested_version: Some(&req.package_id.version),
        };

        // RFC 0015 §4.5 — an exemption written on this version silences its
        // gate on the proxied read too, not only on a locally published one.
        // The verdict gate leaves the verdict it judged under beside its
        // decision (RFC 0018 §4.2), so a refusal can carry the reason codes
        // and a `warned` stream its headers, without the chain's other rules
        // knowing anything about it.
        let ((decision, refused_by), verdict) =
            crate::services::verdict::with_request_verdict(async {
                evaluate_chain(&self.hot, rules, &metadata.id, &ctx).await
            })
            .await;
        if let RuleDecision::Deny { reason } = decision {
            // The stable code `why --last` shows the person refused (RFC 0040
            // decision 39), from the same mapping `why` itself uses.
            let code = crate::services::pulls::pullability::reason_code_for(
                refused_by.as_deref(),
                verdict.as_ref(),
                &metadata,
            );
            let refusal = Refusal {
                reason,
                code,
                verdict: verdict.map(Box::new),
                credential: false,
            };
            return Ok(self.deny(req, refusal, &registry_label, start).await);
        }
        let warned = verdict
            .filter(|v| v.state == crate::entities::VerdictState::Warned)
            .map(Box::new);

        let response = self
            .serve_after_rules(
                req,
                client,
                policy,
                metadata,
                integrity,
                limit,
                revalidate,
                registry_label,
                start,
            )
            .await?;
        Ok(match warned {
            Some(verdict) => ProxyResponse::Warned {
                response: Box::new(response),
                verdict,
            },
            None => response,
        })
    }

    /// Everything after the rules have allowed the request: the firewall
    /// stream, the cache hit, or the fetch-and-cache.
    #[allow(clippy::too_many_arguments)]
    async fn serve_after_rules(
        &self,
        req: ProxyRequest,
        client: Arc<dyn crate::ports::RegistryClient>,
        policy: Option<Arc<crate::services::hot_config::RegistryPolicy>>,
        metadata: crate::entities::PackageMetadata,
        integrity: crate::services::hot_config::IntegrityPolicy,
        limit: u64,
        revalidate: bool,
        registry_label: Arc<str>,
        start: Instant,
    ) -> Result<ProxyResponse, CoreError> {
        let mut req = req;
        // A floating request (`latest`, an npm dist-tag) is cached and fetched
        // as the version the rules just judged: keyed on the spelling asked
        // for, a blocked version's bytes would answer it once `latest` moved.
        if !metadata.id.version.is_empty() && metadata.id.version != req.package_id.version {
            req.package_id.version = metadata.id.version.clone();
        }
        let registry_name: &str = req.package_id.registry.as_str();

        // ── 3. Firewall-only: stream directly from upstream, skip all caching ──
        let firewall_only = policy.as_ref().map(|p| p.firewall_only).unwrap_or(false);

        if firewall_only {
            tracing::debug!(registry = %registry_name, "firewall-only mode, streaming from upstream");
            let upstream_start = Instant::now();
            let mut upstream = self
                .fetch_artifact_or_record_error(
                    &client,
                    &req,
                    &metadata,
                    &registry_label,
                    upstream_start,
                )
                .await?;
            // Times the whole body transfer, not just time-to-headers — this is the
            // only latency signal firewall-only registries get, since they never hit
            // the artifact cache path.
            upstream.stream = super::time_upstream_stream(
                Arc::clone(&registry_label),
                "fetch_artifact",
                upstream_start,
                Arc::clone(&self.metrics),
                upstream.stream,
            );
            super::warn_if_audit_failed(
                // `allowed_read`, not `allowed_download`: a `.sha1`/`.asc`
                // beside a Maven jar is recorded as metadata, so one `mvn`
                // resolution counts as one download rather than four. The local
                // path calls the same function — see
                // `PackageId::is_verification_sidecar`.
                self.repo
                    .record_access(
                        AccessEvent::allowed_read(
                            req.package_id,
                            req.identity.user_id,
                            req.identity.role,
                        )
                        .with_ip_ua(req.ip_address.clone(), req.user_agent.clone()),
                    )
                    .await,
                "allowed download",
            );
            super::finish_request(&registry_label, "allowed", start);
            return Ok(ProxyResponse::Stream(upstream.stream));
        }

        // ── 4. Check artifact cache ────────────────────────────────────────────
        let artifact_key = super::proxy_artifact_key(&req.package_id);
        let artifact_ttl = policy.as_ref().and_then(|p| p.artifact_ttl);
        let cached = self
            .fresh_cached_artifact(&artifact_key, artifact_ttl, registry_name)
            .await?;
        let expired_copy_held = matches!(cached, super::resolve::CachedArtifact::Expired);

        if let super::resolve::CachedArtifact::Fresh(artifact) = cached {
            let timing = RequestTiming {
                registry_label,
                start,
            };
            if revalidate {
                // ── 5a'. A mutable document: refetched on every read, the
                // cached copy served stale only when upstream fails (RFC 0048
                // §15 Q12). shortcut: a full fetch, not a conditional GET on
                // the stored ETag; add one if a revalidated file grows large.
                let before = self
                    .artifact_meta
                    .get_artifact_checksum(&artifact_key)
                    .await
                    .ok()
                    .flatten();
                let label = timing.registry_label.clone();
                match self
                    .fetch_and_cache(
                        req.clone(),
                        client,
                        metadata,
                        &integrity,
                        limit,
                        &timing,
                        true,
                    )
                    .await
                {
                    Ok(resp) => {
                        let after = self
                            .artifact_meta
                            .get_artifact_checksum(&artifact_key)
                            .await
                            .ok()
                            .flatten();
                        let outcome = if before.is_some() && before == after {
                            "fresh"
                        } else {
                            "updated"
                        };
                        metrics::counter!("batlehub_generic_revalidate_total", "registry" => label, "outcome" => outcome).increment(1);
                        return Ok(resp);
                    }
                    Err(e @ CoreError::Registry(_)) => {
                        tracing::warn!(key = %artifact_key, error = %e, "revalidate: upstream failed, serving the cached copy stale");
                        metrics::counter!("batlehub_generic_revalidate_total", "registry" => label, "outcome" => "stale_served").increment(1);
                    }
                    Err(e) => return Err(e),
                }
            }
            // ── 5a. Cache hit (see `cache::serve_cache_hit`) ──────────────────
            return self
                .serve_cache_hit(req, artifact_key, artifact, &integrity, &timing)
                .await;
        }

        // ── 5b. Cache miss: fetch + cache (see `cache::fetch_and_cache`) ───────
        let timing = RequestTiming {
            registry_label,
            start,
        };
        // An expired copy still in storage would answer the fill's "already
        // stored elsewhere?" check (R5), so only then is it skipped: a plain
        // miss on a TTL registry keeps it, and two replicas do not both fetch.
        let refresh = expired_copy_held;
        self.fetch_and_cache(req, client, metadata, &integrity, limit, &timing, refresh)
            .await
    }

    /// Whether this instance answers a listing it does not hold from the set
    /// it does hold (RFC 0008-bis).
    ///
    /// Public because one kind's listing is not a *document*: an `apk`
    /// repository resolves through `APKINDEX.tar.gz`, which is an artifact on a
    /// path route, so the synthesis hook of [`Self::synthesised_listing`] never
    /// sees it and the handler has to ask (RFC 0026 §6.10).
    pub async fn synthesises_listings(&self) -> bool {
        self.hot.read().await.air_gap.synthesises_listings()
    }

    /// Every artifact this instance holds in a registry, paired with the
    /// package name it was filed under — the same projection a registry-wide
    /// document is composed from ([`crate::services::listing_synthesis`]),
    /// reachable by a handler for the one kind whose listing is an artifact.
    pub async fn held_artifacts(
        &self,
        registry: &str,
    ) -> Vec<(String, crate::services::listing_synthesis::HeldVersion)> {
        crate::services::listing_synthesis::held_registry(
            self.artifact_meta.as_ref(),
            self.cache.as_ref(),
            registry,
        )
        .await
    }

    /// Authorize a read against a registry's policy rules **without** resolving
    /// upstream metadata or streaming an artifact.
    ///
    /// Path-addressed registries (deb/rpm) serve approved files straight from
    /// local storage, bypassing [`Self::handle`]. They call this first so a
    /// Local/Hybrid read enforces the same RBAC as the proxy fall-through (which
    /// builds the same synthetic `repo` coordinate and runs the full rule chain).
    /// Returns `AccessDenied` when the policy denies the read.
    ///
    /// The chain itself lives in [`crate::services::authz`] so that
    /// `LocalRegistryService` can run the same evaluation from its own read
    /// funnels — see that module for why it is not a method here.
    pub async fn authorize_read(
        &self,
        package_id: &crate::entities::PackageId,
        identity: &crate::entities::Identity,
        action: Action,
    ) -> Result<(), CoreError> {
        crate::services::authz::authorize_read(&self.hot, package_id, identity, action).await
    }

    /// Authorize a *listing* — a request for a whole package's version document,
    /// not for one version of it. Only the identity-keyed `rbac` rule runs; see
    /// [`crate::services::authz::authorize_listing`] for why the rest
    /// of the chain would blank the document rather than gate it.
    ///
    /// Public because the web layer needs it for the routes that are listings by
    /// shape rather than by name: a search names many packages and no single
    /// version, and so does a whole-registry index such as Composer's
    /// `packages.json`. Handing either to the full chain judges it against a
    /// coordinate that describes nothing.
    ///
    /// Blocked versions are separately stripped from the document itself by
    /// [`Self::version_document`].
    pub async fn authorize_listing(
        &self,
        package_id: &crate::entities::PackageId,
        identity: &crate::entities::Identity,
        action: Action,
    ) -> Result<(), CoreError> {
        crate::services::authz::authorize_listing(&self.hot, package_id, identity, action).await
    }
    /// Authorise a listing read, filing a denial as its own audit event.
    ///
    /// A denial is recorded individually, with the identity, the coordinate and
    /// the reason. It is a security event that has to be inspectable one at a
    /// time, there are few of them, and an operator asking "who was refused,
    /// and why" needs the answer rather than a count.
    ///
    /// `what` names the document in the audit-write warning: the two callers
    /// serve different listing shapes, and a failed audit write should say
    /// which one it was.
    async fn authorize_listing_audited(
        &self,
        req: &ProxyRequest,
        what: &'static str,
    ) -> Result<(), CoreError> {
        let Err(e) = self
            // `releases:list`, not `req.action`: this funnel is only reached for a
            // document that names many versions or many packages, and §4.2 gives
            // that its own verb. The handler's own action still judges the
            // artifact read that follows.
            .authorize_listing(
                &req.package_id,
                &req.identity,
                crate::entities::Action::ReleasesList,
            )
            .await
        else {
            return Ok(());
        };
        if let CoreError::AccessDenied(reason) = &e {
            super::warn_if_audit_failed(
                self.repo
                    .record_access(
                        AccessEvent::denied_metadata(
                            req.package_id.clone(),
                            req.identity.user_id.clone(),
                            req.identity.role.clone(),
                            reason.message.clone(),
                        )
                        .with_ip_ua(req.ip_address.clone(), req.user_agent.clone()),
                    )
                    .await,
                what,
            );
        }
        Err(e)
    }

    /// RFC 0051 §5.1 point 3 — the allowlist's name half for a listing of
    /// **one** package. Not inside `authorize_listing`, which also serves the
    /// whole-registry documents under placeholder names. On this path no rule
    /// chain runs, so this check is the control, not an early exit.
    fn listing_name_refusal(
        &self,
        policy: Option<&crate::services::hot_config::RegistryPolicy>,
        req: &ProxyRequest,
    ) -> Option<crate::error::Denial> {
        match crate::services::authz::judge_name_in(
            policy,
            &req.package_id,
            &req.identity,
            crate::entities::Action::ReleasesList,
        ) {
            Err(CoreError::AccessDenied(d)) => Some(d),
            _ => None,
        }
    }

    async fn authorize_listing_name_audited(
        &self,
        policy: Option<&crate::services::hot_config::RegistryPolicy>,
        req: &ProxyRequest,
        what: &'static str,
    ) -> Result<(), CoreError> {
        let Some(denial) = self.listing_name_refusal(policy, req) else {
            return Ok(());
        };
        super::warn_if_audit_failed(
            self.repo
                .record_access(
                    AccessEvent::denied_metadata(
                        req.package_id.clone(),
                        req.identity.user_id.clone(),
                        req.identity.role.clone(),
                        denial.message.clone(),
                    )
                    .with_ip_ua(req.ip_address.clone(), req.user_agent.clone())
                    .with_reason_code(Some(crate::rules::PACKAGE_NOT_ALLOWED.to_owned())),
                )
                .await,
            what,
        );
        Err(CoreError::AccessDenied(denial))
    }

    /// Serve a proxied registry's version-listing document — for npm, the
    /// packument — with blocked versions removed and artifact URLs pointed back
    /// at this proxy.
    ///
    /// The two rewrites are what make the document *this* proxy's answer rather
    /// than a copy of the upstream's:
    ///
    /// - **Blocked versions are stripped** and `dist-tags.latest` recomputed, so
    ///   a resolver asking for `latest` or a range never selects a version the
    ///   operator has blocked. Without this the resolver picks the blocked
    ///   version from the upstream listing and the install fails at download —
    ///   the block reads as breakage rather than policy.
    /// - **`dist.tarball` is rewritten** to this proxy's own download route.
    ///   The upstream document points at the upstream CDN; served unchanged it
    ///   would route every download around the proxy, past its cache, its audit
    ///   trail and the download-time gate that is the block's other half.
    ///
    /// Only RBAC is evaluated here, not the whole rule chain. The chain judges a
    /// *concrete* version and still runs on the download that follows; applying
    /// it to the listing would deny the entire document because one version in
    /// it is gated, which is the opposite of letting a client resolve past that
    /// version to one it may have.
    /// Count and time a **listing** request, the way `handle` counts an artifact
    /// one.
    ///
    /// `batlehub_requests_total` and `batlehub_request_duration_seconds` were
    /// emitted only from the artifact path, so every per-registry answer they
    /// gave was about downloads alone. That is the wrong half: a listing is the
    /// request a resolver makes most, and for a registry whose listing is the
    /// *whole registry* — a RubyGems compact index, a conda `repodata.json` —
    /// it is also the expensive one (RFC 0015 §11.7). A registry serving
    /// nothing but documents recorded **no requests at all**, so anything
    /// ranking registries by cost ranked it last for free.
    ///
    /// The same two metrics rather than new ones, because they answer the same
    /// question and splitting them would make every existing dashboard wrong by
    /// omission. The `outcome` label is what tells the two apart in a query.
    async fn timed_listing<T>(
        &self,
        registry: &str,
        fut: impl std::future::Future<Output = Result<T, CoreError>>,
    ) -> Result<T, CoreError> {
        let label: Arc<str> = Arc::from(registry);
        let start = Instant::now();
        let out = fut.await;
        let outcome = match &out {
            Ok(_) => "listing",
            Err(CoreError::AccessDenied(_)) => "listing_denied",
            Err(_) => "listing_error",
        };
        super::finish_request(&label, outcome, start);
        out
    }

    /// [`Self::timed_listing`] for the entry points that answer `Ok(None)` to
    /// mean **"not this path"**.
    ///
    /// `Ok(None)` records nothing, because nothing was done: the caller goes on
    /// to take another path, which records itself. Counting both would report
    /// two listing requests for one — and conda does exactly that, trying the
    /// byte path first and falling back to the parsed one, so every conda index
    /// read would have been two rows with the time split across them.
    async fn timed_listing_opt<T>(
        &self,
        registry: &str,
        fut: impl std::future::Future<Output = Result<Option<T>, CoreError>>,
    ) -> Result<Option<T>, CoreError> {
        let start = Instant::now();
        let out = fut.await;
        let outcome = match &out {
            Ok(None) => return out,
            Ok(Some(_)) => "listing",
            Err(CoreError::AccessDenied(_)) => "listing_denied",
            Err(_) => "listing_error",
        };
        super::finish_request(&Arc::from(registry), outcome, start);
        out
    }

    pub async fn version_document(
        &self,
        req: &ProxyRequest,
        doc_kind: DocumentKind,
        public_base: &str,
    ) -> Result<VersionDocument, CoreError> {
        self.timed_listing(
            &req.package_id.registry,
            self.version_document_inner(req, doc_kind, public_base),
        )
        .await
    }

    async fn version_document_inner(
        &self,
        req: &ProxyRequest,
        doc_kind: DocumentKind,
        public_base: &str,
    ) -> Result<VersionDocument, CoreError> {
        let prelude = self.request_prelude(req).await?;
        self.authorize_listing_audited(req, "denied version document")
            .await?;
        self.authorize_listing_name_audited(
            prelude.policy.as_deref(),
            req,
            "denied version document",
        )
        .await?;

        let name = req.package_id.name.as_str();
        let mut doc = match self
            .cached_version_document(&prelude, req, name, doc_kind)
            .await
        {
            Ok(d) => d,
            // A listing an air-gapped instance does not hold is answered
            // from what it does hold (RFC 0008-bis) — through the same
            // filters below as a fetched one — and, where nothing can be
            // composed, is the other half of RFC 0008's record: the next
            // bundle needs the document as much as the bytes.
            Err(e) => match self
                .synthesised_listing(&prelude, req, name, doc_kind, public_base, &e)
                .await
            {
                Some(doc) => doc,
                None => {
                    return Err(self
                        .record_if_missing(e, &req.package_id, MissKind::Document)
                        .await)
                }
            },
        };

        let kind = prelude.client.registry_type().parse().unwrap_or_else(|_| {
            // Unreachable in practice: `registry_type()` returns the same
            // kebab-case string `RegistryKind` round-trips. Treating an unknown
            // one as `Generic` keeps the listing served and unfiltered, which is
            // the fail-open direction this whole path takes.
            tracing::warn!(
                registry_type = prelude.client.registry_type(),
                "registry client reports a type RegistryKind does not know; not filtering"
            );
            crate::entities::RegistryKind::Generic
        });
        // The blocked set is a statement about the *package*, and for one kind
        // the listing coordinate says more than that: SDKMAN's carries the
        // platform (`java/linuxx64`), and a block on a JDK must cover all of
        // them (RFC 0010 §6.2). Every other kind returns `name` unchanged.
        let blocking_name = kind.blocking_package_name(name);
        let hf_policy = match kind {
            crate::entities::RegistryKind::Huggingface => {
                self.huggingface_policy(&req.package_id.registry).await
            }
            _ => None,
        };
        let ctx = crate::services::blocking::ListingContext {
            registry: &req.package_id.registry,
            kind,
            document: doc_kind,
            package: blocking_name,
            public_base,
            huggingface: hf_policy.as_ref(),
        };

        let mut blocked = self
            .blocked_versions_for(&req.package_id.registry, blocking_name, kind)
            .await;
        // The one listing an age gate filters: `mise-versions` has no artifact
        // for the gate to fire on, so the too-young versions are hidden from the
        // list instead (RFC 0043 §11, decision 2).
        if kind == crate::entities::RegistryKind::MiseVersions {
            let gate = prelude.policy.as_ref().and_then(|p| {
                p.rules
                    .iter()
                    .find_map(|r| r.listing_age_gate(&req.identity))
            });
            if let (Some(gate), Some(body)) = (gate, doc.body.as_text()) {
                blocked.extend(crate::services::protocols::mise_versions::younger_than(
                    body,
                    gate,
                    chrono::Utc::now(),
                ));
            }
        }

        // `mise-java` rows carry `created_at`: a too-young build leaves the
        // document, so mise never picks a version the download would refuse
        // (RFC 0048 §5.2).
        let mut too_young = 0;
        if kind == crate::entities::RegistryKind::MiseJava {
            let gate = prelude.policy.as_ref().and_then(|p| {
                p.rules
                    .iter()
                    .find_map(|r| r.listing_age_gate(&req.identity))
            });
            if let (Some(gate), Some(body)) = (gate, doc.body.as_json()) {
                let young = crate::services::protocols::mise_java::younger_than(
                    body,
                    gate,
                    chrono::Utc::now(),
                );
                too_young = young.len();
                blocked.extend(young);
            }
        }

        let removed = crate::services::blocking::dispatch(&ctx, &mut doc, &blocked);
        crate::services::blocking::rewrite_urls(&ctx, &mut doc);
        if kind == crate::entities::RegistryKind::MiseJava {
            crate::services::protocols::mise_java::record_served(
                &req.package_id.registry,
                name,
                &doc,
                removed.len(),
                too_young,
            );
        }

        // An allowed listing is counted, not filed. `StatsRollupService` turns
        // this into one durable row per registry per hour, so a `cargo build`
        // over a 400-crate graph moves a counter 400 times and writes nothing.
        // What that gives up is per-package and per-identity attribution for
        // *allowed* listing reads; "who downloaded this artifact" and "who was
        // refused" both keep their own rows.
        self.metrics.record_listing_read(&req.package_id.registry);

        Ok(doc)
    }

    /// RFC 0008-bis §5.1: a listing this instance holds no document for,
    /// composed from the versions it does hold. `None` — the `503` of RFC
    /// 0008 — unless the miss is the offline client's, the mode is on with
    /// synthesis, something is held, and the kind has a shape to render.
    async fn synthesised_listing(
        &self,
        prelude: &RequestPrelude,
        req: &ProxyRequest,
        name: &str,
        doc_kind: DocumentKind,
        public_base: &str,
        error: &CoreError,
    ) -> Option<VersionDocument> {
        if !matches!(error, CoreError::ContentUnavailable { .. }) {
            return None;
        }
        if !self.hot.read().await.air_gap.synthesises_listings() {
            return None;
        }
        let kind: crate::entities::RegistryKind = prelude.client.registry_type().parse().ok()?;
        if crate::services::listing_synthesis::is_registry_wide(kind, doc_kind) {
            let held = crate::services::listing_synthesis::held_registry(
                self.artifact_meta.as_ref(),
                self.cache.as_ref(),
                &req.package_id.registry,
            )
            .await;
            let doc =
                crate::services::listing_synthesis::render_registry(kind, doc_kind, name, &held)?;
            tracing::info!(
                registry = %req.package_id.registry,
                document = %doc_kind.as_str(),
                held = held.len(),
                "air gap: registry-wide listing synthesised from the held set"
            );
            return Some(doc);
        }
        let held = crate::services::listing_synthesis::held_versions_of(
            self.artifact_meta.as_ref(),
            self.cache.as_ref(),
            &req.package_id.registry,
            &crate::services::listing_synthesis::package_names_for(kind, name),
        )
        .await;
        let doc =
            crate::services::listing_synthesis::render(kind, doc_kind, name, &held, public_base)?;
        tracing::info!(
            registry = %req.package_id.registry,
            package = %name,
            document = %doc_kind.as_str(),
            held = held.len(),
            "air gap: listing synthesised from the held set"
        );
        Some(doc)
    }

    /// RFC 0008-bis §4.3: a document about one version, on a route that
    /// streams bytes — a forge release by tag (the document a pinned `mise
    /// install` asks for first, §13.1), Go's `@v/{v}.info` — composed from
    /// the held set.
    ///
    /// The resolved path failed before its rules ran, so they run here on a
    /// minimal metadata for the coordinate — the grant check, the block
    /// list, the registry's rule chain — and a refusal is a refusal, not a
    /// listing. The URLs are left for the handler to point home, as it does
    /// for the forge's own document.
    async fn synthesised_artifact_document(
        &self,
        coordinate: &crate::entities::PackageId,
        identity: &crate::entities::Identity,
        action: Action,
        error: &CoreError,
    ) -> Option<ProxyResponse> {
        if !matches!(error, CoreError::ContentUnavailable { .. }) {
            return None;
        }
        let (kind, policy) = {
            let hot = self.hot.read().await;
            if !hot.air_gap.synthesises_listings() {
                return None;
            }
            let client = hot.registries.get(&coordinate.registry)?;
            let kind: crate::entities::RegistryKind = client.registry_type().parse().ok()?;
            (
                kind,
                crate::services::authz::policy_in(&hot, &coordinate.registry, &coordinate.name),
            )
        };
        if !crate::services::listing_synthesis::is_document_by_version(
            kind,
            &coordinate.version,
            coordinate.artifact.as_deref(),
        ) {
            return None;
        }
        let held = crate::services::listing_synthesis::held_versions(
            self.artifact_meta.as_ref(),
            self.cache.as_ref(),
            &coordinate.registry,
            &coordinate.name,
        )
        .await;
        let doc = crate::services::listing_synthesis::render_artifact_document(
            kind,
            &coordinate.name,
            &coordinate.version,
            &held,
            "",
        )?;
        if let Err(e) =
            crate::services::authz::authorize_grants_public(&self.hot, coordinate, identity, action)
                .await
        {
            return Some(ProxyResponse::Denied {
                credential: matches!(&e, CoreError::AccessDenied(d) if d.credential),
                reason: e.to_string(),
                verdict: None,
            });
        }
        if let Some(reason) = self.blocked_reason(coordinate).await {
            return Some(ProxyResponse::Denied {
                reason,
                verdict: None,
                credential: false,
            });
        }
        let metadata = crate::entities::PackageMetadata::minimal(
            coordinate.clone(),
            serde_json::json!({ "tag_name": coordinate.version, "synthesised": true }),
        );
        let empty: Vec<Box<dyn crate::rules::Rule>> = vec![];
        let rules = policy
            .as_ref()
            .map(|p| p.rules.as_slice())
            .unwrap_or(empty.as_slice());
        let ctx = RuleContext {
            identity,
            package: &metadata,
            action,
            cache_entry: None,
            requested_version: Some(&coordinate.version),
        };
        let (decision, verdict) = crate::services::verdict::with_request_verdict(async {
            evaluate_chain(&self.hot, rules, coordinate, &ctx).await.0
        })
        .await;
        if let RuleDecision::Deny { reason } = decision {
            return Some(ProxyResponse::Denied {
                reason,
                verdict: verdict.map(Box::new),
                credential: false,
            });
        }
        tracing::info!(
            registry = %coordinate.registry,
            package = %coordinate.name,
            version = %coordinate.version,
            held = doc.synthesised.unwrap_or(0),
            "air gap: by-version document composed from the held set"
        );
        Some(ProxyResponse::Document(doc))
    }

    /// One package's blocked versions, normalised for its protocol, **failing
    /// open**.
    ///
    /// A repository error logs a warning and returns an empty set, matching
    /// `BlockListRule` and the local path's `filter_blocked`: a database blip
    /// should degrade to showing more versions than intended, never to
    /// reporting every package as empty. The download gate re-checks the
    /// concrete coordinate on every request and denies as soon as the store
    /// recovers, so no failure mode here makes blocked *bytes* retrievable.
    ///
    /// Public because JetBrains Marketplace renders three listing documents
    /// from one intermediate version list rather than from a fetched document,
    /// so its handler filters at that chokepoint instead of going through
    /// [`Self::version_document`].
    /// The channel-manifest components a registry never serves (RFC 0024 §4.1).
    ///
    /// Read on every manifest request rather than baked into the registry
    /// client, so a reload takes effect on the next request instead of when the
    /// cached upstream document expires. Empty for every kind but `rustup`.
    pub async fn deny_components(&self, registry: &str) -> Vec<String> {
        self.hot
            .read()
            .await
            .deny_components
            .get(registry)
            .cloned()
            .unwrap_or_default()
    }

    /// A `huggingface` registry's resolved policy (RFC 0058 §6.1), read per
    /// request — `deny_components`' rule. `None` for any other kind.
    pub async fn huggingface_policy(
        &self,
        registry: &str,
    ) -> Option<crate::entities::HuggingfacePolicy> {
        self.hot.read().await.huggingface.get(registry).cloned()
    }

    /// When this package's newest block was written (RFC 0031 §4.4).
    ///
    /// Read only by the galaxy collection document, whose `updated_at` is
    /// served as `max(upstream, newest blocked_at)` — the field
    /// `get_collection_versions` re-reads uncached on every resolve to decide
    /// whether its day-old copy of the versions list is still good.
    ///
    /// Fails open like everything else on this path: a store error is `None`,
    /// which serves upstream's own timestamp rather than an invented one.
    /// How much of the v1 role surface a `galaxy` registry serves
    /// (RFC 0031 §4.4).
    ///
    /// Read on every role request rather than baked into the registry client,
    /// so a reload takes effect on the next request — `deny_components`' rule,
    /// one kind over. `proxy` for a registry that set nothing, which is the
    /// documented default.
    pub async fn galaxy_roles(
        &self,
        registry: &str,
    ) -> crate::services::protocols::galaxy::GalaxyRoleMode {
        self.hot
            .read()
            .await
            .galaxy_roles
            .get(registry)
            .copied()
            .unwrap_or_default()
    }

    /// What an `oci://` entry of this `helm` registry's index becomes
    /// (RFC 0029 §4.4) — `galaxy_roles`' rule: read per request, `drop` when
    /// unset.
    pub async fn helm_oci_entries(
        &self,
        registry: &str,
    ) -> crate::services::protocols::helm::OciEntries {
        self.hot
            .read()
            .await
            .helm_oci_entries
            .get(registry)
            .copied()
            .unwrap_or_default()
    }

    /// How this hybrid `helm` registry composes a local chart with the
    /// upstream one of its name — read per request, `chart` when unset.
    pub async fn helm_hybrid_merge(
        &self,
        registry: &str,
    ) -> crate::services::protocols::helm::HybridMerge {
        self.hot
            .read()
            .await
            .helm_hybrid_merge
            .get(registry)
            .copied()
            .unwrap_or_default()
    }

    /// This `nix` registry's narinfo signing key, if it has one.
    ///
    /// Read from `HotConfig` on each use rather than held, so a rotated key
    /// takes effect on the next publish — `deny_components`' rule. `None` is a
    /// legitimate configuration: the registry then serves what it hosts
    /// unsigned, which every client running Nix's default `require-sigs = true`
    /// refuses, and the reload warning says so.
    pub async fn nix_signing_key(
        &self,
        registry: &str,
    ) -> Option<Arc<crate::services::protocols::nix::NixSigningKey>> {
        self.hot.read().await.nix_signing.get(registry).cloned()
    }

    /// Whether this `nix` registry refuses to relay a narinfo with no `Sig:`
    /// at all (RFC 0028 §4.1).
    ///
    /// Read on every narinfo relay rather than baked into the registry client,
    /// so a reload takes effect on the next request — `deny_components`' and
    /// `galaxy_roles`' rule. `false` for a registry that set nothing, which is
    /// the documented default: a content-addressed path legitimately carries no
    /// signature, and the client's own `require-sigs` is the check that
    /// protects its store.
    pub async fn nix_requires_upstream_sigs(&self, registry: &str) -> bool {
        self.hot
            .read()
            .await
            .nix_require_upstream_sigs
            .contains(registry)
    }

    pub async fn blocked_changed_at(
        &self,
        registry: &str,
        package: &str,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        match self.repo.blocked_changed_at(registry, package).await {
            Ok(at) => at,
            Err(e) => {
                tracing::warn!(
                    registry = %registry,
                    package = %package,
                    error = %e,
                    "failed to read when this package was blocked; serving the upstream timestamp"
                );
                None
            }
        }
    }

    pub async fn blocked_versions_for(
        &self,
        registry: &str,
        package: &str,
        kind: crate::entities::RegistryKind,
    ) -> crate::services::blocking::BlockedVersions {
        let mut versions = self
            .repo
            .blocked_versions(registry, package)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(
                    registry = %registry,
                    package = %package,
                    error = %e,
                    "failed to load blocked versions for listing, failing open"
                );
                Vec::new()
            });
        versions.extend(self.held_versions_for(registry, package).await);
        crate::services::blocking::BlockedVersions::new(kind, versions)
    }

    /// What a `mise-versions` registry hides from the python-build-standalone
    /// index: the blocked versions of `python` and the `release_age_gate`
    /// `identity` does not bypass (RFC 0043 decision 3), for
    /// [`crate::services::blocking::mise_versions::strip_precompiled_index`].
    pub async fn mise_precompiled_hides(
        &self,
        registry: &str,
        identity: &crate::entities::Identity,
    ) -> (
        crate::services::blocking::BlockedVersions,
        Option<crate::rules::ListingAgeGate>,
    ) {
        const PACKAGE: &str = "python";
        let policy = {
            let hot = self.hot.read().await;
            crate::services::authz::policy_in(&hot, registry, PACKAGE)
        };
        let gate = policy
            .as_ref()
            .and_then(|p| p.rules.iter().find_map(|r| r.listing_age_gate(identity)));
        let blocked = self
            .blocked_versions_for(
                registry,
                PACKAGE,
                crate::entities::RegistryKind::MiseVersions,
            )
            .await;
        (blocked, gate)
    }

    /// The versions a security verdict keeps out of the listings (RFC 0018
    /// §4.2 *Listings*), hidden **by the same mechanism as a block** — so
    /// cargo marks them `yanked`, conda drops them from the channel summary,
    /// and every per-registry caveat of RFC 0006 applies unchanged.
    ///
    /// Empty for a registry without `[security]`, and empty on a store error:
    /// a listing fails open like a block does, because the download gate
    /// re-checks the concrete coordinate on every request and no failure here
    /// makes held bytes retrievable.
    async fn held_versions_for(&self, registry: &str, package: &str) -> Vec<String> {
        let (verdicts, mode) = {
            let hot = self.hot.read().await;
            let Some(policy) = hot.security.get(registry) else {
                return Vec::new();
            };
            (hot.verdicts.clone(), policy.mode)
        };
        let Some(verdicts) = verdicts else {
            return Vec::new();
        };
        let now = chrono::Utc::now();
        // Judged under the registry's *current* mode, not the one the row
        // was written under: a `denied` from before a flip to `warn` must
        // not keep hiding a version the gate would now serve (see
        // `Verdict::hides_from_listings_under`).
        match verdicts.list_for_package(registry, package).await {
            Ok(rows) => rows
                .into_iter()
                .filter(|v| v.hides_from_listings_under(now, mode))
                .map(|v| v.package.version)
                .collect(),
            Err(e) => {
                tracing::warn!(
                    registry = %registry,
                    package = %package,
                    error = %e,
                    "failed to load verdicts for listing, failing open"
                );
                Vec::new()
            }
        }
    }

    /// The blocked `(package, version)` set for a whole registry, behind a
    /// short-lived snapshot.
    ///
    /// **The one place in this design where a block is not effective on the very
    /// next request.** Every other path reads the blocked set through on each
    /// request; this one cannot, because a multi-package index —
    /// `repodata.json` for a busy conda channel is tens of megabytes — is
    /// fetched on every `conda install`, and re-querying per request would put
    /// the whole channel's block list on that path.
    ///
    /// Thirty seconds is short enough that nobody waits on it during an
    /// incident and long enough to collapse a burst of installs into one query.
    /// The delay is documented in the admin guide rather than left to be
    /// discovered, because an undocumented delay is indistinguishable from a
    /// block that did not work.
    ///
    /// The snapshot lives in the metadata cache rather than in a process-local
    /// map, so a Redis-backed deployment shares one query across replicas
    /// instead of one per replica.
    /// The fingerprint of this registry's current blocked-set snapshot.
    ///
    /// For a caller that caches something *derived* from a filtered
    /// multi-package document — conda's compressed `repodata.json` — and needs
    /// the derived entry to change when the blocks do. Reads the same snapshot
    /// the filter uses, so the two cannot disagree about what is blocked.
    /// The registry-wide blocked set, for callers outside the listing path.
    ///
    /// Search needs it: a result page names many packages, so a per-package
    /// query would be one query per hit.
    pub async fn blocked_in_registry_snapshot_public(
        &self,
        registry: &str,
        kind: crate::entities::RegistryKind,
    ) -> crate::services::blocking::MultiPackageBlocks {
        self.blocked_in_registry_snapshot(registry, kind).await
    }

    pub async fn blocked_snapshot_fingerprint(
        &self,
        registry: &str,
        kind: crate::entities::RegistryKind,
    ) -> String {
        self.blocked_in_registry_snapshot(registry, kind)
            .await
            .fingerprint()
    }

    /// Resolve a coordinate that names a release by an alias onto the canonical
    /// one, or leave it alone.
    ///
    /// The web layer calls this *before* it renders or proxies anything, so a
    /// request that arrived under a second spelling is answered under the
    /// coordinate this instance publishes, blocks and caches by — see
    /// [`crate::ports::RegistryClient::canonical_coordinate`] for why the
    /// alternative (passing the alias through) is a block-list bypass rather
    /// than a convenience.
    ///
    /// Cached, because an alias is a fact about an upstream release that does
    /// not change: an `installPlugins` run asks for the same pair twice, once
    /// for the blob and once for the archive, and the mapping costs an upstream
    /// call to learn.
    pub async fn canonical_coordinate(
        &self,
        pkg: &crate::entities::PackageId,
    ) -> Result<Option<crate::entities::PackageId>, CoreError> {
        const ALIAS_TTL: std::time::Duration = std::time::Duration::from_secs(3600);
        let key = format!("alias:{}", pkg.cache_key());

        if let Ok(Some(entry)) = self.cache.get(&key).await {
            if let Ok(id) = serde_json::from_value(entry.metadata.extra) {
                return Ok(Some(id));
            }
        }

        let client = {
            let hot = self.hot.read().await;
            match hot.registries.get(&pkg.registry) {
                // Unknown registry: the caller's own guard answers that with the
                // right error, so nothing is said here.
                None => return Ok(None),
                Some(client) => Arc::clone(client),
            }
        };
        let resolved = client.canonical_coordinate(pkg).await?;

        // Only a resolved alias is worth a cache entry. "Already canonical" is
        // the answer for every coordinate of every other kind, and a client
        // reaches it without any I/O at all — caching that would turn one cache
        // write per request into the cost of the feature.
        let Some(id) = resolved else {
            return Ok(None);
        };

        let entry = crate::ports::CacheEntry {
            metadata: crate::entities::PackageMetadata {
                id: pkg.clone(),
                published_at: None,
                download_url: None,
                checksum: None,
                is_signed: None,
                extra: serde_json::to_value(&id).unwrap_or(serde_json::Value::Null),
                cache_control: None,
            },
            cached_at: chrono::Utc::now(),
            expires_at: None,
        };
        if let Err(e) = self.cache.set(&key, entry, Some(ALIAS_TTL)).await {
            tracing::warn!(key = %key, error = %e, "caching the coordinate alias failed");
        }

        Ok(Some(id))
    }

    async fn blocked_in_registry_snapshot(
        &self,
        registry: &str,
        kind: crate::entities::RegistryKind,
    ) -> crate::services::blocking::MultiPackageBlocks {
        const SNAPSHOT_TTL: std::time::Duration = std::time::Duration::from_secs(30);
        let key = format!("blocks:{registry}");

        if let Ok(Some(entry)) = self.cache.get(&key).await {
            if let Ok(pairs) = serde_json::from_value::<Vec<(String, String)>>(entry.metadata.extra)
            {
                return crate::services::blocking::MultiPackageBlocks::new(kind, pairs);
            }
        }

        let pairs = match self.repo.blocked_in_registry(registry).await {
            Ok(p) => p,
            Err(e) => {
                // Fail open, as everywhere else on this path.
                tracing::warn!(
                    registry = %registry,
                    error = %e,
                    "failed to load the registry's blocked set, serving the index unfiltered"
                );
                return crate::services::blocking::MultiPackageBlocks::new(kind, Vec::new());
            }
        };

        let entry = crate::ports::CacheEntry {
            metadata: crate::entities::PackageMetadata {
                id: crate::entities::PackageId::new(registry, "__blocks__", "__snapshot__"),
                published_at: None,
                download_url: None,
                checksum: None,
                is_signed: None,
                extra: serde_json::to_value(&pairs).unwrap_or(serde_json::Value::Null),
                cache_control: None,
            },
            cached_at: chrono::Utc::now(),
            expires_at: None,
        };
        if let Err(e) = self.cache.set(&key, entry, Some(SNAPSHOT_TTL)).await {
            tracing::warn!(key = %key, error = %e, "caching the blocked-set snapshot failed");
        }

        crate::services::blocking::MultiPackageBlocks::new(kind, pairs)
    }

    /// Does this registry block anything at all?
    ///
    /// The 30-second snapshot the listing filter uses, asked as a yes/no. For
    /// callers that must refuse to serve a document they cannot filter — conda's
    /// sharded index is msgpack, and nothing here can take a package out of it,
    /// so a registry with blocks serves no shards and the client falls back to
    /// the `repodata.json` this proxy *can* filter.
    pub async fn registry_blocks_anything(
        &self,
        registry: &str,
        kind: crate::entities::RegistryKind,
    ) -> bool {
        !self
            .blocked_in_registry_snapshot(registry, kind)
            .await
            .is_empty()
    }

    /// The upstream channel index, **unparsed**, when there is nothing to take
    /// out of it.
    ///
    /// Same gate as [`Self::multi_package_document`] — the prelude and the
    /// audited listing authorisation run first and identically, because this
    /// answers the same request with the same bytes and must not be a way round
    /// either. What differs is everything after: no parse, no
    /// `serde_json::Value`, no re-serialisation, so peak memory is one chunk
    /// rather than several GB (`conda-forge/linux-64/repodata.json` is 424 MiB,
    /// and a `Value` of it is the reason that request used to take 11 GB and
    /// time out).
    ///
    /// `Ok(None)` means "not this path": something is blocked in this registry,
    /// the kind has no byte path, or the caller wants a document rewritten. The
    /// caller then takes [`Self::multi_package_document`], which is unchanged —
    /// including its stale-serving and its air-gapped composition, both of which
    /// need the parsed document.
    ///
    /// The blocked set is the same 30-second snapshot the filter uses
    /// ([`Self::blocked_in_registry_snapshot`]), so the window in which a
    /// just-blocked package can still be served is the one that already existed
    /// and is documented; this adds none of its own.
    pub async fn multi_package_document_stream(
        &self,
        req: &ProxyRequest,
        doc_kind: DocumentKind,
        accept: &[crate::ports::DocumentEncoding],
    ) -> Result<Option<StreamedIndex>, CoreError> {
        self.timed_listing_opt(
            &req.package_id.registry,
            self.multi_package_document_stream_inner(req, doc_kind, accept),
        )
        .await
    }

    async fn multi_package_document_stream_inner(
        &self,
        req: &ProxyRequest,
        doc_kind: DocumentKind,
        accept: &[crate::ports::DocumentEncoding],
    ) -> Result<Option<StreamedIndex>, CoreError> {
        let prelude = self.request_prelude(req).await?;
        self.authorize_listing_audited(req, "denied multi-package index")
            .await?;

        let kind = prelude
            .client
            .registry_type()
            .parse()
            .unwrap_or(crate::entities::RegistryKind::Generic);
        let blocked = self
            .blocked_in_registry_snapshot(&req.package_id.registry, kind)
            .await;

        // When something has to come out, the transfer encoding is this
        // service's choice rather than the caller's: the bytes are going to be
        // decoded and re-encoded anyway, so they may as well cross the network
        // small. 55 MiB against 424 MiB on conda-forge's biggest subdir.
        let filtering = !blocked.is_empty();
        let accept: &[crate::ports::DocumentEncoding] = if filtering {
            &[
                crate::ports::DocumentEncoding::Zstd,
                crate::ports::DocumentEncoding::Identity,
            ]
        } else {
            accept
        };

        let name = req.package_id.name.as_str();
        let Some(doc) = prelude
            .client
            .fetch_version_document_stream(name, doc_kind, accept)
            .await?
        else {
            return Ok(None);
        };
        self.metrics.record_listing_read(&req.package_id.registry);

        Ok(Some(if filtering {
            StreamedIndex::Filter { doc, blocked }
        } else {
            StreamedIndex::AsIs(doc)
        }))
    }

    /// Answer "does this index exist, and how big is it" without fetching it.
    ///
    /// Same gate as the two paths that serve the document, because a `HEAD` that
    /// tells an unauthorised caller a channel exists has told them something.
    ///
    /// `Ok(None)` means the kind cannot answer cheaply and the caller should
    /// fall back to fetching — which is what every kind but conda does, and what
    /// conda itself did for every probe until this existed: micromamba sends a
    /// `HEAD` per subdir per encoding before it fetches anything, and each one
    /// used to pull 57 MiB upstream and throw it away.
    ///
    /// Not answered from the blocked set: a filtered index still *exists*, and
    /// its length is the only thing a probe can no longer promise — so the
    /// caller drops the length when it must filter.
    pub async fn multi_package_document_probe(
        &self,
        req: &ProxyRequest,
        doc_kind: DocumentKind,
        accept: &[crate::ports::DocumentEncoding],
    ) -> Result<Option<crate::ports::DocumentProbe>, CoreError> {
        self.timed_listing_opt(
            &req.package_id.registry,
            self.multi_package_document_probe_inner(req, doc_kind, accept),
        )
        .await
    }

    async fn multi_package_document_probe_inner(
        &self,
        req: &ProxyRequest,
        doc_kind: DocumentKind,
        accept: &[crate::ports::DocumentEncoding],
    ) -> Result<Option<crate::ports::DocumentProbe>, CoreError> {
        let prelude = self.request_prelude(req).await?;
        self.authorize_listing_audited(req, "denied multi-package index")
            .await?;
        let Some(mut probe) = prelude
            .client
            .probe_version_document(req.package_id.name.as_str(), doc_kind, accept)
            .await?
        else {
            return Ok(None);
        };

        // A filtered index still exists, so the probe stands — but it is not the
        // document upstream just described, so the length, the etag and the
        // modification date are dropped rather than relayed. A probe that
        // promises the wrong length is worse than one that promises none.
        let kind = prelude
            .client
            .registry_type()
            .parse()
            .unwrap_or(crate::entities::RegistryKind::Generic);
        if !self
            .blocked_in_registry_snapshot(&req.package_id.registry, kind)
            .await
            .is_empty()
        {
            probe.content_length = None;
            probe.etag = None;
            probe.last_modified = None;
        }
        Ok(Some(probe))
    }

    /// Serve a **multi-package** index — conda's `repodata.json` — with blocked
    /// packages removed.
    ///
    /// The sibling of [`Self::version_document`] for the listings that describe
    /// a whole channel rather than one package. Same authorisation, same audit
    /// treatment, same fail-open; what differs is the shape of the blocked set
    /// (see [`Self::blocked_in_registry_snapshot`]) and therefore its freshness.
    pub async fn multi_package_document(
        &self,
        req: &ProxyRequest,
        doc_kind: DocumentKind,
        public_base: &str,
    ) -> Result<VersionDocument, CoreError> {
        self.timed_listing(
            &req.package_id.registry,
            self.multi_package_document_inner(req, doc_kind, public_base),
        )
        .await
    }

    async fn multi_package_document_inner(
        &self,
        req: &ProxyRequest,
        doc_kind: DocumentKind,
        public_base: &str,
    ) -> Result<VersionDocument, CoreError> {
        let prelude = self.request_prelude(req).await?;
        self.authorize_listing_audited(req, "denied multi-package index")
            .await?;

        let name = req.package_id.name.as_str();
        // A registry-wide listing an air-gapped instance does not hold is
        // composed from everything it holds (RFC 0008-bis §13.6) — a conda
        // subdir's `repodata.json` — and, where nothing can be, is RFC
        // 0008's recorded miss, as for a per-package listing.
        let mut doc = match self
            .cached_version_document(&prelude, req, name, doc_kind)
            .await
        {
            Ok(d) => d,
            Err(e) => match self
                .synthesised_listing(&prelude, req, name, doc_kind, public_base, &e)
                .await
            {
                Some(doc) => doc,
                None => {
                    return Err(self
                        .record_if_missing(e, &req.package_id, MissKind::Document)
                        .await)
                }
            },
        };

        let kind = prelude
            .client
            .registry_type()
            .parse()
            .unwrap_or(crate::entities::RegistryKind::Generic);
        let ctx = crate::services::blocking::ListingContext {
            registry: &req.package_id.registry,
            kind,
            document: doc_kind,
            package: name,
            public_base,
            // A whole-registry index: no huggingface document is one.
            huggingface: None,
        };

        let blocked = self
            .blocked_in_registry_snapshot(&req.package_id.registry, kind)
            .await;
        crate::services::blocking::dispatch_multi(&ctx, &mut doc, &blocked);

        self.metrics.record_listing_read(&req.package_id.registry);
        Ok(doc)
    }

    /// The upstream version document, from the metadata cache when fresh.
    ///
    /// What is cached is the document **as the upstream sent it** — before
    /// blocks are applied and before tarball URLs are rewritten. Both of those
    /// must vary per request, and caching them would be wrong in two distinct
    /// ways:
    ///
    /// - A cached *filtered* document would keep serving a version for the rest
    ///   of the TTL after an operator blocked it. Blocks have to take effect on
    ///   the next request, not eventually.
    /// - A cached *rewritten* document would pin one ingress. The same registry
    ///   is reachable at `npm.acme.io` and at `hub.example.com/proxy/npm1`, and
    ///   whichever host warmed the cache would hand its own URLs to clients of
    ///   the other.
    ///
    /// On an upstream failure a stale entry is served when the registry's policy
    /// allows it, matching `resolve_metadata_cached`: an upstream outage should
    /// degrade to slightly old version lists, not to a broken registry.
    /// `pub(super)` so the console's discovery read can reuse the three rungs
    /// rather than inventing a second cache policy for the same document
    /// (RFC 0007 §5.5). Still not public: nothing outside `ProxyService` gets
    /// to fetch a listing document without going through a path that gates it.
    pub(super) async fn cached_version_document(
        &self,
        prelude: &RequestPrelude,
        req: &ProxyRequest,
        name: &str,
        doc_kind: DocumentKind,
    ) -> Result<VersionDocument, CoreError> {
        // Distinct from the `meta:` namespace: that key holds a `PackageMetadata`
        // for one version, this holds a whole package's upstream document.
        //
        // `doc_kind` is part of the key because a registry can have more than
        // one listing for the same name — NuGet's flat index and its
        // registration page, RubyGems' versions list and its gem document. Keyed
        // by name alone they collide, and one is served under the other's URL.
        let key = super::version_document_key(&req.package_id.registry, doc_kind, name);

        // `get` returns only entries the store still considers fresh, so freshness
        // is the store's job here exactly as it is in `resolve_metadata_cached` —
        // hence `expires_at: None` below rather than a second, independently
        // clocked expiry that could disagree with the backing store's own.
        if let Ok(Some(entry)) = self.cache.get(&key).await {
            if let Some(doc) = decode_cached_document(&key, entry.metadata.extra) {
                return Ok(doc);
            }
        }

        match prelude.client.fetch_version_document(name, doc_kind).await {
            Ok(doc) => {
                let encoded = serde_json::to_value(&doc).unwrap_or(serde_json::Value::Null);
                let entry = crate::ports::CacheEntry {
                    metadata: crate::entities::PackageMetadata {
                        id: req.package_id.clone(),
                        published_at: None,
                        download_url: None,
                        checksum: None,
                        is_signed: None,
                        extra: encoded,
                        cache_control: None,
                    },
                    cached_at: chrono::Utc::now(),
                    expires_at: None,
                };
                if let Err(e) = self.cache.set(&key, entry, prelude.ttl).await {
                    tracing::warn!(key = %key, error = %e, "caching version document failed");
                }
                Ok(doc)
            }
            Err(e) => {
                let serve_stale = prelude
                    .policy
                    .as_ref()
                    .map(|p| p.serve_stale_metadata)
                    .unwrap_or(false);
                if serve_stale {
                    if let Ok(Some(stale)) = self.cache.get_stale(&key).await {
                        if let Some(doc) = decode_cached_document(&key, stale.metadata.extra) {
                            tracing::warn!(
                                key = %key,
                                error = %e,
                                "upstream version document unavailable, serving stale"
                            );
                            return Ok(doc);
                        }
                    }
                }
                Err(e)
            }
        }
    }
}

/// Read a cached [`VersionDocument`] back out of the metadata cache's untyped
/// `extra` field.
///
/// `None` on anything that does not deserialize, which is treated as a miss.
/// The realistic cause is an entry written by an older build under a key shape
/// this one reuses; refetching is cheap and correct, where trusting a partially
/// understood document is neither.
fn decode_cached_document(key: &str, extra: serde_json::Value) -> Option<VersionDocument> {
    match serde_json::from_value(extra) {
        Ok(doc) => Some(doc),
        Err(e) => {
            tracing::debug!(key = %key, error = %e, "cached version document unreadable, refetching");
            None
        }
    }
}

/// What [`ProxyService::deny`] records and answers with.
struct Refusal {
    reason: String,
    /// The stable reason code `why --last` shows.
    code: Option<String>,
    verdict: Option<Box<crate::entities::Verdict>>,
    /// A credential might lift it (a grant refusal), as against a rule's.
    credential: bool,
}
