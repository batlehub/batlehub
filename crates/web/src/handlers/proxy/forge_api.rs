//! The typed read-only JSON routes `[registries.api_reads]` adds (RFC 0019
//! §4.1 and §4.2 *API reads*, phase 3).
//!
//! Three families — `tags`, `commits`, `branches` — each a `GET`, each
//! answering **this proxy's own shape** rather than the forge's. That is the
//! whole of the design decision §11 q11 records as "no wildcard": a typed
//! answer has no upstream URL to rewrite, no field that means something
//! different per forge, and no room to grow into a passthrough. `contents`
//! and `git/blobs` are never accepted, because they are raw content by
//! another door and `[registries.raw]` is where that decision lives.
//!
//! A family the registry did not opt into answers `404`, which is what the
//! route did before it existed.

use std::sync::Arc;

use actix_web::{get, web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use batlehub_core::{
    entities::{Action, ApiReadFamily, PackageId},
    services::{authz, ProxyService},
};

use crate::{error::AppError, extractors::AuthIdentity};

#[derive(Serialize, ToSchema)]
pub struct ForgeTagDto {
    pub name: String,
    pub sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ForgeTagsResponse {
    pub registry: String,
    pub package: String,
    pub tags: Vec<ForgeTagDto>,
}

#[derive(Serialize, ToSchema)]
pub struct ForgeCommitResponse {
    pub registry: String,
    pub package: String,
    pub sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub committed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub committer: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ForgeBranchResponse {
    pub registry: String,
    pub package: String,
    pub branch: String,
    pub sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub committed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub committer: Option<String>,
}

/// `owner` and `repo` as GitHub, Forgejo and GitLab spell them:
/// `[A-Za-z0-9._-]`, never `.` or `..`. `validate_path_safe` lets `?`, `#`
/// and `%` through (a branch may hold `#`), and a name holding one is not the
/// name the forge is asked about: authorization ran on `org/secret?` while
/// the forge answered for `org/secret` (inkdex VULN-SSRF, PR #304). The
/// clients encode every segment now; this keeps the two names one name.
pub(crate) fn validate_forge_repo(owner_repo: &str) -> Result<(), AppError> {
    let ok = |seg: &str| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    match owner_repo.split_once('/') {
        Some((owner, repo)) if ok(owner) && ok(repo) => Ok(()),
        _ => Err(AppError::bad_request(format!(
            "'{owner_repo}' is not a repository name: owner and repo are letters, digits, '.', '_' and '-'"
        ))),
    }
}

/// The forge client for `registry`, once the family is enabled and the
/// caller may read the repository.
async fn forge_for(
    svc: &web::Data<Arc<ProxyService>>,
    identity: &AuthIdentity,
    registry: &str,
    owner_repo: &str,
    family: ApiReadFamily,
) -> Result<Arc<dyn batlehub_core::ports::RegistryClient>, AppError> {
    batlehub_core::services::validate_package_name(owner_repo).map_err(AppError::from)?;
    validate_forge_repo(owner_repo)?;
    let (client, enabled) = {
        let hot = svc.hot.read().await;
        (
            hot.registries.get(registry).cloned(),
            hot.forge_api_reads
                .get(registry)
                .is_some_and(|f| f.contains(&family)),
        )
    };
    let Some(client) = client else {
        return Err(AppError::not_found(format!("unknown registry: {registry}")));
    };
    if !enabled {
        return Err(AppError::not_found(format!(
            "registry '{registry}' does not serve the '{}' family; add it to \
             [registries.api_reads].families to turn it on (RFC 0019 §4.1)",
            family.as_str()
        )));
    }
    authorize_repo_read(
        svc,
        identity,
        client,
        registry,
        owner_repo,
        Action::ReleasesRead,
    )
    .await
}

/// `forge_for`'s steps after the `api_reads` gate: a forge, and a caller who
/// may `action` the repository (RFC 0052 §4.2 rule 2 reuses them, and the raw
/// route before it asks the forge for `HEAD`'s default branch).
pub(crate) async fn authorize_repo_read(
    svc: &web::Data<Arc<ProxyService>>,
    identity: &AuthIdentity,
    client: Arc<dyn batlehub_core::ports::RegistryClient>,
    registry: &str,
    owner_repo: &str,
    action: Action,
) -> Result<Arc<dyn batlehub_core::ports::RegistryClient>, AppError> {
    if client.forge().is_none() {
        return Err(AppError::not_found(format!(
            "registry '{registry}' is not a git forge"
        )));
    }
    // The same verb the release listing asks for, resolved against the same
    // hierarchy: a repository whose releases a caller may not read does not
    // disclose its tags either.
    let pkg = PackageId::new(registry, owner_repo, "*");
    authz::authorize_grants_public(&svc.hot, &pkg, &identity.0, action)
        .await
        .map_err(|_| {
            AppError::forbidden(format!(
                "this endpoint requires the '{}' permission",
                action.as_str()
            ))
        })?;
    // RFC 0051 §5.1 point 4 — an unlisted repository is refused before the
    // forge is asked anything.
    authz::authorize_name(&svc.hot, &pkg, &identity.0, action)
        .await
        .map_err(AppError::from)?;
    Ok(client)
}

/// List a repository's tags.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/tags",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
    ),
    responses(
        (status = 200, description = "The repository's tags", body = ForgeTagsResponse),
        (status = 403, description = "`releases:read` required"),
        (status = 404, description = "Unknown registry, not a forge, or the family is not enabled"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/tags")]
pub async fn forge_tags(
    path: web::Path<(String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo) = path.into_inner();
    let owner_repo = format!("{owner}/{repo}");
    let client = forge_for(&svc, &identity, &registry, &owner_repo, ApiReadFamily::Tags).await?;
    let forge = client.forge().expect("checked above");
    let tags = forge
        .tags(&owner_repo)
        .await
        .map_err(AppError::from)?
        .into_iter()
        .map(|t| ForgeTagDto {
            name: t.name,
            sha: t.sha,
            date: t.date.map(|d| d.to_rfc3339()),
        })
        .collect();
    Ok(web::Json(ForgeTagsResponse {
        registry,
        package: owner_repo,
        tags,
    }))
}

/// One commit's date and committer.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/commits/{sha}",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
        ("sha"      = String, Path, description = "Commit SHA"),
    ),
    responses(
        (status = 200, description = "The commit", body = ForgeCommitResponse),
        (status = 403, description = "`releases:read` required"),
        (status = 404, description = "Unknown registry, not a forge, or the family is not enabled"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/commits/{sha}")]
pub async fn forge_commit(
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo, sha) = path.into_inner();
    let owner_repo = format!("{owner}/{repo}");
    batlehub_core::services::validate_path_safe("commit", &sha).map_err(AppError::from)?;
    let client = forge_for(
        &svc,
        &identity,
        &registry,
        &owner_repo,
        ApiReadFamily::Commits,
    )
    .await?;
    let forge = client.forge().expect("checked above");
    let commit = forge
        .commit(&owner_repo, &sha)
        .await
        .map_err(AppError::from)?;
    Ok(web::Json(ForgeCommitResponse {
        registry,
        package: owner_repo,
        sha: commit.sha,
        committed_at: commit.committed_at.map(|d| d.to_rfc3339()),
        committer: commit.committer,
    }))
}

/// A branch head.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{owner}/{repo}/branches/{branch}",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
        ("branch"   = String, Path, description = "Branch name"),
    ),
    responses(
        (status = 200, description = "The branch head", body = ForgeBranchResponse),
        (status = 403, description = "`releases:read` required"),
        (status = 404, description = "Unknown registry, not a forge, the family is not enabled, or no such branch"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{owner}/{repo}/branches/{branch}")]
pub async fn forge_branch(
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<impl Responder, AppError> {
    let (registry, owner, repo, branch) = path.into_inner();
    let owner_repo = format!("{owner}/{repo}");
    batlehub_core::services::validate_path_safe("branch", &branch).map_err(AppError::from)?;
    let client = forge_for(
        &svc,
        &identity,
        &registry,
        &owner_repo,
        ApiReadFamily::Branches,
    )
    .await?;
    let forge = client.forge().expect("checked above");
    // Through the resolver, so the answer is the same commit the read path
    // would serve for `tarball/{branch}` and the resolution is remembered —
    // one source of truth for "what does this branch point at".
    let (store, policy) = {
        let hot = svc.hot.read().await;
        (
            hot.ref_resolutions.clone(),
            hot.forge_refs.get(&registry).copied().unwrap_or_default(),
        )
    };
    let resolved = batlehub_core::services::forge::forge_refs::resolve_ref(
        &registry,
        forge,
        store.as_ref(),
        policy,
        &owner_repo,
        &branch,
    )
    .await
    .map_err(AppError::from)?;
    if resolved.kind != batlehub_core::entities::RefKind::Branch {
        return Err(AppError::not_found(format!(
            "{owner_repo}: '{branch}' is not a branch"
        )));
    }
    Ok(web::Json(ForgeBranchResponse {
        registry,
        package: owner_repo,
        branch,
        sha: resolved.sha,
        committed_at: resolved.object_date.map(|d| d.to_rfc3339()),
        committer: resolved.publisher,
    }))
}

/// A repository, in GitHub's field names (ADR-0003): what postmortem's
/// `github` endpoint reads for its reputation signals, and nothing else of
/// the document.
#[derive(Serialize, ToSchema)]
pub struct ForgeRepositoryResponse {
    pub full_name: String,
    pub default_branch: String,
    pub stargazers_count: u64,
    pub archived: bool,
    pub created_at: Option<String>,
    pub pushed_at: Option<String>,
    pub language: Option<String>,
}

/// The repository document, typed, cached for the registry's passthrough
/// TTL so a fleet of scan workers asks GitHub once per repository.
///
/// Its path is api.github.com's, so postmortem's `github` endpoint can be
/// `https://<host>/proxy/<registry>`. A Bearer token postmortem sends is
/// read as a BatleHub token, never forwarded.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/repos/{owner}/{repo}",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
    ),
    responses(
        (status = 200, description = "The repository", body = ForgeRepositoryResponse),
        (status = 400, description = "Not a repository name"),
        (status = 403, description = "`releases:read` required"),
        (status = 404, description = "Unknown registry, not a forge, the family is not enabled, or no such repository"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/repos/{owner}/{repo}")]
pub async fn forge_repository(
    path: web::Path<(String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<HttpResponse, AppError> {
    let (registry, owner, repo) = path.into_inner();
    let owner_repo = format!("{owner}/{repo}");
    let client = forge_for(
        &svc,
        &identity,
        &registry,
        &owner_repo,
        ApiReadFamily::Repository,
    )
    .await?;
    let answer = repository_document(&svc, client, &registry, &owner_repo).await?;
    Ok(HttpResponse::build(
        actix_web::http::StatusCode::from_u16(answer.status)
            .unwrap_or(actix_web::http::StatusCode::BAD_GATEWAY),
    )
    .content_type(answer.bytes.content_type)
    .body(answer.bytes.body))
}

/// The repository document behind `forge_repository`, from the cache when it
/// is there: also how the raw route turns `HEAD` into the default branch, so
/// both ask GitHub once per repository and TTL. A repository the forge does
/// not know is a `404` answer, never cached.
pub(crate) async fn repository_document(
    svc: &web::Data<Arc<ProxyService>>,
    client: Arc<dyn batlehub_core::ports::RegistryClient>,
    registry: &str,
    owner_repo: &str,
) -> Result<batlehub_core::services::proxy::Passthrough, AppError> {
    use batlehub_core::{
        error::CoreError,
        services::proxy::{FetchOutcome, UpstreamBytes},
    };
    let ttl = super::upstream::passthrough_ttl(svc, registry).await;
    let key = format!("forge-repository:{registry}:{owner_repo}");
    svc.cached_passthrough(registry, &key, Some(ttl), || async {
        let forge = client.forge().ok_or_else(|| {
            CoreError::NotSupported(format!("registry '{registry}' is not a git forge"))
        })?;
        match forge.repository(owner_repo).await {
            Ok(r) => {
                let body = serde_json::to_vec(&ForgeRepositoryResponse {
                    full_name: r.full_name,
                    default_branch: r.default_branch,
                    stargazers_count: r.stargazers_count,
                    archived: r.archived,
                    created_at: r.created_at,
                    pushed_at: r.pushed_at,
                    language: r.language,
                })
                .map_err(|e| CoreError::Registry(e.to_string()))?;
                Ok(FetchOutcome::Cacheable(UpstreamBytes::json(body)))
            }
            Err(CoreError::NotFound(m)) => Ok(FetchOutcome::Definite {
                status: 404,
                bytes: UpstreamBytes::json(
                    serde_json::json!({ "message": m }).to_string().into_bytes(),
                ),
            }),
            Err(e) => Err(e),
        }
    })
    .await
    .map_err(AppError::from)
}

// ── RFC 0052: GitHub artifact attestations ──────────────────────────────────

/// The two query parameters mise sends, forwarded upstream once bounded.
#[derive(Deserialize, IntoParams)]
pub struct AttestationParams {
    /// Page size, at most 100.
    pub per_page: Option<String>,
    /// The predicate type filter, a URI of at most 256 characters.
    pub predicate_type: Option<String>,
}

impl AttestationParams {
    fn bounded(self) -> Result<batlehub_core::ports::AttestationQuery, AppError> {
        let per_page = self
            .per_page
            .map(|n| match n.parse::<u32>() {
                Ok(n @ 1..=100) => Ok(n),
                _ => Err(AppError::bad_request("per_page is a number from 1 to 100")),
            })
            .transpose()?;
        let predicate_type = self
            .predicate_type
            .map(|t| {
                let uri =
                    t.len() <= 256 && t.contains(':') && t.bytes().all(|b| b.is_ascii_graphic());
                if uri {
                    Ok(t)
                } else {
                    Err(AppError::bad_request(
                        "predicate_type is a URI of at most 256 characters",
                    ))
                }
            })
            .transpose()?;
        Ok(batlehub_core::ports::AttestationQuery {
            per_page,
            predicate_type,
        })
    }
}

/// Anything that would be a `404` on this path and is not GitHub's own: mise
/// reads a `404` as "no attestations" and skips its check (RFC 0052 §4.2
/// rule 5), so it becomes `status` instead.
fn never_404(e: AppError, status: fn(String) -> AppError) -> AppError {
    if e.status == actix_web::http::StatusCode::NOT_FOUND {
        status(e.message)
    } else {
        e
    }
}

/// GitHub's attestations for one asset digest, every bundle inlined.
///
/// mise sends no credential on this call, so it is read as anonymous
/// `releases:read`. A `404` is GitHub's, for a repository the registry can
/// see; every other failure is a `403`, `502` or `503`, never a `404`.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/repos/{owner}/{repo}/attestations/{digest}",
    tag = "proxy/github",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("owner"    = String, Path, description = "Repository owner"),
        ("repo"     = String, Path, description = "Repository name"),
        ("digest"   = String, Path, description = "`sha256:` + 64 hex, or `sha512:` + 128 hex"),
        AttestationParams,
    ),
    responses(
        (status = 200, description = "GitHub's attestations document, bundles inlined", body = crate::handlers::schemas::UpstreamDocument),
        (status = 400, description = "A query parameter out of bounds, or not a repository name"),
        (status = 403, description = "`releases:read` refused"),
        (status = 404, description = "GitHub has no attestations for this digest"),
        (status = 502, description = "GitHub or its blob host failed, or the repository is not visible to the registry"),
        (status = 503, description = "Not a github registry"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/repos/{owner}/{repo}/attestations/{digest:sha(?:256|512):[0-9a-f]+}")]
pub async fn github_attestations(
    path: web::Path<(String, String, String, String)>,
    query: web::Query<AttestationParams>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<HttpResponse, AppError> {
    let (registry, owner, repo, digest) = path.into_inner();
    // The route takes any hex run: a `{64}` in the pattern would reach the
    // OpenAPI document as a path parameter. The length is checked here.
    let full_length = match digest.split_once(':') {
        Some(("sha256", hex)) => hex.len() == 64,
        Some(("sha512", hex)) => hex.len() == 128,
        _ => false,
    };
    if !full_length {
        return Err(AppError::bad_request(
            "digest is sha256: and 64 hex digits, or sha512: and 128",
        ));
    }
    let owner_repo = format!("{owner}/{repo}");
    let query = query.into_inner().bounded()?;
    batlehub_core::services::validate_package_name(&owner_repo).map_err(AppError::from)?;
    validate_forge_repo(&owner_repo)?;
    let client = svc.hot.read().await.registries.get(&registry).cloned();
    let Some(client) = client else {
        return Err(AppError::service_unavailable(format!(
            "unknown registry: {registry}"
        )));
    };
    authorize_repo_read(
        &svc,
        &identity,
        client,
        &registry,
        &owner_repo,
        Action::ReleasesRead,
    )
    .await
    .map_err(|e| never_404(e, AppError::forbidden))?;
    let ttl = super::upstream::passthrough_ttl(&svc, &registry).await;
    let answer = svc
        .forge_attestations(&registry, &owner_repo, &digest, &query, ttl)
        .await
        .map_err(|e| never_404(AppError::from(e), AppError::bad_gateway))?;
    Ok(match answer {
        Some(body) => HttpResponse::Ok()
            .content_type("application/json")
            .body(body),
        None => HttpResponse::NotFound()
            .content_type("application/json")
            .body(r#"{"message":"Not Found"}"#),
    })
}

/// The same path on any registry that is not `github` (another kind, or no
/// registry at all): `503`, never the scope's route-not-found `404`, which
/// mise would read as "no attestations" (RFC 0052 §4.2 rule 5).
pub async fn attestations_unavailable(
    path: web::Path<(String, String, String, String)>,
) -> Result<HttpResponse, AppError> {
    let (registry, ..) = path.into_inner();
    Err(AppError::service_unavailable(format!(
        "registry '{registry}' does not serve GitHub attestations"
    )))
}
