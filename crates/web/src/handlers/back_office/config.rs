use std::sync::Arc;

use actix_web::{delete, get, post, put, web, HttpResponse, Responder};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::io;
use utoipa::{IntoParams, ToSchema};

use batlehub_config::schema::ConfigWarning;
use batlehub_core::{
    entities::{BannerLevel, GlobalBanner},
    error::CoreError,
};

use crate::{
    error::AppError,
    extractors::AuthIdentity,
    handlers::schemas::OkResponse,
    services::{
        BannerService, ConfigChangeRow, ConfigReloadService, PendingReloadSnapshot,
        ReloadApplyError, ReloadDiff,
    },
};

// ── Shared guards ─────────────────────────────────────────────────────────────

fn require_hot_reload(svc: &ConfigReloadService) -> Result<(), AppError> {
    if svc.hot_reload_enabled {
        Ok(())
    } else {
        Err(AppError::service_unavailable(
            "hot reload is disabled on this instance (BATLEHUB_DISABLE_HOT_RELOAD=1)",
        ))
    }
}

// ── Config reload ─────────────────────────────────────────────────────────────

#[derive(Serialize, ToSchema)]
pub struct ReloadResponse {
    pub diff: ReloadDiff,
    /// Non-fatal problems with the config this response describes — the one in
    /// force for `reload`/`apply`, the candidate one for `validate`/`from-content`.
    /// Empty for a clean config.
    pub warnings: Vec<ConfigWarning>,
    /// Whether this call left a pending reload staged for approval.
    ///
    /// Only `from-content` can set it: `reload` and `apply` consume the pending
    /// rather than leave one, and `validate` is a dry run. It exists because
    /// `from-content` returns `200` with an empty diff in two very different
    /// situations — a pending was staged, or the submitted content was identical
    /// to the last load attempt so there was nothing to stage. Without this flag
    /// the caller only discovers the difference when the subsequent apply fails
    /// with `404 No pending reload`.
    pub pending_created: bool,
    /// The staged change's id, when `from-content` staged one: send it back to
    /// `pending/apply` so it applies this change and not one staged since.
    pub pending_id: Option<uuid::Uuid>,
}

/// Which staged change `pending/apply` is meant to apply.
#[derive(Deserialize, ToSchema, Default)]
pub struct ApplyPendingRequest {
    /// The `id` of the pending change the caller reviewed (from `from-content`
    /// or `GET pending`). When given and no longer the staged one, `409`.
    #[serde(default)]
    pub pending_id: Option<uuid::Uuid>,
}

/// The status a failed apply answers with.
fn apply_error(e: anyhow::Error) -> AppError {
    match e.downcast_ref::<ReloadApplyError>() {
        Some(ReloadApplyError::NoPendingReload) => AppError::not_found(e.to_string()),
        Some(ReloadApplyError::Expired | ReloadApplyError::Stale(_)) => {
            AppError::conflict(e.to_string())
        }
        Some(ReloadApplyError::PersistFailed(_)) => AppError::internal(e.to_string()),
        _ => AppError::bad_request(e.to_string()),
    }
}

