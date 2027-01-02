//! The Nexus Repository REST API (RFC 0059 §4.3), reads here and writes in
//! [`writes`]: `/service/rest/v1/…` on the main host, answering only about registries that declare a Nexus name.
//!
//! A component is a locally published version. Every listing is cut from what
//! the caller may browse (the repository) and read (each version), by the same
//! filters the native whole-registry documents use, so this surface shows
//! nothing the native one would not.

pub mod models;
mod writes;

pub use writes::{nexus_component_delete, nexus_upload};

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use actix_web::{get, http::header, web, HttpRequest, HttpResponse};
use batlehub_config::schema::RegistryMode;
use batlehub_core::entities::{Identity, PublishedPackage, RegistryKind};
use batlehub_core::services::authz::browsable_registries;
use batlehub_core::services::hot_config::HotConfigLock;
use batlehub_core::services::nexus_components::{component_of, NexusAsset, NexusComponent};
use batlehub_core::services::nexus_ids::{decode_token, encode_token, NexusId};
use batlehub_core::services::nexus_layout::nexus_layout;
use batlehub_core::services::version_order::VersionScheme;
use batlehub_core::services::LocalRegistryService;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use utoipa::IntoParams;

use self::models::{
    AssetXo, ComponentXo, Maven2Attributes, NpmAttributes, PageAssetXo, PageComponentXo,
    RepositoryXo,
};
use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::middleware::proxy_trust::trusted_origin;
use crate::{NexusRoute, RegistryHostMap, RegistryModeMap};

/// Nexus's page size: 100 since 3.74.0, fixed. Search is checked against a
/// real instance by `tests/heavy/nexus_compat.sh`.
const BROWSE_PAGE: usize = 100;
const SEARCH_PAGE: usize = 50;

struct Nexus<'a> {
    map: &'a RegistryHostMap,
    hot: &'a HotConfigLock,
    local: &'a LocalRegistryService,
    identity: &'a Identity,
    origin: String,
}

impl<'a> Nexus<'a> {
    fn new(
        req: &HttpRequest,
        map: &'a RegistryHostMap,
        local: &'a LocalRegistryService,
        identity: &'a AuthIdentity,
    ) -> Option<Self> {
        if map.nexus_is_empty() {
            return None;
        }
        let (scheme, host) = trusted_origin(req);
        Some(Self {
            map,
            hot: &local.hot,
            local,
            identity: &identity.0,
            origin: format!("{scheme}://{host}"),
        })
    }

    /// The Nexus names this caller may browse, each with its route. A name
    /// the caller may not browse is answered as one that does not exist.
    async fn repositories(&self) -> Vec<(String, NexusRoute)> {
        let browsable = browsable_registries(self.hot, self.identity).await;
        self.map
            .nexus_routes()
            .into_iter()
            .filter(|(_, r)| browsable.contains(&r.registry))
            .collect()
    }

    async fn repository(&self, name: &str) -> Option<NexusRoute> {
        let route = self.map.nexus_route(name)?;
        browsable_registries(self.hot, self.identity)
            .await
            .contains(&route.registry)
            .then_some(route)
    }

    fn url(&self, repo: &str) -> String {
        format!("{}/repository/{repo}", self.origin)
    }

