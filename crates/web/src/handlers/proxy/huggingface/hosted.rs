//! The read routes of a `local` registry (RFC 0058 §4.2 *Published
//! repositories*): the same routes and the same JSON shapes as the proxy's,
//! answered from the database and the registry's local key space. The Hub is
//! never asked; every answer carries `X-BatleHub-Origin: local`.
//!
//! Each route goes through [`LocalRegistryService::hf_hosted_commit`], the
//! local read funnel (grant, ref-name block, `validate_coordinate`, rule
//! chain, visibility), then the registry's path policy: a refused path
//! leaves the listings (`hf_filter`) and is refused on `resolve`.

use actix_web::{
    http::{
        header::{self, HeaderMap, HeaderName, HeaderValue},
        StatusCode,
    },
    HttpRequest, HttpResponse,
};
use futures::StreamExt;
use serde_json::{json, Value};

use batlehub_core::{
    entities::{Action, HfPathVerdict, HuggingfaceRepoType},
    ports::{DocumentKind, HfGitFile},
    services::{
        protocols::huggingface::git, HfHostedCommit, HfHostedEntry, LocalRegistryService,
        ProxyService,
    },
};

use super::read::{
    asked_range, header_text, repo_name, require_type, truthy, validate_part, Asked, Fail,
    TreeParams, CURSOR_MAX,
};
use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::handlers::proxy::common::registry_public_base;

/// The most entries of one `tree` page, the Hub's own page size.
const TREE_PAGE: usize = 1_000;

fn origin_headers(headers: &mut HeaderMap, rev: &str, c: &HfHostedCommit) {
    let kind = c.kind.map_or("commit", |k| k.as_str());
    for (name, value) in [
        ("x-batlehub-origin", "local"),
        ("x-batlehub-ref-kind", kind),
        ("x-batlehub-resolved-commit", c.commit.sha.as_str()),
        ("x-batlehub-ref-requested", rev),
    ] {
        headers.insert(HeaderName::from_static(name), header_text(value));
    }
    for (code, message) in &c.warnings {
        headers.append(
            HeaderName::from_static("x-hf-warning"),
            header_text(&format!("{code}; {message}")),
        );
    }
}

fn json_answer(rev: &str, commit: Option<&HfHostedCommit>, document: Value) -> HttpResponse {
    let mut response = HttpResponse::Ok().json(document);
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("x-batlehub-origin"),
        HeaderValue::from_static("local"),
    );
    if let Some(c) = commit {
        origin_headers(headers, rev, c);
    }
    response
}

/// `rev` of `rt`/`id`, admitted for `action`.
async fn commit_at(
    (svc, local): (&ProxyService, &LocalRegistryService),
    identity: &AuthIdentity,
    registry: &str,
    (kind, name): &(HuggingfaceRepoType, String),
    rev: &str,
    action: Action,
) -> Result<HfHostedCommit, Fail> {
    require_type(svc, registry, *kind).await?;
    validate_part("revision", rev)?;
    Ok(local
        .hf_hosted_commit(registry, name, rev, (action, &identity.0, &identity.1))
        .await?)
}

/// The Hub's time format, milliseconds and `Z`.
fn hub_time(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// One `tree`/`paths-info` entry, as the Hub spells it: an LFS file's `oid`
/// is its pointer's blob id and `lfs.oid` its SHA-256.
fn entry_json(e: &HfHostedEntry) -> Value {
    match &e.entry.file {
        Some(f) if f.lfs => json!({
            "type": "file", "oid": e.entry.oid, "size": f.size, "path": e.path,
            "lfs": {
                "oid": f.sha256, "size": f.size,
                "pointerSize": git::lfs_pointer(&f.sha256, f.size).len(),
            },
        }),
        Some(f) => json!({"type": "file", "oid": e.entry.oid, "size": f.size, "path": e.path}),
        None => json!({"type": "directory", "oid": e.entry.oid, "size": 0, "path": e.path}),
    }
}

/// The repository's `revision` document at `rev`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn revision(
    services: (&ProxyService, &LocalRegistryService),
    identity: &AuthIdentity,
    req: &HttpRequest,
    registry: &str,
    rt: &str,
    id: &str,
    rev: &str,
) -> Result<HttpResponse, Fail> {
    let repo = repo_name(rt, id)?;
    let c = commit_at(
        services,
        identity,
        registry,
        &repo,
        rev,
        Action::ReleasesList,
    )
    .await?;
    let files = services
        .1
        .hf_hosted_listing(
            (registry, &c.repository.repository),
            &c.commit.tree,
            None,
            true,
        )
        .await?
        .unwrap_or_default();
    let siblings: Vec<Value> = files
        .iter()
        .filter(|e| e.entry.file.is_some())
        .map(|e| json!({"rfilename": e.path}))
        .collect();
    let mut doc = json!({
        "id": id,
        "author": id.split_once('/').map_or(id, |(org, _)| org),
        "sha": c.commit.sha,
        "lastModified": hub_time(c.commit.committed_at),
        "createdAt": hub_time(c.repository.created_at.timestamp()),
        "private": c.repository.private,
        "gated": false,
        "disabled": false,
        "downloads": 0,
        "likes": 0,
        "tags": [],
        "siblings": siblings,
    });
    if repo.0 == HuggingfaceRepoType::Model {
        doc["modelId"] = json!(id);
    }
    let base = registry_public_base(req, registry);
    let doc = services
        .0
        .hf_filter(registry, &repo.1, DocumentKind::HF_REVISION, &base, doc)
        .await;
    Ok(json_answer(rev, Some(&c), doc))
}

