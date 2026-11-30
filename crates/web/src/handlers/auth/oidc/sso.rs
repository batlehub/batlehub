use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use actix_web::{get, post, web, HttpRequest, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use batlehub_adapters::auth::{random_urlsafe, OidcSsoFlow, PkceChallenge};
use batlehub_core::entities::{AccessAction, AccessEvent, AccessResult, CallerNet, Role};
use batlehub_core::ports::{LoginState, LoginStateStore};
use batlehub_core::services::AdminService;

use super::{spa_error_redirect, url_encode, CallbackQuery, LoginQuery};
use crate::error::AppError;
use crate::extractors::caller_net;
use crate::handlers::schemas::{OkResponse, ProtocolDocument};

/// How long a started login stays redeemable.
///
/// Long enough for a human to authenticate, re-enter a password manager and
/// clear an MFA prompt; short enough that an abandoned login is not sitting in
/// the table an hour later. The identity provider's own code lifetime is
/// typically shorter still (60 s for many), so this is the outer bound, not the
/// operative one.
const LOGIN_STATE_TTL_SECS: u32 = 600;

/// Longest caller-supplied `state` a started login will carry back.
///
/// `GET /api/v1/auth/oidc/login` is unauthenticated by necessity — it is the
/// first request of a sign-in — and it writes a row that lives for
/// [`LOGIN_STATE_TTL_SECS`] with the caller's `state` stored verbatim. Nothing
/// throttles the route: `RateLimitMiddleware` only buckets `/proxy/{registry}/…`
/// and [`RefreshRateLimiter`] guards the refresh endpoint alone. Without a cap,
/// one unauthenticated client can write megabyte rows as fast as it can issue
/// requests and fill the table (and the in-memory store) with entries the prune
/// task cannot reclaim before their TTL.
///
/// The value is a CSRF nonce: the console sends a UUID and the CLI a UUID, so
/// this is two orders of magnitude more than any real caller needs, and a
/// request over it is refused rather than truncated — silently storing a
/// different `state` than the caller kept would fail its own round-trip check
/// with no explanation.
const MAX_SPA_STATE_LEN: usize = 512;

/// How long the one-time code a loopback callback hands the CLI stays
/// redeemable. The CLI exchanges it the moment its listener receives it.
const CLI_HANDOFF_TTL_SECS: u32 = 60;

/// How long the "Authorize batlehub-cli?" page stays answerable: long enough
/// to read it, short enough that an unanswered one is gone before anyone else
/// could stumble on it.
const CLI_CONFIRM_TTL_SECS: u32 = 300;

/// Who started a loopback login, recorded at `oidc_login` and shown on the
/// confirmation page.
#[derive(Serialize, Deserialize)]
struct StartedBy {
    /// Unix seconds.
    at: i64,
    ip: Option<String>,
    user_agent: Option<String>,
}

/// Refresh attempts allowed per client IP per window, and the window.
///
/// `POST /auth/oidc/refresh` is unauthenticated by necessity — a client whose
/// access token has expired has nothing else to present — and it relays to the
/// identity provider with this deployment's `client_secret` attached. That makes
/// it both an oracle for refresh-token validity and a way to aim traffic at the
/// IdP from behind this server's address. Legitimate use is roughly one call per
/// token lifetime, so a generous ceiling still cuts abuse by orders of
/// magnitude.
const REFRESH_MAX_PER_WINDOW: u32 = 30;
const REFRESH_WINDOW: Duration = Duration::from_secs(60);

/// Per-IP fixed-window counter for the refresh endpoint.
///
/// Process-local on purpose. A shared store would bound the total across
/// replicas more tightly, but it would also put a network dependency in front of
/// the one endpoint a client hits when its session is already failing — an
/// outage there would lock everyone out rather than merely fail to throttle.
/// Each replica capping its own share bounds the amplification, which is what
/// this is for.
#[derive(Default)]
pub struct RefreshRateLimiter {
    windows: Mutex<HashMap<String, (Instant, u32)>>,
}

impl RefreshRateLimiter {
    /// Count one attempt from `client`; `false` when it is over the ceiling.
    fn allow(&self, client: &str) -> bool {
        let now = Instant::now();
        let mut windows = self
            .windows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Drop windows that have rolled over, so a burst of distinct source
        // addresses cannot grow the map without bound.
        windows.retain(|_, (started, _)| now.duration_since(*started) < REFRESH_WINDOW);

        let entry = windows.entry(client.to_owned()).or_insert((now, 0));
        if now.duration_since(entry.0) >= REFRESH_WINDOW {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= REFRESH_MAX_PER_WINDOW
    }
}

// ── Provider list ──────────────────────────────────────────────────────────────

#[derive(Serialize, ToSchema)]
pub struct OidcProviderInfo {
    /// Configured provider name (e.g. `"oidc"`, `"oidc2"`).
    pub name: String,
}

/// List OIDC providers that have SSO (browser login) enabled.
///
/// Returns an empty array when no OIDC provider has `redirect_uri` configured.
/// Use this endpoint instead of probing `/api/v1/auth/oidc/login` to decide
/// whether and how many OIDC login buttons to show.
#[utoipa::path(
    get,
    path = "/api/v1/auth/oidc/providers",
    tag = "front-office",
    responses(
        (status = 200, description = "OIDC providers with browser SSO configured", body = Vec<OidcProviderInfo>),
    ),
)]
#[get("/api/v1/auth/oidc/providers")]
pub async fn list_oidc_providers(flows: web::Data<Vec<OidcSsoFlow>>) -> impl Responder {
    let providers: Vec<OidcProviderInfo> = flows
        .iter()
        .map(|sso| OidcProviderInfo {
            name: sso.name.clone(),
        })
        .collect();
    HttpResponse::Ok().json(providers)
}

