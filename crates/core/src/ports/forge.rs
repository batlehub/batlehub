//! The forge-specific ports (RFC 0019 §6.1): what a forge client can answer
//! about a ref, where a resolution is remembered, and the rate-limit budget
//! the proxy and the scan worker share.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::entities::{ForgeProvenance, RefKind};
use crate::error::CoreError;

/// What a forge said a ref points at, in one lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub kind: RefKind,
    /// The commit. For an annotated tag, the commit the tag object points at.
    pub sha: String,
    /// The tagger date for an annotated tag, the committer date for a branch
    /// head or a commit, when the lookup that classified the ref also carried
    /// it. `None` means "ask [`ForgeRegistry::commit`]".
    pub object_date: Option<DateTime<Utc>>,
    /// The tagger or committer, as the forge names them (login when it has
    /// one, else `name <email>`).
    pub publisher: Option<String>,
}

/// One commit, as the forge describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeCommit {
    pub sha: String,
    pub committed_at: Option<DateTime<Utc>>,
    pub committer: Option<String>,
}

/// The read-only questions a forge client answers beyond `RegistryClient`
/// (RFC 0019 §6.1). Reached through [`super::RegistryClient::forge`]; a
/// client that is not a forge returns `None` there and none of this applies.
#[async_trait]
pub trait ForgeRegistry: Send + Sync {
    /// Classify `git_ref` and resolve it to a commit: tag first, then branch,
    /// then `NotFound`. A ref that is both resolves as the tag — the
    /// documented order (RFC 0019 §4.2), pinned by the resolver's tests.
    ///
    /// A full commit SHA never reaches here; the resolver answers it without
    /// a call.
    async fn resolve_ref(
        &self,
        owner_repo: &str,
        git_ref: &str,
    ) -> Result<ResolvedTarget, CoreError>;

    /// The commit's date and committer, for the coordinates that resolved
    /// through a lookup that did not carry them.
    async fn commit(&self, owner_repo: &str, sha: &str) -> Result<ForgeCommit, CoreError>;

    /// Whether `name` is a branch of `owner_repo`. [`Self::resolve_ref`]
    /// answers a name that is both a tag and a branch as the tag; a caffeine
    /// import refuses that name instead (RFC 0055 §15 r16), and asks this.
    ///
    /// The default refuses, so an import through a client that cannot ask
    /// refuses rather than guesses.
    async fn has_branch(&self, _owner_repo: &str, _name: &str) -> Result<bool, CoreError> {
        Err(CoreError::NotSupported(
            "this forge client cannot look up a branch".to_owned(),
        ))
    }

    /// The repository's web page, as a caffeine import's provenance names it
    /// (RFC 0055 §4.2). `None` when the client cannot tell.
    fn repo_web_url(&self, _owner_repo: &str) -> Option<String> {
        None
    }

    /// The repository's tags, newest first as the forge orders them
    /// (RFC 0019 §4.1 `[api_reads]`, phase 3).
    ///
    /// The default refuses: a forge whose client has not implemented it
    /// answers `404` for the family rather than an empty list, because "this
    /// repository has no tags" and "this proxy cannot ask" are different
    /// facts and only one of them is about the repository.
    async fn tags(&self, _owner_repo: &str) -> Result<Vec<ForgeTag>, CoreError> {
        Err(CoreError::NotFound(
            "this forge client cannot list tags".to_owned(),
        ))
    }

    /// The repository's own document, reduced to [`ForgeRepository`]
    /// (`[api_reads]` family `repository`, ADR-0003). The default refuses,
    /// as [`Self::tags`] does.
    async fn repository(&self, _owner_repo: &str) -> Result<ForgeRepository, CoreError> {
        Err(CoreError::NotFound(
            "this forge client cannot read a repository".to_owned(),
        ))
    }

    /// What the forge can say about who made this object and whether that is
    /// verifiable (RFC 0019 phase 5).
    ///
    /// `asset_digest` names a release asset — `sha256:…` — when the
    /// coordinate is one; the commit's own signature is the answer
    /// otherwise. The default is `Missing`, which is what RFC 0019 says a
    /// forge without the capability reports: never a guess.
    async fn provenance(
        &self,
        _owner_repo: &str,
        _sha: &str,
        _asset_digest: Option<&str>,
    ) -> Result<ForgeProvenance, CoreError> {
        Ok(ForgeProvenance::Missing)
    }

