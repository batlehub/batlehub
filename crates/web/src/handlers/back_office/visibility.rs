use std::sync::Arc;

use actix_web::{get, put, web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use batlehub_core::{
    entities::{AccessAction, Action, PackageId, Visibility},
    ports::TeamNamespacePort,
    services::AdminService,
};

use super::require_verb_or_namespace_member;
use crate::{error::AppError, extractors::AuthIdentity};

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetVisibilityRequest {
    pub visibility: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VisibilityResponse {
    /// The three-valued enum, not a free string: the console narrowed this by
    /// hand until RFC 0004, and a narrowing the client invents is one the
    /// server can break without noticing.
    pub visibility: Visibility,
}

/// Get the visibility of a package.
///
/// Accessible with the registry's `owners:read` (get) or `owners:write` (set)
/// permission, or as a member of the team that owns the package namespace.
/// The package name may contain slashes (e.g. `"frontend/utils"`).
#[utoipa::path(
    get,
    path = "/api/v1/admin/registries/{registry}/packages/{name}/visibility",
    tag = "back-office",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name"     = String, Path, description = "Package name (may contain slashes)"),
    ),
    responses(
        (status = 200, description = "Current visibility", body = VisibilityResponse),
        (status = 403, description = "Owners permission or namespace membership required"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/registries/{registry}/packages/{name:.*}/visibility")]
pub async fn get_package_visibility(
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    store: web::Data<Arc<dyn TeamNamespacePort>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    let (registry, name) = path.into_inner();
    require_verb_or_namespace_member(
        &identity,
        Action::OwnersRead,
        &registry,
        &name,
        store.as_ref().as_ref(),
        &hot,
    )
    .await?;
    let vis = store
        .get_visibility(&registry, &name)
        .await
        .map_err(AppError::from)?;
    Ok(HttpResponse::Ok().json(VisibilityResponse { visibility: vis }))
}

/// Set the visibility of a package (all versions simultaneously).
///
/// Requires `owners:write` at the package (an organisation owner holds it at
/// its namespaces). A non-admin may not set a value wider than the operator's
/// TOML visibility there, and `team` needs an attached namespace (`422`).
/// Accepted values: `"public"`, `"internal"`, `"team"`, `"private"`.
/// The package name may contain slashes (e.g. `"frontend/utils"`).
#[utoipa::path(
    put,
    path = "/api/v1/admin/registries/{registry}/packages/{name}/visibility",
    tag = "back-office",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name"     = String, Path, description = "Package name (may contain slashes)"),
    ),
    request_body = SetVisibilityRequest,
    responses(
        (status = 204, description = "Visibility updated"),
        (status = 400, description = "Invalid visibility value"),
        (status = 403, description = "`owners:write` at the package required"),
        (status = 422, description = "Wider than the operator allows, or `team` outside an organisation"),
    ),
    security(("bearer_token" = [])),
)]
#[put("/api/v1/admin/registries/{registry}/packages/{name:.*}/visibility")]
pub async fn set_package_visibility(
    path: web::Path<(String, String)>,
    body: web::Json<SetVisibilityRequest>,
    identity: AuthIdentity,
    store: web::Data<Arc<dyn TeamNamespacePort>>,
    admin_svc: web::Data<Arc<AdminService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
    local_svc: Option<web::Data<Arc<batlehub_core::services::LocalRegistryService>>>,
) -> Result<impl Responder, AppError> {
    let (registry, name) = path.into_inner();
    // RFC 0015-bis §4.2: `owners:write` at the package, not "any group member".
    super::require_verb_at_package(&identity, Action::OwnersWrite, &registry, &name, &hot).await?;
    // Under an org, an owner row kept by migration 076 does not count (§4.2).
    batlehub_core::services::organisation::org_write_gate(
        &hot,
        local_svc.as_ref().and_then(|s| s.ownership.as_deref()),
        &PackageId::new(&registry, &name, ""),
        &identity.0,
        Action::OwnersWrite,
    )
    .await?;
    let vis: Visibility = body
        .visibility
        .parse()
        .map_err(|e: String| AppError::bad_request(e))?;
    check_override(&identity, &registry, &name, vis, &hot).await?;
    store
        .set_visibility(&registry, &name, vis)
        .await
        .map_err(AppError::from)?;

    // Visibility applies to all versions at once, so — like ownership — the
    // audit event carries an empty version to mean "the package as a whole".
    let pkg = PackageId {
        registry,
        name,
        version: String::new(),
        artifact: None,
        role: Default::default(),
    };
    admin_svc
        .record_package_action(&pkg, AccessAction::SetVisibility, &identity.0, &identity.1)
        .await;

    Ok(HttpResponse::NoContent().finish())
}

/// RFC 0015-bis §4.2/§4.3 (T4): the override cap and the `team` rule.
async fn check_override(
    identity: &AuthIdentity,
    registry: &str,
    name: &str,
    vis: Visibility,
    hot: &batlehub_core::services::hot_config::HotConfigLock,
) -> Result<(), AppError> {
    use batlehub_core::services::organisation::{attached_namespace, org_store, wider_than};
    if !identity.is_admin() {
        let floor = hot
            .read()
            .await
            .policy_tiers
            .get(registry)
            .map_or(Visibility::Public, |t| {
                t.path_for(name).resolve().visibility
            });
        if wider_than(vis, floor) {
            return Err(AppError::unprocessable(format!(
                "\"{vis}\" is wider than the operator allows here ({floor})"
            )));
        }
    }
    if vis == Visibility::Team
        && org_store(hot).await.is_some()
        && attached_namespace(hot, registry, name).await?.is_none()
    {
        return Err(AppError::unprocessable(format!(
            "'team' visibility needs an organisation, and '{name}' lies outside every attached namespace"
        )));
    }
    Ok(())
}