// ── Login ──────────────────────────────────────────────────────────────────────

/// Redirect the browser to the OIDC provider's authorization endpoint.
///
/// The caller supplies a `state` query parameter holding a random value it has
/// kept locally (`sessionStorage` in the SPA, memory in the CLI). That value is
/// **not** what goes to the identity provider: the server generates its own
/// unguessable handle, records the caller's value against it along with the PKCE
/// verifier and nonce, and sends only the handle. The caller's value comes back
/// at the end of the flow so it can confirm this callback belongs to the login
/// it started.
///
/// The two halves protect different things and neither replaces the other. The
/// server-side entry gives PKCE verifier custody, one-time redemption, expiry
/// and provider binding; the caller's value is what ties the flow to a
/// particular browser or CLI process, which the server cannot observe.
///
/// Omitting `state` (e.g. a HEAD probe) returns 200 when OIDC is configured,
/// 503 when it is not — useful for the frontend to decide whether to show the
/// "Sign in with OIDC" button.
#[utoipa::path(
    get,
    path = "/api/v1/auth/oidc/login",
    tag = "front-office",
    params(
        ("state" = Option<String>, Query, description = "CSRF state (frontend-generated); omit to probe availability"),
        ("provider" = Option<String>, Query, description = "Provider name to log in with; defaults to the first configured provider"),
        ("return_to" = Option<String>, Query, description = "The CLI's loopback listener, `http://127.0.0.1:<port>/callback` exactly; the callback redirects there with a one-time `oidc_code`, never the tokens"),
        ("code_challenge" = Option<String>, Query, description = "Required with `return_to`: `BASE64URL(SHA256(verifier))`; the CLI presents the verifier to `/api/v1/auth/oidc/cli/exchange`"),
    ),
    responses(
        (status = 200, description = "OIDC is configured (probe response when state is absent)", body = OkResponse),
        (status = 400, description = "`state` too long, a `return_to` other than the loopback callback, or a `return_to` without a `code_challenge`"),
        (status = 302, description = "Redirect to OIDC authorization endpoint"),
        (status = 404, description = "Named provider not found"),
        (status = 503, description = "OIDC not configured"),
    ),
)]
#[get("/api/v1/auth/oidc/login")]
pub async fn oidc_login(
    req: HttpRequest,
    flows: web::Data<Vec<OidcSsoFlow>>,
    login_states: web::Data<Arc<dyn LoginStateStore>>,
    query: web::Query<LoginQuery>,
) -> Result<impl Responder, AppError> {
    if flows.is_empty() {
        return Err(AppError::service_unavailable(
            "OIDC SSO is not configured on this server",
        ));
    }

    // Before anything else, the probe included: a link carrying any other
    // `return_to` is how a code would be sent off the machine (RFC 0040 T6).
    if let Some(ref to) = query.return_to {
        if !is_loopback_return_to(to) {
            return Err(AppError::bad_request(
                "`return_to` must be exactly http://127.0.0.1:<port>/callback",
            ));
        }
        // Without a challenge the loopback would receive the tokens themselves,
        // and whoever listens on that port gets them: the CLI that started the
        // login must be the only one able to redeem what comes back.
        if !query
            .code_challenge
            .as_deref()
            .is_some_and(is_code_challenge)
        {
            return Err(AppError::bad_request(
                "a loopback sign-in needs a `code_challenge`; upgrade batlehub-cli",
            ));
        }
    }

    let Some(ref spa_state) = query.state else {
        // Probe request — confirm the endpoint exists and OIDC is configured.
        return Ok(HttpResponse::Ok().json(OkResponse::new()));
    };

    // Refused before anything is written: this route is unauthenticated and
    // unthrottled, and the row it creates outlives the request by
    // `LOGIN_STATE_TTL_SECS`. See `MAX_SPA_STATE_LEN`.
    if spa_state.len() > MAX_SPA_STATE_LEN {
        return Err(AppError::bad_request(format!(
            "`state` must be at most {MAX_SPA_STATE_LEN} bytes"
        )));
    }

    let sso = if let Some(ref name) = query.provider {
        flows.iter().find(|f| &f.name == name)
    } else {
        flows.first()
    };

    let Some(sso) = sso else {
        return Err(AppError::not_found("OIDC provider not found"));
    };

    // The provider is recorded server-side rather than encoded into the state
    // string. The previous design sent `"<provider>:<caller state>"` and parsed
    // it back on return, which meant the value deciding *which token endpoint a
    // code is redeemed at* arrived from the network.
    let pkce = PkceChallenge::generate();
    let state = random_urlsafe();
    login_states
        .put(
            &state,
            LoginState {
                provider: sso.name.clone(),
                code_verifier: pkce.verifier.clone(),
                nonce: pkce.nonce.clone(),
                spa_state: spa_state.clone(),
                return_to: query.return_to.clone(),
                // Only meaningful with a loopback; a console login stores none.
                code_challenge: query.return_to.as_ref().and(query.code_challenge.clone()),
                handoff: None,
                started: query.return_to.as_ref().and_then(|_| {
                    let net = caller_net(&req);
                    serde_json::to_string(&StartedBy {
                        at: chrono::Utc::now().timestamp(),
                        ip: net.ip,
                        user_agent: net.user_agent,
                    })
                    .ok()
                }),
            },
            LOGIN_STATE_TTL_SECS,
        )
        .await?;

    let location = sso.authorization_url(&state, &pkce);
    Ok(HttpResponse::Found()
        .insert_header(("Location", location))
        // A started login is single-use; a cached 302 would send a second visit
        // to an authorization URL whose state has already been redeemed.
        .insert_header(("Cache-Control", "no-store"))
        .finish())
}

