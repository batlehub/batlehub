//! The read routes of RFC 0058 §4.4, in the order §5.2 fixes: the canonical
//! name, the grant on it, the ref, the commit's metadata, the policy, the
//! answer. Every other `/api/…` path, the search included, falls to the
//! kind scope's `404`. On a `hybrid` registry each route first asks
//! [`hosted`] which side owns the repository (§5.7).
//!
//! A refusal is `403` with its reason in `X-Error-Message` and the usual JSON
//! body, and never an `X-Error-Code`: the codes `huggingface_hub` knows would
//! either cache the refusal (`EntryNotFound`) or send the user to the Hub
//! (`GatedRepo`). A repository, revision or file that does not exist keeps
//! upstream's code, so the client's own error stays exact (§4.2).

use std::sync::Arc;

use actix_web::{
    get,
    http::{
        header::{self, HeaderName, HeaderValue},
        Method, StatusCode,
    },
    post, route, web, HttpRequest, HttpResponse,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use batlehub_core::{
    entities::{Action, HuggingfaceRepoType, PackageId},
    error::CoreError,
    ports::{is_xet_hash, DocumentKind, HfError, HfTreeEntry, HfTreeQuery, HfUpstreamRefusal},
    services::{ByteRange, HfCommit, HfWarning, LocalRegistryService, ProxyRequest, ProxyService},
};

use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::handlers::proxy::common::{
    forge_ref_headers, proxy_answer, proxy_stream, registry_public_base,
};
use crate::handlers::schemas::{ArtifactBytes, UpstreamDocument};
use crate::RegistryModeMap;

/// The most of a `paths-info` body read before it is parsed.
const PATHS_INFO_BODY_MAX: usize = 1024 * 1024;
/// The most paths one `paths-info` names (§6.4).
const PATHS_INFO_MAX: usize = 1_000;
/// The longest `tree` cursor forwarded (§6.4).
pub(super) const CURSOR_MAX: usize = 1024;
/// The largest `tree` page asked upstream: a page of the Hub's.
const TREE_LIMIT_MAX: u32 = 1_000;
/// The longest message put in a header.
const HEADER_TEXT_MAX: usize = 512;

/// Why a route did not answer `200`.
pub(super) enum Fail {
    App(AppError),
    /// Upstream's own refusal, whose code a not-found keeps.
    Hub(HfUpstreamRefusal),
}

impl From<AppError> for Fail {
    fn from(e: AppError) -> Self {
        Self::App(e)
    }
}

impl From<CoreError> for Fail {
    fn from(e: CoreError) -> Self {
        Self::App(e.into())
    }
}

impl From<HfError> for Fail {
    fn from(e: HfError) -> Self {
        match e {
            HfError::Upstream(r) => Self::Hub(r),
            HfError::Core(e) => e.into(),
        }
    }
}

/// A header value from free text: printable ASCII only, bounded.
pub(super) fn header_text(text: &str) -> HeaderValue {
    let clean: String = text
        .chars()
        .map(|c| {
            if c == ' ' || c.is_ascii_graphic() {
                c
            } else {
                '?'
            }
        })
        .take(HEADER_TEXT_MAX)
        .collect();
    HeaderValue::from_str(&clean).unwrap_or_else(|_| HeaderValue::from_static("refused"))
}

/// `Link: <{tree}/{dir}?{query}>; rel="next"`, each segment of `dir`
/// percent-encoded and nothing cut: a client that finds no usable next link
/// keeps a partial tree as the whole one.
pub(super) fn tree_next_link(
    mut url: String,
    dir: Option<&str>,
    query: &str,
) -> Result<HeaderValue, AppError> {
    for segment in dir.into_iter().flat_map(|d| d.split('/')) {
        url.push('/');
        url.push_str(&batlehub_core::services::percent_encode_path_segment(
            segment,
        ));
    }
    HeaderValue::from_str(&format!("<{url}?{query}>; rel=\"next\""))
        .map_err(|e| AppError::internal(format!("the tree's next link: {e}")))
}

/// The not-found code a core error carries in its message: the client's
/// adapter and the ref resolver name it there (`RevisionNotFound: …`, `the
/// Hub answered 404 RepoNotFound: …`).
fn not_found_code(message: &str) -> Option<&'static str> {
    ["RepoNotFound", "RevisionNotFound", "EntryNotFound"]
        .into_iter()
        .find(|code| message.contains(code))
}

const X_ERROR_MESSAGE: HeaderName = HeaderName::from_static("x-error-message");
const X_ERROR_CODE: HeaderName = HeaderName::from_static("x-error-code");

