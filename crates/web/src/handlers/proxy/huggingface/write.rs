//! The write routes of RFC 0058 §4.4 a `local` or `hybrid` registry answers
//! itself: repository creation, branches and tags, and the refusals of what
//! this instance does not serve (pull requests, deleting a ref, super-squash,
//! Xet uploads). On a `proxy` registry every one of them is `405`. On a
//! `hybrid` one, creating a name the Hub has needs `huggingface:repo:claim`,
//! and a write into a repository not created here is refused (§5.7).

use std::sync::Arc;

use actix_web::{delete, get, http::StatusCode, post, web, HttpRequest, HttpResponse};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use batlehub_config::schema::RegistryMode;
use batlehub_core::{
    ports::HfRefKind,
    services::{HfPresence, LocalRegistryService, ProxyService},
};

use super::read::{fail_response, repo_name, require_type, respond, Fail};
use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::handlers::proxy::common::registry_public_base;
use crate::handlers::schemas::OkResponse;
use crate::RegistryModeMap;

/// The longest create/branch/tag body read.
const BODY_MAX: usize = 64 * 1024;

fn method_not_allowed(message: impl Into<String>) -> Fail {
    Fail::App(AppError::with_status(
        StatusCode::METHOD_NOT_ALLOWED,
        message,
    ))
}

/// The registry publishes here, and the request asks for no pull request.
pub(super) fn writable(
    req: &HttpRequest,
    registry: &str,
    modes: &RegistryModeMap,
) -> Result<(), Fail> {
    if modes.get(registry) == RegistryMode::Proxy {
        return Err(method_not_allowed(format!(
            "registry '{registry}' is a proxy of the Hub; publish to a local or hybrid registry"
        )));
    }
    let pr =
        web::Query::<std::collections::HashMap<String, String>>::from_query(req.query_string())
            .ok()
            .and_then(|q| q.get("create_pr").cloned());
    if pr.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        return Err(AppError::bad_request(
            "pull requests are not served; push to a branch instead",
        )
        .into());
    }
    Ok(())
}

/// On a `hybrid` registry, a write into a repository the Hub owns (one not
/// created here) is refused with the reason (RFC 0058 §5.7).
pub(super) async fn hosted_here(
    (local, modes): (&LocalRegistryService, &RegistryModeMap),
    registry: &str,
    name: &str,
    identity: &AuthIdentity,
) -> Result<(), Fail> {
    if modes.get(registry) == RegistryMode::Hybrid {
        local
            .hf_refuse_hub_owned(registry, name, &identity.0)
            .await?;
    }
    Ok(())
}

/// RFC 0058 §5.7: creating a name the Hub has needs
/// `huggingface:repo:claim`, and a Hub that cannot be asked refuses rather
/// than lets through. One refusal text for a name the Hub has and one it
/// holds behind a gate, so a publisher learns nothing more from it.
async fn check_claim(
    (svc, local): (&ProxyService, &LocalRegistryService),
    registry: &str,
    name: &str,
    identity: &AuthIdentity,
) -> Result<(), Fail> {
    if local.holds_hf_claim(registry, name, &identity.0).await? {
        return Ok(());
    }
    match svc.hf_upstream_presence(registry, name).await {
        HfPresence::Absent => Ok(()),
        HfPresence::Present => Err(AppError::forbidden(format!(
            "'{name}' exists on the upstream of registry '{registry}'; creating it here \
             replaces it for every user and needs huggingface:repo:claim"
        ))
        .into()),
        HfPresence::Unknown(why) => {
            tracing::warn!(
                registry,
                repo = name,
                why,
                "huggingface: claim check undecided"
            );
            Err(AppError::service_unavailable(format!(
                "cannot tell whether the Hub has '{name}' ({why}); creating a name the Hub has \
                 needs huggingface:repo:claim, so this creation is refused until the Hub can \
                 be asked"
            ))
            .into())
        }
    }
}

/// A JSON body, or the default when the client sent none.
fn body<T: for<'de> Deserialize<'de> + Default>(bytes: &[u8]) -> Result<T, Fail> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes)
        .map_err(|e| AppError::bad_request(format!("not the JSON body expected: {e}")).into())
}

