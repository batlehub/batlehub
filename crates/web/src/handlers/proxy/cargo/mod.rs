use std::sync::Arc;

use actix_web::{delete, get, put, web, HttpRequest, HttpResponse, Responder};
use bytes::{Buf, Bytes};
use sha2::{Digest, Sha256};

use batlehub_config::schema::RegistryMode;
use batlehub_core::{
    entities::{CargoDep, CargoIndexEntry},
    error::CoreError,
    services::{LocalRegistryService, ProxyService, PublishRequest},
};

use super::common::{
    collect_payload, extract_signature_headers, proxy_document, registry_public_base,
    require_local_mode, serve_local_or_proxy_artifact, ArtifactSignature, LocalOrProxyArtifactOpts,
};
use crate::{
    error::AppError, extractors::AuthIdentity, services::NotificationService, CargoIndexMap,
    RegistryMap, RegistryModeMap,
};
use batlehub_core::entities::NotificationEventType;

pub(super) fn require_cargo(registry: &str, map: &RegistryMap) -> Result<(), AppError> {
    match map.type_of(registry) {
        Some(batlehub_core::entities::RegistryKind::Cargo) => Ok(()),
        Some(_) => Err(AppError::not_found(format!(
            "registry '{registry}' is not a cargo registry"
        ))),
        None => Err(AppError::not_found(format!(
            "unknown registry '{registry}'"
        ))),
    }
}

pub mod helpers;
pub mod index;
pub mod ownership;
pub mod publish;

pub use helpers::CargoIndexProxy;
pub use index::{cargo_crate_info, cargo_registry_config, cargo_registry_index, download_crate};
pub use ownership::{cargo_add_owners, cargo_owners, cargo_remove_owners};
pub use publish::{cargo_publish, cargo_unyank, cargo_yank};
