use std::sync::Arc;

use actix_web::{get, post, web, Responder};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use batlehub_core::{
    entities::{PackageFilter, PackageId, PackageStatus},
    services::pulls::pullability::{
        Answer, Cause, CauseState, Headline, Pullability, PullabilityService, Scope,
    },
    services::{AdminService, LocalRegistryService, ProxyService},
};

use crate::{error::AppError, extractors::AuthIdentity, RegistryHostMap};

#[derive(Deserialize, IntoParams)]
pub struct PackageQuery {
    pub registry: Option<String>,
    pub name: Option<String>,
    /// Only blocked versions, filtered before the page is cut
    #[serde(default)]
    pub blocked: bool,
    #[serde(default)]
    pub page: u64,
    #[serde(default = "default_per_page")]
    pub per_page: u64,
}

fn default_per_page() -> u64 {
    50
}

#[derive(Serialize, ToSchema)]
pub struct PackageListResponse {
    pub items: Vec<PackageSummaryDto>,
    pub total: usize,
    pub page: u64,
    pub per_page: u64,
}

#[derive(Serialize, ToSchema)]
pub struct PackageSummaryDto {
    pub registry: String,
    pub name: String,
    pub version: String,
    pub artifact: Option<String>,
    pub status: PackageStatusDto,
    pub access_count: u64,
    /// More downloads than `access_count` says: it stopped counting there.
    pub access_count_capped: bool,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum PackageStatusDto {
    Available,
    Blocked { reason: String },
}

/// List packages visible to the current user.
///
/// Only packages from registries the caller's role can access are returned.
/// Blocked packages are shown with their block reason.
#[utoipa::path(
    get,
    path = "/api/v1/packages",
    operation_id = "list_visible_packages",
    tag = "front-office",
    params(PackageQuery),
    responses(
        (status = 200, description = "Package listing", body = PackageListResponse),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/packages")]
pub async fn list_packages(
    query: web::Query<PackageQuery>,
    identity: AuthIdentity,
    admin_svc: web::Data<Arc<AdminService>>,
    access: web::Data<crate::AccessConfigLock>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
    registry_map: web::Data<crate::RegistryMap>,
    // Optional: an app without a local registry service has no read set to
    // apply, and the extractor would otherwise refuse the request outright.
    local_svc: Option<web::Data<Arc<LocalRegistryService>>>,
) -> Result<impl Responder, AppError> {
    let accessible =
        crate::access::visible_registries(&access, &hot, &registry_map, &identity).await;

    // An empty accessible set is **nothing**, not "no restriction".
    //
    // `PackageFilter::registries` is a scope, and every implementation of it
    // reads an empty vector as unfiltered: `prepare_registries_param` binds
    // `NULL` and the SQL is `$7::text[] IS NULL OR ps.registry = ANY($7)`
    // (`db/packages/crud.rs`), the in-memory repository is
    // `filter.registries.is_empty() || contains(…)`. That overload is load-
    // bearing — the branch below deliberately passes `vec![]` to mean "no list
    // restriction" once `query.registry` has been checked — so a caller who can
    // reach *no* registry produced the same empty vector and was handed the
    // entire catalogue by the endpoint whose whole job is to scope it.
    //
    // Refused here, before the scope is built, rather than by teaching four
    // repositories to tell "all" from "none" apart. Mirrors the identical guard
    // in `explore/list.rs`, which is the same trap on the sibling endpoint.
    let denied_everywhere = accessible.is_empty();
    let named_registry_denied = query
        .registry
        .as_ref()
        .is_some_and(|reg| !accessible.contains(reg));
    if denied_everywhere || named_registry_denied {
        return Ok(web::Json(PackageListResponse {
            items: vec![],
            total: 0,
            page: query.page,
            per_page: query.per_page,
        }));
    }

    // When no specific registry is requested, restrict to accessible registries at the DB level
    // so that pagination and the total count are accurate.
    let registries = if query.registry.is_none() {
        accessible.into_iter().collect()
    } else {
        vec![]
    };

    // Registry access is the coarse gate; this is the per-package one. A local
    // download writes a `package_statuses` row, so without it a `team`/`internal`
    // package's name and version are listed to callers its download refuses —
    // the same leak `explore/list.rs` closes with the same viewer.
    let viewer = Some(crate::handlers::explore_viewer_for(&identity));
    // The grant tier's per-package gate, applied by the query (TD-0007 M1).
    let readable = match &local_svc {
        Some(local_svc) => {
            let in_scope: Vec<&str> = match query.registry.as_deref() {
                Some(registry) => vec![registry],
                None => registries.iter().map(String::as_str).collect(),
            };
            super::explore::readable_scopes(
                local_svc,
                &identity.0,
                in_scope,
                batlehub_core::entities::Action::ReleasesRead,
            )
            .await
        }
        None => Vec::new(),
    };

    let (page, per_page) = crate::handlers::clamp_pagination(query.page, query.per_page);
    let filter = PackageFilter {
        readable: readable.clone(),
        registry: query.registry.clone(),
        registries: registries.clone(),
        name_contains: query.name.clone(),
        name_exact: None,
        blocked_only: query.blocked,
        limit: per_page,
        offset: page * per_page,
        viewer: viewer.clone(),
    };

    let count_filter = PackageFilter {
        readable: readable.clone(),
        registry: query.registry.clone(),
        registries,
        name_contains: query.name.clone(),
        name_exact: None,
        blocked_only: query.blocked,
        limit: 0,
        offset: 0,
        viewer,
    };

    let (packages, total) = tokio::try_join!(
        admin_svc.list_packages(filter),
        admin_svc.count_packages(count_filter),
    )
    .map_err(AppError::from)?;

    let items: Vec<PackageSummaryDto> = packages
        .into_iter()
        .map(|p| PackageSummaryDto {
            registry: p.package_id.registry,
            name: p.package_id.name,
            version: p.package_id.version,
            artifact: p.package_id.artifact,
            status: match p.status {
                PackageStatus::Available => PackageStatusDto::Available,
                PackageStatus::Blocked { reason, .. } => PackageStatusDto::Blocked { reason },
            },
            access_count: p.access_count,
            access_count_capped: p.access_count_capped,
        })
        .collect();

    Ok(web::Json(PackageListResponse {
        items,
        total: total as usize,
        page: query.page,
        per_page: query.per_page,
    }))
}

#[derive(Deserialize, IntoParams)]
pub struct AccessQuery {
    registry: String,
    name: String,
    /// Absent: explain resolution — which version a client asking for the
    /// newest receives, and the state of the newest ten (RFC 0040 §4.8).
    version: Option<String>,
    artifact: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct AccessCheckResponse {
    pub package: PackageIdentifierDto,
    /// `headline == pullable`, kept for the callers written before the causes.
    pub can_access: bool,
    /// The first cause that refuses or waits, as one line.
    pub reason: Option<String>,
    /// The proxy path for this package (e.g. `/proxy/npm/lodash/4.17.21/tarball`).
    pub proxy_url: Option<String>,
    /// `pullable`, `waiting` or `refused` (RFC 0040 §4.8).
    pub headline: Headline,
    /// For `waiting`: when it lifts, if every waiting cause is a clock.
    pub until: Option<chrono::DateTime<chrono::Utc>>,
    /// Every cause the download checks, in the order it checks them.
    pub causes: Vec<Cause>,
    /// With no version asked: the newest stable version pullable now.
    pub resolved_version: Option<String>,
    /// With no version asked: the newest versions and their answers, newest
    /// first. Empty when a version was asked.
    pub versions: Vec<Pullability>,
}

#[derive(Serialize, ToSchema)]
pub struct PackageIdentifierDto {
    pub registry: String,
    pub name: String,
    pub version: String,
    pub artifact: Option<String>,
}

/// One body for an invisible package and an unknown one (RFC 0040 T1): a
/// caller must not learn that something it may not see exists.
fn not_found() -> AppError {
    AppError::not_found("package not found")
}

/// Why a version is or is not pullable by the caller, now and when it will
/// be (RFC 0040 §6.1): every cause the download funnel checks, in its order.
#[utoipa::path(
    get,
    path = "/api/v1/packages/access",
    tag = "front-office",
    params(AccessQuery),
    responses(
        (status = 200, description = "The pullability answer", body = AccessCheckResponse),
        (status = 404, description = "No such package, or one the caller may not see — alike"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/packages/access")]
#[allow(clippy::too_many_arguments)]
pub async fn check_access(
    query: web::Query<AccessQuery>,
    identity: AuthIdentity,
    access: web::Data<crate::AccessConfigLock>,
    hosts: Option<web::Data<RegistryHostMap>>,
    proxy_svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<crate::RegistryModeMap>,
    registries: web::Data<crate::RegistryMap>,
) -> Result<impl Responder, AppError> {
    let query = query.into_inner();
    let scope = scope_for(
        &query.registry,
        &query.name,
        query.version.as_deref(),
        &identity,
        &access,
        &proxy_svc.hot,
        &modes,
        &registries,
    )
    .await;
    let svc = PullabilityService::new(proxy_svc.get_ref().clone(), local_svc.get_ref().clone());
    tracing::debug!(registry = %query.registry, name = %query.name, "pullability asked");

    let (answer, resolved_version, versions) = match query.version.as_deref() {
        Some(version) => {
            let pkg = PackageId {
                registry: query.registry.clone(),
                name: query.name.clone(),
                version: version.to_owned(),
                artifact: query.artifact.clone(),
                role: Default::default(),
            };
            match svc.explain(&identity.0, &pkg, scope).await? {
                Answer::NotFound => return Err(not_found()),
                Answer::Found(p) => (p, None, Vec::new()),
            }
        }
        None => {
            let Some(res) = svc
                .explain_resolution(&identity.0, &query.registry, &query.name, scope)
                .await?
            else {
                return Err(not_found());
            };
            // The headline answers for the version a client would get, or
            // the newest when none is pullable.
            let head = res
                .resolved_version
                .as_ref()
                .and_then(|v| res.versions.iter().find(|p| &p.version == v))
                .or(res.versions.first())
                .cloned()
                .ok_or_else(not_found)?;
            (head, res.resolved_version, res.versions)
        }
    };

    Ok(web::Json(response(
        query.registry,
        query.name,
        query.artifact,
        answer,
        resolved_version,
        versions,
        hosts.as_ref().map(|h| h.get_ref()),
    )))
}

/// Who may see `registry` at all, as the download funnel sees it: the legacy
/// role table, or a read grant anywhere in the registry — a namespace-only
/// grant included, or a caller who can pull `@team/x` would be told it does
/// not exist — or one on this very coordinate. The coordinate's own grant is
/// judged in `explain`'s step 1.
#[allow(clippy::too_many_arguments)]
async fn scope_for(
    registry: &str,
    name: &str,
    version: Option<&str>,
    identity: &AuthIdentity,
    access: &crate::AccessConfigLock,
    hot: &batlehub_core::services::hot_config::HotConfigLock,
    modes: &crate::RegistryModeMap,
    registries: &crate::RegistryMap,
) -> Scope {
    let visible = registries.contains(registry)
        && (crate::access::sees_registry(access, hot, registry, identity).await
            || coordinate_grant(hot, registry, name, version, identity).await);
    Scope {
        visible,
        falls_through: modes.get(registry) != batlehub_config::schema::RegistryMode::Local,
        holds_local: modes.get(registry) != batlehub_config::schema::RegistryMode::Proxy,
    }
}

/// The single answer's body, which the batch repeats per item.
fn response(
    registry: String,
    name: String,
    artifact: Option<String>,
    answer: Pullability,
    resolved_version: Option<String>,
    versions: Vec<Pullability>,
    hosts: Option<&RegistryHostMap>,
) -> AccessCheckResponse {
    let reason = answer
        .causes
        .iter()
        .find(|c| matches!(c.state, CauseState::Refuse | CauseState::Wait))
        .map(|c| c.detail.clone());
    let proxy_url = build_proxy_url(
        &registry_link_base(&registry, hosts),
        &registry,
        &name,
        &answer.version,
        artifact.as_deref(),
    );
    AccessCheckResponse {
        package: PackageIdentifierDto {
            registry,
            name,
            version: answer.version.clone(),
            artifact,
        },
        can_access: answer.headline == Headline::Pullable,
        reason,
        proxy_url,
        headline: answer.headline,
        until: answer.until,
        causes: answer.causes,
        resolved_version,
        versions,
    }
}

/// The most coordinates one batch may ask about (decision 37).
pub const MAX_ACCESS_BATCH: usize = 50;

/// How long one batch may take; what is not answered by then waits.
const ACCESS_BATCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Deserialize, ToSchema)]
pub struct AccessBatchRequest {
    /// At most 50.
    pub items: Vec<AccessBatchItem>,
}

#[derive(Deserialize, ToSchema)]
pub struct AccessBatchItem {
    pub registry: String,
    pub name: String,
    pub version: String,
}

/// One item's answer: the single endpoint's body, or `not_found` — the same
/// for an unknown coordinate and one the caller may not see (T1).
#[derive(Serialize, ToSchema)]
#[serde(untagged)]
pub enum AccessBatchAnswer {
    Found(Box<AccessCheckResponse>),
    NotFound { state: BatchNotFound },
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BatchNotFound {
    NotFound,
}

#[derive(Serialize, ToSchema)]
pub struct AccessBatchResponse {
    /// In request order.
    pub items: Vec<AccessBatchAnswer>,
}

/// The pullability of up to 50 versions, for `batlehub-cli check`
/// (RFC 0040 §6.1, decision 37). Answered from cached metadata only: a version
/// this instance has not resolved yet waits as "not yet resolved", and so does
/// one not answered within 10 seconds — a batch never fetches upstream. Each
/// item is charged to the caller's rate-limit bucket of its registry, as the
/// download would be.
#[utoipa::path(
    post,
    path = "/api/v1/packages/access/batch",
    tag = "front-office",
    request_body = AccessBatchRequest,
    responses(
        (status = 200, description = "One answer per item, in request order", body = AccessBatchResponse),
        (status = 400, description = "More than 50 items"),
        (status = 429, description = "An item exceeded its registry's rate limit"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/packages/access/batch")]
#[allow(clippy::too_many_arguments)]
pub async fn check_access_batch(
    req: actix_web::HttpRequest,
    body: web::Json<AccessBatchRequest>,
    identity: AuthIdentity,
    access: web::Data<crate::AccessConfigLock>,
    hosts: Option<web::Data<RegistryHostMap>>,
    proxy_svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<crate::RegistryModeMap>,
    registries: web::Data<crate::RegistryMap>,
    rate_limit: Option<web::Data<Arc<crate::RateLimitService>>>,
    advisory: Option<web::Data<Arc<dyn batlehub_core::ports::AdvisoryRepository>>>,
) -> Result<impl Responder, AppError> {
    let items = body.into_inner().items;
    if items.len() > MAX_ACCESS_BATCH {
        return Err(AppError::bad_request(format!(
            "at most {MAX_ACCESS_BATCH} items per batch, got {}",
            items.len()
        )));
    }
    if let Some(rl) = &rate_limit {
        charge(rl, &req, &identity, &items).await?;
    }
    let svc = PullabilityService::new(proxy_svc.get_ref().clone(), local_svc.get_ref().clone());
    let hosts = hosts.as_ref().map(|h| h.get_ref());
    let deadline = tokio::time::Instant::now() + ACCESS_BATCH_DEADLINE;
    let ids: Vec<PackageId> = items
        .iter()
        .map(|i| PackageId::new(&i.registry, &i.name, &i.version))
        .collect();
    let _ = tokio::time::timeout_at(
        deadline,
        svc.prefetch(&ids, advisory.as_ref().map(|a| a.get_ref().as_ref())),
    )
    .await;
    let mut answers = Vec::with_capacity(items.len());
    for item in items {
        let pkg = PackageId::new(&item.registry, &item.name, &item.version);
        let answer = tokio::time::timeout_at(deadline, async {
            let scope = scope_for(
                &item.registry,
                &item.name,
                Some(&item.version),
                &identity,
                &access,
                &proxy_svc.hot,
                &modes,
                &registries,
            )
            .await;
            svc.explain_cached(&identity.0, &pkg, scope).await
        })
        .await;
        let found = match answer {
            Ok(Ok(Answer::Found(p))) => p,
            Ok(Ok(Answer::NotFound)) => {
                answers.push(AccessBatchAnswer::NotFound {
                    state: BatchNotFound::NotFound,
                });
                continue;
            }
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => batlehub_core::services::pulls::pullability::unanswered(
                &item.registry,
                &item.name,
                &item.version,
            ),
        };
        answers.push(AccessBatchAnswer::Found(Box::new(response(
            item.registry,
            item.name,
            None,
            found,
            None,
            Vec::new(),
            hosts,
        ))));
    }
    Ok(web::Json(AccessBatchResponse { items: answers }))
}

/// One token per item from the caller's bucket of the item's registry — what
/// the downloads `check` predicts would cost. The first item over a blocking
/// limit refuses the batch with the middleware's `429`.
pub(super) async fn charge(
    rl: &crate::RateLimitService,
    req: &actix_web::HttpRequest,
    identity: &AuthIdentity,
    items: &[AccessBatchItem],
) -> Result<(), AppError> {
    use crate::middleware::proxy_trust::{client_ip, peer_trust};
    let key = identity
        .0
        .user_id
        .clone()
        .unwrap_or_else(|| format!("ip:{}", client_ip(req, peer_trust(req))));
    for item in items {
        if let Some(Err((wait, _, batlehub_config::schema::RateLimitEnforcement::Block, _))) =
            rl.check(&item.registry, &key, &identity.0.groups).await
        {
            return Err(AppError::too_many_requests(format!(
                "rate limit exceeded on {}; retry after {}s",
                item.registry,
                wait.as_secs().max(1)
            )));
        }
    }
    Ok(())
}

/// The prefix package links for `registry` hang off.
///
/// Normally the SPA-relative `/proxy/{registry}`. For a registry with
/// `path_routing = false` that path does not exist, so the link has to be the
/// registry's absolute public URL instead — otherwise every package link in the
/// admin UI 404s for exactly the registries an operator chose to isolate.
fn registry_link_base(registry: &str, hosts: Option<&RegistryHostMap>) -> String {
    hosts
        .filter(|h| h.is_host_only(registry))
        .and_then(|h| h.public_url_for(registry))
        .unwrap_or_else(|| format!("/proxy/{registry}"))
}

fn build_proxy_url(
    base: &str,
    registry: &str,
    name: &str,
    version: &str,
    artifact: Option<&str>,
) -> Option<String> {
    match registry {
        "github" => Some(match (version, artifact) {
            ("releases", _) => format!("{base}/{name}/releases"),
            (v, Some(art)) if art.starts_with("tarball") => {
                format!("{base}/{name}/tarball/{v}")
            }
            (v, Some("zipball")) => format!("{base}/{name}/zipball/{v}"),
            (v, Some(art)) if art.starts_with("raw/") => {
                let path = art.strip_prefix("raw/").unwrap_or("");
                format!("{base}/{name}/raw/{v}/{path}")
            }
            (_, Some(art)) => format!("{base}/{name}/releases/assets/{art}"),
            (v, None) => format!("{base}/{name}/releases/tags/{v}"),
        }),
        "npm" => Some(match artifact {
            Some("tarball") => format!("{base}/{name}/{version}/tarball"),
            _ => format!("{base}/{name}/{version}"),
        }),
        "cargo" => Some(match artifact {
            Some("download") => format!("{base}/{name}/{version}/download"),
            _ => format!("{base}/{name}/{version}"),
        }),
        _ => None,
    }
}

/// A read granted on this package or version alone — the stored tiers
/// `holds_anywhere_in_registry` deliberately does not enumerate. The download
/// honours such a grant, so `why` must see the package too, or it answers 404
/// for something that installs. Only reached when the registry has a grants
/// hierarchy: without one, `holds_anywhere_in_registry` already said yes.
pub(crate) async fn coordinate_grant(
    hot: &batlehub_core::services::hot_config::HotConfigLock,
    registry: &str,
    name: &str,
    version: Option<&str>,
    identity: &AuthIdentity,
) -> bool {
    use batlehub_core::entities::{Action, RegistryKind};
    let kind = hot
        .read()
        .await
        .registries
        .get(registry)
        .and_then(|c| c.registry_type().parse::<RegistryKind>().ok());
    let name = kind.map_or_else(
        || name.to_owned(),
        |k| k.canonical_package_name(name).into_owned(),
    );
    // No version asked: a package-tier grant still matches.
    let pkg = PackageId::new(registry, name, version.unwrap_or_default());
    for action in [Action::ReleasesRead, Action::SourceRead] {
        if batlehub_core::services::authz::authorize_grants_public(hot, &pkg, identity, action)
            .await
            .is_ok()
        {
            return true;
        }
    }
    false
}
