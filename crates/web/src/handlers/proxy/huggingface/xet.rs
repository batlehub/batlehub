//! The CAS half of the Xet read side (RFC 0058 §4.4, §5.4.2): this instance
//! answers `hf_xet` as `cas-server.xethub.hf.co` and the CDN would.
//!
//! `v2/reconstructions` carries the CAS token as `Authorization: Bearer`,
//! which the auth middleware leaves to this module (it is no instance
//! credential); a xorb URL carries it in the query, because `hf_xet` sends no
//! `Authorization` there. The root span logs the path and never the query
//! (§14 q33), and nothing here logs a request's query.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use actix_web::{
    body::SizedStream,
    get,
    http::{header, StatusCode},
    post, web, HttpRequest, HttpResponse,
};
use serde::Deserialize;

use batlehub_core::error::CoreError;
use batlehub_core::ports::XetHttpRange;
use batlehub_core::services::transfer_budget::REFUSAL_CODE;
use batlehub_core::services::{ProxyService, XetError};

use super::read::{fail_response, Fail};
use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::handlers::proxy::common::registry_public_base;
use crate::handlers::schemas::{ArtifactBytes, UpstreamDocument};

/// Whether `path` is a Xet CAS route of a huggingface registry (`kind_of`
/// names a registry's kind), or the telemetry route, whose bearer is a CAS
/// token the auth providers must not see. A host-routed request is matched
/// too: the host-routing middleware runs first and rewrites it to
/// `/proxy/{registry}/…`.
pub fn is_cas_path(
    path: &str,
    kind_of: impl FnOnce(&str) -> Option<batlehub_core::entities::RegistryKind>,
) -> bool {
    if path == TELEMETRY_PATH {
        return true;
    }
    let Some((registry, rest)) = path
        .strip_prefix("/proxy/")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let cas = rest == "v1/telemetry"
        || [
            "_xet/v2/reconstructions/",
            "_xet/v1/reconstructions/",
            "_xet/xorbs/",
        ]
        .iter()
        .any(|p| rest.starts_with(p));
    cas && kind_of(registry) == Some(batlehub_core::entities::RegistryKind::Huggingface)
}

/// The holder of the CAS token a Xet route carries (`Authorization: Bearer`
/// on a reconstruction, `?token=` on a xorb URL), refused when that user is
/// blocked; anonymous for no token or one this registry did not issue, which
/// the handler then refuses. A store error is anonymous too: the handler
/// reads the same row and fails on it.
pub async fn cas_identity(
    req: &HttpRequest,
) -> Result<batlehub_core::entities::Identity, AppError> {
    let anonymous = batlehub_core::entities::Identity::anonymous();
    let Some((registry, _)) = req
        .path()
        .strip_prefix("/proxy/")
        .and_then(|rest| rest.split_once('/'))
    else {
        return Ok(anonymous);
    };
    let bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().strip_prefix("Bearer "))
        .map(|t| t.trim().to_owned());
    let token = bearer.or_else(|| {
        form_urlencoded::parse(req.query_string().as_bytes())
            .find(|(k, _)| k == "token")
            .map(|(_, v)| v.into_owned())
    });
    let (Some(token), Some(svc)) = (token, req.app_data::<web::Data<Arc<ProxyService>>>()) else {
        return Ok(anonymous);
    };
    let Ok(Some(identity)) = svc.hf_cas_identity(registry, &token).await else {
        return Ok(anonymous);
    };
    crate::handlers::proxy::terraform::shared::reject_blocked_user(req, &identity).await?;
    Ok(identity)
}

/// Where `hf_xet` posts its transfer telemetry: the host root, because it
/// drops the CAS URL's path (`telemetry/mod.rs:168`).
const TELEMETRY_PATH: &str = "/v1/telemetry";
/// The largest telemetry document read before `413`.
const TELEMETRY_MAX_BYTES: usize = 64 * 1024;
/// Telemetry posts per client address per minute: the route has no registry
/// and so no registry's rate limit, and `hf_xet` never retries a refusal.
const TELEMETRY_PER_MINUTE: u32 = 120;

fn xet_fail(e: XetError) -> HttpResponse {
    let error = match e {
        XetError::Unauthorized(m) => AppError::unauthorized(m),
        XetError::Forbidden(m) => AppError::forbidden(m),
        XetError::Unsatisfiable => AppError::with_status(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "the range starts past the end",
        ),
        // `hf_xet` retries `503`, not `429` (§4.5).
        XetError::Core(CoreError::TransferBusy(m)) => {
            AppError::service_unavailable(m).coded(REFUSAL_CODE)
        }
        XetError::Core(e) => e.into(),
    };
    fail_response(Fail::App(error))
}