/// `create_repo`'s body (`hf_api.py`): `organization` is null when the
/// client was given a name with no `/`.
#[derive(Deserialize, Default, ToSchema)]
pub struct HfCreateRepo {
    #[serde(default)]
    pub name: String,
    pub organization: Option<String>,
    /// `public` or `private`.
    pub visibility: Option<String>,
    /// Older clients send this instead of `visibility`.
    pub private: Option<bool>,
    /// `model` (when absent) or `dataset`.
    #[serde(rename = "type")]
    pub repo_type: Option<String>,
}

/// What `create_repo` reads back: `url`, parsed against `HF_ENDPOINT`.
#[derive(Serialize, ToSchema)]
pub struct HfRepoUrl {
    pub url: String,
    pub name: String,
}

/// The repository `create_repo` and `delete_repo` name in their body:
/// `organization` and `name`, or a `name` with its `/`, and `type`.
fn named_repo(
    registry: &str,
    organization: Option<&str>,
    name: &str,
    repo_type: Option<&str>,
) -> Result<(batlehub_core::entities::HuggingfaceRepoType, String), Fail> {
    let id = match (organization, name) {
        (Some(org), name) if !org.is_empty() => format!("{org}/{name}"),
        (_, name) if name.contains('/') => name.to_owned(),
        _ => {
            return Err(
                AppError::bad_request("name an organisation: hf upload <org>/<name>").into(),
            )
        }
    };
    let rt = match repo_type {
        None | Some("model") => "models",
        Some("dataset") => "datasets",
        Some(other) => {
            return Err(AppError::bad_request(format!(
                "registry '{registry}' serves no {other} repositories"
            ))
            .into())
        }
    };
    Ok(repo_name(rt, &id)?)
}

async fn create_answer(
    req: &HttpRequest,
    (svc, local, modes): (&ProxyService, &LocalRegistryService, &RegistryModeMap),
    identity: &AuthIdentity,
    registry: &str,
    asked: HfCreateRepo,
) -> Result<HttpResponse, Fail> {
    let (kind, name) = named_repo(
        registry,
        asked.organization.as_deref(),
        &asked.name,
        asked.repo_type.as_deref(),
    )?;
    require_type(svc, registry, kind)
        .await
        .map_err(|e| AppError::forbidden(e.message))?;
    let private = match asked.visibility.as_deref() {
        Some("private") => true,
        Some("public") | None => asked.private.unwrap_or(false),
        Some(other) => {
            return Err(AppError::bad_request(format!("unknown visibility '{other}'")).into())
        }
    };
    let url = format!("{}/{name}", registry_public_base(req, registry));
    // A deleted name is `410`, not RFC 0016's `409`: `create_repo(exist_ok=True)`,
    // which `hf upload` calls, reads a `409` as "exists" and its `url`, then
    // fails further on; a `410` it raises with this text (`hf_api.py`).
    let spent = |e: batlehub_core::error::CoreError| match e {
        batlehub_core::error::CoreError::Conflict(m) => {
            Fail::App(AppError::with_status(StatusCode::GONE, m))
        }
        e => e.into(),
    };
    if modes.get(registry) == RegistryMode::Hybrid
        && !local
            .hf_create_precheck(registry, &name, &identity.0)
            .await
            .map_err(spent)?
    {
        check_claim((svc, local), registry, &name, identity).await?;
    }
    if !local
        .hf_create_repo(registry, &name, kind, private, &identity.0)
        .await
        .map_err(spent)?
    {
        // `create_repo(exist_ok=True)`, which `hf upload` calls every time,
        // reads `url` from the 409's body (`hf_api.py:create_repo`).
        return Err(
            AppError::conflict(format!("repository '{name}' already exists"))
                .with_details(serde_json::json!({ "url": url }))
                .into(),
        );
    }
    Ok(HttpResponse::Ok().json(HfRepoUrl { url, name }))
}