/// Immediately reload the configuration (load, validate, and apply atomically).
#[utoipa::path(
    post,
    path = "/api/v1/admin/config/reload",
    tag = "back-office",
    responses(
        (status = 200, description = "Config reloaded", body = ReloadResponse),
        (status = 400, description = "Validation or probe failure"),
        (status = 403, description = "`config:write` required"),
        (status = 503, description = "Hot reload disabled"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/admin/config/reload")]
pub async fn reload_config(
    identity: AuthIdentity,
    reload_svc: web::Data<Arc<ConfigReloadService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigWrite,
        None,
        &hot,
    )
    .await?;
    require_hot_reload(&reload_svc)?;
    let user_id = identity.0.user_id.as_deref().unwrap_or("unknown");
    let diff = reload_svc
        .reload_immediate(user_id)
        .await
        .map_err(|e| AppError::bad_request(e.to_string()))?;
    Ok(web::Json(ReloadResponse {
        diff,
        warnings: reload_svc.warnings(),
        // This call consumed the pending reload; nothing is left staged.
        pending_created: false,
        pending_id: None,
    }))
}

/// Get the current pending reload (loaded by the file watcher or a previous request).
#[utoipa::path(
    get,
    path = "/api/v1/admin/config/pending",
    tag = "back-office",
    responses(
        (status = 200, description = "Pending reload snapshot", body = PendingReloadSnapshot),
        (status = 403, description = "`config:read` required"),
        (status = 404, description = "No pending reload"),
        (status = 503, description = "Hot reload disabled"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/config/pending")]
pub async fn get_pending_reload(
    identity: AuthIdentity,
    reload_svc: web::Data<Arc<ConfigReloadService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigRead,
        None,
        &hot,
    )
    .await?;
    require_hot_reload(&reload_svc)?;
    reload_svc
        .pending_snapshot()
        .map(web::Json)
        .ok_or_else(|| AppError::not_found("no pending reload"))
}

/// Apply the current pending reload.
#[utoipa::path(
    post,
    path = "/api/v1/admin/config/pending/apply",
    tag = "back-office",
    request_body(content = Option<ApplyPendingRequest>, description = "Optional: the id of the pending change being applied"),
    responses(
        (status = 200, description = "Pending reload applied", body = ReloadResponse),
        (status = 403, description = "`config:write` required"),
        (status = 404, description = "No pending reload"),
        (status = 409, description = "Pending reload expired, replaced by another one, or the config file changed since the editor loaded it"),
        (status = 500, description = "The config file could not be written; nothing was applied"),
        (status = 503, description = "Hot reload disabled"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/admin/config/pending/apply")]
pub async fn apply_pending_reload(
    identity: AuthIdentity,
    body: Option<web::Json<ApplyPendingRequest>>,
    reload_svc: web::Data<Arc<ConfigReloadService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigWrite,
        None,
        &hot,
    )
    .await?;
    require_hot_reload(&reload_svc)?;
    let user_id = identity.0.user_id.as_deref().unwrap_or("unknown");
    let expected = body.and_then(|b| b.into_inner().pending_id);
    let diff = reload_svc
        .apply_checked(user_id, expected)
        .await
        .map_err(apply_error)?;
    Ok(web::Json(ReloadResponse {
        diff,
        warnings: reload_svc.warnings(),
        // This call consumed the pending reload; nothing is left staged.
        pending_created: false,
        pending_id: None,
    }))
}

/// Discard the current pending reload without applying.
#[utoipa::path(
    delete,
    path = "/api/v1/admin/config/pending",
    tag = "back-office",
    responses(
        (status = 204, description = "Pending reload discarded"),
        (status = 403, description = "`config:write` required"),
        (status = 404, description = "No pending reload"),
        (status = 503, description = "Hot reload disabled"),
    ),
    security(("bearer_token" = [])),
)]
#[delete("/api/v1/admin/config/pending")]
pub async fn discard_pending_reload(
    identity: AuthIdentity,
    reload_svc: web::Data<Arc<ConfigReloadService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigWrite,
        None,
        &hot,
    )
    .await?;
    require_hot_reload(&reload_svc)?;
    if reload_svc.discard_pending() {
        Ok(HttpResponse::NoContent().finish())
    } else {
        Err(AppError::not_found("no pending reload"))
    }
}

#[derive(Deserialize, ToSchema, IntoParams)]
pub struct ChangesQuery {
    #[serde(default)]
    pub page: u64,
    #[serde(default = "default_per_page")]
    pub per_page: u64,
}
fn default_per_page() -> u64 {
    50
}

#[derive(Serialize, ToSchema)]
pub struct ConfigChangesResponse {
    pub items: Vec<ConfigChangeRow>,
    pub total: u64,
    pub page: u64,
    pub per_page: u64,
}

