use std::sync::Arc;

use actix_web::{get, web, Responder};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use batlehub_core::{
    entities::{ExploreFilter, ExploreSortBy, PackageFilter, PackageSource, PackageStatus},
    services::{AdminService, LocalRegistryService, ProxyService},
};

use crate::{error::AppError, extractors::AuthIdentity};

pub mod detail;
pub mod fetch;
pub mod image;
pub mod integrity;
pub mod list;
pub mod readme;
pub mod refs;
pub mod stats;

pub use detail::{
    explore_package_detail, ExplorePackageDetailResponse, ExploreVersionDto, FirewallDto, GateDto,
    PackageDetailPath, SbomDto,
};
pub use fetch::{explore_fetch_version, FetchOfferDto, FetchPath, FetchResponse};
pub use image::{explore_readme_image, ReadmeImagePath};
pub use list::{explore_packages, ExploreEntryDto, ExplorePackageListResponse, ExploreQuery};
pub use readme::{explore_package_readme, ReadmePath, ReadmeQuery, ReadmeResponse};
pub use refs::{explore_forge_refs, ForgeRefDto, ForgeRefsResponse};
pub use stats::{
    explore_registry_stats, explore_upstream_search, ExploreRegistryStatsResponse, RegistryStatDto,
    UpstreamPackageDto, UpstreamSearchQuery, UpstreamSearchResponse, MAX_UPSTREAM_SEARCH_LIMIT,
};

/// Drop the rows whose package this caller may not read, per registry.
///
/// The SQL viewer filters on package `visibility` only; a namespace seal or a
/// grant hierarchy lives in config, so it is applied here with the same read set
/// the download funnel uses. A registry whose read set cannot be resolved drops
/// its rows: an unknown answer must not list what it could not check.
pub(crate) async fn retain_readable<T>(
    local_svc: &LocalRegistryService,
    identity: &batlehub_core::entities::Identity,
    items: &mut Vec<T>,
    key: impl Fn(&T) -> (&str, &str),
    verb: batlehub_core::entities::Action,
) {
    use batlehub_core::services::authz::filter::Readable;
    let mut sets: std::collections::HashMap<String, Option<Readable>> = Default::default();
    for item in items.iter() {
        let (registry, _) = key(item);
        if !sets.contains_key(registry) {
            let set = local_svc
                .readable_set_for(registry, identity, verb)
                .await
                .ok();
            sets.insert(registry.to_owned(), set);
        }
    }
    items.retain(|item| {
        let (registry, name) = key(item);
        sets.get(registry)
            .and_then(Option::as_ref)
            .is_some_and(|set| set.contains(name))
    });
}

/// The grant tier's per-package gate for `registries`, as the scopes a listing
/// query applies itself (TD-0007 M1): the page is then cut from readable rows,
/// and its total counts nothing a seal hides. A registry whose set cannot be
/// built gets a scope that admits nothing, as `retain_readable` drops it.
pub(crate) async fn readable_scopes<'a>(
    local_svc: &LocalRegistryService,
    identity: &batlehub_core::entities::Identity,
    registries: impl IntoIterator<Item = &'a str>,
    verb: batlehub_core::entities::Action,
) -> Vec<batlehub_core::entities::ReadableScope> {
    let mut scopes = Vec::new();
    for registry in registries {
        match local_svc.readable_set_for(registry, identity, verb).await {
            Ok(set) => scopes.extend(set.scope(registry)),
            Err(_) => scopes.push(batlehub_core::entities::ReadableScope::nothing(registry)),
        }
    }
    scopes
}

pub fn format_dt(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339()
}

/// Order two version strings newest-first.
///
/// Re-exported from `batlehub_core::services::version_order` rather than
/// defined here: `proxy::discovery::capped` *truncates* an upstream version
/// list, and a list this sorts one way and that cuts the other way loses the
/// rows this calls newest. One function, so the two cannot drift.
pub use batlehub_core::services::newest_first;

// The catalog's page size is `[limits].packages_per_page`; an unconfigured
// server answers with `batlehub_core::services::hot_config::DEFAULT_PACKAGES_PER_PAGE`.
