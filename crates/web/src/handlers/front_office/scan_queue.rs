//! `POST /api/v1/packages/scans/batch`: queue the first-sight scans of up to
//! 50 exact versions, so a lockfile's pins are scanned before the install asks
//! for them (`batlehub-cli check --queue-scans`).
//!
//! A sibling of `access/batch` rather than a flag on it: that one is read-only
//! by contract (cached metadata, nothing written, RFC 0040 T2b), this one
//! resolves upstream and writes a hold and a job.

use std::sync::Arc;

use actix_web::{post, web, Responder};
use batlehub_core::{
    entities::{Action, PackageId},
    rules::{RuleContext, RuleDecision},
    services::{authz, verdict::coordinate_key, ProxyService},
};
use futures::StreamExt;
use serde::Serialize;
use utoipa::ToSchema;

use super::packages::{charge, AccessBatchItem, AccessBatchRequest, MAX_ACCESS_BATCH};
use crate::{error::AppError, extractors::AuthIdentity};

/// How long one batch may take; an item not answered by then is an `error`.
const DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);
/// Upstream resolutions in flight at once for one batch.
const IN_FLIGHT: usize = 8;

/// What was done for one coordinate.
#[derive(Debug, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScanQueueOutcome {
    /// First sight: a `SCAN_PENDING` hold and a `FirstSeen` job were written.
    Queued,
    /// A verdict already exists (pending or decided); nothing was written.
    AlreadyKnown,
    /// The registry has no security profile, so a download is not held.
    NotGated,
    /// The caller could not download it, or a rule ahead of the verdict gate
    /// refuses it (block list, allowlist); also an unknown registry.
    Refused,
    /// Invalid coordinate, or upstream did not resolve it.
    Error,
}

#[derive(Serialize, ToSchema)]
pub struct ScanQueueAnswer {
    pub registry: String,
    pub name: String,
    pub version: String,
    pub outcome: ScanQueueOutcome,
    pub detail: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct ScanQueueResponse {
    /// In request order.
    pub items: Vec<ScanQueueAnswer>,
}

/// Queue the first-sight security scans of up to 50 versions, as a download
/// of each would — and only for a caller who could download it. Writes the
/// same `SCAN_PENDING` hold and `FirstSeen` job the download's first sight
/// does; fetches no artifact and caches nothing. A version with a verdict is
/// left alone. Each item is charged to the caller's rate-limit bucket of its
/// registry, as the download would be.
#[utoipa::path(
    post,
    path = "/api/v1/packages/scans/batch",
    tag = "front-office",
    request_body = AccessBatchRequest,
    responses(
        (status = 200, description = "One answer per item, in request order", body = ScanQueueResponse),
        (status = 400, description = "More than 50 items"),
        (status = 429, description = "An item exceeded its registry's rate limit"),
    ),
    security(("bearer_token" = [])),
)]
#[post("/api/v1/packages/scans/batch")]
pub async fn queue_scans_batch(
    req: actix_web::HttpRequest,
    body: web::Json<AccessBatchRequest>,
    identity: AuthIdentity,
    proxy_svc: web::Data<Arc<ProxyService>>,
    rate_limit: Option<web::Data<Arc<crate::RateLimitService>>>,
) -> Result<impl Responder, AppError> {
    let items = body.into_inner().items;
    if items.len() > MAX_ACCESS_BATCH {
        return Err(AppError::bad_request(format!(
            "at most {MAX_ACCESS_BATCH} items per batch, got {}",
            items.len()
        )));
    }
    if let Some(rl) = &rate_limit {
        charge(rl, &req, &identity, &items).await?;
    }
    let deadline = tokio::time::Instant::now() + DEADLINE;
    let svc = proxy_svc.get_ref();
    let answers = futures::stream::iter(items)
        .map(|item| async {
            let (outcome, detail) =
                match tokio::time::timeout_at(deadline, queue_one(svc, &identity, &item)).await {
                    Ok(r) => r,
                    Err(_) => (ScanQueueOutcome::Error, Some("not answered in time".into())),
                };
            ScanQueueAnswer {
                registry: item.registry,
                name: item.name,
                version: item.version,
                outcome,
                detail,
            }
        })
        .buffered(IN_FLIGHT)
        .collect::<Vec<_>>()
        .await;
    Ok(web::Json(ScanQueueResponse { items: answers }))
}

