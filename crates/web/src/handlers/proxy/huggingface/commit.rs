//! `POST /api/{rt}/{repo}/commit/{rev}` (RFC 0058 §4.4, §5.6 P3): the
//! NDJSON body `huggingface_hub` streams (`_commit_api.py:
//! _prepare_commit_payload`), read from `web::Payload` one line at a time.
//! The `header` line is judged before any other line is read; each line is
//! at most [`HF_COMMIT_LINE_MAX`] bytes.

use std::sync::Arc;

use actix_web::{http::StatusCode, post, web, HttpRequest, HttpResponse};
use base64::Engine as _;
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use batlehub_core::entities::HuggingfaceRepoType;
use batlehub_core::services::{
    HfCommitError, HfCommitHeader, HfCommitOp, HfCommitSession, LocalRegistryService, ProxyService,
    HF_COMMIT_LINE_MAX,
};

use super::read::{repo_name, require_type, respond, validate_part, Fail};
use super::upload::content_length;
use super::write::{hosted_here, writable};
use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::handlers::proxy::common::registry_public_base;
use crate::RegistryModeMap;

#[derive(Deserialize)]
struct HeaderValue {
    #[serde(default)]
    summary: String,
    description: Option<String>,
    #[serde(rename = "parentCommit")]
    parent_commit: Option<String>,
}

#[derive(Deserialize)]
struct FileValue {
    path: String,
    content: String,
    encoding: Option<String>,
}

#[derive(Deserialize)]
struct LfsValue {
    path: String,
    algo: Option<String>,
    oid: String,
    /// Absent on a copy of an LFS file (`CommitOperationCopy`).
    size: Option<u64>,
}

#[derive(Deserialize)]
struct PathValue {
    path: String,
}

/// One NDJSON line: `{"key": …, "value": …}`.
#[derive(Deserialize)]
#[serde(tag = "key", content = "value", rename_all = "camelCase")]
enum Line {
    Header(HeaderValue),
    File(FileValue),
    LfsFile(LfsValue),
    DeletedFile(PathValue),
    DeletedFolder(PathValue),
}

/// What `create_commit` reads back (`_commit_api.py:_send_commit`).
#[derive(Serialize, ToSchema)]
pub struct HfCommitAnswer {
    /// `{endpoint}/{prefix}{repo}/commit/{oid}`: the client parses the
    /// repository out of it against `HF_ENDPOINT` (`CommitInfo.__post_init__`),
    /// so it is the Hub-shaped URL on this registry.
    #[serde(rename = "commitUrl")]
    pub commit_url: String,
    #[serde(rename = "commitOid")]
    pub commit_oid: String,
}

fn parse(line: &[u8]) -> Result<Line, Fail> {
    serde_json::from_slice(line)
        .map_err(|e| AppError::bad_request(format!("not a commit line: {e}")).into())
}

fn op_of(line: Line) -> Result<HfCommitOp, Fail> {
    Ok(match line {
        Line::Header(_) => {
            return Err(AppError::bad_request("a commit has one header line, first").into())
        }
        Line::File(f) => {
            if f.encoding.as_deref().is_some_and(|e| e != "base64") {
                return Err(AppError::bad_request("a file line's encoding is base64").into());
            }
            let content = base64::engine::general_purpose::STANDARD
                .decode(f.content.as_bytes())
                .map_err(|e| AppError::bad_request(format!("{}: not base64: {e}", f.path)))?;
            HfCommitOp::File {
                path: f.path,
                content: Bytes::from(content),
            }
        }
        Line::LfsFile(l) => {
            if l.algo.as_deref().is_some_and(|a| a != "sha256") {
                return Err(AppError::bad_request("an lfsFile's algo is sha256").into());
            }
            HfCommitOp::LfsFile {
                path: l.path,
                oid: l.oid,
                size: l.size,
            }
        }
        Line::DeletedFile(p) => HfCommitOp::DeletedFile { path: p.path },
        Line::DeletedFolder(p) => HfCommitOp::DeletedFolder { path: p.path },
    })
}

fn commit_fail(e: HfCommitError) -> Fail {
    match e {
        HfCommitError::Stale(msg) => {
            AppError::with_status(StatusCode::PRECONDITION_FAILED, msg).into()
        }
        HfCommitError::Core(e) => e.into(),
    }
}