/// The only `return_to` a login accepts: `http://127.0.0.1:<port>/callback`,
/// the port a plain non-zero number. Not `localhost` (a name the hosts file
/// decides), not a prefix match (`127.0.0.1.evil.example`), not another path.
fn is_loopback_return_to(url: &str) -> bool {
    url.strip_prefix("http://127.0.0.1:")
        .and_then(|rest| rest.strip_suffix("/callback"))
        .is_some_and(|port| {
            !port.starts_with('0')
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok()
        })
}

/// `BASE64URL(SHA256(..))` without padding: 43 characters of the URL-safe
/// alphabet, the only shape a SHA-256 challenge takes (RFC 7636 §4.2).
fn is_code_challenge(c: &str) -> bool {
    c.len() == 43
        && c.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A callback that failed before its code was redeemed: the login is over
/// either way, and taking its state is how the redirect learns whether a CLI
/// is waiting on it.
async fn abandon(
    login_states: &Arc<dyn LoginStateStore>,
    query: &CallbackQuery,
) -> Option<LoginState> {
    let state = query.state.as_deref().filter(|s| !s.is_empty())?;
    login_states.take(state).await.ok().flatten()
}

/// Where a failed callback sends the browser: the CLI that started the login,
/// when one did, so it stops waiting; the console otherwise.
fn error_redirect(login: Option<&LoginState>, base: &str, msg: &str) -> HttpResponse {
    match login.and_then(|l| l.return_to.as_deref()) {
        Some(to) => HttpResponse::Found()
            .insert_header(("Location", format!("{to}?oidc_error={}", url_encode(msg))))
            .finish(),
        None => spa_error_redirect(base, msg),
    }
}

// ── Callback ───────────────────────────────────────────────────────────────────

/// Handle the OIDC provider's redirect back: validate the state, exchange the
/// code for tokens, and redirect the browser to the SPA with the tokens in the
/// URL fragment.
///
/// The returned `state` must match an entry this server created and has not yet
/// consumed, or nothing is exchanged. The caller then compares the echoed
/// `oidc_state` against the value it kept locally — see `oidc_login` for why
/// both checks exist.
#[utoipa::path(
    get,
    path = "/api/v1/auth/oidc/callback",
    tag = "front-office",
    responses(
        (status = 200, description = "A CLI sign-in: the page asking the signed-in user to authorize the command line", body = ProtocolDocument, content_type = "text/html"),
        (status = 302, description = "Redirect to SPA with tokens or error"),
        (status = 503, description = "OIDC not configured"),
    ),
)]
#[get("/api/v1/auth/oidc/callback")]
pub async fn oidc_callback(
    req: HttpRequest,
    flows: web::Data<Vec<OidcSsoFlow>>,
    login_states: web::Data<Arc<dyn LoginStateStore>>,
    admin_svc: web::Data<Arc<AdminService>>,
    query: web::Query<CallbackQuery>,
) -> impl Responder {
    let (response, outcome) = callback_response(&flows, &login_states, &query).await;
    let failed = matches!(outcome, SignInOutcome::Failed { .. });
    if let Some(mut event) = outcome.into_event(caller_net(&req)) {
        // A failed callback is a 302, which `ip_block` never counts: without
        // this, a client looping on a bogus callback writes one row per request.
        // An event with no source IP has nothing to key on and is written as is.
        if let (true, Some(ip)) = (failed, event.ip_address.as_deref()) {
            match SIGN_IN_FAILED_THROTTLE.admit(ip, std::time::Instant::now()) {
                None => return response,
                Some(suppressed) => event.throttled_count = (suppressed > 0).then_some(suppressed),
            }
        }
        admin_svc.record_event(event).await;
    }
    response
}