    // shortcut: every page reads the registry's whole visible listing, as the native
    // whole-registry documents do; page in the query when a registry outgrows that.
    async fn components(
        &self,
        repo: &str,
        route: &NexusRoute,
    ) -> Result<Vec<ComponentXo>, AppError> {
        let mut rows = self
            .local
            .visible_versions_in(&route.registry, self.identity)
            .await
            .map_err(AppError::from)?;
        rows.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then(a.published_at.cmp(&b.published_at))
        });
        Ok(rows
            .iter()
            .filter_map(|p| self.component_xo(repo, route.kind, p))
            .collect())
    }

    fn component_xo(
        &self,
        repo: &str,
        kind: RegistryKind,
        p: &PublishedPackage,
    ) -> Option<ComponentXo> {
        let format = nexus_layout(kind)?.format;
        let c = component_of(kind, p)?;
        let id = NexusId::component(repo, &p.name, &p.version);
        let assets = c
            .assets
            .iter()
            .map(|a| self.asset_xo(repo, format, kind, &id, &c, a))
            .collect();
        Some(ComponentXo {
            id: id.encode(),
            repository: repo.to_owned(),
            format: format.to_owned(),
            group: c.group,
            name: c.name,
            version: c.version,
            assets,
        })
    }

    fn asset_xo(
        &self,
        repo: &str,
        format: &str,
        kind: RegistryKind,
        id: &NexusId,
        c: &NexusComponent,
        a: &NexusAsset,
    ) -> AssetXo {
        let mut checksum = BTreeMap::new();
        if let Some(sha1) = &a.sha1 {
            checksum.insert("sha1".to_owned(), sha1.clone());
        }
        if let Some(sha256) = &a.sha256 {
            checksum.insert("sha256".to_owned(), sha256.clone());
        }
        let maven2 = (kind == RegistryKind::Maven).then(|| Maven2Attributes {
            extension: a.path.rsplit('.').next().unwrap_or_default().to_owned(),
            base_version: base_version(&c.version),
            group_id: c.group.clone().unwrap_or_default(),
            artifact_id: c.name.clone(),
            version: c.version.clone(),
        });
        let npm = (kind == RegistryKind::Npm).then(|| NpmAttributes {
            name: c.name.clone(),
            version: c.version.clone(),
        });
        AssetXo {
            download_url: format!("{}/{}", self.url(repo), a.path),
            // Nexus roots every asset path; the id keeps the layout's own form.
            path: format!("/{}", a.path),
            id: id.clone().with_asset(&a.path).encode(),
            repository: repo.to_owned(),
            format: format.to_owned(),
            checksum,
            content_type: a.content_type.to_owned(),
            last_modified: nexus_time(a.last_modified),
            last_downloaded: None,
            uploader: a.uploader.clone(),
            uploader_ip: None,
            file_size: a.size,
            blob_created: nexus_time(a.last_modified),
            blob_updated: nexus_time(a.last_modified),
            last_verified: None,
            registry_url: None,
            maven2,
            npm,
        }
    }

    /// The component `id` names, when the caller may read it.
    async fn component(&self, id: &NexusId) -> Result<Option<ComponentXo>, AppError> {
        let Some(route) = self.repository(&id.repository).await else {
            return Ok(None);
        };
        Ok(self
            .components(&id.repository, &route)
            .await?
            .into_iter()
            .find(|c| {
                NexusId::decode(&c.id, false)
                    .is_some_and(|d| d.name == id.name && d.version == id.version)
            }))
    }
}

/// Maven's base version: a timestamped snapshot (`1.0-20240101.120000-3`)
/// is `1.0-SNAPSHOT`, anything else is itself.
fn base_version(version: &str) -> String {
    let mut parts = version.rsplitn(3, '-');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(build), Some(stamp), Some(base))
            if build.chars().all(|c| c.is_ascii_digit())
                && stamp.len() == 15
                && stamp.as_bytes().get(8) == Some(&b'.') =>
        {
            format!("{base}-SNAPSHOT")
        }
        _ => version.to_owned(),
    }
}

fn nexus_time(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string()
}

fn disabled() -> HttpResponse {
    HttpResponse::NotFound().finish()
}

/// Nexus's own 404: its REST framework's fault document, whatever was not
/// found, with a fresh fault id as Nexus gives each one.
fn not_found() -> HttpResponse {
    HttpResponse::NotFound().json(serde_json::json!({
        "status-message": "NOT_FOUND",
        "siesta-faultid": uuid::Uuid::new_v4().to_string(),
        "status-code": 404,
    }))
}

/// The slice of `items` a `continuationToken` names, and the next token.
fn page<T>(
    items: Vec<T>,
    token: Option<&str>,
    size: usize,
) -> Result<(Vec<T>, Option<String>), AppError> {
    let offset = match token {
        None => 0,
        Some(t) => decode_token(t)
            .and_then(|o| usize::try_from(o).ok())
            .ok_or_else(|| AppError::bad_request("invalid continuationToken"))?,
    };
    let next = (offset.saturating_add(size) < items.len())
        .then(|| encode_token(u64::try_from(offset.saturating_add(size)).unwrap_or(u64::MAX)));
    Ok((items.into_iter().skip(offset).take(size).collect(), next))
}

