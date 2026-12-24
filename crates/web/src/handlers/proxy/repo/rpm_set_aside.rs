//! Remove one RPM pair the RFC 0054 migration set aside (TD-0011): a record
//! that is unreadable, names a package the server now refuses or another
//! package than its path, or a legacy object the migration cannot move. A
//! package the server serves, or one the migration will still move, is
//! refused: this is not a general delete.

use std::sync::Arc;

use actix_web::{delete, web, HttpResponse, Responder};
use serde::Serialize;
use utoipa::ToSchema;

use batlehub_adapters::repo::rpm;
use batlehub_core::{
    entities::{AccessAction, Action, RegistryKind},
    error::CoreError,
    ports::StorageBackend,
    services::{hot_config::HotConfigLock, validate_path_safe, LocalRegistryService},
};

use super::publish::{regenerate_rpm, regenerate_until_settled, rpm_sidecar_key};
use super::repo_storage_key;
use super::rpm_migration::{corrupt_marker_for, movable};
use crate::{
    error::AppError, extractors::AuthIdentity, handlers::back_office::require_verb, RegistryMap,
    RegistryModeMap, RepoSignerMap,
};

/// What the record at `_index/rpm/{id}.json` is.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Missing,
    /// Served at its own path.
    Served,
    /// A legacy object a later pass moves.
    Pending,
    /// Set aside, for this reason.
    SetAside(&'static str),
}

/// Judge the pair at `packages/{id}.rpm` the way the migration does.
pub async fn verdict(
    storage: &dyn StorageBackend,
    registry: &str,
    id: &str,
) -> Result<Verdict, CoreError> {
    let Some(raw) = storage.retrieve(&rpm_sidecar_key(registry, id)).await? else {
        return Ok(Verdict::Missing);
    };
    let raw = batlehub_core::ports::collect_byte_stream(raw.stream).await?;
    let Ok(pkg) = serde_json::from_slice::<rpm::RpmPackage>(&raw) else {
        return Ok(Verdict::SetAside("its record is unreadable"));
    };
    if rpm::check_coordinate(&pkg).is_err() {
        return Ok(Verdict::SetAside(
            "its record names a package the server refuses",
        ));
    }
    if pkg.storage_path() == id {
        return Ok(Verdict::Served);
    }
    if pkg.epoch == 0 || pkg.legacy_storage_id() != id {
        return Ok(Verdict::SetAside(
            "its record names another package than its path",
        ));
    }
    if movable(storage, registry, &pkg).await? {
        return Ok(Verdict::Pending);
    }
    Ok(Verdict::SetAside("the migration cannot move it"))
}

#[derive(Serialize, ToSchema)]
pub struct RemovedSetAside {
    /// The path removed, below `packages/` and without `.rpm`.
    pub id: String,
    /// Why the migration had set it aside.
    pub reason: String,
}

/// Remove one RPM pair the epoch migration set aside (RFC 0054, TD-0011).
///
/// `id` is the path below `packages/` without `.rpm`, as the migration's
/// warning names its record (`_index/rpm/<id>.json`). Deletes the file, then
/// the record, then regenerates `repodata/`.
#[utoipa::path(
    delete,
    path = "/api/v1/admin/registries/{registry}/rpm/set-aside/{id}",
    tag = "back-office",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("id" = String, Path, description = "Path below `packages/`, without `.rpm`"),
    ),
    responses(
        (status = 200, description = "Pair removed; repodata regenerated", body = RemovedSetAside),
        (status = 400, description = "Invalid id"),
        (status = 403, description = "`releases:delete` required"),
        (status = 404, description = "Unknown or non-local rpm registry, or no such pair"),
        (status = 409, description = "The pair is served, or the migration still moves it"),
    ),
    security(("bearer_token" = [])),
)]
#[allow(clippy::too_many_arguments)]
#[delete("/api/v1/admin/registries/{registry}/rpm/set-aside/{id:.*}")]
pub async fn delete_rpm_set_aside(
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
    signers: web::Data<RepoSignerMap>,
    hot: web::Data<HotConfigLock>,
) -> Result<impl Responder, AppError> {
    let (registry, id) = path.into_inner();
    // The instance tier, as `bulk_delete`: `role:user` holds `releases:delete` on
    // every local registry for its own packages, and this route checks no owner.
    require_verb(&identity, Action::ReleasesDelete, None, &hot).await?;
    super::super::common::require_registry_type(&registry, RegistryKind::Rpm, &map)?;
    super::super::common::require_local_mode(&registry, &mode_map)?;
    if id.is_empty() {
        return Err(AppError::bad_request("id must not be empty"));
    }
    validate_path_safe("id", &id).map_err(|e| AppError::bad_request(e.to_string()))?;

    let storage = local_svc.storage.as_ref();
    let reason = match verdict(storage, &registry, &id).await? {
        Verdict::Missing => return Err(AppError::not_found(format!("no rpm record at '{id}'"))),
        Verdict::Served => {
            return Err(AppError::conflict(format!(
                "'{id}' is a package the registry serves, not one the migration set aside"
            )))
        }
        Verdict::Pending => {
            return Err(AppError::conflict(format!(
                "the migration still moves '{id}'; nothing to remove"
            )))
        }
        Verdict::SetAside(reason) => reason,
    };
    let record = match storage.retrieve(&rpm_sidecar_key(&registry, &id)).await? {
        Some(a) => serde_json::from_slice::<rpm::RpmPackage>(
            &batlehub_core::ports::collect_byte_stream(a.stream).await?,
        )
        .ok(),
        None => None,
    };

    // File before record: a crash in between leaves a record without a file,
    // which this route still removes.
    storage
        .delete(&repo_storage_key(&registry, &format!("packages/{id}.rpm")))
        .await?;
    storage.delete(&rpm_sidecar_key(&registry, &id)).await?;
    storage.delete(&corrupt_marker_for(&registry, &id)).await?;
    let signer = signers.get(&registry);
    regenerate_until_settled(storage, &format!("local:{registry}/_index/rpm/"), || {
        regenerate_rpm(storage, &registry, signer.as_deref())
    })
    .await?;

    let (name, version) = record
        .map(|p| (p.name, p.version))
        .unwrap_or_else(|| (id.clone(), String::new()));
    local_svc
        .record_lifecycle_action(
            &registry,
            &name,
            &version,
            AccessAction::Delete,
            &identity.0,
        )
        .await;
    tracing::info!(
        registry,
        id,
        reason,
        "rpm: removed a pair the epoch migration set aside"
    );

    Ok(HttpResponse::Ok().json(RemovedSetAside {
        id,
        reason: reason.to_owned(),
    }))
}