/// One `sign_in_failed` row per source IP per minute, the rest counted on the
/// next one — the `credential_rejected` throttle. A static, so it is one per
/// process rather than one per actix worker.
static SIGN_IN_FAILED_THROTTLE: std::sync::LazyLock<crate::middleware::RejectionThrottle> =
    std::sync::LazyLock::new(Default::default);

/// What a callback did, for its audit row (RFC 0036 §6.1).
///
/// A failure carries its *class* — never the code, the state or a token — and
/// the provider when the callback got far enough to know it.
enum SignInOutcome {
    /// Nothing was attempted: SSO is not configured.
    NotAttempted,
    Failed {
        class: &'static str,
        provider: Option<String>,
    },
    Succeeded {
        provider: String,
        user_id: Option<String>,
    },
}

impl SignInOutcome {
    fn failed(class: &'static str, provider: Option<&str>) -> Self {
        Self::Failed {
            class,
            provider: provider.map(str::to_owned),
        }
    }

    fn into_event(self, net: CallerNet) -> Option<AccessEvent> {
        let (action, user_id, result, provider) = match self {
            Self::NotAttempted => return None,
            Self::Failed { class, provider } => (
                AccessAction::SignInFailed,
                None,
                AccessResult::Denied {
                    reason: class.to_owned(),
                },
                provider,
            ),
            Self::Succeeded { provider, user_id } => (
                AccessAction::SignIn,
                user_id,
                AccessResult::Allowed,
                Some(provider),
            ),
        };
        Some(AccessEvent::about_identity(
            action,
            user_id,
            Role::Anonymous,
            result,
            net,
            provider.map(|p| format!("provider={p}")),
        ))
    }
}

