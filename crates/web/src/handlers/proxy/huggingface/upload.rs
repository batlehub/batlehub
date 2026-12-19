//! The upload chain of a `local` huggingface registry (RFC 0058 §4.4, §5.6
//! P1, P2): `preupload`, the LFS `batch` and `verify`, under the caller's
//! credential, and the part `PUT`s and their completion under `/_upload`,
//! where the token in the query is the only authority (`huggingface_hub`
//! sends no `Authorization` there, `lfs.py:351,439`).
//!
//! The token rides in the query string, which the root span never logs
//! (§14 q33); nothing here logs a request's query.

use std::sync::Arc;

use actix_web::{http::header, http::StatusCode, post, put, web, HttpRequest, HttpResponse};
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use batlehub_core::error::CoreError;
use batlehub_core::ports::FILL_SEGMENT_BYTES;
use batlehub_core::services::transfer_budget::{TransferClass, REFUSAL_CODE, SLOW_PEER};
use batlehub_core::services::{HfBatchAnswer, HfPartPlan, LocalRegistryService, ProxyService};

use super::read::{repo_name, require_type, respond, validate_part, Fail};
use super::write::{hosted_here, writable};
use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::handlers::proxy::common::registry_public_base;
use crate::handlers::schemas::{ProtocolDocument, UpstreamDocument};
use crate::RegistryModeMap;

/// The longest `preupload` body: 256 files, each a path of at most 1 KiB and
/// a 512-byte sample in base64.
const PREUPLOAD_BODY_MAX: usize = 1024 * 1024;
/// The longest `batch` body: 256 objects of an `oid` and a `size`.
const BATCH_BODY_MAX: usize = 256 * 1024;
/// The longest completion body: one `{partNumber, etag}` per 8 MiB of the
/// 50 GB HTTP ceiling is under 6 000 parts.
const COMPLETE_BODY_MAX: usize = 1024 * 1024;
const VERIFY_BODY_MAX: usize = 4 * 1024;
const LFS_JSON: &str = "application/vnd.git-lfs+json";

/// A core refusal, with the transfer budget and a busy token as `503` and
/// `Retry-After`: `http_backoff` retries `503` (§4.5).
fn upload_fail(e: CoreError) -> Fail {
    match e {
        CoreError::TransferBusy(msg) => {
            Fail::App(AppError::service_unavailable(msg).coded(REFUSAL_CODE))
        }
        e => e.into(),
    }
}