/// `bytes=S-E`, both ends given; `None` for no header, `Err` for any other
/// form, which `hf_xet` never sends.
fn closed_range(req: &HttpRequest) -> Result<Option<XetHttpRange>, XetError> {
    let Some(value) = req.headers().get(header::RANGE) else {
        return Ok(None);
    };
    let parsed = value
        .to_str()
        .ok()
        .and_then(|v| v.trim().strip_prefix("bytes="))
        .and_then(|v| v.split_once('-'))
        .and_then(|(s, e)| Some((s.trim().parse().ok()?, e.trim().parse().ok()?)));
    match parsed {
        Some((start, end)) if start <= end => Ok(Some(XetHttpRange { start, end })),
        _ => Err(XetError::Core(CoreError::InvalidInput(
            "Range must be `bytes=S-E`".to_owned(),
        ))),
    }
}

/// One block of a file's reconstruction, for the holder of a CAS token.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/_xet/v2/reconstructions/{file_hash}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("file_hash" = String, Path, description = "The file's Xet hash, 64 hex"),
    ),
    responses(
        (status = 200, description = "The reconstruction of the asked block, every xorb URL on this instance", body = UpstreamDocument),
        (status = 400, description = "A `Range` other than `bytes=S-E`"),
        (status = 401, description = "No CAS token, or an expired one"),
        (status = 403, description = "Out of the token's scope, refused by the registry's policy, or served over HTTP; never `404`, which pins the client to v1"),
        (status = 416, description = "The block starts past the end of the file"),
        (status = 503, description = "The commit's tree is being indexed; `Retry-After`"),
    ),
    security(("bearer_token" = [])),
)]
#[get("/proxy/{registry}/_xet/v2/reconstructions/{file_hash}")]
pub async fn hf_xet_reconstruction(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    identity: AuthIdentity,
    svc: web::Data<Arc<ProxyService>>,
) -> HttpResponse {
    let (registry, file_hash) = path.into_inner();
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let result = async {
        if token.is_empty() {
            return Err(XetError::Unauthorized(
                "send the CAS token of xet-read-token".to_owned(),
            ));
        }
        let range = closed_range(&req)?;
        let cas = format!("{}/_xet", registry_public_base(&req, &registry));
        let net = (identity.1.ip.clone(), identity.1.user_agent.clone());
        svc.hf_xet_reconstruction(&registry, &token, &file_hash, range, (&cas, net))
            .await
    };
    match result.await {
        Ok((doc, size)) => HttpResponse::Ok()
            .insert_header(("x-xet-file-size", size))
            .json(doc),
        Err(e) => xet_fail(e),
    }
}

/// The v1 reconstruction API: `404`, so `hf_xet` stays on v2.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/_xet/v1/reconstructions/{file_hash}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("file_hash" = String, Path, description = "The file's Xet hash"),
    ),
    responses((status = 404, description = "Only v2 is served")),
)]
#[get("/proxy/{registry}/_xet/v1/reconstructions/{file_hash}")]
pub async fn hf_xet_reconstruction_v1() -> HttpResponse {
    fail_response(Fail::App(AppError::not_found(
        "only v2/reconstructions is served here",
    )))
}

#[derive(Deserialize)]
pub struct XorbQuery {
    token: String,
    exp: i64,
    sig: String,
    /// The file whose verification a range of its final block waits for
    /// (I2); signed with the rest.
    #[serde(default)]
    file: String,
}

/// One xorb range a reconstruction handed out, from the range cache.
#[utoipa::path(
    get,
    path = "/proxy/{registry}/_xet/xorbs/{xorb}/{start}-{end}",
    tag = "proxy/huggingface",
    params(
        ("registry" = String, Path, description = "Registry name"),
        ("xorb" = String, Path, description = "The xorb's hash, 64 hex"),
        ("start" = u64, Path, description = "First byte of the range in the xorb"),
        ("end" = u64, Path, description = "Last byte of the range in the xorb"),
        ("token" = String, Query, description = "The CAS token"),
        ("exp" = i64, Query, description = "The URL's expiry, seconds"),
        ("sig" = String, Query, description = "This instance's signature of the URL"),
        ("file" = Option<String>, Query, description = "On a range of a file's final block: the file whose verification it waits for"),
    ),
    responses(
        (status = 206, description = "The range, every chunk checked; `Content-Range`", body = ArtifactBytes, content_type = "application/octet-stream"),
        (status = 403, description = "Not signed here, expired, or the upstream URL expired: ask the reconstruction again"),
        (status = 416, description = "`Range` outside the signed range"),
        (status = 502, description = "Upstream sent a malformed range (nothing was stored), or the file does not hash to its published SHA-256"),
        (status = 503, description = "The transfer budget is full, or the file is still being verified after 240 s; `Retry-After`"),
    ),
)]
#[get("/proxy/{registry}/_xet/xorbs/{xorb}/{start:[0-9]+}-{end:[0-9]+}")]
pub async fn hf_xet_xorb(
    req: HttpRequest,
    path: web::Path<(String, String, u64, u64)>,
    query: web::Query<XorbQuery>,
    svc: web::Data<Arc<ProxyService>>,
) -> HttpResponse {
    let (registry, xorb, start, end) = path.into_inner();
    let q = query.into_inner();
    let result = async {
        let asked = closed_range(&req)?;
        let signed = XetHttpRange { start, end };
        svc.hf_xet_xorb(
            &registry,
            (&xorb, signed),
            (&q.token, q.exp, &q.sig, &q.file),
            asked,
        )
        .await
    };
    match result.await {
        Ok((stream, r)) => HttpResponse::PartialContent()
            .insert_header((
                header::CONTENT_RANGE,
                format!("bytes {}-{}/*", r.start, r.end),
            ))
            .content_type("application/octet-stream")
            .body(SizedStream::new(r.length(), stream)),
        Err(e) => xet_fail(e),
    }
}