pub(super) fn fail_response(fail: Fail) -> HttpResponse {
    let mut relayed = Vec::new();
    let (error, code) = match fail {
        Fail::App(e) => {
            let code = (e.status == StatusCode::NOT_FOUND)
                .then(|| not_found_code(&e.message))
                .flatten();
            (e, code)
        }
        Fail::Hub(r) => {
            let message = r
                .error_message
                .clone()
                .unwrap_or_else(|| format!("the Hub answered {}", r.status));
            if r.is_not_found() {
                // A missing repository is a `401` with no code upstream.
                let code = match r.error_code.as_deref() {
                    Some("RevisionNotFound") => "RevisionNotFound",
                    Some("EntryNotFound") => "EntryNotFound",
                    _ => "RepoNotFound",
                };
                (AppError::not_found(message), Some(code))
            } else if r.is_gated() {
                (
                    AppError::forbidden(format!("the Hub refused the upstream token: {message}")),
                    None,
                )
            } else if r.status == 429 {
                relayed = r.rate_limit;
                (AppError::too_many_requests(message), None)
            } else if r.is_bad_token() {
                let message = format!("the Hub refused this registry's upstream token: {message}");
                (AppError::bad_gateway(message), None)
            } else {
                (AppError::bad_gateway(message), None)
            }
        }
    };
    let mut response = actix_web::ResponseError::error_response(&error);
    let headers = response.headers_mut();
    headers.insert(X_ERROR_MESSAGE, header_text(&error.message));
    if let Some(code) = code {
        headers.insert(X_ERROR_CODE, HeaderValue::from_static(code));
    }
    for (name, value) in relayed {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::from_str(&value)) {
            headers.insert(name, value);
        }
    }
    response
}

/// Every route's answer: the success, or the failure in the Hub's shape.
pub(super) fn respond(result: Result<HttpResponse, Fail>) -> HttpResponse {
    result.unwrap_or_else(fail_response)
}

/// `X-Error-Message` for a `403` another layer built (a security verdict's
/// hold), from the `error` of its JSON body.
async fn with_error_message(response: HttpResponse) -> HttpResponse {
    if response.status() != StatusCode::FORBIDDEN
        || response.headers().contains_key(X_ERROR_MESSAGE)
    {
        return response;
    }
    let (head, body) = response.into_parts();
    let bytes = actix_web::body::to_bytes(body).await.unwrap_or_default();
    let message = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| "refused by this registry's policy".to_owned());
    let mut response = head.set_body(bytes).map_into_boxed_body();
    response
        .headers_mut()
        .insert(X_ERROR_MESSAGE, header_text(&message));
    response
}

/// `[A-Za-z0-9._-]`, never `.` or `..`: the Hub's repository id segments.
fn valid_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The repository a request names: its type, and the package name every rule
/// and grant reads (`datasets/` kept on a dataset, §4.2).
pub(super) fn repo_name(rt: &str, id: &str) -> Result<(HuggingfaceRepoType, String), AppError> {
    let kind = match rt {
        "models" => HuggingfaceRepoType::Model,
        "datasets" => HuggingfaceRepoType::Dataset,
        _ => return Err(AppError::not_found(format!("no Hub API for '{rt}' here"))),
    };
    let segments: Vec<&str> = id.split('/').collect();
    if segments.len() > 2 || !segments.iter().all(|s| valid_segment(s)) {
        return Err(AppError::bad_request(format!(
            "'{id}' is not a Hub repository: 'org/name', each part letters, digits, '.', '_' \
             and '-'"
        )));
    }
    // `_xet/…` is this registry's CAS route space, never an owner.
    if segments.len() == 2 && segments[0].eq_ignore_ascii_case("_xet") {
        return Err(AppError::bad_request(
            "'_xet' is reserved on this registry and names no Hub owner",
        ));
    }
    // The Hub resolves a repository id whatever its case, so every check here
    // (grant, namespace, seal, block, owner, hosted name) reads one spelling.
    let id = id.to_ascii_lowercase();
    let name = match kind {
        HuggingfaceRepoType::Model => id,
        HuggingfaceRepoType::Dataset => format!("datasets/{id}"),
    };
    batlehub_core::services::validate_package_name(&name)?;
    Ok((kind, name))
}

/// A revision or a file path as decoded once by the router: no traversal,
/// and no `?` or `#` that would move the upstream URL (§7.3).
pub(super) fn validate_part(what: &str, value: &str) -> Result<(), AppError> {
    batlehub_core::services::validate_path_safe(what, value)?;
    batlehub_core::services::reject_url_delimiters("huggingface", "", value, None)?;
    Ok(())
}

/// Whether `rt`/`id` is answered from this instance's own repositories: on a
/// `local` registry always (RFC 0058 §4.2), on a `hybrid` one when the
/// repository was created here, and never a mix in one repository (§5.7). A
/// name that does not parse goes to the proxy path, which refuses it.
pub(super) async fn hosted(
    modes: &RegistryModeMap,
    local: &LocalRegistryService,
    registry: &str,
    (rt, id): (&str, &str),
) -> bool {
    use batlehub_config::schema::RegistryMode;
    match modes.get(registry) {
        RegistryMode::Local => true,
        RegistryMode::Proxy => false,
        RegistryMode::Hybrid => {
            let Ok((_, name)) = repo_name(rt, id) else {
                return false;
            };
            // A store that cannot answer sends the request to the hosted
            // side, whose own read of it fails with the store's `503`:
            // never to the Hub, which might serve a name created here.
            local.hf_is_hosted(registry, &name).await.unwrap_or(true)
        }
    }
}