/// Create a repository, with its initial commit on `main`.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/repos/create",
    tag = "proxy/huggingface",
    params(("registry" = String, Path, description = "Registry name")),
    request_body(content = HfCreateRepo, content_type = "application/json"),
    responses(
        (status = 200, description = "Created; `url` is the repository's", body = HfRepoUrl),
        (status = 400, description = "No organisation, or `create_pr`"),
        (status = 403, description = "No `releases:publish` on the name, a type the registry does not serve, or (hybrid) a name the Hub has without `huggingface:repo:claim`"),
        (status = 405, description = "A proxy registry"),
        (status = 409, description = "The repository exists; `url` names it, as `create_repo(exist_ok=True)` reads it"),
        (status = 410, description = "The name was deleted here (RFC 0016) and is spent for good"),
        (status = 503, description = "Hybrid: the Hub cannot tell whether it has the name, and the caller holds no `huggingface:repo:claim`"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/api/repos/create")]
pub async fn hf_create_repo(
    req: HttpRequest,
    path: web::Path<String>,
    payload: web::Bytes,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let registry = path.into_inner();
    let result = async {
        writable(&req, &registry, &modes)?;
        if payload.len() > BODY_MAX {
            return Err(AppError::payload_too_large("a create body is at most 64 KiB").into());
        }
        let asked = body(&payload)?;
        create_answer(&req, (&svc, &local, &modes), &identity, &registry, asked).await
    };
    respond(result.await)
}

/// `delete_repo`'s body (`hf_api.py`): `organization` is null when the
/// client was given a name with no `/`.
#[derive(Deserialize, Default, ToSchema)]
pub struct HfDeleteRepo {
    #[serde(default)]
    pub name: String,
    pub organization: Option<String>,
    /// `model` (when absent) or `dataset`.
    #[serde(rename = "type")]
    pub repo_type: Option<String>,
}

/// Delete a repository created here, whole (RFC 0016, RFC 0058 §5.7): the
/// same deletion as the admin bulk delete of `<name>@*`, so its name stays
/// spent, a hybrid registry never asks the Hub for it, and its content is
/// left to the unreferenced sweep.
#[utoipa::path(
    delete,
    path = "/proxy/{registry}/api/repos/delete",
    tag = "proxy/huggingface",
    params(("registry" = String, Path, description = "Registry name")),
    request_body(content = HfDeleteRepo, content_type = "application/json"),
    responses(
        (status = 200, description = "Deleted; the name can never be created again", body = OkResponse),
        (status = 400, description = "No organisation"),
        (status = 403, description = "No `releases:delete` on the name, not an owner of it, or (hybrid) a name the Hub owns"),
        (status = 404, description = "No such repository, or deleted already (`X-Error-Code: RepoNotFound`)"),
        (status = 405, description = "A proxy registry"),
    ),
    security(("bearer_token" = [])),
)]
#[delete("/proxy/{registry}/api/repos/delete")]
pub async fn hf_delete_repo(
    req: HttpRequest,
    path: web::Path<String>,
    payload: web::Bytes,
    identity: AuthIdentity,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let registry = path.into_inner();
    let result = async {
        writable(&req, &registry, &modes)?;
        if payload.len() > BODY_MAX {
            return Err(AppError::payload_too_large("a delete body is at most 64 KiB").into());
        }
        let asked: HfDeleteRepo = body(&payload)?;
        let (_, name) = named_repo(
            &registry,
            asked.organization.as_deref(),
            &asked.name,
            asked.repo_type.as_deref(),
        )?;
        // The grant is judged before anything about the name is told.
        if local
            .delete_version(&registry, &name, "*", &identity.0)
            .await?
        {
            return Ok(HttpResponse::Ok().json(OkResponse::new()));
        }
        if modes.get(&registry) == RegistryMode::Hybrid
            && !local.hf_is_hosted(&registry, &name).await?
        {
            return Err(AppError::forbidden(format!(
                "'{name}' was not created on registry '{registry}': it is the Hub's repository, \
                 which this registry cannot delete"
            ))
            .into());
        }
        Err(AppError::not_found(format!(
            "RepoNotFound: {name} is not a repository of registry '{registry}'"
        ))
        .into())
    };
    respond(result.await)
}

#[derive(Deserialize, Default)]
struct BranchBody {
    #[serde(rename = "startingPoint")]
    starting_point: Option<String>,
}

