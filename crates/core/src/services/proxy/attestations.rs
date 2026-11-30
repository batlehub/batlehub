//! GitHub artifact attestations through a `github` registry (RFC 0052).
//!
//! mise reads a `404` from this lookup as "this tool has no attestations" and
//! skips its check, so the one rule here is: `Ok(None)` (the handler's `404`)
//! only when the forge said `404` for a repository the registry can see
//! (the adapter decides that), and every other outcome is an error.

use std::sync::Arc;
use std::time::Duration;

use crate::entities::{PackageId, PackageMetadata};
use crate::error::CoreError;
use crate::ports::{AttestationQuery, CacheEntry};

use super::passthrough::{FetchOutcome, UpstreamBytes};
use super::{time_upstream_call, ProxyService};

/// One total deadline per lookup, below mise's own 30 s request timeout
/// (RFC 0052 §4.2 rule 7): a lookup that would outlive it is a `502`.
const DEADLINE: Duration = Duration::from_secs(25);

impl ProxyService {
    /// The attestations document for `digest` in `owner_repo`, bundles inlined,
    /// as JSON bytes; `None` for a relayed `404`.
    ///
    /// A non-empty answer is cached for `ttl` and may be served stale under
    /// `serve_stale_metadata`. A `404` and an empty answer are cached for the
    /// registry's `[registries.upstream_detail] negative_ttl_secs` under a key
    /// of their own that is only ever read fresh, so neither is served stale
    /// during an outage (rule 6). A lookup already running is joined rather
    /// than repeated, so mise's retries do not multiply upstream calls (rule 7).
    pub async fn forge_attestations(
        &self,
        registry: &str,
        owner_repo: &str,
        digest: &str,
        query: &AttestationQuery,
        ttl: Duration,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        let (client, negative_ttl) = {
            let hot = self.hot.read().await;
            let client = hot
                .registries
                .get(registry)
                .cloned()
                .ok_or_else(|| CoreError::UnknownRegistry(registry.to_owned()))?;
            let cfg = hot
                .upstream_detail
                .get(registry)
                .cloned()
                .unwrap_or_default();
            (client, cfg.negative_ttl)
        };
        let key = format!(
            "attestations:{registry}:{owner_repo}:{digest}:{}",
            serde_json::to_string(&query.pairs()).unwrap_or_default()
        );
        let negative_key = format!("{key}:negative");
        if let Some(answer) = self.negative_attestations(&negative_key).await {
            return Ok(answer);
        }
        // Held until this lookup's answer is cached; a joiner re-reads it.
        let flight = self.discovery.claim(&key, DEADLINE).await;
        if flight.is_none() {
            if let Some(answer) = self.negative_attestations(&negative_key).await {
                return Ok(answer);
            }
        }
        let label: Arc<str> = Arc::from(registry);
        let mut negative = false;
        let answer = self
            .cached_passthrough(registry, &key, Some(ttl), || async {
                let forge = client.forge().ok_or_else(|| {
                    CoreError::NotSupported(format!("registry '{registry}' is not a git forge"))
                })?;
                let lookup =
                    tokio::time::timeout(DEADLINE, forge.attestations(owner_repo, digest, query));
                let doc = time_upstream_call(&label, "attestations", &self.metrics, async {
                    lookup.await.map_err(|_| {
                        CoreError::Registry(format!(
                            "attestation lookup exceeded {}s",
                            DEADLINE.as_secs()
                        ))
                    })?
                })
                .await?;
                let Some(doc) = doc else {
                    negative = true;
                    return Ok(FetchOutcome::Definite {
                        status: 404,
                        bytes: UpstreamBytes::json(Vec::new()),
                    });
                };
                let body = serde_json::to_vec(&doc).map_err(|e| CoreError::Other(e.into()))?;
                let empty = doc
                    .get("attestations")
                    .and_then(|a| a.as_array())
                    .is_none_or(Vec::is_empty);
                negative = empty;
                Ok(if empty {
                    FetchOutcome::Definite {
                        status: 200,
                        bytes: UpstreamBytes::json(body),
                    }
                } else {
                    FetchOutcome::Cacheable(UpstreamBytes::json(body))
                })
            })
            .await?;
        if negative && !negative_ttl.is_zero() {
            let entry = CacheEntry {
                metadata: PackageMetadata {
                    id: PackageId::new(registry, &negative_key, ""),
                    published_at: None,
                    download_url: None,
                    checksum: None,
                    is_signed: None,
                    // A `404` is stored as an empty body: an empty `200` is JSON.
                    extra: UpstreamBytes::json(if answer.status == 404 {
                        Vec::new()
                    } else {
                        answer.bytes.body.clone()
                    })
                    .encode(),
                    cache_control: None,
                },
                cached_at: chrono::Utc::now(),
                expires_at: None,
            };
            if let Err(e) = self
                .cache
                .set(&negative_key, entry, Some(negative_ttl))
                .await
            {
                tracing::warn!(key = %negative_key, error = %e, "caching a negative attestation answer failed");
            }
        }
        drop(flight);
        Ok((answer.status != 404).then_some(answer.bytes.body))
    }

    /// A fresh negative answer: `Some(None)` for a remembered `404`,
    /// `Some(Some(body))` for a remembered empty `200`. Never read stale.
    async fn negative_attestations(&self, negative_key: &str) -> Option<Option<Vec<u8>>> {
        let entry = self.cache.get(negative_key).await.ok()??;
        let body = UpstreamBytes::decode(&entry.metadata.extra)?.body;
        Some((!body.is_empty()).then_some(body))
    }
}
