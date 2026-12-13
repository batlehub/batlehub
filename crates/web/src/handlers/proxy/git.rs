//! Git over smart HTTP from a forge registry's mirrors (RFC 0056 §4.2, §6.5).
//!
//! Registered last in each forge's scope, after every RFC 0019 route: none of
//! those matches a path ending in `info/refs` or `git-upload-pack`, so being
//! last shadows nothing, while a raw file whose path ends in `info/refs` keeps
//! routing to the raw route ahead of these. The `GET` is also guarded on its
//! `service=` query, so a dumb-HTTP `info/refs` stays the registry's `404`.

use std::io::Read;
use std::sync::Arc;

use actix_web::guard::GuardContext;
use actix_web::http::header;
use actix_web::{get, post, web, HttpRequest, HttpResponse};
use bytes::{Bytes, BytesMut};
use futures::StreamExt;

use batlehub_core::ports::GitProtocol;
use batlehub_core::services::git::{GitError, GitService};
use batlehub_core::services::ProxyService;

use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::handlers::schemas::ProtocolDocument;

/// The decompressed request cap (§6.5).
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// The compressed request cap: a gzip body larger than this is refused
/// before it inflates (§6.5).
pub const MAX_GZIP_BYTES: usize = 1024 * 1024;

const ADVERTISEMENT: &str = "application/x-git-upload-pack-advertisement";
const RESULT: &str = "application/x-git-upload-pack-result";
const PUSH_REFUSED: &str = "pushing is not served by this instance (read-only mirror)";

/// `info/refs` is a git route only with a smart-HTTP `service=`.
pub fn is_git_service(ctx: &GuardContext) -> bool {
    service_of(ctx.head().uri.query()).is_some()
}

fn service_of(query: Option<&str>) -> Option<&str> {
    query?
        .split('&')
        .filter_map(|kv| kv.strip_prefix("service="))
        .find(|s| matches!(*s, "git-upload-pack" | "git-receive-pack"))
}

fn protocol(req: &HttpRequest) -> GitProtocol {
    let v2 = req
        .headers()
        .get("Git-Protocol")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(':').any(|p| p.trim() == "version=2"));
    if v2 {
        GitProtocol::V2
    } else {
        GitProtocol::V0
    }
}

/// The answer to a path that is not a git route here, as the scope's own
/// `default_service` would give it.
async fn not_served(req: &HttpRequest) -> Result<HttpResponse, AppError> {
    crate::no_route(req.clone()).await
}

fn git_response(
    content_type: &'static str,
    body: batlehub_core::ports::ByteStream,
) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, content_type))
        .insert_header((header::CACHE_CONTROL, "no-cache"))
        .streaming(body.map(|chunk| chunk.map_err(actix_web::error::ErrorBadGateway)))
}

fn push_refused() -> HttpResponse {
    HttpResponse::Forbidden()
        .insert_header((header::CONTENT_TYPE, "text/plain; charset=utf-8"))
        .body(format!("{PUSH_REFUSED}\n"))
}

/// `None`: not a git route after all, the scope's `404`.
fn answer(
    result: Result<batlehub_core::ports::ByteStream, GitError>,
    content_type: &'static str,
) -> Result<Option<HttpResponse>, AppError> {
    match result {
        Ok(body) => Ok(Some(git_response(content_type, body))),
        Err(GitError::NotServed) => Ok(None),
        Err(GitError::Denied(e)) => Err(AppError::from(e)),
    }
}