/// One page of the tree at `rev`, under `dir`. The cursor is the offset of
/// the page's first entry.
#[allow(clippy::too_many_arguments)]
pub(super) async fn tree(
    services: (&ProxyService, &LocalRegistryService),
    identity: &AuthIdentity,
    req: &HttpRequest,
    (registry, rt, id, rev): (&str, &str, &str, &str),
    dir: Option<&str>,
    params: TreeParams,
) -> Result<HttpResponse, Fail> {
    let repo = repo_name(rt, id)?;
    if let Some(dir) = dir {
        validate_part("path", dir)?;
    }
    let from = match params.cursor.as_deref() {
        None => 0,
        Some(c) if c.len() <= CURSOR_MAX => c
            .parse::<usize>()
            .map_err(|_| AppError::bad_request("cursor is not one this instance issued"))?,
        Some(_) => return Err(AppError::bad_request("cursor is longer than 1 KiB").into()),
    };
    let c = commit_at(
        services,
        identity,
        registry,
        &repo,
        rev,
        Action::ReleasesList,
    )
    .await?;
    let recursive = truthy(params.recursive.as_deref());
    let entries = services
        .1
        .hf_hosted_listing(
            (registry, &c.repository.repository),
            &c.commit.tree,
            dir,
            recursive,
        )
        .await?
        .ok_or_else(|| {
            AppError::not_found(format!(
                "EntryNotFound: {} has no directory '{}' at {}",
                repo.1,
                dir.unwrap_or_default(),
                c.commit.sha
            ))
        })?;
    let limit = params
        .limit
        .map_or(TREE_PAGE, |l| (l as usize).clamp(1, TREE_PAGE));
    let page: Vec<Value> = entries
        .iter()
        .skip(from)
        .take(limit)
        .map(entry_json)
        .collect();
    let base = registry_public_base(req, registry);
    let doc = services
        .0
        .hf_filter(
            registry,
            &repo.1,
            DocumentKind::HF_TREE,
            &base,
            Value::Array(page),
        )
        .await;
    let mut response = json_answer(rev, Some(&c), doc);
    let next = from.saturating_add(limit);
    if next < entries.len() {
        let url = format!("{base}/api/{rt}/{id}/tree/{}", c.commit.sha);
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        if recursive {
            q.append_pair("recursive", "true");
        }
        q.append_pair("limit", &limit.to_string());
        q.append_pair("cursor", &next.to_string());
        let link = super::read::tree_next_link(url, dir, &q.finish())?;
        response.headers_mut().insert(header::LINK, link);
    }
    Ok(response)
}

/// The entries of `paths` at `rev`; a path that names nothing is left out,
/// as the Hub does.
pub(super) async fn paths_info(
    services: (&ProxyService, &LocalRegistryService),
    identity: &AuthIdentity,
    req: &HttpRequest,
    (registry, rt, id, rev): (&str, &str, &str, &str),
    paths: Vec<String>,
) -> Result<HttpResponse, Fail> {
    let repo = repo_name(rt, id)?;
    let c = commit_at(
        services,
        identity,
        registry,
        &repo,
        rev,
        Action::ReleasesList,
    )
    .await?;
    let mut found = Vec::new();
    for path in paths {
        if let Some(entry) = services
            .1
            .hf_hosted_entry((registry, &c.repository.repository), &c.commit.tree, &path)
            .await?
        {
            found.push(entry_json(&HfHostedEntry { path, entry }));
        }
    }
    let base = registry_public_base(req, registry);
    let doc = services
        .0
        .hf_filter(
            registry,
            &repo.1,
            DocumentKind::HF_PATHS_INFO,
            &base,
            Value::Array(found),
        )
        .await;
    Ok(json_answer(rev, Some(&c), doc))
}

/// The repository's branches and tags.
pub(super) async fn refs(
    services: (&ProxyService, &LocalRegistryService),
    identity: &AuthIdentity,
    req: &HttpRequest,
    (registry, rt, id): (&str, &str, &str),
) -> Result<HttpResponse, Fail> {
    let (kind, name) = repo_name(rt, id)?;
    require_type(services.0, registry, kind).await?;
    services
        .1
        .hf_hosted_repository(registry, &name, &identity.0, Action::ReleasesList)
        .await?;
    let refs = services.1.hf_hosted_refs(registry, &name).await?;
    let list = |kind: batlehub_core::ports::HfRefKind, prefix: &str| -> Vec<Value> {
        refs.iter()
            .filter(|r| r.kind == kind)
            .map(|r| json!({"name": r.name, "ref": format!("{prefix}{}", r.name), "targetCommit": r.commit}))
            .collect()
    };
    let doc = json!({
        "branches": list(batlehub_core::ports::HfRefKind::Branch, "refs/heads/"),
        "tags": list(batlehub_core::ports::HfRefKind::Tag, "refs/tags/"),
        "converts": [],
        "pullRequests": [],
    });
    let base = registry_public_base(req, registry);
    let doc = services
        .0
        .hf_filter(registry, &name, DocumentKind::HF_REFS, &base, doc)
        .await;
    Ok(json_answer("", None, doc))
}

