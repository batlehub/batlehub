pub mod access_check;
pub mod audit;
pub mod authz_explain;
pub mod authz_shadow;
pub mod bulk;
pub mod config;
pub mod explore;
pub mod exposure;
pub mod flags;
pub mod gdpr;
pub mod git;
pub mod governance;
pub mod health;
pub mod instance_security;
pub mod notification;
pub mod ops;
pub mod orgs;
pub mod packages;
pub mod registries;
pub mod retention;
pub mod sbom;
pub mod stats;
pub mod stats_history;
pub mod tombstones;
pub mod visibility;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use actix_web::web;

use crate::{error::AppError, extractors::AuthIdentity};
use batlehub_core::entities::Role;

// `require_admin` is **deleted**, not deprecated.
//
// It guarded 98 call sites across 28 files — the whole of RFC 0015 §4.2's
// deferred *"control surfaces stay `role:admin`"* — and every one of them now
// asks [`require_verb`] instead. Leaving the helper behind would leave the
// second authorization model behind with it, one `use` away from the next
// handler that needs a gate and reaches for the familiar name.
//
// A role still decides all of this. It decides it **inside** the engine, where
// `role:admin` is one of §4.3's five subject forms and §10 rule 5 grants it every
// control verb — which is why an administrator's reach is unchanged and the
// verbs are now delegable one at a time.

/// A control-surface verb, resolved by the engine (RFC 0015 §4.2).
///
/// This is what replaces the role check on the endpoints §4.2 deferred. The
/// difference is not the answer — §10 rule 5 grants every control verb to
/// `role:admin`, so an administrator reaches exactly what they reached before —
/// it is **who decides**. A handler asserting `identity.role != Admin` is a
/// second authorization model beside the engine, and one that silently overrides
/// it: a grant naming somebody else resolved to *allow* and was then refused by
/// a role check the operator never wrote.
///
/// `registry` is `Some` for a control endpoint scoped to one registry and `None`
/// for the dozen that name none — config, health, the notification wiring, the
/// block lists, the diagnostics. Those resolve against the instance tier, which
/// exists for exactly this reason (§4.1).
///
/// Fails closed on a registry with no configured hierarchy; see
/// [`authorize_control`](batlehub_core::services::authz::authorize_control) for
/// why that differs from the read path.
pub(crate) async fn require_verb(
    identity: &AuthIdentity,
    action: batlehub_core::entities::Action,
    registry: Option<&str>,
    hot: &batlehub_core::services::hot_config::HotConfigLock,
) -> Result<(), AppError> {
    batlehub_core::services::authz::authorize_control(hot, registry, &identity.0, action)
        .await
        .map_err(|_| {
            AppError::forbidden(format!("this endpoint requires the '{action}' permission"))
        })
}

/// [`require_verb`] at `registry`, or else membership of the group that owns
/// the team namespace covering `package` there.
///
/// An unclaimed package admits nobody by membership: without the verb it is
/// refused.
pub(crate) async fn require_verb_or_namespace_member(
    identity: &AuthIdentity,
    action: batlehub_core::entities::Action,
    registry: &str,
    package: &str,
    store: &dyn batlehub_core::ports::TeamNamespacePort,
    hot: &batlehub_core::services::hot_config::HotConfigLock,
) -> Result<(), AppError> {
    if require_verb(identity, action, Some(registry), hot)
        .await
        .is_ok()
    {
        return Ok(());
    }
    require_authenticated(identity)?;
    // RFC 0015-bis: membership is the organisation's, any role.
    if let Some(orgs) = batlehub_core::services::organisation::org_store(hot).await {
        let ns = batlehub_core::services::organisation::attached_namespace(hot, registry, package)
            .await
            .map_err(AppError::from)?;
        return match ns {
            Some(ns) => {
                let members = orgs.members(&ns.slug).await.map_err(AppError::from)?;
                if batlehub_core::entities::roles_of(&members, &identity.0).is_some() {
                    Ok(())
                } else {
                    Err(AppError::forbidden(format!(
                        "'{}' belongs to an organisation you are not a member of",
                        ns.prefix
                    )))
                }
            }
            None => Err(AppError::forbidden(format!(
                "this endpoint requires the '{action}' permission"
            ))),
        };
    }
    match store
        .find_namespace(registry, package)
        .await
        .map_err(AppError::from)?
    {
        Some(ns) if ns.has_member(&identity.0) => Ok(()),
        Some(ns) => Err(AppError::forbidden(format!(
            "package namespace '{}' is owned by group '{}'; you are not a member",
            ns.prefix, ns.group_id
        ))),
        None => Err(AppError::forbidden(format!(
            "this endpoint requires the '{action}' permission"
        ))),
    }
}