    /// GitHub's attestations document for one asset digest, every bundle
    /// inlined (RFC 0052 §4.2 rules 3 to 5). `Ok(None)` only when the forge
    /// answered `404` for a repository this client can see: mise reads that
    /// as "no attestations" and skips its check, so every other failure is an
    /// error, never `None`.
    ///
    /// The default refuses: a forge without the endpoint must not look like
    /// one that has no attestations.
    async fn attestations(
        &self,
        _owner_repo: &str,
        _digest: &str,
        _query: &AttestationQuery,
    ) -> Result<Option<serde_json::Value>, CoreError> {
        Err(CoreError::NotSupported(
            "this forge client does not serve attestations".to_owned(),
        ))
    }
}

/// The two query parameters an attestation lookup forwards (RFC 0052 §4.2
/// rule 3), already bounded by the caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttestationQuery {
    /// At most 100.
    pub per_page: Option<u32>,
    /// A URI, at most 256 characters.
    pub predicate_type: Option<String>,
}

impl AttestationQuery {
    /// The query pairs, in a fixed order, for the upstream URL and the cache key.
    pub fn pairs(&self) -> Vec<(&'static str, String)> {
        let mut v = Vec::new();
        if let Some(n) = self.per_page {
            v.push(("per_page", n.to_string()));
        }
        if let Some(t) = &self.predicate_type {
            v.push(("predicate_type", t.clone()));
        }
        v
    }
}

/// A repository, reduced to what a reputation check reads (ADR-0003): the
/// fields keep GitHub's names because postmortem's `github` endpoint reads
/// them by name, and nothing else of the document is carried. Timestamps are
/// the forge's RFC 3339 text, unparsed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ForgeRepository {
    pub full_name: String,
    pub default_branch: String,
    pub stargazers_count: u64,
    pub archived: bool,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub pushed_at: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
}

/// One tag, in this proxy's own shape (RFC 0019 §4.1 `[api_reads]`).
///
/// Deliberately not the forge's JSON: a typed answer has no upstream URL in
/// it to rewrite, no field that means something different per forge, and no
/// room for a passthrough to grow into one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ForgeTag {
    pub name: String,
    /// The commit the tag points at — through the tag object for an
    /// annotated tag, directly for a lightweight one.
    pub sha: String,
    /// The tagger's date for an annotated tag, the commit's otherwise;
    /// `None` where the forge exposes neither (Forgejo's tag list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<DateTime<Utc>>,
}

/// A remembered resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRefResolution {
    pub kind: RefKind,
    pub sha: String,
    pub resolved_at: DateTime<Utc>,
    pub previous: Option<String>,
}

/// Where resolutions are remembered (`ref_resolutions`, RFC 0019 §6.3).
///
/// Keyed by `(registry, owner_repo, git_ref)`, with `owner_repo` compared
/// case-insensitively: every forge resolves a repository path regardless of
/// case, and the tarball route keys by the URL as typed where the git route
/// keys by the lowercased path. The table is what makes a
/// moved tag *detectable*: detection compares the forge's answer with the
/// one recorded here, so the first observation is trusted and any later
/// change is a finding.
#[async_trait]
pub trait RefResolutionRepository: Send + Sync {
    async fn get(
        &self,
        registry: &str,
        owner_repo: &str,
        git_ref: &str,
    ) -> Result<Option<StoredRefResolution>, CoreError>;

    /// Record `resolution`, keeping `previous` when the SHA changed.
    async fn upsert(
        &self,
        registry: &str,
        owner_repo: &str,
        git_ref: &str,
        resolution: &StoredRefResolution,
    ) -> Result<(), CoreError>;

    /// [`Self::get`] for many refs of one repository: the rows found, by
    /// ref. The default asks for each on its own.
    async fn get_many(
        &self,
        registry: &str,
        owner_repo: &str,
        git_refs: &[String],
    ) -> Result<HashMap<String, StoredRefResolution>, CoreError> {
        let mut out = HashMap::new();
        for git_ref in git_refs {
            if let Some(row) = self.get(registry, owner_repo, git_ref).await? {
                out.insert(git_ref.clone(), row);
            }
        }
        Ok(out)
    }

    /// [`Self::upsert`] for many refs of one repository, each ref once. The
    /// default writes each on its own.
    async fn upsert_many(
        &self,
        registry: &str,
        owner_repo: &str,
        rows: &[(String, StoredRefResolution)],
    ) -> Result<(), CoreError> {
        for (git_ref, resolution) in rows {
            self.upsert(registry, owner_repo, git_ref, resolution)
                .await?;
        }
        Ok(())
    }

    /// Every ref this instance has resolved for one repository, newest
    /// resolution first — the console's *moving refs* panel (RFC 0019 §6.5).
    ///
    /// The default answers none, so a store that cannot enumerate stays
    /// correct: the panel then says the instance remembers nothing, which is
    /// true of a deployment with no database.
    async fn list_for_repo(
        &self,
        _registry: &str,
        _owner_repo: &str,
    ) -> Result<Vec<(String, StoredRefResolution)>, CoreError> {
        Ok(Vec::new())
    }
}