async fn queue_one(
    svc: &ProxyService,
    identity: &AuthIdentity,
    item: &AccessBatchItem,
) -> (ScanQueueOutcome, Option<String>) {
    use ScanQueueOutcome::*;
    if let Err(e) = batlehub_core::services::validate_coordinate(&item.name, &item.version, None) {
        return (Error, Some(e.to_string()));
    }
    let requested = PackageId::new(&item.registry, &item.name, &item.version);
    // Grants before anything can dial upstream, as `ProxyService::handle`:
    // the ref and metadata resolutions below spend the shared upstream budget.
    if let Err(e) = may_download(svc, identity, &requested).await {
        return (Refused, Some(e));
    }
    let (client, gated, verdicts) = {
        let hot = svc.hot.read().await;
        (
            hot.registries.get(&item.registry).cloned(),
            hot.security.contains_key(&item.registry) && hot.scan_queue.is_some(),
            hot.verdicts.clone(),
        )
    };
    let Some(client) = client else {
        // As a forbidden registry reads, so the answer is no existence oracle.
        return (Refused, Some(format!("{requested}: access denied")));
    };
    let (true, Some(verdicts)) = (gated, verdicts) else {
        return (NotGated, None);
    };
    if let Err(e) = batlehub_core::services::reject_url_delimiters(
        client.registry_type(),
        &item.name,
        &item.version,
        None,
    ) {
        return (Error, Some(e.to_string()));
    }
    // A forge ref's verdict is keyed on its commit (RFC 0019 phase 2).
    let pkg = match crate::handlers::security::resolve_ref_for(svc, &requested).await {
        Some(r) => PackageId::new(&item.registry, &item.name, &r.sha),
        None => requested,
    };
    if let Err(e) = may_download(svc, identity, &pkg).await {
        return (Refused, Some(e));
    }
    match verdicts.get(&pkg).await {
        Ok(Some(_)) => return (AlreadyKnown, None),
        Ok(None) => {}
        Err(e) => return (Error, Some(e.to_string())),
    }
    let mut meta = match svc.cached_metadata_for(&pkg).await {
        Some(m) => m,
        None => match client.resolve_metadata_for_scan(&pkg).await {
            Ok(m) => m,
            Err(e) => return (Error, Some(e.to_string())),
        },
    };
    meta.id.role = pkg.role;
    // The download's own rule chain, so a version a rule ahead of the verdict
    // gate refuses (block list, allowlist) gets no hold, as on a download;
    // the gate's first sight writes the hold and the `FirstSeen` job.
    let policy = authz::policy_in(&*svc.hot.read().await, &pkg.registry, &pkg.name);
    let Some(policy) = policy else {
        return (NotGated, None);
    };
    let ctx = RuleContext {
        identity: &identity.0,
        package: &meta,
        action: Action::ReleasesRead,
        cache_entry: None,
        requested_version: Some(&pkg.version),
    };
    let (decision, _) = authz::evaluate_chain(&svc.hot, &policy.rules, &meta.id, &ctx).await;
    match (verdicts.get(&coordinate_key(&meta.id)).await, decision) {
        (Ok(Some(_)), _) => (Queued, None),
        (Ok(None), RuleDecision::Deny { reason }) => (Refused, Some(reason)),
        (Ok(None), RuleDecision::Allow) => (NotGated, None),
        (Err(e), _) => (Error, Some(e.to_string())),
    }
}

/// What a download of `pkg` needs before its resolve: the grant and the
/// allowlist's name half.
async fn may_download(
    svc: &ProxyService,
    identity: &AuthIdentity,
    pkg: &PackageId,
) -> Result<(), String> {
    authz::authorize_grants_public(&svc.hot, pkg, &identity.0, Action::ReleasesRead)
        .await
        .map_err(|e| e.to_string())?;
    let policy = authz::policy_in(&*svc.hot.read().await, &pkg.registry, &pkg.name);
    authz::judge_name_in(policy.as_deref(), pkg, &identity.0, Action::ReleasesRead)
        .map_err(|e| e.to_string())
}