/// The body, refused past `max` bytes before it is parsed.
pub(super) async fn read_bounded(
    mut payload: web::Payload,
    max: usize,
    what: &str,
) -> Result<Bytes, Fail> {
    let mut body = BytesMut::new();
    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_err(|e| AppError::bad_request(e.to_string()))?;
        if body.len() + chunk.len() > max {
            return Err(AppError::payload_too_large(format!(
                "a {what} body is at most {max} bytes"
            ))
            .into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

fn json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, Fail> {
    serde_json::from_slice(bytes)
        .map_err(|e| AppError::bad_request(format!("not the JSON body expected: {e}")).into())
}

/// The `token` query parameter.
fn query_token(req: &HttpRequest) -> Option<String> {
    url::form_urlencoded::parse(req.query_string().as_bytes())
        .find(|(k, _)| k == "token")
        .map(|(_, v)| v.into_owned())
}

/// `org/name` or `datasets/org/name` as the git-facing routes spell it.
fn git_repo(repo: &str) -> Result<(batlehub_core::entities::HuggingfaceRepoType, String), Fail> {
    Ok(match repo.strip_prefix("datasets/") {
        Some(id) => repo_name("datasets", id)?,
        None => repo_name("models", repo)?,
    })
}

#[derive(Deserialize)]
struct PreuploadFile {
    path: String,
    size: u64,
}

#[derive(Deserialize)]
struct PreuploadBody {
    files: Vec<PreuploadFile>,
}

/// One file of a `preupload` answer.
#[derive(Serialize, ToSchema)]
pub struct HfPreuploadFile {
    pub path: String,
    /// `regular` (at most 1 MiB, or empty) or `lfs`.
    #[serde(rename = "uploadMode")]
    pub upload_mode: String,
    /// Always `false`: this registry ignores no path.
    #[serde(rename = "shouldIgnore")]
    pub should_ignore: bool,
}

/// What `preupload` answers (`_commit_api.py:_validate_preupload_info`).
#[derive(Serialize, ToSchema)]
pub struct HfPreuploadAnswer {
    pub files: Vec<HfPreuploadFile>,
}

/// Each file's upload mode, or the refusal of a path the registry would
/// never serve (`path_allow`, `pickle`, `remote_code`).
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/{rt}/{repo}/preupload/{rev}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("rev" = String, Path, description = "The branch, `%2F`-encoded"),
    ),
    request_body(content = String, content_type = "application/json", description = "`{files: [{path, sample, size}]}`, at most 256"),
    responses(
        (status = 200, description = "Each file's upload mode", body = HfPreuploadAnswer),
        (status = 400, description = "More than 256 files, a bad path, or `create_pr`"),
        (status = 403, description = "No `releases:publish`, or a path the policy refuses (reason in `X-Error-Message`)"),
        (status = 404, description = "No such repository"),
        (status = 405, description = "A proxy registry"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+/[^/]+}/preupload/{rev}")]
#[allow(clippy::too_many_arguments)]
pub async fn hf_preupload(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    payload: web::Payload,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, rt, id, rev) = path.into_inner();
    let result = async {
        writable(&req, &registry, &modes)?;
        validate_part("revision", &rev)?;
        let (kind, name) = repo_name(&rt, &id)?;
        require_type(&svc, &registry, kind).await?;
        hosted_here((&local, &modes), &registry, &name, &identity).await?;
        let body: PreuploadBody =
            json(&read_bounded(payload, PREUPLOAD_BODY_MAX, "preupload").await?)?;
        let files: Vec<(String, u64)> = body.files.into_iter().map(|f| (f.path, f.size)).collect();
        let modes = local
            .hf_preupload(&registry, &name, &identity.0, &files)
            .await?;
        let files = files
            .into_iter()
            .zip(modes)
            .map(|((path, _), mode)| HfPreuploadFile {
                path,
                upload_mode: mode.as_str().to_owned(),
                should_ignore: false,
            })
            .collect();
        Ok(HttpResponse::Ok().json(HfPreuploadAnswer { files }))
    };
    respond(result.await)
}

#[derive(Deserialize)]
struct BatchObject {
    oid: String,
    size: u64,
}

#[derive(Deserialize)]
struct BatchBody {
    operation: String,
    #[serde(default)]
    transfers: Vec<String>,
    objects: Vec<BatchObject>,
    hash_algo: Option<String>,
}

/// One object of the batch answer, in the shape `lfs.py` validates.
fn batch_object(
    base: &str,
    verify: &str,
    oid: &str,
    size: u64,
    answer: HfBatchAnswer,
) -> serde_json::Value {
    let HfBatchAnswer::Upload { token, parts } = answer else {
        return serde_json::json!({"oid": oid, "size": size});
    };
    let part = |n: u32| format!("{base}/_upload/{n}?token={token}");
    let upload = if parts == 1 {
        serde_json::json!({"href": part(1)})
    } else {
        let mut header = serde_json::Map::new();
        header.insert(
            "chunk_size".to_owned(),
            FILL_SEGMENT_BYTES.to_string().into(),
        );
        for n in 1..=parts {
            header.insert(n.to_string(), part(n).into());
        }
        serde_json::json!({"href": format!("{base}/_upload?token={token}"), "header": header})
    };
    serde_json::json!({
        "oid": oid,
        "size": size,
        "authenticated": true,
        "actions": {"upload": upload, "verify": {"href": format!("{verify}?token={token}")}},
    })
}

/// The LFS batch (§5.6 P1, P2): held objects get no `actions`; the others a
/// token, one part URL (`basic`, up to 8 MiB) or one per 8 MiB part and a
/// completion URL (`multipart`), and `verify`.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/{repo}.git/info/lfs/objects/batch",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("repo" = String, Path, description = "`org/name` or `datasets/org/name`"),
    ),
    request_body(content = String, content_type = "application/vnd.git-lfs+json", description = "`{operation: \"upload\", transfers, objects: [{oid, size}], hash_algo}`, at most 256 objects"),
    responses(
        (status = 200, description = "The Git LFS batch answer", body = UpstreamDocument),
        (status = 400, description = "Not an upload, more than 256 objects, or not a SHA-256"),
        (status = 403, description = "No `releases:publish`, above `xet_above_bytes`, the quota, or 64 open uploads"),
        (status = 404, description = "No such repository"),
        (status = 405, description = "A proxy registry"),
        (status = 413, description = "An object above the registry's size limit"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/{repo:(?:datasets/)?[^/]+/[^/]+}.git/info/lfs/objects/batch")]
#[allow(clippy::too_many_arguments)]
pub async fn hf_lfs_batch(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    payload: web::Payload,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, repo) = path.into_inner();
    let result = async {
        writable(&req, &registry, &modes)?;
        let (kind, name) = git_repo(&repo)?;
        require_type(&svc, &registry, kind).await?;
        hosted_here((&local, &modes), &registry, &name, &identity).await?;
        let body: BatchBody = json(&read_bounded(payload, BATCH_BODY_MAX, "batch").await?)?;
        if body.operation != "upload" {
            return Err(AppError::bad_request("this endpoint takes uploads only").into());
        }
        if body.hash_algo.as_deref().is_some_and(|a| a != "sha256") {
            return Err(AppError::bad_request("objects are named by sha256").into());
        }
        if !body.transfers.is_empty() && !body.transfers.iter().any(|t| t == "basic") {
            return Err(AppError::bad_request("this registry offers basic and multipart").into());
        }
        let objects: Vec<(String, u64)> = body
            .objects
            .into_iter()
            .map(|o| (o.oid.to_ascii_lowercase(), o.size))
            .collect();
        let answers = local
            .hf_lfs_batch(&registry, &name, &identity.0, &objects)
            .await?;
        let base = registry_public_base(&req, &registry);
        let verify = format!("{base}/{repo}.git/info/lfs/objects/verify");
        let objects: Vec<_> = objects
            .into_iter()
            .zip(answers)
            .map(|((oid, size), a)| batch_object(&base, &verify, &oid, size, a))
            .collect();
        Ok(HttpResponse::Ok().content_type(LFS_JSON).json(
            serde_json::json!({"transfer": "basic", "objects": objects, "hash_algo": "sha256"}),
        ))
    };
    respond(result.await)
}

#[derive(Deserialize)]
struct VerifyBody {
    oid: String,
    size: u64,
}

/// `verify` (§4.4): `200` when the object is held in a repository the caller
/// may read, or was completed by the caller's own token for this repository,
/// which is the case between the upload and the commit.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/{repo}.git/info/lfs/objects/verify",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("repo" = String, Path, description = "`org/name` or `datasets/org/name`"),
        ("token" = Option<String>, Query, description = "The upload token the batch put in the URL"),
    ),
    request_body(content = String, content_type = "application/json", description = "`{oid, size}`"),
    responses(
        (status = 200, description = "The object is there", body = UpstreamDocument),
        (status = 403, description = "No `releases:publish`"),
        (status = 404, description = "Not held, nor uploaded by the caller"),
        (status = 405, description = "A proxy registry"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/{repo:(?:datasets/)?[^/]+/[^/]+}.git/info/lfs/objects/verify")]
#[allow(clippy::too_many_arguments)]
pub async fn hf_lfs_verify(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    payload: web::Payload,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, repo) = path.into_inner();
    let result = async {
        writable(&req, &registry, &modes)?;
        let (kind, name) = git_repo(&repo)?;
        require_type(&svc, &registry, kind).await?;
        hosted_here((&local, &modes), &registry, &name, &identity).await?;
        let body: VerifyBody = json(&read_bounded(payload, VERIFY_BODY_MAX, "verify").await?)?;
        let oid = body.oid.to_ascii_lowercase();
        let token = query_token(&req);
        if !local
            .hf_lfs_verify(
                &registry,
                &name,
                &identity.0,
                (&oid, body.size),
                token.as_deref(),
            )
            .await?
        {
            return Err(AppError::not_found(format!("{oid} was not uploaded")).into());
        }
        Ok(HttpResponse::Ok()
            .content_type(LFS_JSON)
            .json(serde_json::json!({})))
    };
    respond(result.await)
}

fn require_token(req: &HttpRequest) -> Result<String, Fail> {
    query_token(req).ok_or_else(|| AppError::bad_request("the URL carries no upload token").into())
}

/// `Content-Length`, required: a chunked `what` is refused before any byte.
pub(super) fn content_length(req: &HttpRequest, what: &str) -> Result<u64, Fail> {
    if req.headers().contains_key(header::TRANSFER_ENCODING) {
        return Err(AppError::with_status(
            StatusCode::LENGTH_REQUIRED,
            format!("a {what} is sent with Content-Length, not chunked"),
        )
        .into());
    }
    req.headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .ok_or_else(|| {
            AppError::with_status(
                StatusCode::LENGTH_REQUIRED,
                format!("a {what} needs Content-Length"),
            )
            .into()
        })
}

/// Exactly `expected` bytes of the body, each 8 MiB within [`SLOW_PEER`].
async fn read_part(mut payload: web::Payload, expected: u64) -> Result<Bytes, Fail> {
    let mut body = BytesMut::with_capacity(usize::try_from(expected).unwrap_or(0));
    let read = async {
        while let Some(chunk) = payload.next().await {
            let chunk = chunk.map_err(|e| AppError::bad_request(e.to_string()))?;
            if body.len() as u64 + chunk.len() as u64 > expected {
                return Err(AppError::bad_request(
                    "the part is longer than its Content-Length",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(())
    };
    tokio::time::timeout(SLOW_PEER, read).await.map_err(|_| {
        AppError::with_status(
            StatusCode::REQUEST_TIMEOUT,
            format!("a part must arrive within {} s", SLOW_PEER.as_secs()),
        )
    })??;
    Ok(body.freeze())
}

/// One part, to segment `part − 1` of the token's staging key (§5.6 P1).
/// The token, the part number and `Content-Length` are checked before any
/// byte is read; one transfer-budget permit is held while it is received.
/// The `basic` transfer is this request alone: its one part completes it.
#[utoipa::path(
    put,
    path = "/proxy/{registry}/_upload/{part}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("part" = u32, Path, description = "The part, from 1"),
        ("token" = String, Query, description = "The upload token the batch issued"),
    ),
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "8 MiB, the last part the remainder"),
    responses(
        (status = 200, description = "Received, or a `basic` upload's one part sent again after it completed; `ETag` names the part in the completion", body = ProtocolDocument),
        (status = 400, description = "A part number or `Content-Length` this upload does not have"),
        (status = 404, description = "Unknown or expired token"),
        (status = 409, description = "A multipart upload is complete, or a part arrived before the one expected"),
        (status = 411, description = "No `Content-Length`, or chunked"),
        (status = 422, description = "One part only, and its bytes are not the declared `oid`"),
        (status = 503, description = "Another part of this token is in flight, or the transfer budget is full; `Retry-After`"),
    ),
)]
#[put("/proxy/{registry}/_upload/{part:[0-9]+}")]
pub async fn hf_upload_part(
    req: HttpRequest,
    path: web::Path<(String, u32)>,
    payload: web::Payload,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> HttpResponse {
    let (registry, part) = path.into_inner();
    let result = async {
        let token = require_token(&req)?;
        let length = content_length(&req, "part")?;
        let plan = local
            .hf_part_begin(&registry, &token, part, length)
            .await
            .map_err(upload_fail)?;
        let w = match plan {
            HfPartPlan::Replay(etag) => {
                return Ok(HttpResponse::Ok()
                    .insert_header((header::ETAG, etag))
                    .finish())
            }
            HfPartPlan::Write(w) => w,
        };
        let permit = match svc
            .fills
            .budget()
            .acquire(TransferClass::Upload, &w.token.publisher)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                local.hf_part_abort(&w).await;
                return Err(upload_fail(e));
            }
        };
        let bytes = match read_part(payload, w.expected).await {
            Ok(b) => b,
            Err(e) => {
                local.hf_part_abort(&w).await;
                return Err(e);
            }
        };
        let etag = local.hf_part_write(*w, bytes).await.map_err(upload_fail)?;
        drop(permit);
        Ok(HttpResponse::Ok()
            .insert_header((header::ETAG, etag))
            .finish())
    };
    respond(result.await)
}

#[derive(Deserialize)]
struct CompletePart {
    #[serde(rename = "partNumber")]
    part_number: u32,
    etag: String,
}

#[derive(Deserialize)]
struct CompleteBody {
    oid: String,
    parts: Vec<CompletePart>,
}

/// A multipart upload's completion (§5.6 P2): every part listed with its
/// ETag, the digest checked against the `oid`, the object promoted to its
/// content key. Idempotent: a retry after success answers `200`.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/_upload",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("token" = String, Query, description = "The upload token the batch issued"),
    ),
    request_body(content = String, content_type = "application/vnd.git-lfs+json", description = "`{oid, parts: [{partNumber, etag}]}`"),
    responses(
        (status = 200, description = "Assembled, verified and promoted", body = UpstreamDocument),
        (status = 400, description = "Parts missing, out of order, or with another ETag"),
        (status = 404, description = "Unknown or expired token"),
        (status = 422, description = "The bytes are not the declared `oid`; nothing was kept"),
        (status = 503, description = "A part or completion of this token is in flight; `Retry-After`"),
    ),
)]
#[post("/proxy/{registry}/_upload")]
pub async fn hf_upload_complete(
    req: HttpRequest,
    path: web::Path<String>,
    payload: web::Payload,
    local: web::Data<Arc<LocalRegistryService>>,
) -> HttpResponse {
    let registry = path.into_inner();
    let result = async {
        let token = require_token(&req)?;
        let body: CompleteBody =
            json(&read_bounded(payload, COMPLETE_BODY_MAX, "completion").await?)?;
        let parts: Vec<(u32, String)> = body
            .parts
            .into_iter()
            .map(|p| (p.part_number, p.etag))
            .collect();
        local
            .hf_upload_complete(&registry, &token, &body.oid.to_ascii_lowercase(), &parts)
            .await
            .map_err(upload_fail)?;
        Ok(HttpResponse::Ok()
            .content_type(LFS_JSON)
            .json(serde_json::json!({})))
    };
    respond(result.await)
}
