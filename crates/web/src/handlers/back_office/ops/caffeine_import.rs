//! `POST /api/v1/admin/registries/{registry}/caffeine/import` (RFC 0055
//! §4.2, §4.3 "Import"): a pack from a forge registry, as the caller.
//!
//! Shaped like RFC 0021's `import_registry`, but not authorised like it: no
//! `cache:warm`. The caller needs `releases:publish` on the name here and
//! `source:read` on the repo through the forge registry, and the service
//! checks both before its first forge request.

use std::sync::Arc;

use actix_web::{http::header, post, web, HttpResponse, ResponseError};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use batlehub_core::{
    entities::{NotificationEventType, PackageId},
    services::{
        caffeine::{
            CaffeineImportError, CaffeineImportRequest, CaffeineImportService, CaffeineImportSlots,
        },
        CaffeineHold, LocalRegistryService,
    },
};

use crate::handlers::proxy::caffeine::{metadata, CaffeinePackMetadata};
use crate::handlers::proxy::common::dispatch_notification;
use crate::handlers::security::{hold_visibility, HoldVisibility};
use crate::{error::AppError, extractors::AuthIdentity, services::NotificationService};

/// What a full replica tells the caller to wait, in seconds.
const BUSY_RETRY_AFTER_SECS: &str = "30";

#[derive(Debug, Deserialize, ToSchema)]
pub struct CaffeineImportBody {
    /// A forge registry (`github`, `gitlab`, `forgejo` kind) named in this
    /// registry's `import_from`.
    pub from: String,
    /// `owner/repo` (GitLab: the project path), matching `import_repos`.
    pub repo: String,
    /// A tag or a branch; never a commit SHA, never a name that is both.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// The pack's folder in the repository; the root when absent.
    #[serde(default)]
    pub subdir: Option<String>,
    /// The pack name; must equal the packed `pack.yaml`'s.
    pub name: String,
}

#[derive(Serialize, ToSchema)]
pub struct CaffeineImportResponse {
    /// `false`: the version was already held with the same sha256, and
    /// nothing was written.
    pub created: bool,
    /// Why the version is not served yet — the hold's reason codes
    /// (`SCAN_PENDING`), or a sentence when the caller may not read them;
    /// `null` when it is served.
    pub held: Option<String>,
    pub pack: CaffeinePackMetadata,
}

/// Import a caffeine pack from a forge registry.
#[utoipa::path(
    post,
    path = "/api/v1/admin/registries/{registry}/caffeine/import",
    tag = "back-office",
    params(("registry" = String, Path, description = "The caffeine registry imported into")),
    request_body = CaffeineImportBody,
    responses(
        (status = 200, description = "Already held with the same sha256; nothing written", body = CaffeineImportResponse),
        (status = 201, description = "Imported", body = CaffeineImportResponse),
        (status = 400, description = "Not an owner/repo, an unsafe ref or subdir, a commit SHA, a ref both tag and branch, or the pack refused (RFC 0055 §4.4)"),
        (status = 403, description = "`releases:publish` on the name here, or `source:read` on the repo in the forge registry, is missing; nothing was fetched"),
        (status = 404, description = "No import configured here, a forge or repo this registry does not import from, or no such tag or branch"),
        (status = 409, description = "Held with another sha256, burned, or a publish of it in progress"),
        (status = 413, description = "The tarball or the pack is above its caps"),
        (status = 429, description = "This replica already runs its 4 imports; see `Retry-After`"),
        (status = 502, description = "The forge failed; nothing was stored"),
        (status = 504, description = "The forge did not finish within 2 minutes; nothing was stored"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/admin/registries/{registry}/caffeine/import")]
pub async fn caffeine_import(
    path: web::Path<String>,
    body: web::Json<CaffeineImportBody>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    notifications: web::Data<Option<Arc<NotificationService>>>,
    slots: Option<web::Data<CaffeineImportSlots>>,
) -> Result<HttpResponse, AppError> {
    let registry = path.into_inner();
    let body = body.into_inner();
    let req = CaffeineImportRequest {
        from: body.from,
        repo: body.repo,
        git_ref: body.git_ref,
        subdir: body.subdir,
        name: body.name,
    };
    let svc = CaffeineImportService::new(
        Arc::clone(local_svc.get_ref()),
        Arc::new(batlehub_adapters::registry::CaffeinePackArchiver),
        slots.map_or_else(CaffeineImportSlots::process, |s| s.get_ref().clone()),
    );
    let imported = match svc.import(&registry, &req, &identity.0).await {
        Ok(imported) => imported,
        Err(CaffeineImportError::Core(e)) => return Err(e.into()),
        Err(e @ CaffeineImportError::Busy) => {
            let mut resp = AppError::too_many_requests(e.to_string()).error_response();
            resp.headers_mut().insert(
                header::RETRY_AFTER,
                header::HeaderValue::from_static(BUSY_RETRY_AFTER_SECS),
            );
            return Ok(resp);
        }
        Err(CaffeineImportError::Timeout(m)) => {
            return Err(AppError {
                status: actix_web::http::StatusCode::GATEWAY_TIMEOUT,
                ..AppError::bad_gateway(m)
            })
        }
    };
    if imported.created {
        dispatch_notification(
            &notifications,
            NotificationEventType::PackagePublished,
            &registry,
            &req.name,
            Some(imported.version.clone()),
            identity.0.user_id.as_deref().unwrap_or_default(),
        );
    }
    let stored = local_svc
        .caffeine_stored(&registry, &req.name, &imported.version)
        .await?;
    let held = match &stored.hold {
        None => None,
        Some(CaffeineHold::Unknown) => Some("the verdict store is unavailable".to_owned()),
        Some(CaffeineHold::Verdict(verdict)) => {
            let pkg = PackageId::new(&registry, &req.name, &imported.version);
            Some(
                match hold_visibility(&local_svc.hot, &pkg, &identity.0).await {
                    HoldVisibility::Hidden => "held by a security verdict".to_owned(),
                    _ => verdict
                        .reason_codes
                        .iter()
                        .map(|c| c.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                },
            )
        }
    };
    let pack = metadata(&local_svc, stored, &identity).await;
    let mut resp = if imported.created {
        HttpResponse::Created()
    } else {
        HttpResponse::Ok()
    };
    Ok(resp.json(CaffeineImportResponse {
        created: imported.created,
        held,
        pack,
    }))
}