/// `action` at the package's own resource (RFC 0015-bis §4.4): the whole
/// resolution path, organisation role nodes and stored package grants included,
/// so an org owner (who holds `owners:write` at namespace tier) passes and a
/// registry-tier grant still does. A registry with no hierarchy falls back to
/// [`require_verb`], which fails closed.
pub(crate) async fn require_verb_at_package(
    identity: &AuthIdentity,
    action: batlehub_core::entities::Action,
    registry: &str,
    package: &str,
    hot: &batlehub_core::services::hot_config::HotConfigLock,
) -> Result<(), AppError> {
    let grants = hot.read().await.grants.get(registry).cloned();
    let Some(grants) = grants else {
        return require_verb(identity, action, Some(registry), hot).await;
    };
    let path = batlehub_core::services::authz::resolution_path_for_coordinate(
        hot,
        &grants,
        &batlehub_core::entities::PackageId::new(registry, package, ""),
    )
    .await
    .map_err(AppError::from)?;
    let subject = batlehub_core::entities::Subject::Identity(identity.0.clone());
    if batlehub_core::entities::resolve(&path, &subject).holds(action) {
        Ok(())
    } else {
        Err(AppError::forbidden(format!(
            "this endpoint requires the '{action}' permission on '{package}'"
        )))
    }
}

/// RFC 9745: `Deprecation` is a structured-field Date, `@<unix seconds>`. This
/// is 2026-12-04T00:00:00Z, the date of RFC 0015-bis, from which these routes
/// are deprecated (a past date means "already deprecated"). No `Sunset`: the
/// RFC names the removal as "the next minor", not a date.
pub(crate) const NAMESPACE_ROUTES_DEPRECATED: &str = "@1796342400";

/// RFC 0015-bis §13: the namespace-claim routes answer for one more minor.
pub(crate) fn deprecated() -> actix_web::middleware::DefaultHeaders {
    actix_web::middleware::DefaultHeaders::new()
        .add(("Deprecation", NAMESPACE_ROUTES_DEPRECATED))
        .add(("Link", "</api/v1/orgs>; rel=\"successor-version\""))
}

/// RFC 0015-bis: the organisation service, when this deployment runs
/// organisations (`hot.org_store`). The deprecated claim routes then write the
/// org tables, the ones the write gate reads; a deployment without one keeps
/// the old claim store. A store with no service registered is a wiring fault,
/// answered `500` rather than a write the gate would never read.
pub(crate) async fn org_service(
    hot: &batlehub_core::services::hot_config::HotConfigLock,
    svc: Option<&web::Data<Arc<batlehub_core::services::organisation::OrgService>>>,
) -> Result<Option<Arc<batlehub_core::services::organisation::OrgService>>, AppError> {
    if batlehub_core::services::organisation::org_store(hot)
        .await
        .is_none()
    {
        return Ok(None);
    }
    svc.map(|s| Some(Arc::clone(s.get_ref())))
        .ok_or_else(|| AppError::internal("organisation store without its service"))
}

/// What the core needs to know about a registry to attach a namespace on it.
pub(crate) fn registry_facts(
    registry: &str,
    map: &crate::RegistryMap,
    modes: &crate::RegistryModeMap,
) -> Result<batlehub_core::services::organisation::RegistryFacts, AppError> {
    let kind = map
        .type_of(registry)
        .ok_or_else(|| AppError::not_found(format!("unknown registry '{registry}'")))?;
    Ok(batlehub_core::services::organisation::RegistryFacts {
        kind,
        local_mode: !matches!(
            modes.get(registry),
            batlehub_config::schema::RegistryMode::Proxy
        ),
    })
}

/// Reject anonymous callers, without requiring any control verb. Shared by handlers that only need "authenticated at all" —
/// e.g. deb/rpm repo publish, per-artifact SBOM reads.
pub(crate) fn require_authenticated(identity: &AuthIdentity) -> Result<(), AppError> {
    if identity.role == Role::Anonymous {
        // A credential answers it; only `/proxy/…` turns that into a challenge.
        Err(AppError {
            credential: true,
            ..AppError::forbidden("authentication required")
        })
    } else {
        Ok(())
    }
}

pub(super) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
