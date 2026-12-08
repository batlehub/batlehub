//! RFC 0015-bis §4.4: `/api/v1/orgs*`, `/api/v1/me/orgs` and the admin list.
//!
//! Thin: every rule of §4.2/§4.3 lives in [`OrgService`]. A hidden organisation
//! answers the same `404` as an unknown slug, because `OrgService::visible` is
//! the first thing every route asks (T8).

use std::sync::Arc;

use actix_web::{delete, get, patch, post, put, web, HttpResponse, Responder};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use utoipa::{IntoParams, ToSchema};

use batlehub_core::entities::{Action, OrgNamespace, OrgRole, Visibility};
use batlehub_core::services::hot_config::HotConfigLock;
use batlehub_core::services::organisation::{
    MemberView, NamespaceView, OperatorFacts, OrgService, OrgSummary,
};

use super::{org_service, registry_facts, require_authenticated, require_verb};
use crate::{error::AppError, extractors::AuthIdentity, RegistryMap, RegistryModeMap};

type Svc = Option<web::Data<Arc<OrgService>>>;

async fn svc(hot: &HotConfigLock, orgs: &Svc) -> Result<Arc<OrgService>, AppError> {
    org_service(hot, orgs.as_ref())
        .await?
        .ok_or_else(|| AppError::not_found("organisations are not enabled on this instance"))
}

/// What the operator's TOML says at one attached namespace (§4.3, §4.5).
#[derive(Debug, Serialize, ToSchema)]
pub struct NamespaceOperatorDto {
    /// The widest default visibility an owner may pick here.
    pub visibility_floor: Visibility,
    /// `grants = {}` at or above the prefix: the roles grant nothing here.
    pub sealed: bool,
    /// `org_grants = false` on the prefix's block: roles disabled by operator.
    pub org_grants_off: bool,
    /// Gate overrides set on the namespace in config, `gate key=value`.
    pub rules: Vec<String>,
}