async fn callback_response(
    flows: &[OidcSsoFlow],
    login_states: &Arc<dyn LoginStateStore>,
    query: &CallbackQuery,
) -> (HttpResponse, SignInOutcome) {
    if flows.is_empty() {
        return (
            HttpResponse::ServiceUnavailable()
                .json(serde_json::json!({ "error": "OIDC SSO is not configured on this server" })),
            SignInOutcome::NotAttempted,
        );
    }

    // Use the first provider's frontend_url as fallback for error redirects.
    let fallback_base = flows[0].frontend_url.trim_end_matches('/').to_owned();

    // Provider-side error (e.g. user denied access).
    if let Some(ref err) = query.error {
        let desc = query.error_description.as_deref().unwrap_or(err.as_str());
        return (
            error_redirect(
                abandon(login_states, query).await.as_ref(),
                &fallback_base,
                desc,
            ),
            SignInOutcome::failed("provider_error", None),
        );
    }

    let code = match query.code.as_deref() {
        Some(c) => c.to_owned(),
        None => {
            return (
                error_redirect(
                    abandon(login_states, query).await.as_ref(),
                    &fallback_base,
                    "Authorization code missing from callback.",
                ),
                SignInOutcome::failed("code_missing", None),
            )
        }
    };

    // Consume the state before anything else. `take` deletes as it reads, so a
    // replayed callback — the same code and state delivered twice — finds
    // nothing the second time. A state this server never issued, or one that
    // expired, lands here too.
    let Some(raw_state) = query.state.as_deref().filter(|s| !s.is_empty()) else {
        return (
            spa_error_redirect(&fallback_base, "Sign-in state missing from callback."),
            SignInOutcome::failed("state_missing", None),
        );
    };
    // The provider comes from the server-side `LoginState`; the `state`
    // parameter is an opaque handle with no structure to parse.
    let login = match login_states.take(raw_state).await {
        // A handoff code shares the store with started logins; it is redeemed at
        // the exchange endpoint, never here.
        Ok(Some(login)) if login.handoff.is_none() => login,
        Ok(_) => {
            tracing::warn!("OIDC callback with an unknown, expired or already-redeemed state");
            return (
                spa_error_redirect(
                    &fallback_base,
                    "This sign-in link has expired or was already used. Please sign in again.",
                ),
                SignInOutcome::failed("state_mismatch", None),
            );
        }
        Err(e) => {
            tracing::warn!(error = %e, "reading OIDC login state failed");
            return (
                spa_error_redirect(
                    &fallback_base,
                    "Failed to complete sign-in. Please try again.",
                ),
                SignInOutcome::failed("state_unreadable", None),
            );
        }
    };

    // The provider comes from the stored entry, so a code can only ever be
    // redeemed at the token endpoint that issued the authorization request.
    let Some(sso) = flows.iter().find(|f| f.name == login.provider) else {
        tracing::warn!(
            provider = %login.provider,
            "OIDC login state names a provider that is no longer configured"
        );
        return (
            error_redirect(Some(&login), &fallback_base, "OIDC provider not found."),
            SignInOutcome::failed("provider_unknown", Some(&login.provider)),
        );
    };

    let base = sso.frontend_url.trim_end_matches('/').to_owned();

    let tokens = match sso.exchange_code(&code, &login.code_verifier).await {
        Ok(tokens) => tokens,
        Err(e) => {
            // Log the full anyhow chain (which can include the upstream token
            // endpoint URL) server-side only; the browser-visible redirect gets a
            // generic message so it never leaks upstream connectivity details.
            tracing::warn!(error = %e, "OIDC token exchange failed");
            return (
                error_redirect(
                    Some(&login),
                    &base,
                    "Failed to complete sign-in. Please try again.",
                ),
                SignInOutcome::failed("token_exchange", Some(&sso.name)),
            );
        }
    };

    // Order matters, and it is this way round rather than the reverse.
    //
    // A provider that returns no `id_token` and an opaque access token cannot
    // work here: `OidcAuthProvider::authenticate` validates a JWT. Said once,
    // loudly, at the point of failure — otherwise every later request quietly
    // resolves to anonymous and the operator goes looking at their RBAC rules.
    //
    // Running the nonce check first made this diagnostic unreachable:
    // `login.nonce` is never empty, so `verify_nonce` would `insecure_decode`
    // the opaque token, fail to parse it, and answer with the generic "try
    // again" — leaving the operator with the exact silent failure the message
    // below exists to prevent.
    if !OidcSsoFlow::session_token_is_a_jwt(&tokens.session_token) {
        tracing::error!(
            provider = %login.provider,
            "the identity provider returned no id_token and an opaque access token; \
             batlehub authenticates JWTs, so this provider needs an `openid` scope \
             (or, on Auth0/Okta, an API audience that yields a JWT access token)"
        );
        return (
            error_redirect(
                Some(&login),
                &base,
                "This identity provider is not returning a usable token. Ask an administrator \
                 to check the server log.",
            ),
            SignInOutcome::failed("claims", Some(&sso.name)),
        );
    }

    // OpenID Connect Core §3.1.3.7 step 11. The nonce was minted for this one
    // authorization request and kept server-side, so a matching one proves the
    // ID token was issued in response to *this* login and not replayed from
    // another.
    //
    // Only when the session token *is* the ID token. §3.1.3.7 is a rule about
    // ID tokens, and a provider that issued none has nothing to carry the claim:
    // `token_request` fell back to the access token, and requiring a `nonce` of
    // that rejects every JWT-access-token deployment — the configuration the
    // message above tells operators to reach for. What ties *that* case to this
    // login is PKCE plus the one-time `state`, both already checked, and the
    // fallback never becomes a way to skip the check because the token it
    // reaches for is one the provider minted for this exchange either way.
    if tokens.has_id_token {
        if let Err(e) = OidcSsoFlow::verify_nonce(&tokens.session_token, &login.nonce) {
            tracing::warn!(error = %e, provider = %login.provider, "OIDC nonce check failed");
            return (
                error_redirect(
                    Some(&login),
                    &base,
                    "Failed to complete sign-in. Please try again.",
                ),
                SignInOutcome::failed("nonce", Some(&sso.name)),
            );
        }
    }

    // Tokens ride in the URL **fragment**, not the query string. A fragment is
    // never sent to a server, so it stays out of the SPA host's access logs and
    // out of any proxy in front of it; a query string would be written to both.
    // It is still visible in browser history, which is why `router/index.ts`
    // clears it before the first navigation.
    //
    // `Referrer-Policy: no-referrer` keeps the token-bearing URL out of the
    // `Referer` of sub-resource loads on the landing page, and
    // `Cache-Control: no-store` keeps the redirect out of intermediary caches.
    //
    // The parameter is still called `oidc_access_token` — it is what the SPA and
    // CLI read, and renaming it would break every client mid-upgrade for no
    // security gain. What changed is its *value*: the ID token, when the
    // provider issued one.
    let mut params = format!(
        "oidc_access_token={}&oidc_state={}&oidc_provider={}",
        url_encode(&tokens.session_token),
        url_encode(&login.spa_state),
        url_encode(&sso.name),
    );
    if let Some(ref rt) = tokens.refresh_token {
        params.push_str(&format!("&oidc_refresh_token={}", url_encode(rt)));
    }
    if let Some(exp) = tokens.expires_in {
        params.push_str(&format!("&oidc_expires_in={exp}"));
    }
    // A loopback sign-in is not sent to the loopback yet. Whoever started it
    // holds the CLI's verifier, and on a shared host that need not be the person
    // who just signed in: a link to the provider is all it takes to have someone
    // else's browser finish a login the sender started. So the signed-in user is
    // asked first, on a page that says who started it, and only an explicit
    // "Authorize" issues the one-time code (`oidc_cli_confirm`).
    if let Some(ref to) = login.return_to {
        let user = sso.session_subject(&tokens.session_token);
        let handoff = CliExchangeResponse {
            access_token: tokens.session_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
            expires_in: tokens.expires_in,
            provider: sso.name.clone(),
        };
        let confirm = random_urlsafe();
        let stored = match serde_json::to_string(&handoff) {
            Ok(json) => {
                login_states
                    .put(
                        &confirm,
                        LoginState {
                            provider: sso.name.clone(),
                            code_verifier: String::new(),
                            nonce: String::new(),
                            spa_state: login.spa_state.clone(),
                            return_to: Some(to.clone()),
                            code_challenge: login.code_challenge.clone(),
                            handoff: Some(json),
                            started: login.started.clone(),
                        },
                        CLI_CONFIRM_TTL_SECS,
                    )
                    .await
            }
            Err(e) => Err(batlehub_core::error::CoreError::Other(e.into())),
        };
        if let Err(e) = stored {
            tracing::warn!(error = %e, "storing the CLI sign-in confirmation failed");
            return (
                error_redirect(
                    Some(&login),
                    &base,
                    "Failed to complete sign-in. Please try again.",
                ),
                SignInOutcome::failed("handoff", Some(&sso.name)),
            );
        }
        let page = confirm_page(
            &confirm,
            to,
            login.started.as_deref(),
            user.as_deref(),
            &sso.name,
        );
        return (
            cli_page(actix_web::http::StatusCode::OK, &page),
            SignInOutcome::Succeeded {
                provider: sso.name.clone(),
                user_id: user,
            },
        );
    }
    let location = format!("{base}/#{params}");
    let outcome = SignInOutcome::Succeeded {
        provider: sso.name.clone(),
        user_id: sso.session_subject(&tokens.session_token),
    };
    (
        HttpResponse::Found()
            .insert_header(("Location", location))
            .insert_header(("Referrer-Policy", "no-referrer"))
            .insert_header(("Cache-Control", "no-store"))
            .finish(),
        outcome,
    )
}