fn kind_of(mode: RegistryMode) -> &'static str {
    match mode {
        RegistryMode::Proxy => "proxy",
        RegistryMode::Local => "hosted",
        RegistryMode::Hybrid => "group",
    }
}

// ── status ───────────────────────────────────────────────────────────────────

/// Nexus status: `200` while the Nexus compatibility layer is on.
#[utoipa::path(get, path = "/service/rest/v1/status", tag = "nexus-compat",
    responses((status = 200, description = "Available", body = crate::handlers::schemas::OkResponse)))]
#[get("/service/rest/v1/status")]
pub async fn nexus_status(map: web::Data<RegistryHostMap>) -> HttpResponse {
    if map.nexus_is_empty() {
        return disabled();
    }
    HttpResponse::Ok().json(serde_json::json!({}))
}

/// Nexus writable status: `200` while the database answers, `503` otherwise.
#[utoipa::path(get, path = "/service/rest/v1/status/writable", tag = "nexus-compat",
    responses(
        (status = 200, description = "Writable", body = crate::handlers::schemas::OkResponse),
        (status = 503, description = "The database does not answer"),
    ))]
#[get("/service/rest/v1/status/writable")]
pub async fn nexus_status_writable(
    map: web::Data<RegistryHostMap>,
    pool: Option<web::Data<sqlx::PgPool>>,
) -> HttpResponse {
    if map.nexus_is_empty() {
        return disabled();
    }
    if let Some(pool) = pool {
        let ping = batlehub_adapters::db::timed_query(
            "nexus_status_writable",
            sqlx::query("SELECT 1").execute(pool.get_ref()),
        )
        .await;
        if let Err(e) = ping {
            tracing::warn!(error = %e, "nexus status/writable: database check failed");
            return HttpResponse::ServiceUnavailable().finish();
        }
    }
    HttpResponse::Ok().json(serde_json::json!({}))
}

// ── repositories ─────────────────────────────────────────────────────────────

fn repository_xo(
    n: &Nexus<'_>,
    modes: &RegistryModeMap,
    name: &str,
    route: &NexusRoute,
) -> Option<RepositoryXo> {
    Some(RepositoryXo {
        name: name.to_owned(),
        format: nexus_layout(route.kind)?.format.to_owned(),
        kind: kind_of(modes.get(&route.registry)).to_owned(),
        url: n.url(name),
        online: true,
        attributes: serde_json::json!({}),
    })
}

/// The Nexus repositories this caller may browse.
#[utoipa::path(get, path = "/service/rest/v1/repositories", tag = "nexus-compat",
    responses((status = 200, description = "Repositories", body = Vec<RepositoryXo>)),
    security(("bearer_token" = [])))]
#[get("/service/rest/v1/repositories")]
pub async fn nexus_repositories(
    req: HttpRequest,
    identity: AuthIdentity,
    map: web::Data<RegistryHostMap>,
    modes: web::Data<RegistryModeMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> HttpResponse {
    let Some(n) = Nexus::new(&req, &map, &local, &identity) else {
        return disabled();
    };
    let items: Vec<RepositoryXo> = n
        .repositories()
        .await
        .iter()
        .filter_map(|(name, route)| repository_xo(&n, &modes, name, route))
        .collect();
    HttpResponse::Ok().json(items)
}

/// One Nexus repository.
#[utoipa::path(get, path = "/service/rest/v1/repositories/{name}", tag = "nexus-compat",
    params(("name" = String, Path, description = "Nexus repository name")),
    responses(
        (status = 200, description = "Repository", body = RepositoryXo),
        (status = 404, description = "No such repository, or not one the caller may browse"),
    ),
    security(("bearer_token" = [])))]
