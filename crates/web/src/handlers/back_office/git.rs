//! The git mirrors' admin routes (RFC 0056 §6.5, §5.5): the warm path, which
//! fills a registry's mirrors ahead of time as a background job, and the
//! export that carries them across the air gap. Admin only; neither is a
//! proxy route, so neither is reached by a client's credential.

use std::sync::Arc;

use actix_web::{get, post, web, HttpResponse};
use futures::StreamExt;
use serde::Deserialize;
use utoipa::ToSchema;

use batlehub_core::entities::{Action, GitMirrorStatus, GitWarmJob};
use batlehub_core::services::git::{GitCarryError, GitService, GitWarmError};
use batlehub_core::services::ProxyService;

use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::handlers::schemas::ArtifactBytes;

/// What to warm.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct GitWarmRequest {
    /// Repositories to warm, each listed in `[registries.git].repos`. Empty or
    /// absent: every entry that names no glob; the globs are reported skipped.
    #[serde(default)]
    pub repos: Vec<String>,
}

/// Start filling a registry's git mirrors ahead of time.
#[utoipa::path(
    post,
    path = "/api/v1/admin/registries/{registry}/git/warm",
    tag = "back-office",
    params(("registry" = String, Path, description = "A forge registry with `[git] enabled`")),
    request_body(content = GitWarmRequest, content_type = "application/json"),
    responses(
        (status = 202, description = "The job, running in the background", body = GitWarmJob),
        (status = 400, description = "A repository not listed in `[registries.git].repos`, or not a repository path"),
        (status = 403, description = "`system:write` required"),
        (status = 404, description = "No such registry, or `[git]` off"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/admin/registries/{registry}/git/warm")]
pub async fn start_git_warm(
    registry: web::Path<String>,
    body: Option<web::Json<GitWarmRequest>>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<HttpResponse, AppError> {
    let registry = registry.into_inner();
    super::require_verb(&identity, Action::SystemWrite, Some(&registry), &svc.hot).await?;
    let names = body.map(|b| b.into_inner().repos).unwrap_or_default();
    let job = GitService::new(Arc::clone(&svc.hot))
        .warm(&registry, &names)
        .await
        .map_err(|e| match e {
            GitWarmError::NoFacet(_) => AppError::not_found(e.to_string()),
            GitWarmError::NotListed { .. } | GitWarmError::NotARepository(_) => {
                AppError::bad_request(e.to_string())
            }
            GitWarmError::Store(e) => AppError::from(e),
        })?;
    tracing::info!(registry = %registry, job = %job.id, by = ?identity.0.user_id, "git warm: started");
    Ok(HttpResponse::Accepted().json(job))
}

/// A warm job's progress.
#[utoipa::path(
    get,
    path = "/api/v1/admin/registries/{registry}/git/warm/{job}",
    tag = "back-office",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("job" = String, Path, description = "The id `POST …/git/warm` answered"),
    ),
    responses(
        (status = 200, description = "The job; `finished_at` is set once every repository is done", body = GitWarmJob),
        (status = 403, description = "`system:read` required"),
        (status = 404, description = "No such job for this registry"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/registries/{registry}/git/warm/{job}")]
pub async fn get_git_warm(
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<web::Json<GitWarmJob>, AppError> {
    let (registry, id) = path.into_inner();
    super::require_verb(&identity, Action::SystemRead, Some(&registry), &svc.hot).await?;
    GitService::new(Arc::clone(&svc.hot))
        .warm_job(&id)
        .await
        .map_err(AppError::from)?
        .filter(|job| job.registry == registry)
        .map(web::Json)
        .ok_or_else(|| AppError::not_found(format!("no warm job '{id}' for registry '{registry}'")))
}

/// A registry's git mirrors in one line, and the repositories refused as too
/// large at their last refresh (RFC 0056 §4.4): the console's registry view.
/// Counts only the entries and repositories the caller may clone.
#[utoipa::path(
    get,
    path = "/api/v1/admin/registries/{registry}/git",
    tag = "back-office",
    params(("registry" = String, Path, description = "A forge registry with `[git] enabled`")),
    responses(
        (status = 200, description = "The mirror line and the `git.too-large` warnings", body = GitMirrorStatus),
        (status = 403, description = "`system:read` required"),
        (status = 404, description = "No such registry, or `[git]` off"),
        (status = 503, description = "The head rows could not be read"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/registries/{registry}/git")]
pub async fn get_git_status(
    registry: web::Path<String>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<web::Json<GitMirrorStatus>, AppError> {
    let registry = registry.into_inner();
    super::require_verb(&identity, Action::SystemRead, Some(&registry), &svc.hot).await?;
    GitService::new(Arc::clone(&svc.hot))
        .mirror_status(&identity.0, &registry)
        .await
        .map_err(|e| AppError::service_unavailable(e.to_string()))?
        .map(web::Json)
        .ok_or_else(|| AppError::not_found(format!("registry '{registry}' has no [git] facet")))
}

/// Stream a registry's git mirrors for the air gap: an unsigned version-2
/// bundle, the manifest last, which `batlehub-cli git export --sign-key` signs.
#[utoipa::path(
    get,
    path = "/api/v1/admin/registries/{registry}/git/export",
    tag = "back-office",
    params(("registry" = String, Path, description = "A forge registry with `[git] enabled`")),
    responses(
        (status = 200, description = "A tar: `blobs/{sha256}` per pack, index and snapshot, then `manifest.json`", body = ArtifactBytes, content_type = "application/x-tar"),
        (status = 403, description = "`system:write` required"),
        (status = 404, description = "No such registry, or `[git]` off"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/registries/{registry}/git/export")]
pub async fn export_git_mirrors(
    registry: web::Path<String>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<HttpResponse, AppError> {
    let registry = registry.into_inner();
    super::require_verb(&identity, Action::SystemWrite, Some(&registry), &svc.hot).await?;
    let stream = GitService::new(Arc::clone(&svc.hot))
        .export(&registry)
        .await
        .map_err(|e| match e {
            GitCarryError::NoFacet(_) => AppError::not_found(e.to_string()),
            GitCarryError::Refused(_) => AppError::service_unavailable(e.to_string()),
        })?;
    tracing::info!(registry = %registry, by = ?identity.0.user_id, "git export: started");
    Ok(HttpResponse::Ok()
        .content_type("application/x-tar")
        .streaming(stream.map(|chunk| chunk.map_err(actix_web::error::ErrorBadGateway))))
}