impl From<OperatorFacts> for NamespaceOperatorDto {
    fn from(f: OperatorFacts) -> Self {
        Self {
            visibility_floor: f.visibility_floor,
            sealed: f.sealed,
            org_grants_off: f.org_grants_off,
            rules: f.rules,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgNamespaceDto {
    pub registry: String,
    pub prefix: String,
    /// Members and admins only; absent for anyone else (T8).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator: Option<NamespaceOperatorDto>,
}

impl From<NamespaceView> for OrgNamespaceDto {
    fn from(v: NamespaceView) -> Self {
        Self {
            registry: v.ns.registry,
            prefix: v.ns.prefix,
            operator: v.operator.map(Into::into),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgMemberCountsDto {
    pub owners: usize,
    pub maintainers: usize,
    pub members: usize,
}

/// One organisation as the caller may see it.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgDto {
    pub slug: String,
    pub name: String,
    pub description: String,
    /// The organisation's default for new packages; `null` leaves the operator's.
    pub default_visibility: Option<Visibility>,
    pub created_at: DateTime<Utc>,
    /// Born from a migrated namespace claim; an admin may rename it once while ownerless.
    pub migrated: bool,
    /// The caller's strongest role, `owner`, `maintainer` or `member`.
    pub role: Option<String>,
    /// How many owners; shown to members and admins only (`0` is the admin worklist).
    pub owners: Option<usize>,
    pub namespaces: Vec<OrgNamespaceDto>,
    /// The packages the caller can see: on `GET /api/v1/orgs/{slug}`, on
    /// `/me/orgs` (a member sees them all) and on the admin list.
    pub package_count: Option<usize>,
    /// Packages under its namespaces that still have package owner rows (the
    /// hand-over's worklist, §13): the admin list, and the page for an owner
    /// or admin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_rows_left: Option<u64>,
    /// `GET /api/v1/orgs/{slug}` only, for members and admins.
    pub member_counts: Option<OrgMemberCountsDto>,
}

fn dto(s: OrgSummary, admin: bool) -> OrgDto {
    let insider = admin || s.role.is_some();
    OrgDto {
        slug: s.org.slug,
        name: s.org.name,
        description: s.org.description,
        default_visibility: s.org.default_visibility,
        created_at: s.org.created_at,
        migrated: s.org.migrated,
        role: s.role.map(|r| r.to_string()),
        owners: insider.then_some(s.owners),
        namespaces: s.namespaces.into_iter().map(Into::into).collect(),
        package_count: s.packages.map(|n| n as usize),
        owner_rows_left: s.owner_rows_left,
        member_counts: None,
    }
}

async fn page_dto(svc: &OrgService, id: &AuthIdentity, slug: &str) -> Result<OrgDto, AppError> {
    let (org, role) = svc.visible(&id.0, slug).await?;
    let summary = svc.summary(&id.0, org, role).await?;
    // The hand-over is an owner's or an admin's: only they get its worklist.
    let left = if role == Some(OrgRole::Owner) || id.is_admin() {
        let namespaces: Vec<OrgNamespace> =
            summary.namespaces.iter().map(|v| v.ns.clone()).collect();
        svc.owner_rows_left(&namespaces).await?
    } else {
        None
    };
    let mut out = dto(summary, id.is_admin());
    out.owner_rows_left = left;
    out.package_count = Some(svc.packages(&id.0, slug, None, 0, 0).await?.1 as usize);
    if role.is_some() || id.is_admin() {
        let members = svc.store.members(slug).await?;
        let count = |r| members.iter().filter(|m| m.role == r).count();
        out.member_counts = Some(OrgMemberCountsDto {
            owners: count(OrgRole::Owner),
            maintainers: count(OrgRole::Maintainer),
            members: count(OrgRole::Member),
        });
    }
    Ok(out)
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct OrgListQuery {
    /// Zero-based page.
    #[serde(default)]
    pub page: u64,
    /// At most 100.
    #[serde(default = "default_per_page")]
    pub per_page: u64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgListResponse {
    pub items: Vec<OrgDto>,
    pub total: u64,
    pub page: u64,
    pub per_page: u64,
}

/// Organisations whose page the caller may see, one page at a time, by slug.
#[utoipa::path(
    get,
    path = "/api/v1/orgs",
    tag = "orgs",
    params(OrgListQuery),
    responses((status = 200, description = "Visible organisations", body = OrgListResponse)),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/orgs")]
pub async fn list_orgs(
    query: web::Query<OrgListQuery>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    let admin = identity.is_admin();
    let (page, per_page) = crate::handlers::clamp_pagination(query.page, query.per_page);
    let (rows, total) = svc.list(&identity.0, page * per_page, per_page).await?;
    Ok(HttpResponse::Ok().json(OrgListResponse {
        items: rows.into_iter().map(|s| dto(s, admin)).collect(),
        total,
        page,
        per_page,
    }))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateOrgRequest {
    /// `[a-z0-9][a-z0-9-]{0,38}`, never reused once deleted.
    pub slug: String,
    /// Defaults to the slug.
    pub name: Option<String>,
    #[serde(default)]
    pub description: String,
}

/// Create an organisation; the caller becomes its first owner.
#[utoipa::path(
    post,
    path = "/api/v1/orgs",
    tag = "orgs",
    request_body = CreateOrgRequest,
    responses(
        (status = 201, description = "Created", body = OrgDto),
        (status = 403, description = "`orgs:create` required"),
        (status = 409, description = "Slug taken or used before"),
        (status = 422, description = "Malformed slug, name or description, or the per-user cap"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/orgs")]
pub async fn create_org(
    body: web::Json<CreateOrgRequest>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    require_verb(&identity, Action::OrgsCreate, None, &hot).await?;
    let org = svc
        .create(
            &identity.0,
            &identity.1,
            &body.slug,
            body.name.as_deref(),
            &body.description,
        )
        .await?;
    Ok(HttpResponse::Created().json(page_dto(&svc, &identity, &org.slug).await?))
}

/// One organisation's page.
#[utoipa::path(
    get,
    path = "/api/v1/orgs/{slug}",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug")),
    responses(
        (status = 200, description = "The organisation", body = OrgDto),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/orgs/{slug}")]
pub async fn get_org(
    path: web::Path<String>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    Ok(HttpResponse::Ok().json(page_dto(&svc, &identity, &path).await?))
}

/// Present-and-null stays `Some(None)`, so `null` clears the default visibility.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct EditOrgRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    /// `null` clears it; absent leaves it.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<Visibility>)]
    pub default_visibility: Option<Option<Visibility>>,
    /// A new slug: admins only, once, for a migrated organisation with no owner.
    pub slug: Option<String>,
}

/// Edit name, description, default visibility; an admin may also rename a migrated slug.
#[utoipa::path(
    patch,
    path = "/api/v1/orgs/{slug}",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug")),
    request_body = EditOrgRequest,
    responses(
        (status = 200, description = "Edited", body = OrgDto),
        (status = 403, description = "Owner (or admin) only"),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
        (status = 409, description = "Rename refused"),
        (status = 422, description = "Wider than the operator allows, or malformed input"),
    ),
    security(("bearer_token" = [])),
)]
#[patch("/api/v1/orgs/{slug}")]
pub async fn edit_org(
    path: web::Path<String>,
    body: web::Json<EditOrgRequest>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    let mut slug = path.into_inner();
    let body = body.into_inner();
    let edits =
        body.name.is_some() || body.description.is_some() || body.default_visibility.is_some();
    if let Some(new) = body.slug.as_deref().filter(|n| *n != slug) {
        // The rename commits on its own: the edit is checked first, so a request
        // answered 422 leaves the old slug in place and tombstones nothing.
        if edits {
            svc.check_edit(
                &identity.0,
                &slug,
                body.name.as_deref(),
                body.description.as_deref(),
                body.default_visibility,
            )
            .await?;
        }
        svc.rename(&identity.0, &identity.1, &slug, new).await?;
        slug = new.to_owned();
    }
    if edits {
        svc.edit(
            &identity.0,
            &identity.1,
            &slug,
            body.name.as_deref(),
            body.description.as_deref(),
            body.default_visibility,
        )
        .await?;
    }
    Ok(HttpResponse::Ok().json(page_dto(&svc, &identity, &slug).await?))
}

/// Delete an organisation with no namespace attached; its slug is never reused.
#[utoipa::path(
    delete,
    path = "/api/v1/orgs/{slug}",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 403, description = "Owner (or admin) only"),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
        (status = 409, description = "A namespace is still attached"),
    ),
    security(("bearer_token" = [])),
)]
#[delete("/api/v1/orgs/{slug}")]
pub async fn delete_org(
    path: web::Path<String>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    svc.delete(&identity.0, &identity.1, &path).await?;
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgMemberDto {
    /// `user:<provider>:<id>` or `group:<provider>:<name>`, as stored.
    pub subject: String,
    /// `user` or `group`.
    pub kind: String,
    pub role: String,
    /// Moved from a namespace claim and not yet confirmed: the role passes the
    /// write gate but grants none of its verbs until an owner or administrator
    /// sets it (to any role, the same one included).
    pub verbs_pending: bool,
    /// A group: whether a personal access token has ever carried it (the only
    /// place this instance records groups; a sign-in records none). `false` is
    /// the Members tab's "not seen yet". Absent for a user, or when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seen: Option<bool>,
    /// A user, for an owner or admin: this organisation's group members that a
    /// live token of the user carries, so a removal leaves that access in place.
    /// Groups a user carries only on a sign-in are recorded nowhere and never
    /// listed. Absent for anyone else, or when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via_groups: Option<Vec<String>>,
}

impl From<MemberView> for OrgMemberDto {
    fn from(v: MemberView) -> Self {
        Self {
            kind: if v.member.is_group() { "group" } else { "user" }.to_owned(),
            subject: v.member.subject,
            role: v.member.role.to_string(),
            verbs_pending: v.member.verbs_pending,
            seen: v.seen,
            via_groups: v.via_groups,
        }
    }
}

/// The members, for members and admins.
#[utoipa::path(
    get,
    path = "/api/v1/orgs/{slug}/members",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug")),
    responses(
        (status = 200, description = "Members", body = Vec<OrgMemberDto>),
        (status = 403, description = "Members and admins only"),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/orgs/{slug}/members")]
pub async fn list_org_members(
    path: web::Path<String>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    let members: Vec<OrgMemberDto> = svc
        .members(&identity.0, &path)
        .await?
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(HttpResponse::Ok().json(members))
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct SubjectsQuery {
    /// A prefix of at least three characters.
    pub q: String,
}

/// Subjects this instance has seen, for an owner adding a member: prefix
/// matches of three characters or more, at most ten.
#[utoipa::path(
    get,
    path = "/api/v1/orgs/{slug}/subjects",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug"), SubjectsQuery),
    responses(
        (status = 200, description = "Matching `user:` subjects", body = Vec<String>),
        (status = 403, description = "Owner (or admin) only"),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
        (status = 422, description = "`q` shorter than three characters"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/orgs/{slug}/subjects")]
pub async fn lookup_org_subjects(
    path: web::Path<String>,
    query: web::Query<SubjectsQuery>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    let found = svc.lookup_subjects(&identity.0, &path, &query.q).await?;
    Ok(HttpResponse::Ok().json(found))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetOrgMemberRequest {
    /// `owner`, `maintainer` or `member`.
    pub role: String,
}

/// Add a member, or change its role.
#[utoipa::path(
    put,
    path = "/api/v1/orgs/{slug}/members/{subject}",
    tag = "orgs",
    params(
        ("slug" = String, Path, description = "Organisation slug"),
        ("subject" = String, Path, description = "`user:<provider>:<id>` or `group:<provider>:<name>`"),
    ),
    request_body = SetOrgMemberRequest,
    responses(
        (status = 204, description = "Member set"),
        (status = 403, description = "Owner (or admin) only"),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
        (status = 409, description = "Demoting the last owner"),
        (status = 422, description = "Not a person or group, unknown user, unknown role, or the member cap"),
    ),
    security(("bearer_token" = [])),
)]
#[put("/api/v1/orgs/{slug}/members/{subject}")]
pub async fn set_org_member(
    path: web::Path<(String, String)>,
    body: web::Json<SetOrgMemberRequest>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    let (slug, subject) = path.into_inner();
    let role: OrgRole = body.role.parse().map_err(AppError::unprocessable)?;
    svc.set_member(&identity.0, &identity.1, &slug, &subject, role)
        .await?;
    Ok(HttpResponse::NoContent().finish())
}

/// Remove a member; a member may remove itself (leave).
#[utoipa::path(
    delete,
    path = "/api/v1/orgs/{slug}/members/{subject}",
    tag = "orgs",
    params(
        ("slug" = String, Path, description = "Organisation slug"),
        ("subject" = String, Path, description = "The member's subject, as listed"),
    ),
    responses(
        (status = 204, description = "Member removed"),
        (status = 403, description = "Owner, admin, or the member itself only"),
        (status = 404, description = "No such organisation or member"),
        (status = 409, description = "Removing the last owner"),
    ),
    security(("bearer_token" = [])),
)]
#[delete("/api/v1/orgs/{slug}/members/{subject}")]
pub async fn remove_org_member(
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    let (slug, subject) = path.into_inner();
    svc.remove_member(&identity.0, &identity.1, &slug, &subject)
        .await?;
    Ok(HttpResponse::NoContent().finish())
}

/// The namespaces the organisation owns.
#[utoipa::path(
    get,
    path = "/api/v1/orgs/{slug}/namespaces",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug")),
    responses(
        (status = 200, description = "Namespaces", body = Vec<OrgNamespaceDto>),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/orgs/{slug}/namespaces")]
pub async fn list_org_namespaces(
    path: web::Path<String>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    let list: Vec<OrgNamespaceDto> = svc
        .namespaces(&identity.0, &path)
        .await?
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(HttpResponse::Ok().json(list))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AttachNamespaceRequest {
    pub registry: String,
    pub prefix: String,
}

/// Attach a namespace (§4.2 rules 1–6).
#[utoipa::path(
    post,
    path = "/api/v1/orgs/{slug}/namespaces",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug")),
    request_body = AttachNamespaceRequest,
    responses(
        (status = 201, description = "Attached", body = OrgNamespaceDto),
        (status = 403, description = "Owner and `namespaces:claim` on the registry required"),
        (status = 404, description = "No such organisation or registry"),
        (status = 409, description = "Overlap, sealed, or packages owned outside the organisation"),
        (status = 422, description = "Proxy registry, malformed prefix, or the namespace cap"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/orgs/{slug}/namespaces")]
pub async fn attach_org_namespace(
    path: web::Path<String>,
    body: web::Json<AttachNamespaceRequest>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
    map: web::Data<RegistryMap>,
    modes: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    // Hidden or unknown first (T8), then the registry-tier verb (rule 2).
    svc.visible(&identity.0, &path).await?;
    require_verb(
        &identity,
        Action::NamespacesClaim,
        Some(&body.registry),
        &hot,
    )
    .await?;
    let facts = registry_facts(&body.registry, &map, &modes)?;
    let ns = svc
        .attach(
            &identity.0,
            &identity.1,
            &path,
            &body.registry,
            &body.prefix,
            facts,
        )
        .await?;
    // The caller is an owner or an admin: it sees the operator's facts.
    let operator = Some(svc.operator_facts(&ns).await.into());
    Ok(HttpResponse::Created().json(OrgNamespaceDto {
        registry: ns.registry,
        prefix: ns.prefix,
        operator,
    }))
}

/// Detach a namespace; admins only once a package lies under it.
#[utoipa::path(
    delete,
    path = "/api/v1/orgs/{slug}/namespaces/{registry}/{prefix}",
    tag = "orgs",
    params(
        ("slug" = String, Path, description = "Organisation slug"),
        ("registry" = String, Path, description = "Registry name"),
        ("prefix" = String, Path, description = "Namespace prefix (may contain slashes)"),
    ),
    responses(
        (status = 204, description = "Detached"),
        (status = 403, description = "Owner (or admin) only"),
        (status = 404, description = "No such organisation or namespace"),
        (status = 409, description = "Packages lie under the prefix (non-admin caller)"),
    ),
    security(("bearer_token" = [])),
)]
#[delete("/api/v1/orgs/{slug}/namespaces/{registry}/{prefix:.*}")]
pub async fn detach_org_namespace(
    path: web::Path<(String, String, String)>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    let (slug, registry, prefix) = path.into_inner();
    // Attached prefixes are stored canonical: `Contoso` on NuGet is `contoso`.
    let prefix = match map.type_of(&registry) {
        Some(kind) => kind.canonical_package_name(&prefix).into_owned(),
        None => prefix,
    };
    svc.detach(&identity.0, &identity.1, &slug, &registry, &prefix)
        .await?;
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct OrgPackagesQuery {
    /// Only this registry.
    pub registry: Option<String>,
    #[serde(default)]
    pub page: u64,
    #[serde(default = "default_per_page")]
    pub per_page: u64,
}

fn default_per_page() -> u64 {
    50
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgPackageDto {
    pub registry: String,
    pub name: String,
    pub latest: String,
    pub visibility: Visibility,
    pub updated: DateTime<Utc>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgPackageListResponse {
    pub items: Vec<OrgPackageDto>,
    pub total: u64,
    pub page: u64,
    pub per_page: u64,
}

/// The packages under the organisation's namespaces that the caller may see.
#[utoipa::path(
    get,
    path = "/api/v1/orgs/{slug}/packages",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug"), OrgPackagesQuery),
    responses(
        (status = 200, description = "Packages", body = OrgPackageListResponse),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/orgs/{slug}/packages")]
pub async fn list_org_packages(
    path: web::Path<String>,
    query: web::Query<OrgPackagesQuery>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    let (page, per_page) = crate::handlers::clamp_pagination(query.page, query.per_page);
    let (rows, total) = svc
        .packages(
            &identity.0,
            &path,
            query.registry.as_deref(),
            page * per_page,
            per_page,
        )
        .await?;
    let items = rows
        .into_iter()
        .map(|p| OrgPackageDto {
            registry: p.registry,
            name: p.name,
            latest: p.latest,
            visibility: p.visibility,
            updated: p.updated,
        })
        .collect();
    Ok(HttpResponse::Ok().json(OrgPackageListResponse {
        items,
        total,
        page,
        per_page,
    }))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgCountResponse {
    /// Packages whose owner rows were removed, or whose visibility was rewritten.
    pub count: usize,
}

/// Hand the packages under the organisation's prefixes to it: remove their
/// owner rows. Admins always; an owner when every such owner is a member.
#[utoipa::path(
    post,
    path = "/api/v1/orgs/{slug}/handover",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug")),
    responses(
        (status = 200, description = "Packages handed over", body = OrgCountResponse),
        (status = 403, description = "Owner (or admin) only"),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
        (status = 409, description = "A package is owned outside the organisation (non-admin caller)"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/orgs/{slug}/handover")]
pub async fn handover_org(
    path: web::Path<String>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    let count = svc.handover(&identity.0, &identity.1, &path).await?;
    Ok(HttpResponse::Ok().json(OrgCountResponse { count }))
}

/// *Apply to existing packages*: rewrite the visibility of the packages under
/// the organisation's prefixes to its default, never widening one.
#[utoipa::path(
    post,
    path = "/api/v1/orgs/{slug}/visibility/apply",
    tag = "orgs",
    params(("slug" = String, Path, description = "Organisation slug")),
    responses(
        (status = 200, description = "Packages rewritten", body = OrgCountResponse),
        (status = 403, description = "Owner (or admin) only"),
        (status = 404, description = "No such organisation, or the caller cannot see it"),
        (status = 422, description = "The organisation has no default visibility"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/orgs/{slug}/visibility/apply")]
pub async fn apply_org_visibility(
    path: web::Path<String>,
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    let count = svc
        .apply_default_visibility(&identity.0, &identity.1, &path)
        .await?;
    Ok(HttpResponse::Ok().json(OrgCountResponse { count }))
}

/// The organisations the caller is a member of, with its role.
#[utoipa::path(
    get,
    path = "/api/v1/me/orgs",
    tag = "user",
    responses(
        (status = 200, description = "Memberships", body = Vec<OrgDto>),
        (status = 403, description = "Authentication required"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/me/orgs")]
pub async fn my_orgs(
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    require_authenticated(&identity)?;
    let admin = identity.is_admin();
    let list: Vec<OrgDto> = svc
        .mine(&identity.0)
        .await?
        .into_iter()
        .map(|s| dto(s, admin))
        .collect();
    Ok(HttpResponse::Ok().json(list))
}

/// The organisation owning a package, as the package page names it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PackageOrgDto {
    pub slug: String,
    pub name: String,
}

/// §4.5 *Package page header*: the owning organisation, only when the caller
/// may see its page (`OrgService::owning_org`); otherwise, and on any error,
/// nothing — the header must never say more than `GET /api/v1/orgs/{slug}` (T8).
pub(crate) async fn owning_org(
    hot: &HotConfigLock,
    orgs: Option<&web::Data<Arc<OrgService>>>,
    identity: &AuthIdentity,
    registry: &str,
    package: &str,
) -> Option<PackageOrgDto> {
    let svc = org_service(hot, orgs).await.ok().flatten()?;
    match svc.owning_org(&identity.0, registry, package).await {
        Ok(org) => org.map(|o| PackageOrgDto {
            slug: o.slug,
            name: o.name,
        }),
        Err(e) => {
            tracing::warn!(error = %e, registry, package, "could not resolve the owning organisation");
            None
        }
    }
}

/// Every organisation, for the admin page; `owners == 0` is the worklist of
/// claim-born organisations nobody runs yet.
#[utoipa::path(
    get,
    path = "/api/v1/admin/orgs",
    tag = "orgs",
    responses(
        (status = 200, description = "All organisations", body = Vec<OrgDto>),
        (status = 403, description = "Administrators only"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/orgs")]
pub async fn admin_list_orgs(
    identity: AuthIdentity,
    hot: web::Data<HotConfigLock>,
    orgs: Svc,
) -> Result<impl Responder, AppError> {
    let svc = svc(&hot, &orgs).await?;
    let list: Vec<OrgDto> = svc
        .list_all(&identity.0)
        .await?
        .into_iter()
        .map(|s| dto(s, true))
        .collect();
    Ok(HttpResponse::Ok().json(list))
}