#[get("/service/rest/v1/repositories/{name}")]
pub async fn nexus_repository(
    req: HttpRequest,
    path: web::Path<String>,
    identity: AuthIdentity,
    map: web::Data<RegistryHostMap>,
    modes: web::Data<RegistryModeMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> HttpResponse {
    let Some(n) = Nexus::new(&req, &map, &local, &identity) else {
        return disabled();
    };
    let name = path.into_inner();
    match n.repository(&name).await {
        Some(route) => match repository_xo(&n, &modes, &name, &route) {
            Some(xo) => HttpResponse::Ok().json(xo),
            None => not_found(),
        },
        None => not_found(),
    }
}

// ── components and assets ────────────────────────────────────────────────────

#[derive(Deserialize, IntoParams)]
#[serde(rename_all = "camelCase")]
pub struct BrowseQuery {
    /// Nexus repository name.
    pub repository: Option<String>,
    pub continuation_token: Option<String>,
}

async fn browse(n: &Nexus<'_>, q: &BrowseQuery) -> Result<Option<Vec<ComponentXo>>, AppError> {
    let Some(repo) = q.repository.as_deref() else {
        return Err(AppError::bad_request("repository is required"));
    };
    match n.repository(repo).await {
        Some(route) => Ok(Some(n.components(repo, &route).await?)),
        None => Ok(None),
    }
}

/// The components of a Nexus repository, a hundred at a time.
#[utoipa::path(get, path = "/service/rest/v1/components", tag = "nexus-compat",
    params(BrowseQuery),
    responses(
        (status = 200, description = "A page of components", body = PageComponentXo),
        (status = 404, description = "No such repository"),
    ),
    security(("bearer_token" = [])))]
#[get("/service/rest/v1/components")]
pub async fn nexus_components(
    req: HttpRequest,
    query: web::Query<BrowseQuery>,
    identity: AuthIdentity,
    map: web::Data<RegistryHostMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> Result<HttpResponse, AppError> {
    let Some(n) = Nexus::new(&req, &map, &local, &identity) else {
        return Ok(disabled());
    };
    let Some(all) = browse(&n, &query).await? else {
        return Ok(not_found());
    };
    let (items, continuation_token) = page(all, query.continuation_token.as_deref(), BROWSE_PAGE)?;
    Ok(HttpResponse::Ok().json(PageComponentXo {
        items,
        continuation_token,
        total: None,
    }))
}

/// One component, by the id a listing gave.
#[utoipa::path(get, path = "/service/rest/v1/components/{id}", tag = "nexus-compat",
    params(("id" = String, Path, description = "Component id")),
    responses(
        (status = 200, description = "Component", body = ComponentXo),
        (status = 404, description = "No such component, or not one the caller may read"),
    ),
    security(("bearer_token" = [])))]
#[get("/service/rest/v1/components/{id}")]
pub async fn nexus_component(
    req: HttpRequest,
    path: web::Path<String>,
    identity: AuthIdentity,
    map: web::Data<RegistryHostMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> Result<HttpResponse, AppError> {
    let Some(n) = Nexus::new(&req, &map, &local, &identity) else {
        return Ok(disabled());
    };
    let Some(id) = NexusId::decode(&path, false) else {
        return Ok(not_found());
    };
    Ok(match n.component(&id).await? {
        Some(c) => HttpResponse::Ok().json(c),
        None => not_found(),
    })
}

/// The assets of a Nexus repository, a hundred at a time.
#[utoipa::path(get, path = "/service/rest/v1/assets", tag = "nexus-compat",
    params(BrowseQuery),
    responses(
        (status = 200, description = "A page of assets", body = PageAssetXo),
        (status = 404, description = "No such repository"),
    ),
    security(("bearer_token" = [])))]
#[get("/service/rest/v1/assets")]
pub async fn nexus_assets(
    req: HttpRequest,
    query: web::Query<BrowseQuery>,
    identity: AuthIdentity,
    map: web::Data<RegistryHostMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> Result<HttpResponse, AppError> {
    let Some(n) = Nexus::new(&req, &map, &local, &identity) else {
        return Ok(disabled());
    };
    let Some(all) = browse(&n, &query).await? else {
        return Ok(not_found());
    };
    let assets: Vec<AssetXo> = all.into_iter().flat_map(|c| c.assets).collect();
    let (items, continuation_token) =
        page(assets, query.continuation_token.as_deref(), BROWSE_PAGE)?;
    Ok(HttpResponse::Ok().json(PageAssetXo {
        items,
        continuation_token,
    }))
}

/// One asset, by the id a listing gave.
#[utoipa::path(get, path = "/service/rest/v1/assets/{id}", tag = "nexus-compat",
    params(("id" = String, Path, description = "Asset id")),
    responses(
        (status = 200, description = "Asset", body = AssetXo),
        (status = 404, description = "No such asset, or not one the caller may read"),
    ),
    security(("bearer_token" = [])))]