/// `resolve`: the headers of §4.2 from the tree, then the bytes from the
/// content key, `206` on a `Range` the file satisfies.
pub(super) async fn resolve(
    services: (&ProxyService, &LocalRegistryService),
    identity: &AuthIdentity,
    (head, range): (bool, Option<String>),
    (registry, (kind, name), rev, path): (&str, (HuggingfaceRepoType, String), &str, &str),
) -> Result<HttpResponse, Fail> {
    validate_part("path", path)?;
    let repo = (kind, name);
    let c = commit_at(
        services,
        identity,
        registry,
        &repo,
        rev,
        Action::ReleasesRead,
    )
    .await?;
    let missing = || {
        Fail::App(AppError::not_found(format!(
            "EntryNotFound: {} has no file '{path}' at {}",
            repo.1, c.commit.sha
        )))
    };
    let entry = services
        .1
        .hf_hosted_entry((registry, &c.repository.repository), &c.commit.tree, path)
        .await?
        .ok_or_else(missing)?;
    let Some(file) = entry.file.as_ref() else {
        return Err(missing());
    };
    services
        .1
        .hf_within_limit(registry, path, file.size)
        .await?;
    let policy = services
        .0
        .huggingface_policy(registry)
        .await
        .ok_or_else(|| AppError::not_found(format!("unknown registry '{registry}'")))?;
    let warnings = match policy.judge_path(path) {
        HfPathVerdict::Refuse(reason) => return Err(AppError::forbidden(reason).into()),
        HfPathVerdict::Serve(w) => w,
    };
    let file_headers = |headers: &mut HeaderMap| {
        // The Hub's identity of the file: the LFS SHA-256, else the blob id.
        let etag = format!("\"{}\"", if file.lfs { &file.sha256 } else { &entry.oid });
        headers.insert(
            HeaderName::from_static("x-repo-commit"),
            header_text(&c.commit.sha),
        );
        headers.insert(HeaderName::from_static("x-linked-etag"), header_text(&etag));
        headers.insert(header::ETAG, header_text(&etag));
        headers.insert(
            HeaderName::from_static("x-linked-size"),
            HeaderValue::from(file.size),
        );
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        origin_headers(headers, rev, &c);
        for (code, message) in &warnings {
            headers.append(
                HeaderName::from_static("x-hf-warning"),
                header_text(&format!("{code}; {message}")),
            );
        }
    };
    if head {
        let mut response = HttpResponse::Ok().finish();
        file_headers(response.headers_mut());
        return Ok(response);
    }
    let (start, len, status) = match asked_range(range.as_deref(), file.size) {
        Asked::Unsatisfiable => {
            return Ok(HttpResponse::RangeNotSatisfiable()
                .insert_header((header::ACCEPT_RANGES, "bytes"))
                .insert_header((header::CONTENT_RANGE, format!("bytes */{}", file.size)))
                .finish());
        }
        Asked::Whole => (0, file.size, StatusCode::OK),
        Asked::Part(r) => {
            let end = r.end.unwrap_or(file.size - 1);
            (r.start, end - r.start + 1, StatusCode::PARTIAL_CONTENT)
        }
    };
    let stored = open(services.1, &c, (registry, path, file), start, identity).await?;
    let mut builder = HttpResponse::build(status);
    builder.content_type("application/octet-stream");
    if status == StatusCode::PARTIAL_CONTENT {
        builder.insert_header((
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{}", start + len - 1, file.size),
        ));
    }
    let stream = take(stored.stream, len);
    let mut response = builder.body(actix_web::body::SizedStream::new(len, stream));
    file_headers(response.headers_mut());
    Ok(response)
}

async fn open(
    local: &LocalRegistryService,
    c: &HfHostedCommit,
    file: (&str, &str, &HfGitFile),
    offset: u64,
    identity: &AuthIdentity,
) -> Result<batlehub_core::ports::StoredArtifact, Fail> {
    Ok(local
        .hf_hosted_open(c, file, offset, (&identity.0, &identity.1))
        .await?)
}

/// The first `len` bytes of `stream`.
fn take(
    stream: batlehub_core::ports::ByteStream,
    len: u64,
) -> impl futures::Stream<Item = Result<bytes::Bytes, batlehub_core::error::CoreError>> {
    stream.scan(len, |left, chunk| {
        let out = (*left > 0).then(|| {
            chunk.map(|mut b| {
                b.truncate(usize::try_from(*left).unwrap_or(usize::MAX));
                *left -= b.len() as u64;
                b
            })
        });
        std::future::ready(out)
    })
}