// ── CLI exchange ───────────────────────────────────────────────────────────────

#[derive(Deserialize, ToSchema)]
pub struct CliExchangeRequest {
    /// The one-time `oidc_code` the callback sent to the CLI's loopback.
    pub code: String,
    /// The verifier whose `BASE64URL(SHA256(..))` the CLI sent as `code_challenge`.
    pub verifier: String,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct CliExchangeResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: Option<u64>,
    /// The provider that signed the user in; sent back with every refresh.
    pub provider: String,
}

/// Redeem the one-time code a loopback sign-in handed the CLI.
///
/// The code is consumed by the first attempt whatever its outcome, and every
/// refusal — unknown, expired, already used, wrong verifier — is the same 400,
/// so the endpoint says nothing about which part was wrong.
#[utoipa::path(
    post,
    path = "/api/v1/auth/oidc/cli/exchange",
    tag = "front-office",
    request_body = CliExchangeRequest,
    responses(
        (status = 200, description = "The tokens of the sign-in this CLI started", body = CliExchangeResponse),
        (status = 400, description = "Unknown, expired or already-used code, or a verifier that does not match"),
    ),
)]
#[post("/api/v1/auth/oidc/cli/exchange")]
pub async fn oidc_cli_exchange(
    login_states: web::Data<Arc<dyn LoginStateStore>>,
    body: web::Json<CliExchangeRequest>,
) -> Result<impl Responder, AppError> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use sha2::{Digest, Sha256};

    let refused = || AppError::bad_request("invalid or expired sign-in code");
    let entry = login_states.take(&body.code).await?.ok_or_else(refused)?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(body.verifier.as_bytes()));
    // A handoff still awaiting confirmation carries its `return_to`; only the
    // code `oidc_cli_confirm` issued is redeemable.
    let (Some(handoff), Some(expected), None) =
        (entry.handoff, entry.code_challenge, entry.return_to)
    else {
        return Err(refused());
    };
    if challenge != expected {
        return Err(refused());
    }
    let tokens: CliExchangeResponse = serde_json::from_str(&handoff).map_err(|e| {
        tracing::warn!(error = %e, "unreadable CLI sign-in handoff");
        refused()
    })?;
    Ok(HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(tokens))
}

// ── CLI confirmation ───────────────────────────────────────────────────────────

/// The "Authorize batlehub-cli?" form, posted by the page the callback serves.
#[derive(Deserialize, ToSchema)]
pub struct CliConfirmForm {
    /// The page's one-time token; not the code, which does not exist yet.
    pub token: String,
    /// `authorize`, or anything else to cancel.
    pub decision: String,
}

