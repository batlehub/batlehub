//! GitHub artifact attestations through a `github` registry (RFC 0052).
//!
//! mise reads a `404` from this lookup as "this tool has no attestations" and
//! skips its check, so the one rule here is: `Ok(None)` (the handler's `404`)
//! only when the forge said `404` for a repository the registry can see
//! (the adapter decides that), and every other outcome is an error.

use std::sync::Arc;
use std::time::Duration;

use crate::error::CoreError;
use crate::ports::AttestationQuery;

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
    /// `serve_stale_metadata`. A `404` and an empty answer are never cached,
    /// so neither can be served stale during an outage (rule 6).
    ///
    /// shortcut: no join of concurrent fills and no negative cache, so a burst
    /// of retries for a digest without attestations costs two upstream calls
    /// each; add a single-flight map if the budget gauges show it.
    pub async fn forge_attestations(
        &self,
        registry: &str,
        owner_repo: &str,
        digest: &str,
        query: &AttestationQuery,
        ttl: Duration,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        let client = self
            .hot
            .read()
            .await
            .registries
            .get(registry)
            .cloned()
            .ok_or_else(|| CoreError::UnknownRegistry(registry.to_owned()))?;
        let key = format!(
            "attestations:{registry}:{owner_repo}:{digest}:{}",
            serde_json::to_string(&query.pairs()).unwrap_or_default()
        );
        let label: Arc<str> = Arc::from(registry);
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
        Ok((answer.status != 404).then_some(answer.bytes.body))
    }
}