/// The ref advertisement.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{repo}/info/refs",
    tag = "proxy/git",
    params(
        ("registry" = String, Path, description = "Registry name (a forge with `[git] enabled`)"),
        ("repo"     = String, Path, description = "`owner/repo` (GitLab: `group[/subgroup…]/repo`), `.git` optional"),
        ("service"  = String, Query, description = "`git-upload-pack`; `git-receive-pack` is refused"),
    ),
    responses(
        (status = 200, description = "v2 capabilities, or a protocol `ERR`", body = ProtocolDocument, content_type = "application/x-git-upload-pack-advertisement"),
        (status = 401, description = "Anonymous on a registry that is not anonymous-readable; `WWW-Authenticate: Basic`"),
        (status = 403, description = "No `source:read` on the repository, or `git-receive-pack`"),
        (status = 404, description = "Unknown registry, `[git]` off, or not a repository path"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{repo:.+}/info/refs", guard = "is_git_service")]
pub async fn git_info_refs(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<HttpResponse, AppError> {
    let (registry, repo) = path.into_inner();
    let git = GitService::new(Arc::clone(&svc.hot));
    if service_of(req.uri().query()) == Some("git-receive-pack") {
        return match git.facet(&registry).await {
            Some(_) => Ok(push_refused()),
            None => not_served(&req).await,
        };
    }
    let result = git
        .advertise(&identity.0, &registry, &repo, protocol(&req))
        .await;
    match answer(result, ADVERTISEMENT)? {
        Some(resp) => Ok(resp),
        None => not_served(&req).await,
    }
}

/// `ls-refs` or `fetch` (v2).
#[utoipa::path(
    post,
    path = "/proxy/{registry}/{repo}/git-upload-pack",
    tag = "proxy/git",
    params(
        ("registry" = String, Path, description = "Registry name (a forge with `[git] enabled`)"),
        ("repo"     = String, Path, description = "`owner/repo` (GitLab: `group[/subgroup…]/repo`), `.git` optional"),
    ),
    request_body(content = ProtocolDocument, content_type = "application/x-git-upload-pack-request", description = "pkt-lines; `Content-Encoding: gzip` accepted"),
    responses(
        (status = 200, description = "The command's answer (a pack for `fetch`), or a protocol `ERR`", body = ProtocolDocument, content_type = "application/x-git-upload-pack-result"),
        (status = 401, description = "Anonymous on a registry that is not anonymous-readable; `WWW-Authenticate: Basic`"),
        (status = 403, description = "No `source:read` on the repository"),
        (status = 404, description = "Unknown registry, `[git]` off, or not a repository path"),
        (status = 413, description = "Body over 16 MiB, or a gzip body over 1 MiB"),
        (status = 415, description = "A `Content-Encoding` other than gzip"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/{repo:.+}/git-upload-pack")]
pub async fn git_upload_pack(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    payload: web::Payload,
) -> Result<HttpResponse, AppError> {
    let (registry, repo) = path.into_inner();
    let git = GitService::new(Arc::clone(&svc.hot));
    // Not a git route here: answered before the body is read.
    if git.facet(&registry).await.is_none() {
        return not_served(&req).await;
    }
    let body = read_body(&req, payload).await?;
    let result = git
        .fetch(&identity.0, &registry, &repo, protocol(&req), body)
        .await;
    match answer(result, RESULT)? {
        Some(resp) => Ok(resp),
        None => not_served(&req).await,
    }
}

/// Push: refused, this is a read-only mirror.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/{repo}/git-receive-pack",
    tag = "proxy/git",
    params(
        ("registry" = String, Path, description = "Registry name (a forge with `[git] enabled`)"),
        ("repo"     = String, Path, description = "Repository path"),
    ),
    responses(
        (status = 403, description = "Always: `pushing is not served by this instance (read-only mirror)`, as `text/plain` so git prints it"),
        (status = 404, description = "Unknown registry or `[git]` off"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/{repo:.+}/git-receive-pack")]
pub async fn git_receive_pack(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    svc: web::Data<Arc<ProxyService>>,
) -> Result<HttpResponse, AppError> {
    let (registry, _) = path.into_inner();
    match GitService::new(Arc::clone(&svc.hot)).facet(&registry).await {
        Some(_) => Ok(push_refused()),
        None => not_served(&req).await,
    }
}

/// The request body, bounded as it streams and, gzip, through a bounded
/// decompressor (§6.5, §7.3).
async fn read_body(req: &HttpRequest, mut payload: web::Payload) -> Result<Bytes, AppError> {
    let encoding = req
        .headers()
        .get(header::CONTENT_ENCODING)
        .map(|v| v.to_str().unwrap_or_default().trim().to_ascii_lowercase());
    let gzip = match encoding.as_deref() {
        None | Some("" | "identity") => false,
        Some("gzip" | "x-gzip") => true,
        Some(_) => {
            return Err(AppError::unsupported_media_type(
                "a git request body is sent plain or gzip",
            ))
        }
    };
    let cap = if gzip { MAX_GZIP_BYTES } else { MAX_BODY_BYTES };
    let too_large = || AppError::payload_too_large("the git request body is over its limit");
    let mut raw = BytesMut::new();
    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_err(|_| AppError::bad_request("the request body was cut short"))?;
        if raw.len().saturating_add(chunk.len()) > cap {
            return Err(too_large());
        }
        raw.extend_from_slice(&chunk);
    }
    if !gzip {
        return Ok(raw.freeze());
    }
    let mut out = Vec::new();
    let limit = u64::try_from(MAX_BODY_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    flate2::read::GzDecoder::new(&raw[..])
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|_| AppError::bad_request("the gzip request body is corrupt"))?;
    if out.len() > MAX_BODY_BYTES {
        return Err(too_large());
    }
    Ok(Bytes::from(out))
}

#[cfg(test)]
mod tests {
    use super::service_of;

    #[test]
    fn only_the_two_smart_services_are_git_routes() {
        assert_eq!(
            service_of(Some("service=git-upload-pack")),
            Some("git-upload-pack")
        );
        assert_eq!(
            service_of(Some("a=b&service=git-receive-pack")),
            Some("git-receive-pack")
        );
        assert_eq!(service_of(Some("service=git-upload-archive")), None);
        assert_eq!(service_of(None), None);
    }
}