/// `datasets/org/name` or `org/name`, as `resolve` and the LFS routes spell
/// a repository, split into the API's `(rt, id)`.
fn split_repo(repo: &str) -> (&str, &str) {
    match repo.strip_prefix("datasets/") {
        Some(id) => ("datasets", id),
        None => ("models", repo),
    }
}

/// The registry serves this repository type.
pub(super) async fn require_type(
    svc: &ProxyService,
    registry: &str,
    kind: HuggingfaceRepoType,
) -> Result<(), AppError> {
    let policy = svc
        .huggingface_policy(registry)
        .await
        .ok_or_else(|| AppError::not_found(format!("unknown registry '{registry}'")))?;
    if policy.repo_types.contains(&kind) {
        Ok(())
    } else {
        Err(AppError::not_found(format!(
            "registry '{registry}' does not serve {} repositories (repo_types)",
            match kind {
                HuggingfaceRepoType::Model => "model",
                HuggingfaceRepoType::Dataset => "dataset",
            }
        )))
    }
}

fn proxy_request(identity: &AuthIdentity, package_id: PackageId, action: Action) -> ProxyRequest {
    ProxyRequest {
        package_id,
        identity: identity.0.clone(),
        action,
        ip_address: identity.1.ip.clone(),
        user_agent: identity.1.user_agent.clone(),
    }
}

/// Steps 1–5 of §5.2 for `rev` of `rt`/`id`: the commit the caller may read.
async fn admitted_commit(
    svc: &ProxyService,
    identity: &AuthIdentity,
    registry: &str,
    (kind, asked): (HuggingfaceRepoType, String),
    rev: &str,
    action: Action,
) -> Result<HfCommit, Fail> {
    require_type(svc, registry, kind).await?;
    validate_part("revision", rev)?;
    let name = svc.hf_admit(registry, &asked, &identity.0, action).await?;
    let req = proxy_request(identity, PackageId::new(registry, name, rev), action);
    Ok(svc.hf_commit(&req).await?)
}

/// The headers every answer about a commit carries: its ref (RFC 0019) and
/// each warning as `X-HF-Warning: <code>; <message>` (§14 q36).
fn commit_headers(
    headers: &mut actix_web::http::header::HeaderMap,
    commit: &HfCommit,
    extra: &[HfWarning],
) {
    let mut b = HttpResponse::Ok();
    forge_ref_headers(&mut b, &commit.resolved);
    for (k, v) in b.finish().headers() {
        headers.insert(k.clone(), v.clone());
    }
    if commit.stale {
        headers.insert(
            HeaderName::from_static("x-batlehub-ref-stale"),
            HeaderValue::from_static("true"),
        );
    }
    for (code, message) in commit.warnings.iter().chain(extra) {
        headers.append(
            HeaderName::from_static("x-hf-warning"),
            header_text(&format!("{code}; {message}")),
        );
    }
}

fn json_answer(commit: Option<&HfCommit>, document: serde_json::Value) -> HttpResponse {
    let mut response = HttpResponse::Ok().json(document);
    if let Some(commit) = commit {
        commit_headers(response.headers_mut(), commit, &[]);
    }
    response
}

/// The repository's `revision` document at `rev`, `siblings` filtered.
async fn revision_document(
    svc: &ProxyService,
    identity: &AuthIdentity,
    req: &HttpRequest,
    registry: &str,
    rt: &str,
    id: &str,
    rev: &str,
) -> Result<HttpResponse, Fail> {
    let repo = repo_name(rt, id)?;
    let commit = admitted_commit(svc, identity, registry, repo, rev, Action::ReleasesList).await?;
    let hub = commit.hub()?;
    let asked = format!("revision\n{}", commit.commit());
    let fetch = async { Ok(hub.revision(&commit.name, commit.commit()).await?.document) };
    let (doc, _) = svc
        .hf_document(registry, &commit.name, &asked, fetch)
        .await?;
    let base = registry_public_base(req, registry);
    let doc = svc
        .hf_filter(
            registry,
            &commit.name,
            DocumentKind::HF_REVISION,
            &base,
            doc,
        )
        .await;
    Ok(json_answer(Some(&commit), doc))
}

/// The `whoami-v2` answer: the caller's instance identity in the Hub's shape.
#[derive(Serialize, ToSchema)]
pub struct HfWhoami {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub fullname: String,
    /// The namespaces where the caller holds `releases:publish` (§14 q41).
    pub orgs: Vec<HfWhoamiOrg>,
}

#[derive(Serialize, ToSchema)]
pub struct HfWhoamiOrg {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
}

