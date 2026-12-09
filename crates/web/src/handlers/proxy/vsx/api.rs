//! The OpenVSX native REST API — what `ovsx` and openvsx-native clients speak.
//!
//! A second client protocol over the same [`super::source`] entries, so it
//! hides the same blocked versions and points at the same asset routes as the
//! VS Code gallery does. Only the document shape differs.

use std::sync::Arc;

use actix_web::{get, post, web, HttpRequest, HttpResponse, Responder};

use batlehub_core::services::{LocalRegistryService, ProxyService};
use sha2::Digest as _;

use super::protocol::GalleryQuery;
use super::render::{openvsx_extension_json, openvsx_search_json, GalleryUrls};
use super::{require_single_segment, require_vsx, source, vsx_kind};
use crate::handlers::proxy::common::{
    dispatch_notification, registry_public_base, require_local_mode, PublishBody,
};
use crate::handlers::schemas::{ArtifactBytes, ProtocolDocument, UpstreamDocument};
use crate::{
    error::AppError, extractors::AuthIdentity, services::NotificationService, RegistryMap,
    RegistryModeMap,
};

/// `ovsx publish` — `POST /api/-/publish`.
///
/// RFC 0009 §7.6 said this was what `ovsx publish` calls and that BatleHub
/// served only `PUT …/{ext}/{version}/vsix`, "which no tool sends". Measured
/// against **ovsx 1.1.1** (§12.6): it sends exactly
/// `POST /api/-/publish?token=…`, and got a `404`.
///
/// Two things the URL does not carry, both of which shape this handler:
///
/// - **No coordinate.** The extension id and version come from the VSIX's own
///   `extension/package.json`. `vsix_publish` prefers the URL when the two
///   disagree; here there is nothing to prefer, so an unreadable manifest is a
///   `400` rather than a degraded publish.
/// - **The token is a query parameter**, not an `Authorization` header. The
///   auth middleware only reads the header, so a bare `ovsx publish` arrives
///   anonymous. That is left to the middleware rather than worked around here —
///   see the note on `PublishToken`.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/-/publish",
    tag = "proxy/openvsx",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("token" = Option<String>, Query, description = "Publish token, as `ovsx` sends it"),
    ),
    request_body(content_type = "application/octet-stream", description = "VSIX bytes"),
    responses(
        (status = 201, description = "Extension published", body = ProtocolDocument),
        (status = 400, description = "Not a readable VSIX"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry, or not in local/hybrid mode"),
    ),
    security(("bearer_token" = [])),
)]
#[allow(clippy::too_many_arguments)]
#[post("/proxy/{registry}/api/-/publish")]
pub async fn openvsx_publish(
    req: HttpRequest,
    path: web::Path<String>,
    payload: PublishBody,
    identity: AuthIdentity,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    notification_svc: web::Data<Option<Arc<NotificationService>>>,
) -> Result<impl Responder, AppError> {
    let registry = path.into_inner();
    require_vsx(&registry, &map)?;
    require_local_mode(&registry, &mode_map)?;

    let vsix_bytes = payload.collect().await?;

    // The coordinate is only in the archive here, so a manifest we cannot read
    // means we do not know what is being published — refuse rather than invent.
    let manifest = super::archive::parse_manifest(&vsix_bytes).ok_or_else(|| {
        AppError::bad_request(
            "could not read extension/package.json from the uploaded VSIX: \
             /api/-/publish carries no coordinate in its URL, so the manifest is \
             the only thing that names what is being published"
                .to_owned(),
        )
    })?;

    let extension_id = manifest.extension_id();
    let version = manifest.version.clone();
    let checksum = hex::encode(sha2::Sha256::digest(&vsix_bytes));

    let index_metadata = manifest.index_metadata(&extension_id, &version);

    let (signature_bytes, signature_type) =
        crate::handlers::proxy::common::ArtifactSignature::split(
            crate::handlers::proxy::common::extract_signature_headers(&req)?,
        );

    let signed_bytes = vsix_bytes.clone();
    let registry_name = registry.clone();
    let quota = local_svc
        .publish(batlehub_core::services::PublishRequest {
            validator: None,
            unlisted: false,
            registry,
            name: extension_id.clone(),
            version: version.clone(),
            artifact: vsix_bytes,
            checksum,
            index_metadata,
            publisher: identity.0.clone(),
            signature_bytes,
            signature_type,
        })
        .await
        .map_err(AppError::from)?;
    super::signing::sign_after_publish(
        &local_svc,
        &registry_name,
        &extension_id,
        &version,
        &signed_bytes,
    )
    .await;
    dispatch_notification(
        &notification_svc,
        batlehub_core::entities::NotificationEventType::PackagePublished,
        &registry_name,
        &extension_id,
        Some(version.clone()),
        identity.0.user_id.as_deref().unwrap_or_default(),
    );

    let mut resp = HttpResponse::Created();
    for (name, value) in quota.headers() {
        resp.insert_header((name, value));
    }
    Ok(resp.json(serde_json::json!({
        "namespace": manifest.publisher,
        "name": manifest.name,
        "version": version,
        // `ovsx` prints `@{targetPlatform}` for anything that is not
        // `"universal"`, so omitting the field made a successful publish report
        // itself as `Published e2eorg.e2eprobe v1.0.0@undefined` — measured with
        // ovsx 1.1.1 (RFC 0009 §12.14). Publishing a platform-specific VSIX is
        // not supported here, and universal is what it is.
        "targetPlatform": "universal",
    })))
}