#[get("/service/rest/v1/assets/{id}")]
pub async fn nexus_asset(
    req: HttpRequest,
    path: web::Path<String>,
    identity: AuthIdentity,
    map: web::Data<RegistryHostMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> Result<HttpResponse, AppError> {
    let Some(n) = Nexus::new(&req, &map, &local, &identity) else {
        return Ok(disabled());
    };
    let Some(id) = NexusId::decode(&path, true) else {
        return Ok(not_found());
    };
    let asset = n.component(&id).await?.and_then(|c| {
        c.assets
            .into_iter()
            .find(|a| a.path.strip_prefix('/') == id.asset.as_deref())
    });
    Ok(match asset {
        Some(a) => HttpResponse::Ok().json(a),
        None => not_found(),
    })
}

// ── search ───────────────────────────────────────────────────────────────────

#[derive(Deserialize, IntoParams, Default)]
#[serde(rename_all = "camelCase")]
pub struct SearchQuery {
    pub continuation_token: Option<String>,
    /// `group`, `name`, `version` or `repository`.
    pub sort: Option<String>,
    /// `asc` or `desc`.
    pub direction: Option<String>,
    /// A keyword, matched against group and name.
    pub q: Option<String>,
    pub repository: Option<String>,
    pub format: Option<String>,
    /// `*` matches any run of characters, as in Nexus.
    pub group: Option<String>,
    pub name: Option<String>,
    pub version: Option<String>,
    #[serde(rename = "maven.groupId")]
    #[param(rename = "maven.groupId")]
    pub maven_group_id: Option<String>,
    #[serde(rename = "maven.artifactId")]
    #[param(rename = "maven.artifactId")]
    pub maven_artifact_id: Option<String>,
    #[serde(rename = "maven.baseVersion")]
    #[param(rename = "maven.baseVersion")]
    pub maven_base_version: Option<String>,
    #[serde(rename = "maven.extension")]
    #[param(rename = "maven.extension")]
    pub maven_extension: Option<String>,
    /// No asset here has a classifier, so any value matches nothing.
    #[serde(rename = "maven.classifier")]
    #[param(rename = "maven.classifier")]
    pub maven_classifier: Option<String>,
}

/// `pattern` against `value`, case-insensitively, `*` matching any run.
fn glob(pattern: &str, value: &str) -> bool {
    let (p, v) = (pattern.to_lowercase(), value.to_lowercase());
    let parts: Vec<&str> = p.split('*').collect();
    let [first, middle @ .., last] = parts.as_slice() else {
        return p == v;
    };
    if parts.len() == 1 {
        return p == v;
    }
    let Some(mut rest) = v.strip_prefix(first) else {
        return false;
    };
    for part in middle {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

fn matches(pattern: Option<&str>, value: Option<&str>) -> bool {
    pattern.is_none_or(|p| value.is_some_and(|v| glob(p, v)))
}

impl SearchQuery {
    fn keeps(&self, c: &ComponentXo) -> bool {
        let keyword = self.q.as_deref().map(str::to_lowercase);
        matches(self.format.as_deref(), Some(&c.format))
            && matches(self.group.as_deref(), c.group.as_deref())
            && matches(self.name.as_deref(), Some(&c.name))
            && matches(self.version.as_deref(), Some(&c.version))
            && (self.maven_group_id.is_none()
                && self.maven_artifact_id.is_none()
                && self.maven_base_version.is_none()
                || c.format == "maven2"
                    && matches(self.maven_group_id.as_deref(), c.group.as_deref())
                    && matches(self.maven_artifact_id.as_deref(), Some(&c.name))
                    && matches(self.maven_base_version.as_deref(), Some(&c.version)))
            && keyword.is_none_or(|k| {
                c.name.to_lowercase().contains(&k)
                    || c.group
                        .as_deref()
                        .is_some_and(|g| g.to_lowercase().contains(&k))
            })
    }

    fn keeps_asset(&self, a: &AssetXo) -> bool {
        if self
            .maven_classifier
            .as_deref()
            .is_some_and(|c| !c.is_empty())
        {
            return false;
        }
        self.maven_extension.as_deref().is_none_or(|ext| {
            a.maven2
                .as_ref()
                .is_some_and(|m| m.extension.eq_ignore_ascii_case(ext))
        })
    }

    fn sorts(&self) -> bool {
        self.sort.is_some()
    }
}

/// Components matching `q`, in the order it asks for.
async fn search(n: &Nexus<'_>, q: &SearchQuery) -> Result<Vec<ComponentXo>, AppError> {
    let repos: Vec<(String, NexusRoute)> = match q.repository.as_deref() {
        Some(repo) => n
            .repository(repo)
            .await
            .map(|r| (repo.to_owned(), r))
            .into_iter()
            .collect(),
        // A registry under several Nexus names is searched once, under the first.
        None => {
            let mut seen = HashSet::new();
            n.repositories()
                .await
                .into_iter()
                .filter(|(_, r)| seen.insert(r.registry.clone()))
                .collect()
        }
    };
    let mut found = Vec::new();
    let mut schemes: HashMap<String, VersionScheme> = HashMap::new();
    for (repo, route) in repos {
        schemes.insert(repo.clone(), n.local.version_scheme(&route.registry).await);
        found.extend(
            n.components(&repo, &route)
                .await?
                .into_iter()
                .filter(|c| q.keeps(c)),
        );
    }
    if q.maven_extension.is_some() || q.maven_classifier.is_some() {
        found.retain(|c| c.assets.iter().any(|a| q.keeps_asset(a)));
    }
    // Nexus sorts versions newest first unless told otherwise, the rest A to Z.
    let desc = match q.direction.as_deref() {
        Some(d) => d == "desc",
        None => q.sort.as_deref() == Some("version"),
    };
    let by_version = |a: &ComponentXo, b: &ComponentXo| {
        a.repository.cmp(&b.repository).then_with(|| {
            let scheme = schemes
                .get(&a.repository)
                .copied()
                .unwrap_or(VersionScheme::Generic);
            scheme.newest_first(&b.version, &a.version)
        })
    };
    let order = |a: &ComponentXo, b: &ComponentXo| match q.sort.as_deref() {
        Some("version") => by_version(a, b),
        Some("name") => a.name.cmp(&b.name),
        Some("group") => a.group.cmp(&b.group),
        Some("repository") => a.repository.cmp(&b.repository),
        _ => Ordering::Equal,
    };
    if q.sorts() {
        found.sort_by(|a, b| if desc { order(b, a) } else { order(a, b) });
    }
    Ok(found)
}

/// Components matching the query, across the repositories the caller may
/// browse, fifty at a time.
#[utoipa::path(get, path = "/service/rest/v1/search", tag = "nexus-compat",
    params(SearchQuery),
    responses((status = 200, description = "A page of components", body = PageComponentXo)),
    security(("bearer_token" = [])))]
#[get("/service/rest/v1/search")]
pub async fn nexus_search(
    req: HttpRequest,
    query: web::Query<SearchQuery>,
    identity: AuthIdentity,
    map: web::Data<RegistryHostMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> Result<HttpResponse, AppError> {
    let Some(n) = Nexus::new(&req, &map, &local, &identity) else {
        return Ok(disabled());
    };
    let found = search(&n, &query).await?;
    let total = Some(found.len());
    let (items, continuation_token) =
        page(found, query.continuation_token.as_deref(), SEARCH_PAGE)?;
    Ok(HttpResponse::Ok().json(PageComponentXo {
        items,
        continuation_token,
        total,
    }))
}

async fn search_assets_of(n: &Nexus<'_>, q: &SearchQuery) -> Result<Vec<AssetXo>, AppError> {
    Ok(search(n, q)
        .await?
        .into_iter()
        .flat_map(|c| c.assets)
        .filter(|a| q.keeps_asset(a))
        .collect())
}

/// Assets of the components matching the query, fifty at a time.
#[utoipa::path(get, path = "/service/rest/v1/search/assets", tag = "nexus-compat",
    params(SearchQuery),
    responses((status = 200, description = "A page of assets", body = PageAssetXo)),
    security(("bearer_token" = [])))]