/// Answer the confirmation page of a loopback sign-in.
///
/// `authorize` issues the one-time code and sends the browser to the CLI's
/// loopback with it; anything else drops the sign-in. Either way the page's
/// token is consumed, so a second answer finds nothing.
#[utoipa::path(
    post,
    path = "/api/v1/auth/oidc/cli/confirm",
    tag = "front-office",
    request_body(content = CliConfirmForm, content_type = "application/x-www-form-urlencoded"),
    responses(
        (status = 200, description = "The sign-in was cancelled", body = ProtocolDocument, content_type = "text/html"),
        (status = 303, description = "Authorized: to the CLI's loopback with a one-time `oidc_code`"),
        (status = 400, description = "Unknown, expired or already-answered confirmation", body = ProtocolDocument, content_type = "text/html"),
    ),
)]
#[post("/api/v1/auth/oidc/cli/confirm")]
pub async fn oidc_cli_confirm(
    login_states: web::Data<Arc<dyn LoginStateStore>>,
    form: web::Form<CliConfirmForm>,
) -> HttpResponse {
    use actix_web::http::StatusCode;
    let gone = || {
        cli_page(
            StatusCode::BAD_REQUEST,
            "<h1>This sign-in can no longer be confirmed</h1>\
             <p>It expired or was already answered. Run <code>batlehub-cli auth login</code> again.</p>",
        )
    };
    // Only an entry awaiting confirmation: a handoff that still knows its loopback.
    let entry = match login_states.take(&form.token).await {
        Ok(Some(e)) if e.handoff.is_some() && e.return_to.is_some() => e,
        _ => return gone(),
    };
    if form.decision != "authorize" {
        return cli_page(
            StatusCode::OK,
            "<h1>Sign-in cancelled</h1><p>Nothing was sent to the command line. You can close this tab.</p>",
        );
    }
    let Some(to) = entry.return_to.clone() else {
        return gone();
    };
    let code = random_urlsafe();
    let stored = login_states
        .put(
            &code,
            LoginState {
                return_to: None,
                started: None,
                spa_state: String::new(),
                ..entry.clone()
            },
            CLI_HANDOFF_TTL_SECS,
        )
        .await;
    if let Err(e) = stored {
        tracing::warn!(error = %e, "storing the CLI sign-in handoff failed");
        return gone();
    }
    // The listener reads the query, since a fragment never reaches an HTTP server.
    HttpResponse::SeeOther()
        .insert_header((
            "Location",
            format!(
                "{to}?oidc_code={}&oidc_state={}",
                url_encode(&code),
                url_encode(&entry.spa_state)
            ),
        ))
        .insert_header(("Referrer-Policy", "no-referrer"))
        .insert_header(("Cache-Control", "no-store"))
        .finish()
}

/// The body of the confirmation page; every interpolated value is escaped.
fn confirm_page(
    token: &str,
    return_to: &str,
    started: Option<&str>,
    user: Option<&str>,
    provider: &str,
) -> String {
    use batlehub_core::services::escaping::escape_html as e;
    let port = return_to
        .strip_prefix("http://127.0.0.1:")
        .and_then(|r| r.strip_suffix("/callback"))
        .unwrap_or("?");
    let started: Option<StartedBy> = started.and_then(|s| serde_json::from_str(s).ok());
    let when = started
        .as_ref()
        .and_then(|s| chrono::DateTime::from_timestamp(s.at, 0))
        .map_or_else(|| "unknown".to_owned(), |t| t.to_rfc3339());
    let from = started
        .as_ref()
        .and_then(|s| s.ip.as_deref())
        .unwrap_or("unknown");
    let agent = started
        .as_ref()
        .and_then(|s| s.user_agent.as_deref())
        .unwrap_or("unknown");
    format!(
        "<h1>Authorize batlehub-cli on this machine?</h1>\
         <p>You are signed in as <strong>{user}</strong> ({provider}). A command line asked for \
         this sign-in; authorizing gives it your session.</p>\
         <p><strong>Only continue if you just ran <code>batlehub-cli auth login</code> yourself.</strong> \
         If someone sent you this link, cancel.</p>\
         <dl><dt>Started at</dt><dd>{when}</dd>\
         <dt>Started from</dt><dd>{from}</dd>\
         <dt>Client</dt><dd>{agent}</dd>\
         <dt>Local port</dt><dd>127.0.0.1:{port}</dd></dl>\
         <form method=\"post\" action=\"cli/confirm\">\
         <input type=\"hidden\" name=\"token\" value=\"{token}\">\
         <button type=\"submit\" name=\"decision\" value=\"authorize\">Authorize</button> \
         <button type=\"submit\" name=\"decision\" value=\"cancel\">Cancel</button>\
         </form>",
        user = e(user.unwrap_or("unknown user")),
        provider = e(provider),
        when = e(&when),
        from = e(from),
        agent = e(agent),
        port = e(port),
        token = e(token),
    )
}