/// Search the registry — `GET …/api/-/search`.
///
/// Registered **before** the `{namespace}` routes below, or `-` is taken for a
/// publisher name.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/-/search",
    tag = "proxy/openvsx",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("query"  = Option<String>, Query, description = "Free-text query"),
        ("size"   = Option<usize>,  Query, description = "Page size"),
        ("offset" = Option<usize>,  Query, description = "Result offset"),
    ),
    responses(
        (status = 200, description = "Search results", body = UpstreamDocument),
        (status = 404, description = "Unknown registry or wrong type"),
    ),
    security(("bearer_token" = [])),
)]
#[allow(clippy::too_many_arguments)]
#[get("/proxy/{registry}/api/-/search")]
pub async fn openvsx_search(
    req: HttpRequest,
    path: web::Path<String>,
    query: web::Query<SearchQuery>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    let registry = path.into_inner();
    require_vsx(&registry, &map)?;

    let size = query.size.unwrap_or(18).clamp(1, 200);
    let offset = query.offset.unwrap_or(0);
    let gallery_query = GalleryQuery {
        search_text: query.query.clone().filter(|q| !q.trim().is_empty()),
        // The OpenVSX API pages by offset; the shared query type pages by
        // number, so convert rather than teach it a second scheme.
        page_number: offset / size + 1,
        page_size: size,
        ..Default::default()
    };

    let (entries, total) = source::search_entries(
        &svc,
        &local_svc,
        mode_map.get(&registry),
        &registry,
        vsx_kind(&registry, &map),
        &gallery_query,
        &identity,
    )
    .await?;

    let urls = GalleryUrls::new(&registry_public_base(&req, &registry));
    Ok(HttpResponse::Ok()
        .content_type("application/json")
        .json(openvsx_search_json(&entries, total, &urls)))
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
pub struct SearchQuery {
    pub query: Option<String>,
    pub size: Option<usize>,
    pub offset: Option<usize>,
}

/// Query the registry — `GET …/api/-/query`.
///
/// What Theia (and so Eclipse Che) resolves an extension through, by
/// `extensionId` or `namespaceName` + `extensionName`, rather than by search.
/// Each result is the full extension document `api/{ns}/{ext}/{v}` serves, one
/// per version, built from the same filtered entry list — so a version hidden
/// there is absent here.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/-/query",
    tag = "proxy/openvsx",
    params(("registry" = String, Path, description = "Registry name"), QueryParams),
    responses(
        (status = 200, description = "Query results", body = ProtocolDocument),
        (status = 400, description = "No usable criterion"),
        (status = 404, description = "Unknown registry or wrong type"),
    ),
    security(("bearer_token" = [])),
)]
#[allow(clippy::too_many_arguments)]
#[get("/proxy/{registry}/api/-/query")]
pub async fn openvsx_query(
    req: HttpRequest,
    path: web::Path<String>,
    query: web::Query<QueryParams>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    serve_query(
        req,
        path.into_inner(),
        query.into_inner(),
        identity,
        svc,
        local_svc,
        map,
        mode_map,
    )
    .await
}

