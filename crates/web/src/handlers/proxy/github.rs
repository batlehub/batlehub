use std::sync::Arc;

use actix_web::{get, web, HttpRequest, Responder};

use batlehub_core::{entities::PackageId, services::ProxyService};

use super::common::{proxy_document, proxy_stream};
use crate::handlers::schemas::{ArtifactBytes, UpstreamDocument};
use crate::{error::AppError, extractors::AuthIdentity, RegistryMap};
use batlehub_core::entities::Action;

/// Forgejo/Gitea expose an identical release URL scheme (`{owner}/{repo}/releases…`)
/// and the same `PackageId` semantics as GitHub, so they share these handlers — the
/// concrete upstream client is resolved by registry *name* in `ProxyService`. The
/// guard therefore accepts both `github` and `forgejo` registry types.
fn require_github(registry: &str, map: &RegistryMap) -> Result<(), AppError> {
    match map.type_of(registry) {
        Some(batlehub_core::entities::RegistryKind::Github)
        | Some(batlehub_core::entities::RegistryKind::Forgejo) => Ok(()),
        Some(_) => Err(AppError::not_found(format!(
            "registry '{registry}' is not a github or forgejo registry"
        ))),
        None => Err(AppError::not_found(format!(
            "unknown registry '{registry}'"
        ))),
    }
}

/// Validate the registry, build the `PackageId` for a GitHub resource, and stream it
/// from upstream/cache.
///
/// `artifact` is appended via `PackageId::with_artifact` when present.
#[allow(clippy::too_many_arguments)]
async fn github_proxy(
    registry: &str,
    repo: String,
    pkg_ref: impl Into<String>,
    artifact: Option<String>,
    scope: Action,
    svc: web::Data<Arc<ProxyService>>,
    identity: AuthIdentity,
    map: &RegistryMap,
) -> Result<impl Responder, AppError> {
    require_github(registry, map)?;
    let mut pkg = PackageId::new(registry, repo, pkg_ref);
    if let Some(artifact) = artifact {
        pkg = pkg.with_artifact(artifact);
    }
    proxy_stream(svc, pkg, identity, scope, None).await
}

