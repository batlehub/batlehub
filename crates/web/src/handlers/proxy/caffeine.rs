//! Caffeine pack registries (RFC 0055 §4.2): policy, search, versions,
//! metadata, archive and publish under `/proxy/{registry}/caffeine/`, local
//! only.
//!
//! Every error is the kind's JSON shape, `{"error": <message>, …}`: caffeine
//! prints `error`, so it carries the refusal, not the status's reason phrase.

use std::sync::Arc;

use actix_web::{put, route, web, HttpRequest, HttpResponse, Responder};
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use batlehub_core::{
    entities::{Action, NotificationEventType, PackageId, RegistryKind},
    error::CoreError,
    ports::PUBLISH_CAPS,
    services::{
        local_registry::PublishRequest, validate_caffeine_coordinate, CaffeineHold,
        CaffeineSearchHit, CaffeineValidator, CaffeineVersion, LocalRegistryService,
    },
};

use super::common::{admit_publish, dispatch_notification};
use crate::handlers::schemas::ArtifactBytes;
use crate::handlers::security::{hold_response, hold_visibility, HoldVisibility};
use crate::{error::AppError, extractors::AuthIdentity, services::NotificationService};

const ZSTD: &str = "application/zstd";

/// The kind's error body: `error` is the message, whatever the status.
fn native(e: AppError) -> AppError {
    let message = e.message.clone();
    e.with_details(serde_json::json!({ "error": message }))
}

fn edge(name: &str, version: &str) -> Result<(), AppError> {
    validate_caffeine_coordinate(name, version).map_err(AppError::from)
}

/// `-/policy`'s `direct_git`.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CaffeineDirectGit {
    Allow,
    Deny,
}

/// `-/policy` (RFC 0055 §4.3): what the registry tells clients about git
/// sources. Advice the client applies, not a control.
#[derive(Serialize, ToSchema)]
pub struct CaffeinePolicy {
    pub direct_git: CaffeineDirectGit,
    /// With `allow`: the git hosts clients may fetch from; empty means any.
    pub allowed_git_hosts: Vec<String>,
}

/// The registry's git policy, from its config only.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/caffeine/-/policy",
    tag = "proxy/caffeine",
    params(("registry" = String, Path, description = "Registry name")),
    responses(
        (status = 200, description = "The registry's git policy", body = CaffeinePolicy),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry"),
    ),
    security(("bearer_token" = [])),
)]
#[route("/proxy/{registry}/caffeine/-/policy", method = "GET", method = "HEAD")]
pub async fn caffeine_policy(
    path: web::Path<String>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
) -> Result<impl Responder, AppError> {
    let registry = path.into_inner();
    async {
        let p = local_svc.caffeine_policy(&registry, &identity.0).await?;
        Ok(HttpResponse::Ok().json(CaffeinePolicy {
            direct_git: if p.deny_direct_git {
                CaffeineDirectGit::Deny
            } else {
                CaffeineDirectGit::Allow
            },
            allowed_git_hosts: p.allowed_git_hosts,
        }))
    }
    .await
    .map_err(native)
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CaffeineSearchQuery {
    /// At most 10 words of at most 64 characters, all of which must match.
    #[serde(default)]
    pub q: String,
    /// 1 to 50; 50 when absent.
    pub limit: Option<usize>,
}

/// One `-/search` row.
#[derive(Serialize, ToSchema)]
pub struct CaffeineSearchRow {
    pub name: String,
    pub description: Option<String>,
    pub latest: String,
    pub publisher: Option<String>,
}

const SEARCH_LIMIT: usize = 50;

/// Packs whose latest version matches every word of the query.
///
/// A word matches the name, the description or a keyword, case-insensitively;
/// the exact name comes first, then the rest by name.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/caffeine/-/search",
    tag = "proxy/caffeine",
    params(
        ("registry" = String, Path, description = "Registry name"),
        CaffeineSearchQuery,
    ),
    responses(
        (status = 200, description = "Matching packs; [] when none or no word", body = [CaffeineSearchRow]),
        (status = 400, description = "More than 10 words, a word above 64 characters, or limit outside 1-50"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry"),
        (status = 503, description = "The package store could not be read"),
    ),
    security(("bearer_token" = [])),
)]
#[route("/proxy/{registry}/caffeine/-/search", method = "GET", method = "HEAD")]
pub async fn caffeine_search(
    path: web::Path<String>,
    query: web::Query<CaffeineSearchQuery>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
) -> Result<impl Responder, AppError> {
    let registry = path.into_inner();
    async {
        let limit = query.limit.unwrap_or(SEARCH_LIMIT);
        if !(1..=SEARCH_LIMIT).contains(&limit) {
            return Err(AppError::bad_request(format!(
                "limit is 1 to {SEARCH_LIMIT}, not {limit}"
            )));
        }
        let hits = local_svc
            .caffeine_search(&registry, &query.q, limit, &identity.0)
            .await?;
        Ok(HttpResponse::Ok().json(
            hits.into_iter()
                .map(
                    |CaffeineSearchHit {
                         name,
                         description,
                         latest,
                         publisher,
                     }| CaffeineSearchRow {
                        name,
                        description,
                        latest,
                        publisher,
                    },
                )
                .collect::<Vec<_>>(),
        ))
    }
    .await
    .map_err(native)
}

