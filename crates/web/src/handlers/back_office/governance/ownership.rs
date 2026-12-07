use std::sync::Arc;

use actix_web::{delete, get, post, web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use batlehub_core::{
    entities::{AccessAction, PackageId},
    ports::{OwnerEntry, OwnershipPort},
    services::{AdminService, LocalRegistryService},
};

use crate::{error::AppError, extractors::AuthIdentity};

fn require_ownership(
    local_svc: &LocalRegistryService,
) -> Result<&Arc<dyn OwnershipPort>, AppError> {
    local_svc
        .ownership
        .as_ref()
        .ok_or_else(|| AppError::service_unavailable("ownership not configured"))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OwnerEntryDto {
    pub principal_type: String,
    pub principal_id: String,
    pub role: String,
    pub granted_by: Option<String>,
}

impl From<OwnerEntry> for OwnerEntryDto {
    fn from(e: OwnerEntry) -> Self {
        Self {
            principal_type: e.principal_type,
            principal_id: e.principal_id,
            role: e.role,
            granted_by: e.granted_by,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AddOwnerRequest {
    pub principal_type: String,
    pub principal_id: String,
    #[serde(default = "default_role")]
    pub role: String,
    pub granted_by: Option<String>,
}

fn default_role() -> String {
    "maintainer".to_owned()
}

/// List owners of a package.
#[utoipa::path(
    get,
    path = "/api/v1/admin/registries/{registry}/packages/{name}/owners",
    tag = "back-office",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name" = String, Path, description = "Package name"),
    ),
    responses(
        (status = 200, description = "Owner list", body = Vec<OwnerEntryDto>),
        (status = 403, description = "`owners:read` at the package required"),
        (status = 503, description = "Ownership not configured"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/registries/{registry}/packages/{name}/owners")]
pub async fn list_package_owners(
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    let (registry, name) = path.into_inner();
    // RFC 0015-bis §4.4: at the package's resource, where an org owner holds it.
    crate::handlers::back_office::require_verb_at_package(
        &identity,
        batlehub_core::entities::Action::OwnersRead,
        &registry,
        &name,
        &hot,
    )
    .await?;
    let ownership = require_ownership(&local_svc)?;
    let owners: Vec<OwnerEntryDto> = ownership
        .list_owners(&registry, &name)
        .await
        .map_err(AppError::from)?
        .into_iter()
        .map(OwnerEntryDto::from)
        .collect();
    Ok(HttpResponse::Ok().json(owners))
}

/// A user owner is stored as `<provider>:<id>` (what `explicit_owner` compares
/// against); a bare id is scoped to the one provider that yields user ids, and
/// refused when there are several. Group owners pass through unchanged.
pub(crate) async fn scope_owner_principal(
    hot: &batlehub_core::services::hot_config::HotConfigLock,
    principal_type: &str,
    principal_id: &str,
) -> Result<String, AppError> {
    if principal_type != "user" {
        return Ok(principal_id.to_owned());
    }
    let providers = hot.read().await.user_providers.clone();
    batlehub_core::entities::scope_user_principal(principal_id, &providers)
        .map_err(AppError::bad_request)
}

/// Add an owner to a package.
#[utoipa::path(
    post,
    path = "/api/v1/admin/registries/{registry}/packages/{name}/owners",
    tag = "back-office",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name" = String, Path, description = "Package name"),
    ),
    request_body = AddOwnerRequest,
    responses(
        (status = 204, description = "Owner added"),
        (status = 403, description = "`owners:write` at the package required"),
        (status = 409, description = "Already an owner, or the package lies under an organisation"),
        (status = 503, description = "Ownership not configured"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/admin/registries/{registry}/packages/{name}/owners")]
pub async fn add_package_owner(
    path: web::Path<(String, String)>,
    body: web::Json<AddOwnerRequest>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    admin_svc: web::Data<Arc<AdminService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    let (registry, name) = path.into_inner();
    // RFC 0015-bis §4.4: at the package's resource, where an org owner holds it.
    crate::handlers::back_office::require_verb_at_package(
        &identity,
        batlehub_core::entities::Action::OwnersWrite,
        &registry,
        &name,
        &hot,
    )
    .await?;
    let ownership = require_ownership(&local_svc)?;
    // RFC 0015-bis §4.2: under an attached namespace the organisation is the
    // owner; a new owner row would be a second authority beside it.
    if let Some(ns) =
        batlehub_core::services::organisation::attached_namespace(&hot, &registry, &name).await?
    {
        return Err(AppError::conflict(format!(
            "'{name}' is owned by organisation '{}'; manage its members at /orgs/{}",
            ns.slug, ns.slug
        )));
    }
    let principal_id =
        scope_owner_principal(&hot, &body.principal_type, &body.principal_id).await?;
    ownership
        .add_owner(
            &registry,
            &name,
            OwnerEntry {
                principal_type: body.principal_type.clone(),
                principal_id,
                role: body.role.clone(),
                granted_by: body.granted_by.clone(),
            },
        )
        .await
        .map_err(AppError::from)?;

    // Ownership is not version-scoped, so the audit event carries an empty
    // version to indicate "the package as a whole" (see `record_package_action`
    // callers in visibility.rs for the same convention).
    let pkg = PackageId {
        registry,
        name,
        version: String::new(),
        artifact: None,
        role: Default::default(),
    };
    admin_svc
        .record_package_action(&pkg, AccessAction::AddOwner, &identity.0, &identity.1)
        .await;

    Ok(HttpResponse::NoContent().finish())
}

/// Remove an owner from a package.
#[utoipa::path(
    delete,
    path = "/api/v1/admin/registries/{registry}/packages/{name}/owners/{principal_type}/{principal_id}",
    tag = "back-office",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name" = String, Path, description = "Package name"),
        ("principal_type" = String, Path, description = "\"user\" or \"group\""),
        ("principal_id" = String, Path, description = "`<provider>:<user id>` or group name"),
    ),
    responses(
        (status = 204, description = "Owner removed"),
        (status = 403, description = "`owners:write` at the package required"),
        (status = 503, description = "Ownership not configured"),
    ),
    security(("bearer_token" = [])),
)]
#[delete(
    "/api/v1/admin/registries/{registry}/packages/{name}/owners/{principal_type}/{principal_id}"
)]
pub async fn remove_package_owner(
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    admin_svc: web::Data<Arc<AdminService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    let (registry, name, principal_type, principal_id) = path.into_inner();
    // RFC 0015-bis §4.4: at the package's resource, where an org owner holds it.
    crate::handlers::back_office::require_verb_at_package(
        &identity,
        batlehub_core::entities::Action::OwnersWrite,
        &registry,
        &name,
        &hot,
    )
    .await?;
    let ownership = require_ownership(&local_svc)?;
    // Under an org, an owner row kept by migration 076 does not count (§4.2).
    batlehub_core::services::organisation::org_write_gate(
        &hot,
        Some(ownership.as_ref()),
        &PackageId::new(&registry, &name, ""),
        &identity.0,
        batlehub_core::entities::Action::OwnersWrite,
    )
    .await?;
    let principal_id = scope_owner_principal(&hot, &principal_type, &principal_id).await?;
    ownership
        .remove_owner(&registry, &name, &principal_type, &principal_id)
        .await
        .map_err(AppError::from)?;

    let pkg = PackageId {
        registry,
        name,
        version: String::new(),
        artifact: None,
        role: Default::default(),
    };
    admin_svc
        .record_package_action(&pkg, AccessAction::RemoveOwner, &identity.0, &identity.1)
        .await;

    Ok(HttpResponse::NoContent().finish())
}

#[cfg(test)]
mod tests {
    use super::{default_role, OwnerEntryDto};
    use batlehub_core::ports::OwnerEntry;

    #[test]
    fn default_role_is_maintainer() {
        assert_eq!(default_role(), "maintainer");
    }

    #[test]
    fn owner_entry_dto_conversion() {
        let entry = OwnerEntry {
            principal_type: "user".into(),
            principal_id: "alice".into(),
            role: "admin".into(),
            granted_by: Some("bob".into()),
        };
        let dto = OwnerEntryDto::from(entry);
        assert_eq!(dto.principal_type, "user");
        assert_eq!(dto.principal_id, "alice");
        assert_eq!(dto.role, "admin");
        assert_eq!(dto.granted_by.as_deref(), Some("bob"));
    }

    #[test]
    fn owner_entry_dto_none_granted_by() {
        let entry = OwnerEntry {
            principal_type: "group".into(),
            principal_id: "devs".into(),
            role: "maintainer".into(),
            granted_by: None,
        };
        let dto = OwnerEntryDto::from(entry);
        assert!(dto.granted_by.is_none());
    }
}