/// List GitHub releases for a repository.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/releases",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
    ),
    responses(
        (status = 200, description = "Release list (GitHub API JSON)", body = Vec<UpstreamDocument>),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry"),
        (status = 500, description = "Internal error"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/releases")]
pub async fn list_releases(
    req: HttpRequest,
    path: web::Path<(String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo) = path.into_inner();
    require_github(&registry, &map)?;
    // A listing, not an artifact: `proxy_document` removes administratively
    // blocked releases before a client picks one and is then refused its assets.
    //
    // The public base is what RFC 0019 §4.2 *API reads* needs: every
    // `tarball_url` and `browser_download_url` in the document is repointed
    // at this proxy, so a client that follows the release JSON instead of
    // building a path does not walk past every rule on the way to the forge.
    proxy_document(
        svc,
        PackageId::listing(&registry, format!("{owner}/{repo}"), "releases"),
        identity,
        Action::ReleasesRead,
        batlehub_core::ports::DocumentKind::Versions,
        crate::handlers::proxy::common::registry_public_base(&req, &registry),
    )
    .await
}

/// Get a specific GitHub release by tag.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/releases/tags/{tag}",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
        ("tag"      = String, Path, description = "Release tag"),
    ),
    responses(
        (status = 200, description = "Release metadata", body = UpstreamDocument),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/releases/tags/{tag}")]
pub async fn get_release(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo, tag) = path.into_inner();
    require_github(&registry, &map)?;
    // The document `mise` reads to find an asset: its URLs are repointed at
    // this proxy (RFC 0019 §4.2 *API reads*).
    crate::handlers::proxy::common::proxy_release_document(
        svc,
        PackageId::new(&registry, format!("{owner}/{repo}"), tag),
        identity,
        Action::ReleasesRead,
        crate::handlers::proxy::common::registry_public_base(&req, &registry),
    )
    .await
}

/// Download a GitHub release asset by ID.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/releases/assets/{asset_id}",
    tag = "proxy/github",
    params(
        ("registry"  = String, Path, description = "Registry name"),
        ("owner"     = String, Path, description = "Repository owner"),
        ("repo"      = String, Path, description = "Repository name"),
        ("asset_id"  = String, Path, description = "Asset ID"),
    ),
    responses(
        (status = 200, description = "Asset binary stream", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/releases/assets/{asset_id}")]
pub async fn download_asset(
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    map: web::Data<RegistryMap>,
    req: HttpRequest,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo, asset_id) = path.into_inner();
    let tag =
        web::Query::<std::collections::HashMap<String, String>>::from_query(req.query_string())
            .ok()
            .and_then(|q| q.into_inner().remove("tag"))
            .unwrap_or_else(|| "unknown".to_owned());
    github_proxy(
        &registry,
        format!("{owner}/{repo}"),
        tag,
        Some(asset_id),
        Action::ReleasesRead,
        svc,
        identity,
        &map,
    )
    .await
}

/// Download a GitHub release asset by filename.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/releases/download/{tag}/{filename}",
    tag = "proxy/github",
    params(
        ("registry"  = String, Path, description = "Registry name"),
        ("owner"     = String, Path, description = "Repository owner"),
        ("repo"      = String, Path, description = "Repository name"),
        ("tag"       = String, Path, description = "Release tag"),
        ("filename"  = String, Path, description = "Asset filename"),
    ),
    responses(
        (status = 200, description = "Asset binary stream", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 404, description = "Asset not found or unknown registry"),
        (status = 403, description = "Access denied"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/releases/download/{tag}/{filename}")]
pub async fn download_asset_by_name(
    path: web::Path<(String, String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo, tag, filename) = path.into_inner();
    github_proxy(
        &registry,
        format!("{owner}/{repo}"),
        tag,
        Some(format!("filename/{filename}")),
        Action::ReleasesRead,
        svc,
        identity,
        &map,
    )
    .await
}

/// Download a GitHub source tarball.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/tarball/{tag}",
    operation_id = "github_download_tarball",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
        ("tag"      = String, Path, description = "Release tag"),
    ),
    responses(
        (status = 200, description = "Source tarball stream", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/tarball/{tag}")]
pub async fn download_tarball(
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo, tag) = path.into_inner();
    let artifact = format!("tarball/{tag}");
    github_proxy(
        &registry,
        format!("{owner}/{repo}"),
        tag,
        Some(artifact),
        Action::SourceRead,
        svc,
        identity,
        &map,
    )
    .await
}

/// Download a GitHub zip archive.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/zipball/{tag}",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
        ("tag"      = String, Path, description = "Release tag"),
    ),
    responses(
        (status = 200, description = "Zip archive stream", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/zipball/{tag}")]
pub async fn download_zipball(
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo, tag) = path.into_inner();
    github_proxy(
        &registry,
        format!("{owner}/{repo}"),
        tag,
        Some("zipball".to_owned()),
        Action::SourceRead,
        svc,
        identity,
        &map,
    )
    .await
}

/// A raw file at raw.githubusercontent.com's path shape, `{owner}/{repo}/{ref}/{path}`,
/// so postmortem's `github_raw` endpoint can be `https://<host>/proxy/<registry>/raw.githubusercontent.com`.
/// The `raw.githubusercontent.com` segment cannot be a GitHub owner (no dots in a login),
/// so no repository is shadowed. `HEAD` is the repository's default branch, read through
/// the same cached document as the `repository` family, after the caller is authorized.
/// Everything else is [`download_raw`]: the raw policy, the mutable-ref rules, the cache.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/raw.githubusercontent.com/{owner}/{repo}/{git_ref}/{path}",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
        ("git_ref"  = String, Path, description = "Branch, tag, commit SHA, or `HEAD` for the default branch"),
        ("path"     = String, Path, description = "File path within the repository"),
    ),
    responses(
        (status = 200, description = "Raw file content", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 400, description = "Not a repository name"),
        (status = 403, description = "Access denied, or raw is off for this registry"),
        (status = 404, description = "File, repository or registry not found"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/raw.githubusercontent.com/{owner}/{repo}/{git_ref}/{path:.*}")]
pub async fn download_raw_githubusercontent(
    path: web::Path<(String, String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo, git_ref, file_path) = path.into_inner();
    let owner_repo = format!("{owner}/{repo}");
    let git_ref = if git_ref == "HEAD" {
        require_github(&registry, &map)?;
        batlehub_core::services::validate_package_name(&owner_repo).map_err(AppError::from)?;
        super::forge_api::validate_forge_repo(&owner_repo)?;
        let client = svc
            .hot
            .read()
            .await
            .registries
            .get(&registry)
            .cloned()
            .ok_or_else(|| AppError::not_found(format!("unknown registry '{registry}'")))?;
        let client = super::forge_api::authorize_repo_read(
            &svc,
            &identity,
            client,
            &registry,
            &owner_repo,
            Action::SourceRead,
        )
        .await?;
        let doc =
            super::forge_api::repository_document(&svc, client, &registry, &owner_repo).await?;
        if doc.status != 200 {
            return Err(AppError::not_found(format!("{owner_repo} not found")));
        }
        serde_json::from_slice::<serde_json::Value>(&doc.bytes.body)
            .ok()
            .and_then(|v| v.get("default_branch")?.as_str().map(str::to_owned))
            .ok_or_else(|| AppError::bad_gateway(format!("{owner_repo}: no default branch")))?
    } else {
        git_ref
    };
    github_proxy(
        &registry,
        owner_repo,
        git_ref,
        Some(format!("raw/{file_path}")),
        Action::SourceRead,
        svc,
        identity,
        &map,
    )
    .await
}

/// Download a raw file from a GitHub repository.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/raw/{git_ref}/{path}",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
        ("git_ref"  = String, Path, description = "Branch, tag, or commit SHA"),
        ("path"     = String, Path, description = "File path within the repository"),
    ),
    responses(
        (status = 200, description = "Raw file content", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 404, description = "File not found or unknown registry"),
        (status = 403, description = "Access denied"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/raw/{git_ref}/{path:.*}")]
pub async fn download_raw(
    path: web::Path<(String, String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo, git_ref, file_path) = path.into_inner();
    let artifact = format!("raw/{file_path}");
    github_proxy(
        &registry,
        format!("{owner}/{repo}"),
        git_ref,
        Some(artifact),
        Action::SourceRead,
        svc,
        identity,
        &map,
    )
    .await
}