/// `-/packs/{name}`.
#[derive(Serialize, ToSchema)]
pub struct CaffeinePackVersions {
    pub name: String,
    /// The newest listed version that is not yanked; a pre-release only when
    /// no release qualifies. `null` when none does.
    pub latest: Option<String>,
    /// Newest first.
    pub versions: Vec<CaffeinePackVersionRow>,
}

#[derive(Serialize, ToSchema)]
pub struct CaffeinePackVersionRow {
    pub version: String,
    pub yanked: bool,
    pub published_at: String,
}

/// Why a version is held (RFC 0018); `reason` is withheld from a caller who
/// may not read it.
#[derive(Serialize, ToSchema)]
pub struct CaffeineQuarantine {
    pub reason: String,
}

/// One version's metadata (RFC 0055 §4.2). Every field is always present.
#[derive(Serialize, ToSchema)]
pub struct CaffeinePackMetadata {
    pub name: String,
    pub version: String,
    pub sha256: String,
    pub size: u64,
    pub description: Option<String>,
    pub keywords: Vec<String>,
    /// `{ <dep>: { hub, version } }`.
    #[schema(value_type = Object)]
    pub requires: serde_json::Value,
    pub yanked: bool,
    pub yank_reason: Option<String>,
    pub quarantine: Option<CaffeineQuarantine>,
    /// `{ "kind": "publish" }`, or the import's source.
    #[schema(value_type = Object)]
    pub provenance: serde_json::Value,
    pub publisher: Option<String>,
    pub published_at: String,
}

fn rfc3339(t: chrono::DateTime<chrono::Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub(crate) async fn metadata(
    local_svc: &LocalRegistryService,
    v: CaffeineVersion,
    identity: &AuthIdentity,
) -> CaffeinePackMetadata {
    let row = v.row;
    let quarantine = match v.hold {
        None => None,
        Some(CaffeineHold::Unknown) => Some("the verdict store is unavailable".to_owned()),
        Some(CaffeineHold::Verdict(verdict)) => {
            let pkg = PackageId::new(&row.registry, &row.name, &row.version);
            Some(
                match hold_visibility(&local_svc.hot, &pkg, &identity.0).await {
                    HoldVisibility::Hidden => "held by a security verdict".to_owned(),
                    _ => verdict.short_message(),
                },
            )
        }
    }
    .map(|reason| CaffeineQuarantine { reason });
    let m = &row.index_metadata;
    CaffeinePackMetadata {
        sha256: row.checksum.clone(),
        size: m["size"].as_u64().unwrap_or_default(),
        description: m["description"].as_str().map(str::to_owned),
        keywords: serde_json::from_value(m["keywords"].clone()).unwrap_or_default(),
        requires: match &m["requires"] {
            serde_json::Value::Null => serde_json::json!({}),
            r => r.clone(),
        },
        yanked: row.yanked,
        yank_reason: row.yank_reason.clone(),
        quarantine,
        provenance: m["provenance"].clone(),
        publisher: row.published_by.clone(),
        published_at: rfc3339(row.published_at),
        name: row.name,
        version: row.version,
    }
}

/// A pack's versions, newest first, and its `latest`.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/caffeine/-/packs/{name}",
    tag = "proxy/caffeine",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name" = String, Path, description = "Pack name"),
    ),
    responses(
        (status = 200, description = "Listed versions; yanked ones included, never latest", body = CaffeinePackVersions),
        (status = 400, description = "Not a pack name"),
        (status = 403, description = "Access denied, or every version blocked"),
        (status = 404, description = "Not published here, or unknown registry"),
    ),
    security(("bearer_token" = [])),
)]
#[route(
    "/proxy/{registry}/caffeine/-/packs/{name}",
    method = "GET",
    method = "HEAD"
)]
pub async fn caffeine_versions(
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
) -> Result<impl Responder, AppError> {
    let (registry, name) = path.into_inner();
    async {
        edge(&name, "0.0.0")?;
        let pack = local_svc
            .caffeine_pack(&registry, &name, &identity.0)
            .await?;
        Ok(HttpResponse::Ok().json(CaffeinePackVersions {
            latest: pack.latest,
            versions: pack
                .versions
                .into_iter()
                .map(|p| CaffeinePackVersionRow {
                    version: p.version,
                    yanked: p.yanked,
                    published_at: rfc3339(p.published_at),
                })
                .collect(),
            name,
        }))
    }
    .await
    .map_err(native)
}

