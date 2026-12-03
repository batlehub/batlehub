use actix_web::http::StatusCode;

use super::{
    get, proxy_document, registry_public_base, require_cargo, serve_local_or_proxy_artifact, web,
    AppError, Arc, AuthIdentity, CargoIndexMap, CoreError, HttpRequest, HttpResponse,
    LocalOrProxyArtifactOpts, LocalRegistryService, ProxyService, RegistryMap, RegistryMode,
    RegistryModeMap, Responder,
};
use crate::handlers::schemas::{ArtifactBytes, ProtocolDocument, UpstreamDocument};
use batlehub_core::entities::{Action, Identity, PackageId};

/// Cargo sparse registry `config.json`.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/registry/config.json",
    tag = "proxy/cargo",
    params(("registry" = String, Path, description = "Registry name")),
    responses(
        (status = 200, description = "Sparse registry configuration", body = UpstreamDocument),
        (status = 404, description = "No cargo registry configured"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/registry/config.json")]
pub async fn cargo_registry_config(
    path: web::Path<String>,
    indexes: web::Data<CargoIndexMap>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
    svc: web::Data<Arc<ProxyService>>,
    req: HttpRequest,
) -> Result<impl Responder, AppError> {
    let registry = path.into_inner();
    if !map.is_type(&registry, batlehub_core::entities::RegistryKind::Cargo) {
        return Err(AppError::not_found(format!(
            "unknown cargo registry '{registry}'"
        )));
    }

    let mode = mode_map.get(&registry);

    // Proxy and Hybrid modes require a configured upstream index.
    if matches!(mode, RegistryMode::Proxy | RegistryMode::Hybrid)
        && indexes.get(&registry).is_none()
    {
        return Err(AppError::not_found("no cargo index configured"));
    }

    let base = registry_public_base(&req, &registry);
    let dl = format!("{base}/{{crate}}/{{version}}/download");
    let mut resp = serde_json::json!({ "dl": dl });

    // Expose the publish API URL for local and hybrid registries.
    if matches!(mode, RegistryMode::Local | RegistryMode::Hybrid) {
        resp["api"] = serde_json::Value::String(base);
    }

    // ── `auth-required` ──────────────────────────────────────────────────────
    //
    // The registry index reference defines it as marking "a private registry
    // that requires all operations to be authenticated including API requests,
    // crate downloads and sparse index updates", and that is the only switch
    // there is: **without it cargo sends no credential on a read at all.** A
    // registry that refuses anonymous callers was therefore not "authenticated"
    // to cargo, it was unusable — the token went out on `cargo publish` and on
    // nothing else.
    //
    // Derived rather than always-on, because the field is a claim about the
    // whole registry and setting it on an open one would break anonymous cargo
    // for no reason: an anonymous caller would be made to present a credential
    // it does not have. So the question asked here is the one the field
    // answers — *can an anonymous caller read this registry?* — and the answer
    // comes from the same authorization chain a download will consult.
    //
    // The coordinate is synthetic (`_@_`) because the question is about the
    // registry tier, which is what cargo is asking about: it reads this file
    // once, before it knows which crate it wants. A grant that re-opens one
    // package to `*` under a closed tier is therefore invisible here and the
    // registry is advertised as closed — `cargo_auth_required` in the registry
    // config is the operator's override for exactly that case.
    let explicit = {
        svc.hot
            .read()
            .await
            .cargo_auth_required
            .get(&registry)
            .copied()
    };
    let auth_required = match explicit {
        Some(required) => required,
        // `authorize_listing`, not `authorize_read`: grants only, no rule
        // chain. The chain would be run against the synthetic coordinate
        // above, and `authorize_read_against`'s own doc comment warns that a
        // synthetic `PackageMetadata` reports `published_at` and `is_signed`
        // as `None` — which `release_age_gate` and `require_signed_release`
        // both read as *refuse*. An open, anonymous-readable registry that
        // also carries a release-age rule would therefore advertise
        // `auth-required: true` and stop working for anonymous cargo, which
        // is the exact failure the comment above says the derivation exists to
        // avoid. Whether the tier is readable anonymously is a grant question.
        None => svc
            .authorize_listing(
                &PackageId::registry_document(&registry, "_", "_"),
                &Identity::anonymous(),
                Action::SourceRead,
            )
            .await
            .is_err(),
    };
    if auth_required {
        resp["auth-required"] = serde_json::Value::Bool(true);
    }

    Ok(HttpResponse::Ok()
        .content_type("application/json")
        .json(resp))
}

/// Cargo sparse registry index entries.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/registry/{path}",
    tag = "proxy/cargo",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("path"     = String, Path, description = "Crate index path, e.g. se/rd/serde"),
    ),
    responses(
        (status = 200, description = "Sparse index entry (newline-delimited JSON)", body = ProtocolDocument, content_type = "text/plain"),
        (status = 404, description = "Crate not found in index"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/registry/{path:.*}")]
pub async fn cargo_registry_index(
    path: web::Path<(String, String)>,
    indexes: web::Data<CargoIndexMap>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    identity: AuthIdentity,
) -> Result<impl Responder, AppError> {
    let (registry, index_path) = path.into_inner();
    if !map.is_type(&registry, batlehub_core::entities::RegistryKind::Cargo) {
        return Err(AppError::not_found(format!(
            "unknown cargo registry '{registry}'"
        )));
    }

    let mode = mode_map.get(&registry);

    match mode {
        RegistryMode::Local => {
            serve_local_index(&local_svc, &registry, &index_path, &identity).await
        }
        RegistryMode::Hybrid => {
            match serve_local_index(&local_svc, &registry, &index_path, &identity).await {
                Err(e) if e.status == StatusCode::NOT_FOUND => {
                    proxy_upstream_index(svc, &indexes, &registry, &index_path, identity).await
                }
                other => other,
            }
        }
        RegistryMode::Proxy => {
            proxy_upstream_index(svc, &indexes, &registry, &index_path, identity).await
        }
    }
}

/// The crate name a sparse-index path addresses.
///
/// The layout is `{prefix1}/{prefix2}/{name}` for names of 4+ characters and
/// `{len}/{name}` for shorter ones, so the name is always the final component.
/// `splitn(3, '/')` keeps slashes inside the name intact — a name decoded from
/// `scope%2Fpkg` stays `scope/pkg` rather than being truncated to `pkg`.
fn crate_name_from_index_path(index_path: &str) -> &str {
    index_path.splitn(3, '/').last().unwrap_or(index_path)
}

async fn serve_local_index(
    local_svc: &LocalRegistryService,
    registry: &str,
    index_path: &str,
    identity: &batlehub_core::entities::Identity,
) -> Result<HttpResponse, AppError> {
    let mut name = super::helpers::local_crate_name(crate_name_from_index_path(index_path));
    let mut found = local_svc.get_index(registry, &name, identity).await;
    // The sparse path is always lowercase; a crate stored as `MyCrate` before
    // names were folded is looked up only once the folded name missed.
    if matches!(found, Err(CoreError::NotFound(_))) {
        let stored = super::helpers::local_crate_key(local_svc, registry, &name).await?;
        if stored != name {
            name = stored;
            found = local_svc.get_index(registry, &name, identity).await;
        }
    }
    match found {
        Ok(content) => Ok(HttpResponse::Ok()
            .content_type("text/plain; charset=utf-8")
            .body(content)),
        Err(CoreError::NotFound(_)) => Err(AppError::not_found(format!(
            "crate '{name}' not found in local registry"
        ))),
        Err(e) => Err(AppError::from(e)),
    }
}

/// Serve a crate's sparse-index entry from upstream, through `ProxyService`.
///
/// This route used to answer with a bare `reqwest` GET forwarded to the client:
/// no rule chain, no access event, no metadata cache. Blocked-version filtering
/// is why it moved, but the **authorisation** gap was the more serious finding
/// — a private cargo registry's crate names and versions were readable by
/// anyone who could reach the port. Both are closed by the same change, and a
/// client that was relying on the unauthenticated read will now get a `403`.
///
/// Blocked versions are marked `yanked` rather than dropped; see
/// `blocking::cargo`.
async fn proxy_upstream_index(
    svc: web::Data<Arc<ProxyService>>,
    indexes: &CargoIndexMap,
    registry: &str,
    index_path: &str,
    identity: AuthIdentity,
) -> Result<HttpResponse, AppError> {
    // The map is still the record of *whether* an index is configured; the URL
    // itself now lives on the registry client, which is what fetches it.
    if indexes.get(registry).is_none() {
        return Err(AppError::not_found("no cargo registry configured"));
    }
    let name = crate_name_from_index_path(index_path);
    proxy_document(
        svc,
        batlehub_core::entities::PackageId::listing(registry, name, "__index__"),
        identity,
        Action::ReleasesRead,
        batlehub_core::ports::DocumentKind::Versions,
        String::new(),
    )
    .await
}

/// The crates.io API's crate document, read from upstream (`postmortem tree --online`).
///
/// What postmortem reads per crate (issue #458), so a scan worker pointed
/// here through its `endpoints.crates` resolves through this instance's
/// authorisation and metadata cache rather than crates.io directly. A read
/// like the sparse index: `releases:read`, blocked versions marked `yanked`.
/// A local registry has no such document and answers `404`.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/api/v1/crates/{name}",
    tag = "proxy/cargo",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name"     = String, Path, description = "Crate name"),
    ),
    responses(
        (status = 200, description = "The upstream crate document", body = UpstreamDocument),
        (status = 400, description = "Invalid crate name"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry, local registry, or crate not found"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/api/v1/crates/{name}")]
pub async fn cargo_crate_info(
    path: web::Path<(String, String)>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
    svc: web::Data<Arc<ProxyService>>,
    identity: AuthIdentity,
) -> Result<impl Responder, AppError> {
    let (registry, name) = path.into_inner();
    require_cargo(&registry, &map)?;
    if mode_map.get(&registry) == RegistryMode::Local {
        return Err(AppError::not_found(format!(
            "registry '{registry}' has no upstream crate document"
        )));
    }
    batlehub_core::services::validate_package_name(&name).map_err(AppError::from)?;
    proxy_document(
        svc,
        PackageId::listing(&registry, &name, "__crate__"),
        identity,
        Action::ReleasesRead,
        batlehub_core::ports::DocumentKind::CRATE_INFO,
        String::new(),
    )
    .await
}

/// Download a `.crate` file for a specific version.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/{name}/{version}/download",
    tag = "proxy/cargo",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("name"     = String, Path, description = "Crate name"),
        ("version"  = String, Path, description = "Version"),
    ),
    responses(
        (status = 200, description = ".crate file stream", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Unknown registry"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/{name}/{version}/download")]
pub async fn download_crate(
    path: web::Path<(String, String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
    local_svc: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
) -> Result<impl Responder, AppError> {
    let (registry, name, version) = path.into_inner();
    require_cargo(&registry, &map)?;
    // A local crate is keyed by its lowercased name; an upstream keeps the
    // spelling the client sent.
    // cargo builds this URL from the index entry's own `name`, so a lowercase
    // request is a lowercase crate and needs no lookup; a mixed-case one may be
    // a crate stored as `MyCrate` before names were folded.
    let key_name = if mode_map.get(&registry) == RegistryMode::Proxy
        || name == super::helpers::local_crate_name(&name)
    {
        name.clone()
    } else {
        super::helpers::local_crate_key(&local_svc, &registry, &name).await?
    };

    let mut resp = serve_local_or_proxy_artifact(
        svc,
        local_svc,
        &mode_map,
        &registry,
        &key_name,
        &version,
        identity,
        LocalOrProxyArtifactOpts {
            artifact_suffix: "dl",
            local_content_type: "application/octet-stream",
            proxy_content_type: None,
            action: Action::SourceRead,
            check_prerelease: true,
            append_signature: true,
        },
    )
    .await?;
    // The route ends in `/download`, so a browser saving it writes a file called
    // `download`. cargo does not read this header; the console's link does.
    resp.headers_mut().insert(
        actix_web::http::header::CONTENT_DISPOSITION,
        crate::handlers::proxy::common::attachment_disposition(&format!("{name}-{version}.crate"))?,
    );
    Ok(resp)
}
