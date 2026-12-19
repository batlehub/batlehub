//! The instance as a Xet client of the Hub (RFC 0058 §5.4.2, §6.3): the
//! Hub's `xet-read-token`, the CAS's `v2/reconstructions` by `Range` block,
//! and a signed xorb range.
//!
//! Three credentials, three hosts, never crossed: the registry's
//! `upstream_auth` goes to the Hub's `xet-read-token` only (the Hub client,
//! which carries it); the CAS token it returns goes to `casUrl` only; a xorb
//! URL gets nothing, its signature is in its query. `casUrl` and every xorb
//! URL come from upstream JSON, not a redirect, so each passes
//! [`ensure_public_url`] before it is dialled — unless the Hub itself is on a
//! private address, the operator's on-prem choice the redirect rule already
//! honours (`http_client::is_private_host`).

use std::collections::HashMap;
use std::sync::Mutex;

use futures::{StreamExt as _, TryStreamExt as _};
use serde::Deserialize;

use super::client::{bad_document, idle_cut, refusal, HuggingfaceRegistryClient};
use crate::registry::http_client::{
    apply_upstream_tls, private_host_answer, to_registry_error, CappedBody, UpstreamHttpOptions,
};
use crate::registry::ssrf::{ensure_public_url, public_only_dns};
use batlehub_core::{
    error::CoreError,
    ports::{is_xet_hash, ByteStream, HfError, XetHttpRange, XetReconstruction, MAX_XORB_BYTES},
};

#[cfg(test)]
mod tests;

/// The most of a token answer or a reconstruction block read into memory.
/// A block of 8 GB names ~128 xorbs: a few hundred KB of JSON.
const TOKEN_CAP: usize = 64 * 1024;
const RECONSTRUCTION_CAP: usize = 32 * 1024 * 1024;
/// A CAS token this close to its `exp` is asked again rather than used.
const TOKEN_MARGIN_SECS: i64 = 60;
/// Tokens held per registry; past it the expired ones go, then all.
const TOKEN_CACHE_MAX: usize = 1024;

/// The Hub's `xet-read-token` body, as `hf_xet`'s refresher reads it
/// (`hub_client/types.rs:9-15`).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenView {
    cas_url: String,
    access_token: String,
    exp: i64,
}

/// A CAS token: no `Debug`, so it reaches no log line.
#[derive(Clone)]
struct CasToken {
    cas_url: reqwest::Url,
    access_token: String,
    exp: i64,
}

/// The client half that holds no upstream credential.
pub(crate) struct Xet {
    /// No credential, no redirect, a resolver that refuses private addresses.
    public: reqwest::Client,
    /// The same without that resolver, for a Hub on a private address.
    onprem: reqwest::Client,
    hub_is_private: tokio::sync::OnceCell<bool>,
    tokens: Mutex<HashMap<String, CasToken>>,
}

impl Xet {
    pub(crate) fn new(opts: &UpstreamHttpOptions) -> Result<Self, CoreError> {
        let base = || {
            reqwest::Client::builder()
                .user_agent("batlehub/0.1")
                .redirect(reqwest::redirect::Policy::none())
        };
        let build = |b: reqwest::ClientBuilder| {
            apply_upstream_tls(b, opts)
                .map_err(CoreError::Other)?
                .build()
                .map_err(|e| CoreError::Other(e.into()))
        };
        Ok(Self {
            public: build(public_only_dns(base(), opts))?,
            onprem: build(base())?,
            hub_is_private: tokio::sync::OnceCell::new(),
            tokens: Mutex::new(HashMap::new()),
        })
    }

    fn cached(&self, key: &str) -> Option<CasToken> {
        let now = chrono::Utc::now().timestamp();
        self.tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .filter(|t| t.exp - TOKEN_MARGIN_SECS > now)
            .cloned()
    }

    fn remember(&self, key: String, token: CasToken) {
        let now = chrono::Utc::now().timestamp();
        let mut tokens = self
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tokens.len() >= TOKEN_CACHE_MAX {
            tokens.retain(|_, t| t.exp > now);
            if tokens.len() >= TOKEN_CACHE_MAX {
                tokens.clear();
            }
        }
        tokens.insert(key, token);
    }

    fn forget(&self, key: &str) {
        self.tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
    }
}

/// `url` may be dialled with no credential: `http(s)`, no userinfo, and a
/// public address unless the Hub itself is private.
async fn check_target(url: &reqwest::Url, hub_is_private: bool) -> Result<(), CoreError> {
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() {
        return Err(CoreError::Registry(format!(
            "refusing the Xet URL '{}': not a plain http(s) URL",
            crate::registry::http_client::redacted(url)
        )));
    }
    if hub_is_private {
        return Ok(());
    }
    ensure_public_url(url).await
}

impl HuggingfaceRegistryClient {
    /// Remembered once answered; a failed lookup is asked again next time,
    /// so a DNS blip cannot hold a private Hub's Xet refused until reload.
    async fn hub_is_private(&self) -> bool {
        if let Some(known) = self.xet.hub_is_private.get() {
            return *known;
        }
        let Ok(url) = reqwest::Url::parse(&self.base_url) else {
            return false;
        };
        match private_host_answer(&url).await {
            Some(answer) => {
                *self
                    .xet
                    .hub_is_private
                    .get_or_init(|| async { answer })
                    .await
            }
            None => false,
        }
    }