/// Query the registry — `GET …/api/v2/-/query`, the version Theia prefers.
///
/// Same criteria and document as v1; `includeAllVersions=links` is read as
/// "newest only", whose document already carries every version's link.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/v2/-/query",
    tag = "proxy/openvsx",
    params(("registry" = String, Path, description = "Registry name"), QueryParams),
    responses(
        (status = 200, description = "Query results", body = ProtocolDocument),
        (status = 400, description = "No usable criterion"),
        (status = 404, description = "Unknown registry or wrong type"),
    ),
    security(("bearer_token" = [])),
)]
#[allow(clippy::too_many_arguments)]
#[get("/proxy/{registry}/api/v2/-/query")]
pub async fn openvsx_query_v2(
    req: HttpRequest,
    path: web::Path<String>,
    query: web::Query<QueryParams>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    serve_query(
        req,
        path.into_inner(),
        query.into_inner(),
        identity,
        svc,
        local_svc,
        map,
        mode_map,
    )
    .await
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub struct QueryParams {
    /// `{namespace}.{extension}`; wins over the two fields below.
    pub extension_id: Option<String>,
    pub namespace_name: Option<String>,
    pub extension_name: Option<String>,
    pub extension_version: Option<String>,
    /// `true` returns one document per version; anything else, the newest.
    pub include_all_versions: Option<String>,
    pub size: Option<usize>,
    pub offset: Option<usize>,
}

#[allow(clippy::too_many_arguments)]
async fn serve_query(
    req: HttpRequest,
    registry: String,
    q: QueryParams,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<HttpResponse, AppError> {
    require_vsx(&registry, &map)?;
    let mode = mode_map.get(&registry);
    let kind = vsx_kind(&registry, &map);

    let (namespace, extension) = match (
        q.extension_id.as_deref(),
        q.namespace_name,
        q.extension_name,
    ) {
        (Some(id), _, _) => {
            let (ns, ext) = id.split_once('.').ok_or_else(|| {
                AppError::bad_request(format!(
                    "extensionId '{id}' is not '{{namespace}}.{{extension}}'"
                ))
            })?;
            (ns.to_owned(), Some(ext.to_owned()))
        }
        (None, Some(ns), ext) => (ns, ext),
        _ => {
            return Err(AppError::bad_request(
                "give 'extensionId', or 'namespaceName' with an optional 'extensionName'",
            ))
        }
    };
    require_single_segment("namespace", &namespace)?;

    let entries = match extension {
        Some(ext) => {
            require_single_segment("extension name", &ext)?;
            source::extension_entry(
                &svc,
                &local_svc,
                mode,
                &registry,
                kind,
                &format!("{namespace}.{ext}"),
                &identity,
            )
            .await?
            .into_iter()
            .collect::<Vec<_>>()
        }
        // A namespace query is the namespace document's scan, see `openvsx_namespace`.
        None => {
            let scan = GalleryQuery {
                search_text: Some(namespace.clone()),
                page_size: 100,
                ..Default::default()
            };
            let (entries, _) =
                source::search_entries(&svc, &local_svc, mode, &registry, kind, &scan, &identity)
                    .await?;
            entries
                .into_iter()
                .filter(|e| e.publisher.eq_ignore_ascii_case(&namespace))
                .collect()
        }
    };

    // `versions` is newest-first and already filtered for this caller.
    let all = q.include_all_versions.as_deref() == Some("true");
    let hits: Vec<_> = entries
        .iter()
        .flat_map(|e| {
            let picked: Vec<_> = match &q.extension_version {
                Some(v) => e.versions.iter().filter(|x| &x.version == v).collect(),
                None if all => e.versions.iter().collect(),
                None => e.versions.first().into_iter().collect(),
            };
            picked.into_iter().map(move |v| (e, v))
        })
        .collect();

    let size = q.size.unwrap_or(100).clamp(1, 200);
    let offset = q.offset.unwrap_or(0);
    let urls = GalleryUrls::new(&registry_public_base(&req, &registry));
    Ok(HttpResponse::Ok()
        .content_type("application/json")
        .json(serde_json::json!({
            "offset": offset,
            "totalSize": hits.len(),
            "extensions": hits
                .iter()
                .skip(offset)
                .take(size)
                .map(|(e, v)| openvsx_extension_json(e, v, &e.versions, &urls))
                .collect::<Vec<_>>(),
        })))
}

/// `GET /api/version` — the registry's own version document.
///
/// `ovsx` and the Open VSX web UI read it to decide which API shape they are
/// talking to. Trivial, and its absence makes a client assume the oldest
/// behaviour it supports.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/version",
    tag = "proxy/openvsx",
    params(("registry" = String, Path, description = "Registry name")),
    responses(
        (status = 200, description = "Registry API version", body = ProtocolDocument),
        (status = 404, description = "Unknown or non-extension registry"),
    ),
)]
#[get("/proxy/{registry}/api/version")]
pub async fn openvsx_version(
    path: web::Path<String>,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let registry = path.into_inner();
    require_vsx(&registry, &map)?;
    Ok(HttpResponse::Ok()
        .content_type("application/json")
        .json(serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
        })))
}