#[get("/service/rest/v1/search/assets")]
pub async fn nexus_search_assets(
    req: HttpRequest,
    query: web::Query<SearchQuery>,
    identity: AuthIdentity,
    map: web::Data<RegistryHostMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> Result<HttpResponse, AppError> {
    let Some(n) = Nexus::new(&req, &map, &local, &identity) else {
        return Ok(disabled());
    };
    let assets = search_assets_of(&n, &query).await?;
    let (items, continuation_token) =
        page(assets, query.continuation_token.as_deref(), SEARCH_PAGE)?;
    Ok(HttpResponse::Ok().json(PageAssetXo {
        items,
        continuation_token,
    }))
}

/// A redirect to the one asset the query matches. More than one is a `400`
/// unless `sort` says which comes first, as in Nexus.
#[utoipa::path(get, path = "/service/rest/v1/search/assets/download", tag = "nexus-compat",
    params(SearchQuery),
    responses(
        (status = 302, description = "The asset's `/repository/…` URL"),
        (status = 400, description = "More than one asset matches and no `sort` was given"),
        (status = 404, description = "No asset matches"),
    ),
    security(("bearer_token" = [])))]
#[get("/service/rest/v1/search/assets/download")]
pub async fn nexus_search_assets_download(
    req: HttpRequest,
    query: web::Query<SearchQuery>,
    identity: AuthIdentity,
    map: web::Data<RegistryHostMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> Result<HttpResponse, AppError> {
    let Some(n) = Nexus::new(&req, &map, &local, &identity) else {
        return Ok(disabled());
    };
    let assets = search_assets_of(&n, &query).await?;
    if assets.len() > 1 && !query.sorts() {
        // Nexus 3.99's own body, byte for byte: its validation error's toString.
        return Ok(HttpResponse::BadRequest().content_type("text/plain").body(
            "ValidationErrorXO{id='*', message='Search returned multiple assets, please refine \
             search criteria to find a single asset or use the sort query parameter to retrieve \
             the first result.'}",
        ));
    }
    Ok(match assets.into_iter().next() {
        Some(a) => HttpResponse::Found()
            .insert_header((header::LOCATION, a.download_url))
            .finish(),
        None => HttpResponse::NotFound()
            .content_type("text/plain")
            .body("ValidationErrorXO{id='*', message='Asset search returned no results'}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timestamped_snapshot_has_a_snapshot_base_version() {
        assert_eq!(base_version("1.0-20240101.120000-3"), "1.0-SNAPSHOT");
        assert_eq!(base_version("1.10.0"), "1.10.0");
        assert_eq!(base_version("2.0-rc-1"), "2.0-rc-1");
    }

    #[test]
    fn glob_matches_like_nexus_wildcards() {
        assert!(glob("org.acme", "ORG.acme"));
        assert!(glob("org.*", "org.acme"));
        assert!(glob("*acme*", "org.acme.util"));
        assert!(glob("1.*.0", "1.2.0"));
        assert!(!glob("org.*", "com.acme"));
        assert!(!glob("a*a", "a"));
        assert!(glob("*", ""));
    }

    #[test]
    fn a_page_carries_the_token_of_the_next_one() {
        let (first, next) = page((0..25).collect(), None, 10).expect("page");
        assert_eq!(first, (0..10).collect::<Vec<_>>());
        let (last, none) = page((0..25).collect(), next.as_deref(), 20).expect("page");
        assert_eq!(last, (10..25).collect::<Vec<_>>());
        assert_eq!(none, None);
        assert!(page::<u8>(vec![], Some("nope"), 10).is_err());
    }
}