/// Telemetry posts per client per minute, bounded like the auth middleware's
/// `RejectionThrottle`: expired windows are swept at most once a second past
/// [`Self::SWEEP_AT`] clients, and past [`Self::MAX_TRACKED`] a new client is
/// admitted untracked, so an address spray costs no memory and no O(n) scan
/// per post. Process-wide: the actix factory runs per worker.
#[derive(Default)]
struct TelemetryThrottle {
    seen: std::sync::Mutex<TelemetryWindows>,
}

/// Per client, when its window started and the posts in it; and when the
/// table was last swept.
#[derive(Default)]
struct TelemetryWindows(HashMap<String, (Instant, u32)>, Option<Instant>);

impl TelemetryThrottle {
    const WINDOW: Duration = Duration::from_secs(60);
    const SWEEP_AT: usize = 10_000;
    const SWEEP_EVERY: Duration = Duration::from_secs(1);
    const MAX_TRACKED: usize = 100_000;

    /// Count one post from `client`; `false` above the per-minute ceiling.
    fn admit(&self, client: &str, now: Instant) -> bool {
        let key = telemetry_key(client);
        let mut guard = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let TelemetryWindows(windows, swept_at) = &mut *guard;
        if let Some((start, count)) = windows.get_mut(&key) {
            if now.duration_since(*start) >= Self::WINDOW {
                *start = now;
                *count = 0;
            }
            *count += 1;
            return *count <= TELEMETRY_PER_MINUTE;
        }
        if windows.len() >= Self::SWEEP_AT
            && swept_at.is_none_or(|t| now.duration_since(t) >= Self::SWEEP_EVERY)
        {
            windows.retain(|_, (start, _)| now.duration_since(*start) < Self::WINDOW);
            *swept_at = Some(now);
        }
        if windows.len() < Self::MAX_TRACKED {
            windows.insert(key, (now, 1));
        }
        true
    }
}

/// An IPv6 client counts by its /64, which one host holds whole.
fn telemetry_key(client: &str) -> String {
    match client.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(v6)) => {
            let net = u128::from(v6) & !((1u128 << 64) - 1);
            format!("{}/64", std::net::Ipv6Addr::from(net))
        }
        _ => client.to_owned(),
    }
}

fn telemetry_allowed(client: &str) -> bool {
    static THROTTLE: std::sync::OnceLock<TelemetryThrottle> = std::sync::OnceLock::new();
    THROTTLE
        .get_or_init(TelemetryThrottle::default)
        .admit(client, Instant::now())
}

async fn telemetry(req: &HttpRequest, mut body: web::Payload, svc: &ProxyService) -> HttpResponse {
    use futures::StreamExt;
    // Registered only when a huggingface registry exists: read at request
    // time, so a reload that adds or removes one is followed.
    if svc.hot.read().await.huggingface.is_empty() {
        return fail_response(Fail::App(AppError::not_found("no such route")));
    }
    let client = crate::extractors::caller_net(req).ip.unwrap_or_default();
    if !telemetry_allowed(&client) {
        return fail_response(Fail::App(AppError::with_status(
            StatusCode::TOO_MANY_REQUESTS,
            "too many telemetry posts from this address",
        )));
    }
    // Read and dropped: the document names the client's transfers, and
    // nothing here keeps or forwards it (the RFC 0043 beacon rule).
    let mut read = 0usize;
    while let Some(chunk) = body.next().await {
        let Ok(chunk) = chunk else {
            return fail_response(Fail::App(AppError::bad_request("unreadable body")));
        };
        read += chunk.len();
        if read > TELEMETRY_MAX_BYTES {
            return fail_response(Fail::App(AppError::with_status(
                StatusCode::PAYLOAD_TOO_LARGE,
                "a telemetry document is at most 64 KiB",
            )));
        }
    }
    HttpResponse::NoContent().finish()
}