/// The caller's identity on this instance, as `hf auth whoami` reads it.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/whoami-v2",
    tag = "proxy/huggingface",
    params(("registry" = String, Path, description = "Registry name")),
    responses(
        (status = 200, description = "The caller, and the namespaces it may publish to", body = HfWhoami),
        (status = 401, description = "No instance token"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/whoami-v2")]
pub async fn hf_whoami(
    path: web::Path<String>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> HttpResponse {
    let registry = path.into_inner();
    let Some(name) = identity.0.user_id.clone() else {
        return fail_response(Fail::App(AppError::unauthorized(
            "send this instance's token (HF_TOKEN=`batlehub-cli auth token`)",
        )));
    };
    let orgs = svc
        .hf_publish_namespaces(&registry, &identity.0)
        .await
        .into_iter()
        .map(|name| HfWhoamiOrg {
            kind: "org".to_owned(),
            name,
        })
        .collect();
    HttpResponse::Ok().json(HfWhoami {
        kind: "user".to_owned(),
        fullname: name.clone(),
        name,
        orgs,
    })
}

/// A repository's `revision` document at a branch, tag or commit.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{rt}/{repo}/revision/{rev}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("rev" = String, Path, description = "Branch, tag or commit, `%2F`-encoded"),
    ),
    responses(
        (status = 200, description = "The Hub's document, refused files removed", body = UpstreamDocument),
        (status = 403, description = "Refused: grant, policy or ref rule"),
        (status = 404, description = "No such repository or revision"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+(?:/[^/]+)?}/revision/{rev}")]
pub async fn hf_revision(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, rt, id, rev) = path.into_inner();
    if hosted(&modes, &local, &registry, (&rt, &id)).await {
        let services = (svc.as_ref().as_ref(), local.as_ref().as_ref());
        return respond(
            super::hosted::revision(services, &identity, &req, &registry, &rt, &id, &rev).await,
        );
    }
    respond(revision_document(&svc, &identity, &req, &registry, &rt, &id, &rev).await)
}

/// `tree` query parameters, as `huggingface_hub` spells them (`True`).
#[derive(Deserialize, Default)]
pub struct TreeParams {
    pub(super) recursive: Option<String>,
    expand: Option<String>,
    pub(super) cursor: Option<String>,
    pub(super) limit: Option<u32>,
}

pub(super) fn truthy(v: Option<&str>) -> bool {
    v.is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1")
}

/// One page of a `tree`, filtered, its next link rebuilt on this instance
/// from the upstream cursor only (§7.3), at the commit, so every page reads
/// the same tree.
#[allow(clippy::too_many_arguments)]
async fn tree_page(
    svc: &ProxyService,
    identity: &AuthIdentity,
    req: &HttpRequest,
    registry: &str,
    rt: &str,
    id: &str,
    rev: &str,
    dir: Option<String>,
    params: TreeParams,
) -> Result<HttpResponse, Fail> {
    let repo = repo_name(rt, id)?;
    if let Some(dir) = &dir {
        validate_part("path", dir)?;
    }
    if params.cursor.as_ref().is_some_and(|c| c.len() > CURSOR_MAX) {
        return Err(AppError::bad_request("cursor is longer than 1 KiB").into());
    }
    let commit = admitted_commit(svc, identity, registry, repo, rev, Action::ReleasesList).await?;
    let query = HfTreeQuery {
        path: dir,
        recursive: truthy(params.recursive.as_deref()),
        expand: truthy(params.expand.as_deref()),
        cursor: params.cursor,
        limit: params.limit.map(|l| l.clamp(1, TREE_LIMIT_MAX)),
    };
    let hub = commit.hub()?;
    let asked = format!("tree\n{}\n{query:?}", commit.commit());
    let fetch = async {
        let page = hub.tree_page(&commit.name, commit.commit(), &query).await?;
        Ok(serde_json::json!({ "document": page.document, "next": page.next_cursor }))
    };
    let (mut page, _) = svc
        .hf_document(registry, &commit.name, &asked, fetch)
        .await?;
    let base = registry_public_base(req, registry);
    let doc = svc
        .hf_filter(
            registry,
            &commit.name,
            DocumentKind::HF_TREE,
            &base,
            page["document"].take(),
        )
        .await;
    let mut response = json_answer(Some(&commit), doc);
    if let Some(cursor) = page["next"].as_str() {
        let id = commit
            .name
            .strip_prefix("datasets/")
            .unwrap_or(&commit.name);
        let url = format!("{base}/api/{rt}/{id}/tree/{}", commit.commit());
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        if query.recursive {
            q.append_pair("recursive", "true");
        }
        if query.expand {
            q.append_pair("expand", "true");
        }
        if let Some(limit) = query.limit {
            q.append_pair("limit", &limit.to_string());
        }
        q.append_pair("cursor", cursor);
        let link = tree_next_link(url, query.path.as_deref(), &q.finish())?;
        response.headers_mut().insert(header::LINK, link);
    }
    Ok(response)
}

/// One page of a commit's tree at its root.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{rt}/{repo}/tree/{rev}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("rev" = String, Path, description = "Branch, tag or commit, `%2F`-encoded"),
        ("recursive" = Option<bool>, Query, description = "Every level"),
        ("expand" = Option<bool>, Query, description = "Last commit and security status"),
        ("cursor" = Option<String>, Query, description = "The next page, from `Link`"),
        ("limit" = Option<u32>, Query, description = "Entries per page"),
    ),
    responses(
        (status = 200, description = "The Hub's page, refused files removed; `Link: rel=\"next\"` points here", body = Vec<UpstreamDocument>),
        (status = 403, description = "Refused: grant, policy or ref rule"),
        (status = 404, description = "No such repository or revision"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+(?:/[^/]+)?}/tree/{rev}")]
pub async fn hf_tree(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    params: web::Query<TreeParams>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, rt, id, rev) = path.into_inner();
    let params = params.into_inner();
    if hosted(&modes, &local, &registry, (&rt, &id)).await {
        let services = (svc.as_ref().as_ref(), local.as_ref().as_ref());
        let at = (registry.as_str(), rt.as_str(), id.as_str(), rev.as_str());
        return respond(super::hosted::tree(services, &identity, &req, at, None, params).await);
    }
    respond(
        tree_page(
            &svc, &identity, &req, &registry, &rt, &id, &rev, None, params,
        )
        .await,
    )
}

/// One page of a directory of a commit's tree.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{rt}/{repo}/tree/{rev}/{path}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("rev" = String, Path, description = "Branch, tag or commit, `%2F`-encoded"),
        ("path" = String, Path, description = "A directory of the commit"),
        ("recursive" = Option<bool>, Query, description = "Every level"),
        ("expand" = Option<bool>, Query, description = "Last commit and security status"),
        ("cursor" = Option<String>, Query, description = "The next page, from `Link`"),
        ("limit" = Option<u32>, Query, description = "Entries per page"),
    ),
    responses(
        (status = 200, description = "The Hub's page, refused files removed", body = Vec<UpstreamDocument>),
        (status = 400, description = "Traversal in the path"),
        (status = 403, description = "Refused: grant, policy or ref rule"),
        (status = 404, description = "No such repository, revision or directory"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+(?:/[^/]+)?}/tree/{rev}/{path:.*}")]
pub async fn hf_tree_path(
    req: HttpRequest,
    path: web::Path<(String, String, String, String, String)>,
    params: web::Query<TreeParams>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, rt, id, rev, dir) = path.into_inner();
    let params = params.into_inner();
    if hosted(&modes, &local, &registry, (&rt, &id)).await {
        let services = (svc.as_ref().as_ref(), local.as_ref().as_ref());
        let at = (registry.as_str(), rt.as_str(), id.as_str(), rev.as_str());
        let page = super::hosted::tree(services, &identity, &req, at, Some(&dir), params);
        return respond(page.await);
    }
    let result = tree_page(
        &svc,
        &identity,
        &req,
        &registry,
        &rt,
        &id,
        &rev,
        Some(dir),
        params,
    );
    respond(result.await)
}