/// List config change history.
///
/// **No restore endpoint, and deliberately so** (RFC 0004-bis A5, declined —
/// see the RFC's decision log for the recorded row).
///
/// `config_changes` stores a *diff summary* — added, removed and changed
/// registry names — and never the config itself. `POST …/history/{id}/restore`
/// cannot be built on that: a list of registry names does not reconstruct a
/// TOML file. Making it possible means storing the full config content per
/// change, and `config.toml` carries `upstream_auth` credentials, static bearer
/// tokens and OIDC client secrets. That would put every secret this instance
/// has ever been configured with into a table any admin can read through an
/// API, retained indefinitely and surviving the rotation that was supposed to
/// end their life.
///
/// The revert path that exists is the config editor: it shows the live content,
/// accepts a replacement, and validates before staging. What it lacks is the
/// *previous* content to paste, and closing that honestly is a question about
/// where config history should live — a git-backed config, or an encrypted
/// store — not a field on this response.
#[utoipa::path(
    get,
    path = "/api/v1/admin/config/changes",
    tag = "back-office",
    params(ChangesQuery),
    responses(
        (status = 200, description = "Config change history", body = ConfigChangesResponse),
        (status = 403, description = "`config:read` required"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/config/changes")]
pub async fn list_config_changes(
    identity: AuthIdentity,
    query: web::Query<ChangesQuery>,
    reload_svc: web::Data<Arc<ConfigReloadService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigRead,
        None,
        &hot,
    )
    .await?;
    let (page, per_page) = crate::handlers::clamp_pagination(query.page, query.per_page);
    let (items, total) = tokio::try_join!(
        reload_svc.list_changes(page, per_page),
        reload_svc.count_changes(),
    )
    .map_err(CoreError::Other)?;
    Ok(web::Json(ConfigChangesResponse {
        items,
        total,
        page,
        per_page,
    }))
}

// ── Config content endpoints ──────────────────────────────────────────────────

#[derive(Serialize, ToSchema)]
pub struct ConfigContentResponse {
    pub content: String,
    /// True when hot reload is disabled (e.g. Kubernetes ConfigMap mount).
    /// Changes submitted via the editor API will be rejected when this is true.
    pub is_readonly: bool,
    /// SHA-256 of `content`, hex: send it back as `from-content`'s `base_hash`
    /// so a save never overwrites a file that changed since it was loaded.
    pub content_hash: String,
}

/// Retrieve the raw TOML content of the current config file.
#[utoipa::path(
    get,
    path = "/api/v1/admin/config/content",
    tag = "back-office",
    responses(
        (status = 200, description = "Raw config TOML content", body = ConfigContentResponse),
        (status = 403, description = "`config:read` required"),
        (status = 500, description = "Config file could not be read"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/config/content")]
pub async fn get_config_content(
    identity: AuthIdentity,
    reload_svc: web::Data<Arc<ConfigReloadService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigRead,
        None,
        &hot,
    )
    .await?;
    let content = reload_svc
        .config_content()
        .await
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => AppError::not_found("config file not found"),
            _ => AppError::from(CoreError::Other(anyhow::anyhow!(
                "reading config file: {e}"
            ))),
        })?;
    // `config:read` is delegable on its own; the literal secrets in the file
    // (a static admin token, upstream credentials) are not, or reading them
    // is the way to `admin`. A holder of `config:write` could rewrite them
    // anyway, so only they get the file as it is.
    let writer = crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigWrite,
        None,
        &hot,
    )
    .await
    .is_ok();
    let (content, is_readonly) = if writer {
        (content, !reload_svc.hot_reload_enabled)
    } else {
        let masked = mask_config_secrets(&content).map_err(|_| {
            AppError::forbidden(
                "the config file does not parse, so its secrets cannot be masked: \
                 reading it needs 'config:write'",
            )
        })?;
        (masked, true)
    };
    Ok(web::Json(ConfigContentResponse {
        content_hash: crate::services::content_hash(&content),
        content,
        is_readonly,
    }))
}

const MASK: &str = "********";

