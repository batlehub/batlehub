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
/// Accessible with the registry's `owners:read` (get) or `owners:write` (set)
/// permission, or as a member of the team that owns the package namespace.
/// Accepted values: `"public"`, `"internal"`, `"team"`.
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
        (status = 403, description = "Owners permission or namespace membership required"),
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
) -> Result<impl Responder, AppError> {
    let (registry, name) = path.into_inner();
    require_verb_or_namespace_member(
        &identity,
        Action::OwnersWrite,
        &registry,
        &name,
        store.as_ref().as_ref(),
        &hot,
    )
    .await?;
    let vis: Visibility = body
        .visibility
        .parse()
        .map_err(|e: String| AppError::bad_request(e))?;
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