/// `GET /api/{namespace}` — what a publisher has here.
///
/// A namespace document, not an extension one: `ovsx` reads it to check a
/// namespace exists before publishing into it, and the web UI lists a
/// publisher's extensions from it.
///
/// Built from the same filtered entry list the gallery and the extension
/// document use, so a blocked version cannot be visible through this route
/// while hidden in the other two.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{namespace}",
    tag = "proxy/openvsx",
    params(
        ("registry"  = String, Path, description = "Registry name"),
        ("namespace" = String, Path, description = "Publisher namespace"),
    ),
    responses(
        (status = 200, description = "Namespace document", body = ProtocolDocument),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry or namespace"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{namespace}")]
pub async fn openvsx_namespace(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    let (registry, namespace) = path.into_inner();
    require_vsx(&registry, &map)?;
    require_single_segment("namespace", &namespace)?;

    let base = registry_public_base(&req, &registry);

    // A namespace listing is a search restricted to one publisher, so it goes
    // through the same source — one filter, three documents that agree.
    let query = GalleryQuery {
        search_text: Some(namespace.clone()),
        page_size: 100,
        ..Default::default()
    };
    let (entries, _total) = source::search_entries(
        &svc,
        &local_svc,
        mode_map.get(&registry),
        &registry,
        vsx_kind(&registry, &map),
        &query,
        &identity,
    )
    .await?;

    let extensions: serde_json::Map<String, serde_json::Value> = entries
        .iter()
        .filter(|e| e.publisher.eq_ignore_ascii_case(&namespace))
        .map(|e| {
            (
                e.extension_name.clone(),
                serde_json::json!(format!(
                    "{}/api/{}/{}",
                    base.trim_end_matches('/'),
                    e.publisher,
                    e.extension_name
                )),
            )
        })
        .collect();

    if extensions.is_empty() {
        return Err(AppError::not_found(format!(
            "namespace '{namespace}' has no extensions in this registry"
        )));
    }

    // RFC 0015 §4.2 — `verified` now answers from the claim, where there is one.
    //
    // This was hardcoded `false`, with a comment saying BatleHub had no
    // namespace-ownership model. It had one — `team_namespaces` — and what was
    // actually missing was the ability to match a *dotted* namespace, because
    // every matcher hardcoded `/` (§4.1). With the separator on the claim, an
    // OpenVSX namespace is a namespace like any other and `verified` can mean
    // what the protocol says it means: somebody with `openvsx:namespace:claim`
    // asserted ownership, and this server recorded who.
    //
    // Still `false` for an unclaimed namespace, for the original reason: saying a
    // namespace is verified when nothing verified it is a claim about provenance
    // this server cannot back.
    let verified = local_svc
        .namespace_verified(&registry, &namespace)
        .await
        .map_err(AppError::from)?;

    Ok(HttpResponse::Ok()
        .content_type("application/json")
        .json(serde_json::json!({
            "name": namespace,
            "extensions": extensions,
            "verified": verified,
        })))
}