/// `hf_xet`'s transfer telemetry, at the host root: absorbed, forwarded
/// nowhere.
#[utoipa::path(
    post,
    path = "/v1/telemetry",
    tag = "proxy/huggingface",
    request_body(content = String, content_type = "application/json", description = "Discarded unread, at most 64 KiB"),
    responses(
        (status = 204, description = "Absorbed: nothing stored, nothing forwarded"),
        (status = 404, description = "No huggingface registry is configured"),
        (status = 413, description = "Above 64 KiB"),
        (status = 429, description = "Too many posts from this address"),
    ),
)]
#[post("/v1/telemetry")]
pub async fn hf_xet_telemetry(
    req: HttpRequest,
    body: web::Payload,
    svc: web::Data<Arc<ProxyService>>,
) -> HttpResponse {
    telemetry(&req, body, &svc).await
}

/// [`hf_xet_telemetry`] as a registry host sends it: the host-routing
/// middleware rewrites the host root to the registry's path.
#[utoipa::path(
    post,
    path = "/proxy/{registry}/v1/telemetry",
    tag = "proxy/huggingface",
    params(("registry" = String, Path, description = "Registry name")),
    request_body(content = String, content_type = "application/json", description = "Discarded unread, at most 64 KiB"),
    responses(
        (status = 204, description = "Absorbed: nothing stored, nothing forwarded"),
        (status = 404, description = "No huggingface registry is configured"),
        (status = 413, description = "Above 64 KiB"),
        (status = 429, description = "Too many posts from this address"),
    ),
)]
#[post("/proxy/{registry}/v1/telemetry")]
pub async fn hf_xet_telemetry_routed(
    req: HttpRequest,
    body: web::Payload,
    svc: web::Data<Arc<ProxyService>>,
) -> HttpResponse {
    telemetry(&req, body, &svc).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_telemetry_throttle_counts_an_ipv6_64_as_one_client_and_stays_bounded() {
        let throttle = TelemetryThrottle::default();
        let now = Instant::now();
        for i in 0..TELEMETRY_PER_MINUTE {
            assert!(throttle.admit(&format!("2001:db8::{i:x}"), now));
        }
        assert!(!throttle.admit("2001:db8::ffff:1", now), "same /64");
        assert!(throttle.admit("2001:db8:0:1::1", now), "another /64");
        let later = now + TelemetryThrottle::WINDOW;
        assert!(throttle.admit("2001:db8::1", later), "a new window");

        for i in 0..TelemetryThrottle::MAX_TRACKED + 10 {
            throttle.admit(
                &format!("10.{}.{}.{}", i >> 16, (i >> 8) & 255, i & 255),
                now,
            );
        }
        let tracked = throttle.seen.lock().unwrap().0.len();
        assert_eq!(tracked, TelemetryThrottle::MAX_TRACKED);
        let swept = later + TelemetryThrottle::SWEEP_EVERY;
        throttle.admit("192.0.2.1", swept);
        assert!(
            throttle.seen.lock().unwrap().0.len() <= 2,
            "expired windows swept"
        );
    }

    #[test]
    fn only_a_huggingface_registry_s_xet_routes_are_cas_paths() {
        use batlehub_core::entities::RegistryKind;
        let hf = |r: &str| (r == "hf").then_some(RegistryKind::Huggingface);
        assert!(is_cas_path("/proxy/hf/_xet/v2/reconstructions/ab", hf));
        assert!(is_cas_path("/proxy/hf/_xet/v1/reconstructions/ab", hf));
        assert!(is_cas_path("/proxy/hf/_xet/xorbs/ab/0-9", hf));
        assert!(is_cas_path("/v1/telemetry", hf));
        assert!(is_cas_path("/proxy/hf/v1/telemetry", hf));
        assert!(!is_cas_path("/v1/telemetry/x", hf));
        assert!(!is_cas_path("/proxy/hf/api/models/_xet/x", hf));
        assert!(!is_cas_path("/proxy/hf/_xet/m/resolve/main/f", hf));
        assert!(!is_cas_path("/proxy/_xet/x", hf));
        assert!(!is_cas_path("/api/v1/_xet/", hf));
        assert!(!is_cas_path("/proxy/gl/_xet/xorbs/ab/0-9", |_| {
            Some(RegistryKind::Gitlab)
        }));
    }
}