    fn cas_client(&self, hub_is_private: bool) -> &reqwest::Client {
        if hub_is_private {
            &self.xet.onprem
        } else {
            &self.xet.public
        }
    }

    /// `GET /api/{rt}/{repo}/xet-read-token/{commit}` with the registry's
    /// credential: the Hub's API, the only place it goes.
    async fn cas_token(&self, repo: &str, commit: &str) -> Result<CasToken, HfError> {
        let url = self.api_url_of(repo, &format!("/xet-read-token/{commit}"))?;
        let resp = self.send(self.get(&url)).await?;
        let body = resp.capped_bytes_within(TOKEN_CAP).await?;
        let view: TokenView =
            serde_json::from_slice(&body).map_err(|e| bad_document("xet-read-token", e))?;
        let cas_url = reqwest::Url::parse(view.cas_url.trim_end_matches('/'))
            .map_err(|e| bad_document("xet-read-token casUrl", e))?;
        check_target(&cas_url, self.hub_is_private().await).await?;
        Ok(CasToken {
            cas_url,
            access_token: view.access_token,
            exp: view.exp,
        })
    }

    pub(super) async fn xet_reconstruction_impl(
        &self,
        repo: &str,
        commit: &str,
        file_hash: &str,
        range: Option<XetHttpRange>,
    ) -> Result<Option<XetReconstruction>, HfError> {
        if !is_xet_hash(file_hash)
            || commit.len() != 40
            || !commit.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(HfError::Core(CoreError::InvalidInput(format!(
                "'{file_hash}' at '{commit}' is not a Xet file hash at a commit"
            ))));
        }
        let key = format!("{repo}@{commit}");
        let private = self.hub_is_private().await;
        let mut fresh = false;
        loop {
            let token = match self.xet.cached(&key) {
                Some(t) => t,
                None => {
                    fresh = true;
                    let t = self.cas_token(repo, commit).await?;
                    self.xet.remember(key.clone(), t.clone());
                    t
                }
            };
            let url = format!(
                "{}/v2/reconstructions/{file_hash}",
                token.cas_url.as_str().trim_end_matches('/')
            );
            let mut req = self
                .cas_client(private)
                .get(&url)
                .bearer_auth(&token.access_token);
            if let Some(r) = range {
                req = req.header(reqwest::header::RANGE, r.header());
            }
            let resp = req.send().await.map_err(to_registry_error)?;
            match resp.status().as_u16() {
                200 | 206 => {
                    let body = resp.capped_bytes_within(RECONSTRUCTION_CAP).await?;
                    let doc: XetReconstruction = serde_json::from_slice(&body)
                        .map_err(|e| bad_document("Xet reconstruction", e))?;
                    doc.validate()
                        .map_err(|e| bad_document("Xet reconstruction", e))?;
                    return Ok(Some(doc));
                }
                416 => return Ok(None),
                // Expired or revoked: one new token, then upstream's answer.
                401 | 403 if !fresh => {
                    self.xet.forget(&key);
                }
                _ => return Err(refusal(&resp)),
            }
        }
    }

    pub(super) async fn xet_xorb_range_impl(
        &self,
        url: &str,
        range: XetHttpRange,
    ) -> Result<ByteStream, HfError> {
        let want = range.length();
        if range.start > range.end || want > MAX_XORB_BYTES {
            return Err(HfError::Core(CoreError::Registry(format!(
                "a xorb range of {want} bytes is above {MAX_XORB_BYTES}"
            ))));
        }
        let url = reqwest::Url::parse(url).map_err(|e| bad_document("xorb URL", e))?;
        let private = self.hub_is_private().await;
        check_target(&url, private).await?;
        let resp = self
            .cas_client(private)
            .get(url)
            .header(reqwest::header::RANGE, range.header())
            .send()
            .await
            .map_err(to_registry_error)?;
        if resp.status().as_u16() != 206 {
            return Err(refusal(&resp));
        }
        let content_range = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let expected = format!("bytes {}-{}/", range.start, range.end);
        let length_ok = resp.content_length().is_none_or(|n| n == want);
        if !content_range.starts_with(&expected) || !length_ok {
            return Err(HfError::Core(CoreError::Registry(format!(
                "the xorb host answered '{content_range}' for {}",
                range.header()
            ))));
        }
        let body = idle_cut(
            Box::pin(resp.bytes_stream().map_err(to_registry_error)),
            self.idle,
        );
        Ok(exactly(body, want))
    }
}

/// `body`, failing once it passes `want` bytes or ends short of it.
fn exactly(body: ByteStream, want: u64) -> ByteStream {
    Box::pin(futures::stream::unfold(
        Some((body, 0u64)),
        move |state| async move {
            let (mut body, seen) = state?;
            let short = |seen: u64| {
                CoreError::Registry(format!("the xorb host sent {seen} of {want} bytes"))
            };
            match body.next().await {
                Some(Ok(chunk)) => {
                    let seen = seen + chunk.len() as u64;
                    if seen > want {
                        Some((Err(short(seen)), None))
                    } else {
                        Some((Ok(chunk), Some((body, seen))))
                    }
                }
                Some(Err(e)) => Some((Err(e), None)),
                None if seen < want => Some((Err(short(seen)), None)),
                None => None,
            }
        },
    ))
}