/// The newest version of one extension — `GET …/api/{namespace}/{extension}`.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{namespace}/{extension}",
    tag = "proxy/openvsx",
    params(
        ("registry"  = String, Path, description = "Registry name"),
        ("namespace" = String, Path, description = "Extension publisher"),
        ("extension" = String, Path, description = "Extension name"),
    ),
    responses(
        (status = 200, description = "Extension metadata", body = UpstreamDocument),
        (status = 404, description = "Unknown registry or extension"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{namespace}/{extension}")]
pub async fn openvsx_extension(
    req: HttpRequest,
    path: web::Path<(String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    let (registry, namespace, extension) = path.into_inner();
    serve_extension(
        req, registry, namespace, extension, None, identity, svc, local_svc, map, mode_map,
    )
    .await
}

/// One specific version — `GET …/api/{namespace}/{extension}/{version}`.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{namespace}/{extension}/{version}",
    tag = "proxy/openvsx",
    params(
        ("registry"  = String, Path, description = "Registry name"),
        ("namespace" = String, Path, description = "Extension publisher"),
        ("extension" = String, Path, description = "Extension name"),
        ("version"   = String, Path, description = "Extension version"),
    ),
    responses(
        (status = 200, description = "Extension version metadata", body = UpstreamDocument),
        (status = 404, description = "Unknown registry, extension or version"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{namespace}/{extension}/{version}")]
pub async fn openvsx_extension_version(
    req: HttpRequest,
    path: web::Path<(String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    let (registry, namespace, extension, version) = path.into_inner();
    serve_extension(
        req,
        registry,
        namespace,
        extension,
        Some(version),
        identity,
        svc,
        local_svc,
        map,
        mode_map,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_extension(
    req: HttpRequest,
    registry: String,
    namespace: String,
    extension: String,
    version: Option<String>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    require_vsx(&registry, &map)?;
    require_single_segment("namespace", &namespace)?;
    require_single_segment("extension name", &extension)?;
    let extension_id = format!("{namespace}.{extension}");

    let entry = source::extension_entry(
        &svc,
        &local_svc,
        mode_map.get(&registry),
        &registry,
        vsx_kind(&registry, &map),
        &extension_id,
        &identity,
    )
    .await?
    .ok_or_else(|| AppError::not_found(format!("extension '{extension_id}' not found")))?;

    // `versions` is newest-first and already filtered, so "no version given"
    // means the newest one a caller may have — not the newest one that exists.
    let selected = match &version {
        Some(v) => entry.versions.iter().find(|x| &x.version == v),
        None => entry.versions.first(),
    }
    .ok_or_else(|| {
        AppError::not_found(match &version {
            Some(v) => format!("extension '{extension_id}' has no version '{v}'"),
            None => format!("extension '{extension_id}' has no available versions"),
        })
    })?;

    let urls = GalleryUrls::new(&registry_public_base(&req, &registry));
    Ok(HttpResponse::Ok()
        .content_type("application/json")
        .json(openvsx_extension_json(
            &entry,
            selected,
            &entry.versions,
            &urls,
        )))
}

/// One file out of an extension — `GET …/api/{ns}/{ext}/{version}/file/{name}`.
///
/// OpenVSX's own download URL shape. `ovsx get` resolves the extension through
/// the metadata route above and then fetches `files.download`, which this
/// server points here.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/{namespace}/{extension}/{version}/file/{filename}",
    tag = "proxy/openvsx",
    params(
        ("registry"  = String, Path, description = "Registry name"),
        ("namespace" = String, Path, description = "Extension publisher"),
        ("extension" = String, Path, description = "Extension name"),
        ("version"   = String, Path, description = "Extension version"),
        ("filename"  = String, Path, description = "File name, or a path inside the extension"),
    ),
    responses(
        (status = 200, description = "File bytes", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "No such file"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/{namespace}/{extension}/{version}/file/{filename:.*}")]
pub async fn openvsx_file(
    path: web::Path<(String, String, String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    let (registry, namespace, extension, version, filename) = path.into_inner();
    require_vsx(&registry, &map)?;
    require_single_segment("namespace", &namespace)?;
    require_single_segment("extension name", &extension)?;
    let extension_id = format!("{namespace}.{extension}");

    let bytes = super::assets::vsix_bytes(
        &svc,
        &local_svc,
        &mode_map,
        &registry,
        &extension_id,
        &version,
        &identity,
    )
    .await?;

    // OpenVSX names the package itself `{namespace}.{extension}-{version}.vsix`;
    // anything else is a path inside the archive.
    if filename == format!("{extension_id}-{version}.vsix") || filename.ends_with(".vsix") {
        return Ok(HttpResponse::Ok()
            .content_type("application/octet-stream")
            .body(bytes));
    }

    batlehub_core::services::validate_path_safe("extension file", &filename)
        .map_err(AppError::from)?;
    super::assets::serve_entry(&bytes, &filename, super::assets::SvgHandling::Verbatim)
}

// ── RFC 0015 §4.2 — `openvsx:namespace:claim` ────────────────────────────────

/// The group that will own the namespace.
#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct ClaimNamespaceRequest {
    /// The auth-provider group whose members own this namespace. Matched against
    /// `Identity.groups` with spaces stripped, exactly as `check_team_visibility`
    /// compares them.
    pub group_id: String,
}

/// Claim an OpenVSX publisher namespace.
///
/// `POST /proxy/{registry}/api/-/namespace/create` is OpenVSX's own shape. The
/// protocol assumes first-come self-service; this server does not — see
/// `LocalRegistryService::claim_openvsx_namespace` for why, and for the one-line
/// grant that turns it back on for an estate that wants it.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/api/-/namespace/create",
    tag = "proxy/openvsx",
    params(("registry" = String, Path, description = "Registry name")),
    request_body = ClaimNamespaceRequest,
    responses(
        (status = 200, description = "Namespace claimed", body = crate::handlers::schemas::OkResponse),
        (status = 400, description = "Namespace or group missing"),
        (status = 403, description = "`openvsx:namespace:claim` required"),
        (status = 404, description = "Unknown registry, or an organisation of that name the caller does not own"),
        (status = 409, description = "Already claimed"),
        (status = 422, description = "The name does not map to an organisation slug"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/proxy/{registry}/api/-/namespace/create")]
#[allow(clippy::too_many_arguments)]
pub async fn openvsx_namespace_create(
    path: web::Path<String>,
    query: web::Query<std::collections::HashMap<String, String>>,
    body: web::Json<ClaimNamespaceRequest>,
    identity: AuthIdentity,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
    orgs: Option<web::Data<Arc<batlehub_core::services::organisation::OrgService>>>,
) -> Result<impl Responder, AppError> {
    let registry = path.into_inner();
    require_vsx(&registry, &map)?;

    // OpenVSX's CLI sends the namespace as `?name=`, which is why this is a query
    // parameter rather than a path segment: the route has to be the one `ovsx`
    // already calls, not a tidier one of our own.
    let namespace = query
        .get("name")
        .map(String::as_str)
        .unwrap_or_default()
        .to_owned();
    if namespace.is_empty() {
        return Err(AppError::bad_request("name must not be empty"));
    }
    require_single_segment("namespace", &namespace)?;
    if body.group_id.trim().is_empty() {
        return Err(AppError::bad_request("group_id must not be empty"));
    }

    // RFC 0015-bis §6.4 / §15 decision 18: under organisations the old verb
    // stands in for both new ones, and the call creates or reuses an org.
    if let Some(orgs) =
        crate::handlers::back_office::org_service(&local_svc.hot, orgs.as_ref()).await?
    {
        local_svc
            .authorize_openvsx_namespace_claim(&registry, &namespace, &identity.0)
            .await
            .map_err(AppError::from)?;
        let facts = crate::handlers::back_office::registry_facts(&registry, &map, &mode_map)?;
        orgs.openvsx_create(
            &identity.0,
            &identity.1,
            &registry,
            &namespace,
            body.group_id.trim(),
            facts,
        )
        .await
        .map_err(AppError::from)?;
        return Ok(HttpResponse::Ok().json(crate::handlers::schemas::OkResponse { ok: true }));
    }
    local_svc
        .claim_openvsx_namespace(&registry, &namespace, &body.group_id, &identity.0)
        .await
        .map_err(AppError::from)?;

    Ok(HttpResponse::Ok().json(crate::handlers::schemas::OkResponse { ok: true }))
}

/// `GET /proxy/{registry}/api/-/public-key/{key_id}` — the key this
/// registry's VSIX signatures verify under (RFC 0020 §4.2), PEM
/// (`SubjectPublicKeyInfo`), the shape Open VSX serves and its clients
/// parse. Anonymous: a public key is public, and the id names a key, not an
/// extension. `404` for any id but the current key's.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/-/public-key/{key_id}",
    tag = "proxy/openvsx",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("key_id"   = String, Path, description = "The key id the gallery's PublicKey asset names"),
    ),
    responses(
        (status = 200, description = "The public key, PEM", body = ProtocolDocument, content_type = "text/plain"),
        (status = 404, description = "Unknown registry, or not this registry's key"),
    ),
)]
#[get("/proxy/{registry}/api/-/public-key/{key_id}")]
pub async fn openvsx_public_key(
    path: web::Path<(String, String)>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
) -> Result<impl Responder, AppError> {
    let (registry, key_id) = path.into_inner();
    require_vsx(&registry, &map)?;
    require_single_segment("key id", &key_id)?;
    match super::signing::registry_key(&local_svc, &registry).await {
        Some(key) if key.key_id() == key_id => Ok(HttpResponse::Ok()
            .content_type("text/plain; charset=utf-8")
            .insert_header(("Cache-Control", "public, max-age=86400"))
            .body(key.public_key_pem())),
        _ => Err(AppError::not_found(format!(
            "registry '{registry}' holds no VSIX signing key '{key_id}'"
        ))),
    }
}