/// One version's metadata, yanked and unlisted versions included.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/caffeine/-/packs/{name}/{version}",
    tag = "proxy/caffeine",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name" = String, Path, description = "Pack name"),
        ("version" = String, Path, description = "Semver version"),
    ),
    responses(
        (status = 200, description = "The version's metadata", body = CaffeinePackMetadata),
        (status = 400, description = "Not a pack coordinate"),
        (status = 403, description = "Access denied, or the version is blocked"),
        (status = 404, description = "Not published here, or unknown registry"),
    ),
    security(("bearer_token" = [])),
)]
#[route(
    "/proxy/{registry}/caffeine/-/packs/{name}/{version}",
    method = "GET",
    method = "HEAD"
)]
pub async fn caffeine_version(
    path: web::Path<(String, String, String)>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
) -> Result<impl Responder, AppError> {
    let (registry, name, version) = path.into_inner();
    async {
        edge(&name, &version)?;
        let v = local_svc
            .caffeine_version(&registry, &name, &version, &identity.0)
            .await?;
        Ok(HttpResponse::Ok().json(metadata(&local_svc, v, &identity).await))
    }
    .await
    .map_err(native)
}

/// The pack archive, byte-exact; a yanked version's too.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/caffeine/{name}/{version}/{file}",
    tag = "proxy/caffeine",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name" = String, Path, description = "Pack name"),
        ("version" = String, Path, description = "Semver version"),
        ("file" = String, Path, description = "Exactly {name}-{version}.tar.zst"),
    ),
    responses(
        (status = 200, description = "The .tar.zst", body = ArtifactBytes, content_type = "application/zstd"),
        (status = 400, description = "Not a pack coordinate or file name"),
        (status = 403, description = "Access denied, blocked, or held by a verdict"),
        (status = 404, description = "Not published here, deleted, or unknown registry"),
        (status = 503, description = "Waiting for its first scan; retry after Retry-After"),
    ),
    security(("bearer_token" = [])),
)]
#[route(
    "/proxy/{registry}/caffeine/{name}/{version}/{file}",
    method = "GET",
    method = "HEAD"
)]
pub async fn caffeine_archive(
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
) -> Result<impl Responder, AppError> {
    let (registry, name, version, file) = path.into_inner();
    async {
        coordinate_file(&name, &version, &file)?;
        match local_svc
            .get_artifact(
                &registry,
                &name,
                &version,
                Action::ReleasesRead,
                &identity.0,
                &identity.1,
            )
            .await
        {
            Ok(bytes) => Ok(HttpResponse::Ok().content_type(ZSTD).body(bytes)),
            Err(e @ CoreError::AccessDenied(_)) => {
                local_svc
                    .caffeine_read_access(&registry, &name, &identity.0, || {
                        CoreError::NotFoundWithheld(format!(
                            "{registry}/{name}@{version} not found in local registry"
                        ))
                    })
                    .await?;
                let Some(verdict) = local_svc
                    .caffeine_hold_behind(&registry, &name, &version, &identity.0)
                    .await
                else {
                    return Err(AppError::from(e));
                };
                let pkg = PackageId::new(&registry, &name, &version);
                let visibility = hold_visibility(&local_svc.hot, &pkg, &identity.0).await;
                Ok(hold_response(
                    RegistryKind::Caffeine,
                    &verdict,
                    visibility,
                    chrono::Utc::now(),
                ))
            }
            Err(e) => Err(AppError::from(e)),
        }
    }
    .await
    .map_err(native)
}