/// The body's lines, each refused past [`HF_COMMIT_LINE_MAX`] before it is
/// whole; blank lines skipped.
struct Lines {
    payload: web::Payload,
    buf: BytesMut,
    /// `buf[..scanned]` holds no line break: each byte is searched once.
    scanned: usize,
    done: bool,
}

impl Lines {
    async fn next(&mut self) -> Result<Option<Bytes>, Fail> {
        loop {
            let from = self.scanned.min(self.buf.len());
            let found = self.buf[from..].iter().position(|&b| b == b'\n');
            self.scanned = self.buf.len();
            if let Some(at) = found.map(|at| from + at) {
                self.scanned = 0;
                if at > HF_COMMIT_LINE_MAX {
                    return Err(AppError::payload_too_large("commit line above 1.5 MiB").into());
                }
                let line = self.buf.split_to(at + 1).freeze();
                let line = line.slice(..at);
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                return Ok(Some(line));
            }
            if self.buf.len() > HF_COMMIT_LINE_MAX {
                return Err(AppError::payload_too_large("commit line above 1.5 MiB").into());
            }
            if self.done {
                let rest = self.buf.split().freeze();
                return Ok((!rest.iter().all(u8::is_ascii_whitespace)).then_some(rest));
            }
            match self.payload.next().await {
                Some(chunk) => {
                    let chunk = chunk.map_err(|e| AppError::bad_request(e.to_string()))?;
                    self.buf.extend_from_slice(&chunk);
                }
                None => self.done = true,
            }
        }
    }
}

async fn commit_body(
    local: &LocalRegistryService,
    mut session: HfCommitSession,
    lines: &mut Lines,
) -> Result<String, Fail> {
    let read = async {
        while let Some(line) = lines.next().await? {
            local
                .hf_commit_line(&mut session, op_of(parse(&line)?)?)
                .await?;
        }
        Ok::<(), Fail>(())
    }
    .await;
    if let Err(e) = read {
        local.hf_commit_abort(session).await;
        return Err(e);
    }
    local.hf_commit_finish(session).await.map_err(commit_fail)
}

/// Commit to a branch of a hosted repository.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/{rt}/{repo}/commit/{rev}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("rev" = String, Path, description = "The branch, `%2F`-encoded"),
    ),
    request_body(content = String, content_type = "application/x-ndjson", description = "A `header` line, then `file`, `lfsFile`, `deletedFile` and `deletedFolder` lines"),
    responses(
        (status = 200, description = "Committed, or this very commit sent again", body = HfCommitAnswer),
        (status = 400, description = "A malformed line, a bad path, no operation after the header, a tag or commit id as `rev`, or `create_pr`"),
        (status = 403, description = "No `releases:publish`, a path the policy refuses, an `lfsFile` not uploaded by the caller nor readable, or the quota"),
        (status = 404, description = "No such repository or branch"),
        (status = 405, description = "A proxy registry"),
        (status = 409, description = "A spent name, or an object's content gone"),
        (status = 411, description = "No Content-Length"),
        (status = 412, description = "`parentCommit` is not the branch's head"),
        (status = 413, description = "A line above 1.5 MiB, a path above 1 024 bytes, more than 100 000 operations or directories, or more than 1 GiB of regular files"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+/[^/]+}/commit/{rev}")]
#[allow(clippy::too_many_arguments)]
pub async fn hf_commit(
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
        let body_len = content_length(&req, "commit")?;
        // No byte of the body is read for a caller who may not publish here.
        local.hf_publishable(&registry, &name, &identity.0).await?;
        let mut lines = Lines {
            payload,
            buf: BytesMut::new(),
            scanned: 0,
            done: false,
        };
        let Some(Line::Header(h)) = lines.next().await?.map(|l| parse(&l)).transpose()? else {
            return Err(AppError::bad_request("a commit opens with its header line").into());
        };
        let header = HfCommitHeader {
            summary: h.summary,
            description: h.description,
            parent_commit: h.parent_commit,
        };
        let session = local
            .hf_commit_begin((&registry, &name, &rev), header, body_len, &identity.0)
            .await
            .map_err(commit_fail)?;
        let oid = commit_body(&local, session, &mut lines).await?;
        let prefix = match kind {
            HuggingfaceRepoType::Dataset => "datasets/",
            HuggingfaceRepoType::Model => "",
        };
        let base = registry_public_base(&req, &registry);
        Ok(HttpResponse::Ok().json(HfCommitAnswer {
            commit_url: format!("{base}/{prefix}{id}/commit/{oid}"),
            commit_oid: oid,
        }))
    };
    respond(result.await)
}
