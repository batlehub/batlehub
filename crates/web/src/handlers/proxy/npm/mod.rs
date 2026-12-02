use std::sync::Arc;

use actix_web::{get, post, web, HttpRequest, HttpResponse, Responder};

use batlehub_core::{
    entities::PackageId,
    services::{LocalRegistryService, ProxyService},
};

use super::common::{
    proxy_stream, registry_public_base, serve_local_or_proxy_artifact,
    serve_local_or_proxy_document, serve_local_or_proxy_json, LocalOrProxyArtifactOpts,
};
use crate::{error::AppError, extractors::AuthIdentity, RegistryMap, RegistryModeMap, UpstreamMap};

pub mod cli;
pub mod read;
pub mod write;

pub use cli::{npm_dist_tag_add, npm_dist_tag_remove, npm_dist_tags, npm_ping, npm_whoami};
pub use read::{
    audit_bulk, audit_bulk_legacy, audit_quick, audit_quick_legacy, download_scoped_tarball_file,
    download_tarball, download_tarball_file, get_packument, get_version,
};
pub use write::npm_publish;

/// The npm-shaped `{name}` / `{name}/{version}` metadata routes are shared with
/// cargo, which addresses packages the same way.
///
/// **Not** `openvsx`, which this used to accept: an extension registry answered
/// the npm packument route with an npm-shaped document that no VS Code client
/// reads, and it shadowed nothing useful. Extensions have their own surface —
/// the VS Code gallery and the OpenVSX API in `handlers/proxy/vsx/`.
pub(crate) fn require_npm_or_cargo(
    registry: &str,
    map: &crate::RegistryMap,
) -> Result<(), crate::error::AppError> {
    match map.type_of(registry) {
        Some(batlehub_core::entities::RegistryKind::Npm)
        | Some(batlehub_core::entities::RegistryKind::Cargo) => Ok(()),
        Some(_) => Err(crate::error::AppError::not_found(format!(
            "registry '{registry}' is not an npm or cargo registry"
        ))),
        None => Err(crate::error::AppError::not_found(format!(
            "unknown registry '{registry}'"
        ))),
    }
}

pub(crate) fn require_npm(
    registry: &str,
    map: &crate::RegistryMap,
) -> Result<(), crate::error::AppError> {
    match map.type_of(registry) {
        Some(batlehub_core::entities::RegistryKind::Npm) => Ok(()),
        Some(_) => Err(crate::error::AppError::not_found(format!(
            "registry '{registry}' is not an npm registry"
        ))),
        None => Err(crate::error::AppError::not_found(format!(
            "unknown registry '{registry}'"
        ))),
    }
}