/// `content` re-serialised with every secret-looking string replaced by
/// [`MASK`]: keys named like a credential, every `value` (a static token, a
/// custom header's value), every `url` under `[notifications]` (a Slack or
/// Teams webhook URL *is* the secret), and in any URL the password of its
/// userinfo and its credential-looking query parameters. A `${VAR}`
/// placeholder is left, since it names a variable and holds nothing.
/// Comments and layout are lost; the result is a read-only view.
fn mask_config_secrets(content: &str) -> Result<String, toml::de::Error> {
    let mut doc: toml::Table = toml::from_str(content)?;
    for (k, v) in doc.iter_mut() {
        mask_value(k, v, k == "notifications");
    }
    Ok(toml::to_string_pretty(&doc).unwrap_or_default())
}

fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k == "value"
        || k.ends_with("_key")
        || ["secret", "password", "token", "credential", "private"]
            .iter()
            .any(|w| k.contains(w))
}

fn mask_value(key: &str, v: &mut toml::Value, in_notifications: bool) {
    match v {
        toml::Value::String(s) if s.contains("${") => {}
        toml::Value::String(s) if is_secret_key(key) => *s = MASK.to_owned(),
        toml::Value::String(s) if in_notifications && key == "url" => *s = MASK.to_owned(),
        toml::Value::String(s) => {
            let userinfo = mask_url_password(s);
            if let Some(masked) = mask_url_query(userinfo.as_deref().unwrap_or(s)).or(userinfo) {
                *s = masked;
            }
        }
        toml::Value::Array(items) => items
            .iter_mut()
            .for_each(|i| mask_value(key, i, in_notifications)),
        toml::Value::Table(t) => t
            .iter_mut()
            .for_each(|(k, i)| mask_value(k, i, in_notifications)),
        _ => {}
    }
}

/// `scheme://host/p?token=t&x=1` → `scheme://host/p?token=********&x=1`, for
/// every parameter named like a credential (`password`, `token`, `sig`, `key`,
/// …). `None` when there is nothing to mask.
fn mask_url_query(s: &str) -> Option<String> {
    s.find("://")?;
    let (head, rest) = s.split_once('?')?;
    let (query, fragment) = match rest.split_once('#') {
        Some((query, fragment)) => (query, Some(fragment)),
        None => (rest, None),
    };
    let mut masked_any = false;
    let params: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, _)) if is_secret_query_param(name) => {
                masked_any = true;
                format!("{name}={MASK}")
            }
            _ => pair.to_owned(),
        })
        .collect();
    let mut out = format!("{head}?{}", params.join("&"));
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    masked_any.then_some(out)
}

fn is_secret_query_param(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    is_secret_key(&name) || name == "sig" || name == "key"
}

/// `scheme://user:pass@host…` → `scheme://user:********@host…`.
fn mask_url_password(s: &str) -> Option<String> {
    let start = s.find("://")? + 3;
    let authority_end = s[start..].find('/').map_or(s.len(), |i| start + i);
    let at = s[start..authority_end].rfind('@')? + start;
    let colon = s[start..at].find(':')? + start;
    Some(format!("{}{MASK}{}", &s[..=colon], &s[at..]))
}

#[derive(Deserialize, ToSchema)]
pub struct ConfigFromContentRequest {
    pub content: String,
    /// `content_hash` of the file the editor loaded. Given, `from-content`
    /// (and the apply after it) answers `409` if the file changed since.
    #[serde(default)]
    pub base_hash: Option<String>,
}