#[derive(Deserialize, Default)]
struct TagBody {
    tag: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn ref_answer(
    req: &HttpRequest,
    (svc, local, modes): (&ProxyService, &LocalRegistryService, &RegistryModeMap),
    identity: &AuthIdentity,
    (registry, rt, id): (&str, &str, &str),
    kind: HfRefKind,
    (ref_name, at): (&str, Option<&str>),
) -> Result<HttpResponse, Fail> {
    writable(req, registry, modes)?;
    let (rkind, name) = repo_name(rt, id)?;
    require_type(svc, registry, rkind).await?;
    hosted_here((local, modes), registry, &name, identity).await?;
    if let Some(at) = at {
        batlehub_core::services::validate_path_safe("revision", at)?;
    }
    if !local
        .hf_create_ref(registry, &name, (kind, ref_name), at, &identity.0)
        .await?
    {
        return Err(AppError::conflict(format!(
            "'{ref_name}' already names a branch or a tag of {name}"
        ))
        .into());
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({})))
}

/// Create a branch, at `startingPoint` or `main`.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/{rt}/{repo}/branch/{branch}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("branch" = String, Path, description = "The branch, `%2F`-encoded"),
    ),
    request_body(content = String, content_type = "application/json", description = "`{\"startingPoint\": rev}`, optional"),
    responses(
        (status = 200, description = "Created", body = crate::handlers::schemas::UpstreamDocument),
        (status = 400, description = "Not a valid ref name, or `create_pr`"),
        (status = 403, description = "No `releases:publish` on the repository"),
        (status = 404, description = "No such repository or starting point"),
        (status = 405, description = "A proxy registry"),
        (status = 409, description = "The name is a branch or a tag already"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+/[^/]+}/branch/{branch}")]
#[allow(clippy::too_many_arguments)]
pub async fn hf_create_branch(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    payload: web::Bytes,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, rt, id, branch) = path.into_inner();
    let result = async {
        let b: BranchBody = body(&payload)?;
        let at = b.starting_point.as_deref();
        ref_answer(
            &req,
            (&svc, &local, &modes),
            &identity,
            (&registry, &rt, &id),
            HfRefKind::Branch,
            (&branch, at),
        )
        .await
    };
    respond(result.await)
}

/// Tag `revision` (`main` when the client names none) with the body's `tag`.
/// The client puts the revision in the path and the tag in the body
/// (`hf_api.py` `create_tag`); a tag's `message` is not kept.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/{rt}/{repo}/tag/{revision}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("revision" = String, Path, description = "The branch, tag or commit tagged, `%2F`-encoded"),
    ),
    request_body(content = String, content_type = "application/json", description = "`{\"tag\": name, \"message\": …}`"),
    responses(
        (status = 200, description = "Created", body = crate::handlers::schemas::UpstreamDocument),
        (status = 400, description = "No `tag`, not a valid ref name, or `create_pr`"),
        (status = 403, description = "No `releases:publish` on the repository"),
        (status = 404, description = "No such repository or revision"),
        (status = 405, description = "A proxy registry"),
        (status = 409, description = "The name is a branch or a tag already"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+/[^/]+}/tag/{revision}")]
#[allow(clippy::too_many_arguments)]
pub async fn hf_create_tag(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    payload: web::Bytes,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local: web::Data<Arc<LocalRegistryService>>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let (registry, rt, id, revision) = path.into_inner();
    let result = async {
        let t: TagBody = body(&payload)?;
        let tag = t
            .tag
            .ok_or_else(|| AppError::bad_request("the body names no 'tag'"))?;
        ref_answer(
            &req,
            (&svc, &local, &modes),
            &identity,
            (&registry, &rt, &id),
            HfRefKind::Tag,
            (&tag, Some(&revision)),
        )
        .await
    };
    respond(result.await)
}

/// Deleting a branch or a tag: refused, a ref here only ever moves forward
/// (a branch) or never (a tag), and a tag's name stays spent.
#[utoipa::path(
    delete,
    path = "/proxy/{registry}/api/{rt}/{repo}/{what}/{name}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("what" = String, Path, description = "`branch` or `tag`"),
        ("name" = String, Path, description = "The ref"),
    ),
    responses((status = 405, description = "Refs are never deleted here")),
    security(("bearer_token" = [])),
)]
#[delete("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+/[^/]+}/{what:branch|tag}/{name}")]
pub async fn hf_delete_ref(
    path: web::Path<(String, String, String, String, String)>,
) -> HttpResponse {
    let what = path.into_inner().3;
    fail_response(method_not_allowed(format!(
        "a {what} is never deleted on this registry: branches only move forward and tags never \
         move"
    )))
}