/// A small server-rendered page: no script at all, framing refused, never
/// cached. `form-action` admits the loopback because the authorize answer is a
/// redirect there, and browsers check a form's redirects against it too.
fn cli_page(status: actix_web::http::StatusCode, body: &str) -> HttpResponse {
    HttpResponse::build(status)
        .content_type("text/html; charset=utf-8")
        .insert_header((
            "Content-Security-Policy",
            "default-src 'none'; form-action 'self' http://127.0.0.1:*; \
             frame-ancestors 'none'; base-uri 'none'",
        ))
        .insert_header(("X-Frame-Options", "DENY"))
        .insert_header(("Cache-Control", "no-store"))
        .insert_header(("Referrer-Policy", "no-referrer"))
        .body(format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
             <title>BatleHub sign-in</title></head><body>{body}</body></html>"
        ))
}

// ── Refresh ────────────────────────────────────────────────────────────────────

#[derive(Deserialize, ToSchema)]
pub struct RefreshRequest {
    pub refresh_token: String,
    /// Provider name that issued the refresh token. Defaults to the first configured provider.
    pub provider: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct RefreshResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: Option<u64>,
}

/// Exchange a refresh token for a new access token.
///
/// The backend performs the confidential token refresh grant so the
/// `client_secret` never needs to be exposed to the browser.
#[utoipa::path(
    post,
    path = "/api/v1/auth/oidc/refresh",
    tag = "front-office",
    request_body = RefreshRequest,
    responses(
        (status = 200, description = "New tokens", body = RefreshResponse),
        (status = 400, description = "Refresh failed"),
        (status = 404, description = "Named provider not found"),
        (status = 429, description = "Too many refresh attempts from this client"),
        (status = 503, description = "OIDC not configured"),
    ),
)]
#[post("/api/v1/auth/oidc/refresh")]
pub async fn oidc_refresh(
    req: HttpRequest,
    flows: web::Data<Vec<OidcSsoFlow>>,
    limiter: web::Data<Arc<RefreshRateLimiter>>,
    body: web::Json<RefreshRequest>,
) -> Result<impl Responder, AppError> {
    // Same proxy-trust verdict as every other IP-consuming path, so a caller
    // behind an untrusted peer cannot spoof `X-Forwarded-For` to get a fresh
    // bucket per request.
    let client = crate::middleware::proxy_trust::client_ip(
        &req,
        crate::middleware::proxy_trust::peer_trust(&req),
    );
    if !limiter.allow(&client) {
        tracing::warn!(client = %client, "OIDC refresh rate limit exceeded");
        return Err(AppError::too_many_requests(
            "too many refresh attempts; try again shortly",
        ));
    }

    if flows.is_empty() {
        return Err(AppError::service_unavailable(
            "OIDC SSO is not configured on this server",
        ));
    }

    let sso = if let Some(ref name) = body.provider {
        flows.iter().find(|f| &f.name == name)
    } else {
        flows.first()
    };

    let Some(sso) = sso else {
        return Err(AppError::not_found("OIDC provider not found"));
    };

    match sso.refresh(&body.refresh_token).await {
        // `session_token`, matching the callback: the client stores this under
        // `access_token` and sends it back as a bearer, so it has to be the same
        // kind of credential the callback handed out or the session dies at the
        // first refresh. No nonce check here — a refresh has no authorization
        // request to be tied to, and OIDC Core §12.2 says an ID token from a
        // refresh may omit the claim.
        Ok(tokens) => {
            // The same shape check the callback makes, for the same reason and
            // with more at stake. An ID token in a refresh response is optional
            // (OIDC Core §12.2) and `refresh` sends no `scope`, so a provider
            // that omits one lands `session_token` on the access token — opaque
            // on Okta and Auth0. Handing that back would replace a working
            // credential with one `OidcAuthProvider::authenticate` answers
            // `Ok(None)` to: the client stores it, keeps sending it, and every
            // request from then on resolves to *anonymous* with no error
            // anywhere. Failing the refresh instead is recoverable — the client
            // still holds the credential that works and the user is asked to
            // sign in again.
            if !OidcSsoFlow::session_token_is_a_jwt(&tokens.session_token) {
                tracing::error!(
                    provider = %sso.name,
                    "OIDC refresh returned no id_token and an opaque access token; \
                     refusing to downgrade the session to an unusable credential"
                );
                return Err(AppError::bad_request("failed to refresh OIDC token"));
            }
            Ok(HttpResponse::Ok().json(RefreshResponse {
                access_token: tokens.session_token,
                refresh_token: tokens.refresh_token,
                expires_in: tokens.expires_in,
            }))
        }
        Err(e) => {
            tracing::warn!(error = %e, "OIDC token refresh failed");
            Err(AppError::bad_request("failed to refresh OIDC token"))
        }
    }
}