/// Validate a config TOML string without creating a pending reload.
///
/// Returns the diff that would result from applying the new config.
/// Use `POST /api/v1/admin/config/from-content` to also create the pending reload.
#[utoipa::path(
    post,
    path = "/api/v1/admin/config/validate",
    tag = "back-office",
    request_body = ConfigFromContentRequest,
    responses(
        (status = 200, description = "Config is valid; diff returned", body = ReloadResponse),
        (status = 400, description = "Validation failure"),
        (status = 403, description = "`config:write` required"),
        (status = 503, description = "Hot reload disabled"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/admin/config/validate")]
pub async fn validate_config_content(
    identity: AuthIdentity,
    body: web::Json<ConfigFromContentRequest>,
    reload_svc: web::Data<Arc<ConfigReloadService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    // `config:write`, not read: the submitted file is expanded against the
    // server's environment and a validation error can quote the expansion.
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigWrite,
        None,
        &hot,
    )
    .await?;
    require_hot_reload(&reload_svc)?;
    let outcome = reload_svc
        .validate_content(&body.content)
        .await
        .map_err(|e| AppError::bad_request(e.to_string()))?;
    Ok(web::Json(ReloadResponse {
        diff: outcome.diff,
        warnings: outcome.warnings,
        pending_created: outcome.pending_created,
        pending_id: outcome.pending_id,
    }))
}

/// Validate a config TOML string and store it as a pending reload.
///
/// The content is parsed and validated exactly like the on-disk file;
/// environment variable placeholders (`${VAR}`) are still expanded.
/// On success a pending reload is created and can be confirmed via
/// `POST /api/v1/admin/config/pending/apply`.
#[utoipa::path(
    post,
    path = "/api/v1/admin/config/from-content",
    tag = "back-office",
    request_body = ConfigFromContentRequest,
    responses(
        (status = 200, description = "Pending reload created", body = ReloadResponse),
        (status = 400, description = "Validation failure"),
        (status = 409, description = "The config file changed since `base_hash` was read"),
        (status = 403, description = "`config:write` required"),
        (status = 503, description = "Hot reload disabled"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/admin/config/from-content")]
pub async fn load_config_from_content(
    identity: AuthIdentity,
    body: web::Json<ConfigFromContentRequest>,
    reload_svc: web::Data<Arc<ConfigReloadService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigWrite,
        None,
        &hot,
    )
    .await?;
    require_hot_reload(&reload_svc)?;
    let user_id = identity.0.user_id.as_deref().unwrap_or("unknown");
    let outcome = reload_svc
        .load_pending_from_editor(&body.content, user_id, body.base_hash.as_deref())
        .await
        .map_err(apply_error)?;
    Ok(web::Json(ReloadResponse {
        diff: outcome.diff,
        warnings: outcome.warnings,
        pending_created: outcome.pending_created,
        pending_id: outcome.pending_id,
    }))
}

// ── Config warnings ───────────────────────────────────────────────────────────

#[derive(Serialize, ToSchema)]
pub struct ConfigWarningsResponse {
    pub warnings: Vec<ConfigWarning>,
}

/// List the non-fatal problems with the configuration currently in force.
///
/// These are the states `validate` accepts but degrades on — a registry name
/// that cannot become a DNS label, a deprecated key being shadowed, a permissive
/// security default. Each carries a stable `code` and the `path` of the offending
/// config location, verbatim enough to search for in the TOML.
#[utoipa::path(
    get,
    path = "/api/v1/admin/config/warnings",
    tag = "back-office",
    responses(
        (status = 200, description = "Warnings for the active config", body = ConfigWarningsResponse),
        (status = 403, description = "`config:read` required"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/api/v1/admin/config/warnings")]
pub async fn get_config_warnings(
    identity: AuthIdentity,
    reload_svc: web::Data<Arc<ConfigReloadService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
    hosts: Option<web::Data<crate::RegistryHostMap>>,
    access: Option<web::Data<crate::AccessConfigLock>>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigRead,
        None,
        &hot,
    )
    .await?;
    let mut warnings = reload_svc.warnings();
    // Not part of the config's own warnings: the replicas' disagreement is
    // read from the shared state at each request.
    warnings.extend(reload_svc.replica_drift().await);
    // RFC 0045: the wire's rows, the † ones from this replica's last build.
    if let Some(wire) = hosts.and_then(|h| h.wire()) {
        let anonymous = match &access {
            Some(a) => a.read().await.anonymous.clone(),
            None => Default::default(),
        };
        warnings.extend(crate::handlers::proxy::mise_versions::mise_wire_warnings(
            &wire,
            &|name| anonymous.contains(name),
        ));
    }
    // `[console].accepted` covers the rows raised outside `AppConfig::warnings` too.
    let accepted = hot.read().await.accepted_warnings.clone();
    for w in &mut warnings {
        // The drift row's acceptance is the replicas' joint answer (drift.rs),
        // not the answering replica's own list.
        if w.code != batlehub_config::schema::warnings::CONFIG_REPLICA_DRIFT {
            w.accepted |= accepted.contains(&w.code);
        }
    }
    Ok(web::Json(ConfigWarningsResponse { warnings }))
}

// ── Banner endpoints ──────────────────────────────────────────────────────────

#[derive(Deserialize, ToSchema)]
pub struct SetBannerRequest {
    pub message: String,
    pub level: BannerLevel,
}

/// Set or replace the global admin banner.
#[utoipa::path(
    put,
    path = "/api/v1/admin/banner",
    tag = "back-office",
    request_body = SetBannerRequest,
    responses(
        (status = 200, description = "Banner set", body = OkResponse),
        (status = 403, description = "`config:write` required"),
    ),
    security(("bearer_token" = [])),
)]
#[put("/api/v1/admin/banner")]
pub async fn set_banner(
    identity: AuthIdentity,
    body: web::Json<SetBannerRequest>,
    banner_svc: web::Data<Arc<BannerService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigWrite,
        None,
        &hot,
    )
    .await?;
    let set_by = identity
        .0
        .user_id
        .clone()
        .unwrap_or_else(|| "admin".to_owned());
    banner_svc
        .set(GlobalBanner {
            message: body.message.clone(),
            level: body.level.clone(),
            set_at: Utc::now(),
            set_by,
        })
        .await
        .map_err(AppError::from)?;
    Ok(HttpResponse::Ok().json(OkResponse::new()))
}