/// Squashing a branch's history: refused, it would rewrite commits readers
/// pinned.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/{rt}/{repo}/super-squash/{branch}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("branch" = String, Path, description = "The branch"),
    ),
    responses((status = 405, description = "History is never rewritten here")),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+/[^/]+}/super-squash/{branch}")]
pub async fn hf_super_squash() -> HttpResponse {
    fail_response(method_not_allowed(
        "super-squash is not served: it rewrites commits readers may have pinned",
    ))
}

/// `_validate_yaml`'s body (`hf_api.py`).
#[derive(Deserialize, Default, ToSchema)]
pub struct HfValidateYaml {
    #[serde(default)]
    pub content: String,
    #[serde(rename = "repoType")]
    pub repo_type: Option<String>,
}

/// One finding of [`HfYamlVerdict`].
#[derive(Serialize, ToSchema)]
pub struct HfYamlMessage {
    pub message: String,
}

/// What `_validate_yaml` reads: `warnings` it prints, `errors` it raises on
/// a `400`.
#[derive(Serialize, ToSchema)]
pub struct HfYamlVerdict {
    pub errors: Vec<HfYamlMessage>,
    pub warnings: Vec<HfYamlMessage>,
}

/// The longest model card `validate-yaml` reads: a regular file's limit.
const CARD_MAX: usize = 1024 * 1024 + BODY_MAX;

/// Check a model card's front matter, as `create_commit` asks before any
/// upload of a commit holding `README.md`. Reads and writes nothing of a
/// repository; a `local` registry only, like every write.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/validate-yaml",
    tag = "proxy/huggingface",
    params(("registry" = String, Path, description = "Registry name")),
    request_body(content = HfValidateYaml, content_type = "application/json"),
    responses(
        (status = 200, description = "The front matter is a mapping, or absent", body = HfYamlVerdict),
        (status = 400, description = "It is not", body = HfYamlVerdict),
        (status = 405, description = "A proxy registry"),
        (status = 413, description = "A card above 1 MiB"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/api/validate-yaml")]
pub async fn hf_validate_yaml(
    req: HttpRequest,
    path: web::Path<String>,
    payload: web::Payload,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let registry = path.into_inner();
    let result = async {
        writable(&req, &registry, &modes)?;
        // Read here, not by `web::Bytes`, whose 256 KiB default refuses a
        // larger card in plain text the client cannot parse.
        let payload = super::upload::read_bounded(payload, CARD_MAX, "model card").await?;
        let asked: HfValidateYaml = body(&payload)?;
        let errors: Vec<HfYamlMessage> =
            batlehub_core::services::local_registry::hf_card_yaml_error(&asked.content)
                .map(|message| HfYamlMessage { message })
                .into_iter()
                .collect();
        let mut answer = match errors.is_empty() {
            true => HttpResponse::Ok(),
            false => HttpResponse::BadRequest(),
        };
        Ok(answer.json(HfYamlVerdict {
            errors,
            warnings: Vec::new(),
        }))
    };
    respond(result.await)
}

/// A Xet write token: refused with the instruction that makes the client
/// upload over LFS instead (§5.6 P5).
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{rt}/{repo}/xet-write-token/{rev}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("rt" = String, Path, description = "`models` or `datasets`"),
        ("repo" = String, Path, description = "`org/name`"),
        ("rev" = String, Path, description = "Branch"),
    ),
    responses(
        (status = 403, description = "Xet uploads are not accepted; set HF_HUB_DISABLE_XET=1"),
        (status = 405, description = "A proxy registry"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{rt:models|datasets}/{repo:[^/]+/[^/]+}/xet-write-token/{rev}")]
pub async fn hf_xet_write_token(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    modes: web::Data<RegistryModeMap>,
) -> HttpResponse {
    let registry = path.into_inner().0;
    respond(writable(&req, &registry, &modes).and_then(|()| {
        Err(AppError::forbidden(
            "this registry does not accept Xet uploads; set HF_HUB_DISABLE_XET=1",
        )
        .into())
    }))
}