fn coordinate_file(name: &str, version: &str, file: &str) -> Result<(), AppError> {
    edge(name, version)?;
    if file != format!("{name}-{version}.tar.zst") {
        return Err(AppError::bad_request(format!(
            "the file must be {name}-{version}.tar.zst, not {file}"
        )));
    }
    Ok(())
}

/// Read at most `cap` bytes of the body, refusing `413` while reading.
async fn read_capped(mut payload: web::Payload, cap: u64) -> Result<Bytes, AppError> {
    let too_large = || {
        AppError::from(CoreError::PayloadTooLarge(format!(
            "a pack archive is at most {cap} bytes"
        )))
    };
    let mut body = BytesMut::new();
    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_err(|e| AppError::bad_request(e.to_string()))?;
        if body.len() as u64 + chunk.len() as u64 > cap {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

/// Publish a pack version, validated against RFC 0055 §4.4.
///
/// `201` with its metadata, or `200` with the stored metadata when these very
/// bytes are already held.
#[utoipa::path(
    put,
    path = "/proxy/{registry}/caffeine/{name}/{version}/{file}",
    tag = "proxy/caffeine",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name" = String, Path, description = "Pack name"),
        ("version" = String, Path, description = "Semver version, equal to pack.yaml's"),
        ("file" = String, Path, description = "Exactly {name}-{version}.tar.zst"),
    ),
    request_body(content = String, description = "The .tar.zst", content_type = "application/zstd"),
    responses(
        (status = 200, description = "Already held with the same sha256; nothing written", body = CaffeinePackMetadata),
        (status = 201, description = "Stored", body = CaffeinePackMetadata),
        (status = 400, description = "Not a pack coordinate, or the archive refused (RFC 0055 §4.4), every missing requires listed"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry"),
        (status = 409, description = "Held with other bytes, burned, or a publish of it in progress"),
        (status = 413, description = "Above 16 MiB, 64 MiB unpacked or 5 000 entries"),
    ),
    security(("bearer_token" = [])),
)]
#[put("/proxy/{registry}/caffeine/{name}/{version}/{file}")]
pub async fn caffeine_publish(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    payload: web::Payload,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    notifications: web::Data<Option<Arc<NotificationService>>>,
) -> Result<impl Responder, AppError> {
    let (registry, name, version, file) = path.into_inner();
    async {
        coordinate_file(&name, &version, &file)?;
        admit_publish(&req, &identity.0)?;
        let body = read_capped(payload, PUBLISH_CAPS.compressed_bytes).await?;
        let checksum = hex::encode(Sha256::digest(&body));
        let held_already = local_svc
            .get_version_meta(&registry, &name, &version)
            .await?
            .is_some_and(|p| p.checksum.eq_ignore_ascii_case(&checksum));
        let validator = CaffeineValidator::new(
            Arc::clone(local_svc.get_ref()),
            Arc::new(batlehub_adapters::registry::CaffeinePackArchiver),
            identity.0.clone(),
        );
        let quota = local_svc
            .publish(PublishRequest {
                registry: registry.clone(),
                name: name.clone(),
                version: version.clone(),
                artifact: body,
                checksum,
                index_metadata: serde_json::Value::Null,
                unlisted: false,
                publisher: identity.0.clone(),
                signature_bytes: None,
                signature_type: None,
                validator: Some(validator),
            })
            .await?;
        if !held_already {
            dispatch_notification(
                &notifications,
                NotificationEventType::PackagePublished,
                &registry,
                &name,
                Some(version.clone()),
                identity.0.user_id.as_deref().unwrap_or_default(),
            );
        }
        let stored = local_svc
            .caffeine_stored(&registry, &name, &version)
            .await?;
        let mut resp = if held_already {
            HttpResponse::Ok()
        } else {
            HttpResponse::Created()
        };
        for (header, value) in quota.headers() {
            resp.insert_header((header, value));
        }
        Ok(resp.json(metadata(&local_svc, stored, &identity).await))
    }
    .await
    .map_err(native)
}