/// Clear the global admin banner.
#[utoipa::path(
    delete,
    path = "/api/v1/admin/banner",
    tag = "back-office",
    responses(
        (status = 204, description = "Banner cleared"),
        (status = 403, description = "`config:write` required"),
    ),
    security(("bearer_token" = [])),
)]
#[delete("/api/v1/admin/banner")]
pub async fn clear_banner(
    identity: AuthIdentity,
    banner_svc: web::Data<Arc<BannerService>>,
    hot: web::Data<batlehub_core::services::hot_config::HotConfigLock>,
) -> Result<impl Responder, AppError> {
    crate::handlers::back_office::require_verb(
        &identity,
        batlehub_core::entities::Action::ConfigWrite,
        None,
        &hot,
    )
    .await?;
    banner_svc.clear().await.map_err(AppError::from)?;
    Ok(HttpResponse::NoContent().finish())
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn disabled_svc() -> Arc<ConfigReloadService> {
        use crate::services::{ConfigReloadParams, HotConfigBuilder};
        use batlehub_core::services::new_hot_lock;
        use std::collections::HashMap;

        let hot = new_hot_lock(batlehub_core::services::HotConfig {
            registries: HashMap::new(),
            policies: HashMap::new(),
            ..Default::default()
        });
        let access = crate::new_access_lock(crate::AccessConfig {
            anonymous: Default::default(),
            user: Default::default(),
            admin: Default::default(),
            groups: Default::default(),
            explore_anonymous: Default::default(),
            explore_user: Default::default(),
            explore_admin: Default::default(),
        });
        let builder: HotConfigBuilder =
            Arc::new(|_| anyhow::bail!("builder not used in this test"));
        Arc::new(ConfigReloadService::new(ConfigReloadParams {
            hot,
            access,
            search: crate::new_search_lock(false),
            routing: crate::RoutingMaps::default(),
            discovery: Default::default(),
            config_path: "config.toml".to_owned(),
            config_overlays: Vec::new(),
            startup_layers: Vec::new(),
            config_change_repo: None,
            hot_reload_enabled: false,
            builder,
            banner: None,
        }))
    }

    #[test]
    fn require_hot_reload_returns_503_when_disabled() {
        let svc = disabled_svc();
        let err = require_hot_reload(&svc).unwrap_err();
        assert_eq!(err.status, actix_web::http::StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn require_hot_reload_passes_when_enabled() {
        use crate::services::{ConfigReloadParams, HotConfigBuilder};
        use batlehub_core::services::new_hot_lock;
        use std::collections::HashMap;

        let hot = new_hot_lock(batlehub_core::services::HotConfig {
            registries: HashMap::new(),
            policies: HashMap::new(),
            ..Default::default()
        });
        let access = crate::new_access_lock(crate::AccessConfig {
            anonymous: Default::default(),
            user: Default::default(),
            admin: Default::default(),
            groups: Default::default(),
            explore_anonymous: Default::default(),
            explore_user: Default::default(),
            explore_admin: Default::default(),
        });
        let builder: HotConfigBuilder = Arc::new(|_| anyhow::bail!("unused"));
        let svc = Arc::new(ConfigReloadService::new(ConfigReloadParams {
            hot,
            access,
            search: crate::new_search_lock(false),
            routing: crate::RoutingMaps::default(),
            discovery: Default::default(),
            config_path: "config.toml".to_owned(),
            config_overlays: Vec::new(),
            startup_layers: Vec::new(),
            config_change_repo: None,
            hot_reload_enabled: true,
            builder,
            banner: None,
        }));
        assert!(require_hot_reload(&svc).is_ok());
    }
}

#[cfg(test)]
mod mask_tests {
    use super::mask_config_secrets;

    #[test]
    fn literal_secrets_are_masked_and_placeholders_kept() {
        let toml = r#"
[database]
url = "postgresql://batlehub:hunter2@db:5432/batlehub"

[[auth]]
type = "token"
[[auth.tokens]]
value = "plain-admin-token"
role = "admin"

[[auth]]
type = "oidc"
client_id = "batlehub"
client_secret = "${OIDC_CLIENT_SECRET}"

[[registries]]
name = "npm"
upstream_auth = { type = "basic", username = "me", password = "s3cret" }

[audit]
seal_signing_key = "deadbeef"
"#;
        let out = mask_config_secrets(toml).unwrap();
        for leaked in ["hunter2", "plain-admin-token", "s3cret", "deadbeef"] {
            assert!(!out.contains(leaked), "{leaked} leaked");
        }
        for kept in [
            "${OIDC_CLIENT_SECRET}",
            "batlehub:********@db",
            "role = \"admin\"",
            "username = \"me\"",
        ] {
            assert!(out.contains(kept), "{kept} missing");
        }
    }

    #[test]
    fn notification_urls_and_credential_query_parameters_are_masked() {
        let toml = r#"
[database]
url = "postgres://db:5432/batlehub?sslmode=require&password=hunter2"

[[notifications.channels]]
type = "webhook"
url = "https://example.com/hook?token=hook-token"

[[notifications.channels]]
type = "slack"
url = "https://hooks.slack.com/services/T0/B0/slack-secret"

[[notifications.channels]]
type = "teams"
url = "https://acme.webhook.office.com/webhookb2/teams-secret"

[[registries]]
name = "blob"
url = "https://acct.blob.core.windows.net/c?sv=2022&sig=sas-sig&Key=k3y#frag"
"#;
        let out = mask_config_secrets(toml).unwrap();
        for leaked in [
            "hunter2",
            "hook-token",
            "slack-secret",
            "teams-secret",
            "sas-sig",
            "k3y",
        ] {
            assert!(!out.contains(leaked), "{leaked} leaked:\n{out}");
        }
        for kept in [
            "?sslmode=require&password=********",
            "?sv=2022&sig=********&Key=********#frag",
        ] {
            assert!(out.contains(kept), "{kept} missing:\n{out}");
        }
    }

    #[test]
    fn an_unparsable_file_is_refused_not_passed_through() {
        assert!(mask_config_secrets("value = \"x").is_err());
    }
}