/// Who is asking for budget (RFC 0019 §5.2).
///
/// The proxy always has priority: it refuses below a 10 % reserve, the
/// worker below 25 %, so under pressure the worker degrades first and the
/// proxy keeps serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetRole {
    Proxy,
    Worker,
}

impl BudgetRole {
    /// The fraction of the limit this role leaves untouched.
    pub fn reserve(&self) -> f64 {
        match self {
            Self::Proxy => 0.10,
            Self::Worker => 0.25,
        }
    }
}

/// What the forge last said about a token's budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitObservation {
    pub remaining: i64,
    pub limit: i64,
    pub reset_at: DateTime<Utc>,
}

/// Shared rate-limit state per `(registry, token fingerprint)`
/// (`rate_limit_budget`, RFC 0019 §5.2).
///
/// In the database rather than in the process because the whole point is
/// that two roles — the proxy and, with RFC 0018, the scan worker — on the
/// same token see one number. A caller that finds no observation yet is
/// allowed through: the first call is what produces one.
#[async_trait]
pub trait RateLimitBudget: Send + Sync {
    /// Whether `role` may make a call on this budget now.
    async fn acquire(
        &self,
        registry: &str,
        token_fingerprint: &str,
        role: BudgetRole,
    ) -> Result<bool, CoreError>;

    /// Record what the forge just reported.
    async fn observe(
        &self,
        registry: &str,
        token_fingerprint: &str,
        observation: RateLimitObservation,
    ) -> Result<(), CoreError>;
}

/// The decision [`RateLimitBudget::acquire`] makes, shared by every
/// implementation so the two stores cannot disagree.
///
/// `None` observation: allowed. Past `reset_at`: allowed, the window has
/// rolled. Otherwise allowed while `remaining` is above the role's reserve
/// of `limit`.
pub fn budget_allows(
    observation: Option<RateLimitObservation>,
    role: BudgetRole,
    now: DateTime<Utc>,
) -> bool {
    let Some(obs) = observation else {
        return true;
    };
    if now >= obs.reset_at {
        return true;
    }
    let reserve = (obs.limit as f64 * role.reserve()).ceil() as i64;
    obs.remaining > reserve
}

/// A stable, non-reversible name for a token, so the budget row can be
/// shared across registries that use the same one without storing it.
pub fn token_fingerprint(secret: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    match secret {
        Some(s) if !s.is_empty() => hex::encode(&Sha256::digest(s.as_bytes())[..16]),
        _ => "anonymous".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(remaining: i64, limit: i64, reset_in_secs: i64) -> RateLimitObservation {
        RateLimitObservation {
            remaining,
            limit,
            reset_at: Utc::now() + chrono::Duration::seconds(reset_in_secs),
        }
    }

    #[test]
    fn nothing_observed_yet_is_allowed() {
        assert!(budget_allows(None, BudgetRole::Proxy, Utc::now()));
        assert!(budget_allows(None, BudgetRole::Worker, Utc::now()));
    }

    #[test]
    fn the_proxy_keeps_ten_percent_and_the_worker_twenty_five() {
        let now = Utc::now();
        // 60/hour anonymous GitHub: proxy reserve 6, worker reserve 15.
        assert!(budget_allows(Some(obs(7, 60, 600)), BudgetRole::Proxy, now));
        assert!(!budget_allows(
            Some(obs(6, 60, 600)),
            BudgetRole::Proxy,
            now
        ));
        assert!(budget_allows(
            Some(obs(16, 60, 600)),
            BudgetRole::Worker,
            now
        ));
        assert!(!budget_allows(
            Some(obs(15, 60, 600)),
            BudgetRole::Worker,
            now
        ));
        // The proxy still goes when the worker is already refused.
        assert!(budget_allows(
            Some(obs(10, 60, 600)),
            BudgetRole::Proxy,
            now
        ));
    }

    #[test]
    fn a_rolled_window_is_allowed_again() {
        let now = Utc::now();
        assert!(budget_allows(Some(obs(0, 60, -1)), BudgetRole::Worker, now));
    }

    #[test]
    fn fingerprints_are_stable_and_never_the_secret() {
        let a = token_fingerprint(Some("ghp_secret"));
        assert_eq!(a, token_fingerprint(Some("ghp_secret")));
        assert_ne!(a, token_fingerprint(Some("ghp_other")));
        assert!(!a.contains("secret"));
        assert_eq!(token_fingerprint(None), "anonymous");
        assert_eq!(token_fingerprint(Some("")), "anonymous");
    }
}