/// `paths` and `expand` from a `paths-info` form body, bounded before it is
/// parsed and in what it names.
async fn paths_info_form(mut payload: web::Payload) -> Result<(Vec<String>, bool), AppError> {
    let mut body = bytes::BytesMut::new();
    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_err(|e| AppError::bad_request(e.to_string()))?;
        if body.len() + chunk.len() > PATHS_INFO_BODY_MAX {
            return Err(AppError::payload_too_large(
                "a paths-info body is at most 1 MiB",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    let mut paths = Vec::new();
    let mut expand = false;
    for (key, value) in url::form_urlencoded::parse(&body) {
        match key.as_ref() {
            "paths" => {
                if paths.len() == PATHS_INFO_MAX {
                    return Err(AppError::bad_request(format!(
                        "paths-info names at most {PATHS_INFO_MAX} paths"
                    )));
                }
                validate_part("path", &value)?;
                paths.push(value.into_owned());
            }
            "expand" => expand = truthy(Some(&value)),
            _ => {}
        }
    }
    // One cached answer per set of paths, whatever order the form names them.
    paths.sort_unstable();
    paths.dedup();
    Ok((paths, expand))
}

async fn paths_info_answer(
    svc: &ProxyService,
    identity: &AuthIdentity,
    req: &HttpRequest,
    (registry, rt, id, rev): (String, String, String, String),
    payload: web::Payload,
) -> Result<HttpResponse, Fail> {
    let repo = repo_name(&rt, &id)?;
    let (paths, expand) = paths_info_form(payload).await?;
    let commit =
        admitted_commit(svc, identity, &registry, repo, &rev, Action::ReleasesList).await?;
    let hub = commit.hub()?;
    let asked = format!("paths-info\n{}\n{expand}\n{paths:?}", commit.commit());
    let fetch = async {
        let page = hub.paths_info(&commit.name, commit.commit(), &paths, expand);
        Ok(page.await?.document)
    };
    let (doc, _) = svc
        .hf_document(&registry, &commit.name, &asked, fetch)
        .await?;
    let base = registry_public_base(req, &registry);
    let doc = svc
        .hf_filter(
            &registry,
            &commit.name,
            DocumentKind::HF_PATHS_INFO,
            &base,
            doc,
        )
        .await;
    Ok(json_answer(Some(&commit), doc))
}

/// The entries of some paths of a commit (a form body, `paths` repeated).
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/{rt}/{repo}/paths-info/{rev}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("rev" = String, Path, description = "Branch, tag or commit, `%2F`-encoded"),
    ),
    request_body(content = String, content_type = "application/x-www-form-urlencoded", description = "`paths=…` repeated, at most 1 000; `expand`"),
    responses(
        (status = 200, description = "The Hub's entries, refused files removed", body = Vec<UpstreamDocument>),
        (status = 400, description = "More than 1 000 paths, or traversal in one"),
        (status = 403, description = "Refused: grant, policy or ref rule"),
        (status = 413, description = "Body above 1 MiB"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+(?:/[^/]+)?}/paths-info/{rev}")]
pub async fn hf_paths_info(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    payload: web::Payload,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let path = path.into_inner();
    if hosted(&modes, &local, &path.0, (&path.1, &path.2)).await {
        let services = (svc.as_ref().as_ref(), local.as_ref().as_ref());
        let result = async {
            let (paths, _) = paths_info_form(payload).await?;
            let at = (
                path.0.as_str(),
                path.1.as_str(),
                path.2.as_str(),
                path.3.as_str(),
            );
            super::hosted::paths_info(services, &identity, &req, at, paths).await
        };
        return respond(result.await);
    }
    respond(paths_info_answer(&svc, &identity, &req, path, payload).await)
}

async fn refs_answer(
    svc: &ProxyService,
    identity: &AuthIdentity,
    req: &HttpRequest,
    (registry, rt, id): (String, String, String),
) -> Result<HttpResponse, Fail> {
    let (kind, asked) = repo_name(&rt, &id)?;
    require_type(svc, &registry, kind).await?;
    let name = svc
        .hf_admit(&registry, &asked, &identity.0, Action::ReleasesList)
        .await?;
    let req_at = proxy_request(
        identity,
        PackageId::new(&registry, &name, "main"),
        Action::ReleasesList,
    );
    let (doc, stale) = svc.hf_refs(&req_at).await?;
    let base = registry_public_base(req, &registry);
    let doc = svc
        .hf_filter(&registry, &name, DocumentKind::HF_REFS, &base, doc)
        .await;
    let mut response = json_answer(None, doc);
    if stale {
        response.headers_mut().insert(
            HeaderName::from_static("x-batlehub-ref-stale"),
            HeaderValue::from_static("true"),
        );
    }
    Ok(response)
}

/// A repository's branches, tags and pull requests, blocked commits removed.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{rt}/{repo}/refs",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
    ),
    responses(
        (status = 200, description = "The Hub's refs, blocked commits removed", body = UpstreamDocument),
        (status = 403, description = "No `releases:list` grant, or a gated or private repository the registry refuses"),
        (status = 404, description = "No such repository"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+(?:/[^/]+)?}/refs")]
pub async fn hf_refs(
    req: HttpRequest,
    path: web::Path<(String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, rt, id) = path.into_inner();
    if hosted(&modes, &local, &registry, (&rt, &id)).await {
        let services = (svc.as_ref().as_ref(), local.as_ref().as_ref());
        let at = (registry.as_str(), rt.as_str(), id.as_str());
        return respond(super::hosted::refs(services, &identity, &req, at).await);
    }
    respond(refs_answer(&svc, &identity, &req, (registry, rt, id)).await)
}

/// The CAS token answer, as `hf_xet`'s refresher reads it
/// (`hub_client/types.rs:9-15`); the same three values go in `X-Xet-*`.
#[derive(Serialize, ToSchema)]
pub struct HfXetToken {
    #[serde(rename = "casUrl")]
    pub cas_url: String,
    #[serde(rename = "accessToken")]
    pub access_token: String,
    /// Expiry, seconds since the epoch.
    pub exp: i64,
}

async fn xet_token_answer(
    svc: &ProxyService,
    identity: &AuthIdentity,
    req: &HttpRequest,
    (registry, rt, id, rev): (String, String, String, String),
) -> Result<HttpResponse, Fail> {
    let repo = repo_name(&rt, &id)?;
    let commit =
        admitted_commit(svc, identity, &registry, repo, &rev, Action::ReleasesRead).await?;
    let issued = svc.hf_xet_issue(&commit, &identity.0).await?;
    let body = HfXetToken {
        cas_url: format!("{}/_xet", registry_public_base(req, &registry)),
        access_token: issued.token,
        exp: issued.expires_at.timestamp(),
    };
    Ok(HttpResponse::Ok()
        .insert_header(("x-xet-cas-url", header_text(&body.cas_url)))
        .insert_header(("x-xet-access-token", body.access_token.as_str()))
        .insert_header(("x-xet-token-expiration", body.exp))
        .json(body))
}

/// A CAS token for `rev` of a repository: what `hf_xet` reads files above
/// `xet_above_bytes` with (§5.4.2 row 2). It opens nothing by itself: each
/// reconstruction checks its file against the commit's filtered tree.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{rt}/{repo}/xet-read-token/{rev}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("rev" = String, Path, description = "Branch, tag or commit"),
    ),
    responses(
        (status = 200, description = "The CAS URL, a token for this commit, its expiry; also in `X-Xet-Cas-Url`, `X-Xet-Access-Token`, `X-Xet-Token-Expiration`", body = HfXetToken),
        (status = 403, description = "Refused: grant, policy or ref rule"),
        (status = 404, description = "No such repository or revision, or a repository hosted here, which has no Xet file"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+(?:/[^/]+)?}/xet-read-token/{rev}")]
pub async fn hf_xet_read_token(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let path = path.into_inner();
    if hosted(&modes, &local, &path.0, (&path.1, &path.2)).await {
        return fail_response(Fail::App(AppError::not_found(
            "a repository hosted here has no file served over Xet",
        )));
    }
    respond(xet_token_answer(&svc, &identity, &req, path).await)
}

/// A repository's `revision` document at `main` (the Hub's `model_info`
/// without a revision).
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{rt}/{repo}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
    ),
    responses(
        (status = 200, description = "The Hub's document at `main`, refused files removed", body = UpstreamDocument),
        (status = 403, description = "Refused: grant, policy or ref rule"),
        (status = 404, description = "No such repository"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+(?:/[^/]+)?}")]
pub async fn hf_info(
    req: HttpRequest,
    path: web::Path<(String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, rt, id) = path.into_inner();
    if hosted(&modes, &local, &registry, (&rt, &id)).await {
        let services = (svc.as_ref().as_ref(), local.as_ref().as_ref());
        return respond(
            super::hosted::revision(services, &identity, &req, &registry, &rt, &id, "main").await,
        );
    }
    respond(revision_document(&svc, &identity, &req, &registry, &rt, &id, "main").await)
}

/// The headers of §4.2 for one file: the commit, the identity the client
/// caches the file under, its size.
fn file_headers(
    headers: &mut actix_web::http::header::HeaderMap,
    commit: &HfCommit,
    entry: &HfTreeEntry,
    warnings: &[HfWarning],
) {
    // The LFS SHA-256 or the git blob SHA-1, bare hex, as upstream sends
    // them; not the `gitsha1-` checksum the fill verifies with.
    let etag = format!("\"{}\"", entry.lfs_oid.as_deref().unwrap_or(&entry.git_oid));
    headers.insert(
        HeaderName::from_static("x-repo-commit"),
        header_text(commit.commit()),
    );
    headers.insert(HeaderName::from_static("x-linked-etag"), header_text(&etag));
    headers.insert(header::ETAG, header_text(&etag));
    headers.insert(
        HeaderName::from_static("x-linked-size"),
        HeaderValue::from(entry.size),
    );
    commit_headers(headers, commit, warnings);
}

/// What a `Range` header asks of a file of `size` bytes (RFC 9110 §14).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Asked {
    /// No header, or one this kind does not serve: a multi-range, a suffix
    /// (`bytes=-N`), anything malformed. Answered as if absent.
    Whole,
    Part(ByteRange),
    /// `N` at or past the end: `416`.
    Unsatisfiable,
}

pub(super) fn asked_range(value: Option<&str>, size: u64) -> Asked {
    let Some(spec) = value.and_then(|v| v.trim().strip_prefix("bytes=")) else {
        return Asked::Whole;
    };
    let Some((first, last)) = spec.split_once('-').filter(|_| !spec.contains(',')) else {
        return Asked::Whole;
    };
    let Ok(start) = first.trim().parse::<u64>() else {
        return Asked::Whole;
    };
    let end = match last.trim() {
        "" => None,
        last => match last.parse::<u64>() {
            Ok(end) if end >= start => Some(end),
            _ => return Asked::Whole,
        },
    };
    if start >= size {
        return Asked::Unsatisfiable;
    }
    // A last position past the end is clamped (RFC 9110 §14.1.2).
    Asked::Part(ByteRange {
        start,
        end: end.map(|e| e.min(size - 1)),
    })
}

/// `response`, a `200` of the whole file, turned into the `206` of
/// `range`: its stream already holds exactly those bytes.
fn partial(response: HttpResponse, range: ByteRange, size: u64) -> HttpResponse {
    use actix_web::body::{MessageBody, SizedStream};
    let end = range.end.unwrap_or(size - 1);
    let (mut head, mut body) = response.into_parts();
    *head.status_mut() = StatusCode::PARTIAL_CONTENT;
    head.headers_mut().insert(
        header::CONTENT_RANGE,
        header_text(&format!("bytes {}-{end}/{size}", range.start)),
    );
    let stream = futures::stream::poll_fn(move |cx| std::pin::Pin::new(&mut body).poll_next(cx));
    head.set_body(SizedStream::new(end - range.start + 1, stream))
        .map_into_boxed_body()
}

async fn resolve_answer(
    svc: web::Data<Arc<ProxyService>>,
    identity: AuthIdentity,
    (head, range, base): (bool, Option<String>, String),
    (registry, repo, rev, file): (String, String, String, String),
) -> Result<HttpResponse, Fail> {
    let repo = match repo.strip_prefix("datasets/") {
        Some(id) => repo_name("datasets", id)?,
        None => repo_name("models", &repo)?,
    };
    validate_part("path", &file)?;
    let commit =
        admitted_commit(&svc, &identity, &registry, repo, &rev, Action::ReleasesRead).await?;
    // The path policy, then the tree index: a refused file is refused before
    // anything about it is asked upstream.
    let (entry, warnings) = svc.hf_file(&commit, &file, &identity.0).await?;
    let accept_ranges = (header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if head {
        let mut response = HttpResponse::Ok().insert_header(accept_ranges).finish();
        file_headers(response.headers_mut(), &commit, &entry, &warnings);
        // §5.4.2 row 1: only a file above `xet_above_bytes` is offered Xet.
        let xet = entry.xet_hash.as_deref().filter(|h| is_xet_hash(h));
        if let Some(hash) = xet {
            if svc.hf_xet_serves(&registry, entry.size).await {
                let (rt, id) = split_repo(&commit.name);
                let link = format!(
                    "<{base}/api/{rt}/{id}/xet-read-token/{}>; rel=\"xet-auth\"",
                    commit.commit()
                );
                let headers = response.headers_mut();
                headers.insert(HeaderName::from_static("x-xet-hash"), header_text(hash));
                headers.insert(header::LINK, header_text(&link));
            }
        }
        return Ok(response);
    }
    let pkg = PackageId::new(&registry, &commit.name, commit.commit()).with_artifact(&file);
    // §5.3 L3: the range is judged against the tree entry's size, which
    // `HEAD` already tells this caller; the rule chain still runs below.
    let (response, ranged) = match asked_range(range.as_deref(), entry.size) {
        Asked::Unsatisfiable => {
            return Ok(HttpResponse::RangeNotSatisfiable()
                .insert_header(accept_ranges)
                .insert_header((header::CONTENT_RANGE, format!("bytes */{}", entry.size)))
                .finish());
        }
        Asked::Whole => {
            let net = identity.1.clone();
            let response = proxy_stream(
                svc,
                pkg,
                AuthIdentity(identity.0, net),
                Action::ReleasesRead,
                None,
            )
            .await?;
            (response, None)
        }
        Asked::Part(r) => {
            let req = proxy_request(&identity, pkg.clone(), Action::ReleasesRead);
            let (response, ranged) = svc.handle_range(req, r).await.map_err(AppError::from)?;
            let response = proxy_answer(&svc, pkg, &identity.0, response, None).await?;
            (response, ranged.then_some(r))
        }
    };
    let mut response = with_error_message(response).await;
    if response.status().is_success() {
        file_headers(response.headers_mut(), &commit, &entry, &warnings);
        response
            .headers_mut()
            .insert(accept_ranges.0, accept_ranges.1);
        if let Some(r) = ranged {
            response = partial(response, r, entry.size);
        }
    }
    Ok(response)
}

/// A file of a commit: `HEAD` answers its headers from the tree index, no
/// body; `GET` streams it through the cache.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{repo}/resolve/{rev}/{path}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("repo" = String, Path, description = "`org/name`, or `datasets/org/name`"),
        ("rev" = String, Path, description = "Branch, tag or commit, `%2F`-encoded"),
        ("path" = String, Path, description = "The file's path in the commit"),
    ),
    responses(
        (status = 200, description = "The file, with `X-Repo-Commit`, `X-Linked-Etag`, `X-Linked-Size`", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 206, description = "`Range: bytes=N-` or `bytes=N-M`: those bytes, with `Content-Range`; a closed range once the file is verified", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 400, description = "Traversal in the revision or the path"),
        (status = 403, description = "Refused: grant, policy, format or ref rule (`X-Error-Message`)"),
        (status = 404, description = "No such repository, revision or file (upstream's `X-Error-Code`)"),
        (status = 416, description = "`Range` starts at or past the end; `Content-Range: bytes */<size>`"),
        (status = 429, description = "The transfer budget is full; `Retry-After`"),
    ),
    security(("bearer_token" = [])),
)]
#[route(
    "/proxy/{registry}/{repo:(?:datasets/)?[^/]+(?:/[^/]+)?}/resolve/{rev}/{path:.*}",
    method = "GET",
    method = "HEAD"
)]
pub async fn hf_resolve(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let head = req.method() == Method::HEAD;
    let range = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let path = path.into_inner();
    if hosted(&modes, &local, &path.0, split_repo(&path.1)).await {
        let services = (svc.as_ref().as_ref(), local.as_ref().as_ref());
        let (registry, repo, rev, file) = path;
        let result = async {
            let repo = match repo.strip_prefix("datasets/") {
                Some(id) => repo_name("datasets", id)?,
                None => repo_name("models", &repo)?,
            };
            let at = (registry.as_str(), repo, rev.as_str(), file.as_str());
            super::hosted::resolve(services, &identity, (head, range), at).await
        };
        return respond(result.await);
    }
    let base = registry_public_base(&req, &path.0);
    respond(resolve_answer(svc, identity, (head, range, base), path).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_not_found_keeps_the_code_its_message_names() {
        assert_eq!(
            not_found_code("the Hub answered 404 RevisionNotFound: x"),
            Some("RevisionNotFound")
        );
        assert_eq!(not_found_code("unknown registry 'x'"), None);
    }

    #[test]
    fn a_repository_name_is_one_or_two_plain_segments() {
        assert!(repo_name("models", "openai-community/gpt2").is_ok());
        assert!(repo_name("models", "gpt2").is_ok());
        let (_, name) = repo_name("datasets", "HuggingFaceFW/fineweb").unwrap();
        assert_eq!(name, "datasets/huggingfacefw/fineweb");
        assert!(repo_name("models", "_xet/m").is_err());
        assert!(repo_name("models", "_XET/m").is_err());
        assert!(repo_name("models", "a/b/c").is_err());
        assert!(repo_name("models", "../x").is_err());
        assert!(repo_name("spaces", "a/b").is_err());
    }
}
