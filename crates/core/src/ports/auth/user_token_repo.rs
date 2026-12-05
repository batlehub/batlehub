use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::entities::Role;
use crate::error::CoreError;

/// Who a personal access token belongs to.
///
/// A `user_id` on its own is not an identity: it is whatever string the
/// authenticating provider chose — an OIDC `sub`, a Kubernetes service account
/// username, a value an operator typed into a static `[[auth.tokens]]` entry.
/// Two providers can hand back the same string for entirely different people, so
/// the provider name has to travel with it. Listing and revocation used to match
/// on `user_id` alone, which meant any identity carrying the same string could
/// enumerate and destroy another principal's tokens.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TokenOwner {
    /// The `name` of the `[[auth]]` provider that authenticated the caller.
    pub provider: String,
    pub user_id: String,
}

impl TokenOwner {
    pub fn new(provider: impl Into<String>, user_id: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            user_id: user_id.into(),
        }
    }
}

#[derive(Clone)]
pub struct UserToken {
    pub id: Uuid,
    pub user_id: String,
    /// Provider that authenticated the session which created this token.
    pub provider: String,
    pub name: String,
    pub role: Role,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    /// When the token was last presented, or `None` if not since this was
    /// recorded. Not the same as "never used" for a token that predates the
    /// column.
    pub last_used_at: Option<DateTime<Utc>>,
    /// The source IP the token was last presented from, written with
    /// `last_used_at`. `None` until its first use since this was recorded —
    /// "unknown", which no `token_new_source` event is ever emitted against.
    pub last_used_ip: Option<String>,
    /// The creator's groups, snapshotted at creation and capped to a subset of
    /// what they held (RFC 0011-bis §4.4).
    ///
    /// A snapshot rather than a live lookup because there is nothing to look up
    /// *from*: a PAT has no session and no refresh token, so re-resolving from
    /// the IDP is not an option that exists. The cost is staleness — a developer
    /// who leaves a team keeps reading that team's packages until the token
    /// expires or is revoked — which is why the TTL is capped and mandatory and
    /// why offboarding means revoking tokens.
    ///
    /// Empty for every token minted before this column, which is exactly what
    /// those tokens already resolved to.
    pub groups: Vec<String>,
}

/// A token to create, as [`UserTokenRepository::create_token`] takes it.
///
/// Named fields because `name` and `token_hash` are adjacent `&str`s that a
/// positional call could swap without a compile error.
pub struct NewUserToken<'a> {
    pub id: Uuid,
    pub owner: &'a TokenOwner,
    pub name: &'a str,
    pub token_hash: &'a str,
    pub role: Role,
    pub expires_at: DateTime<Utc>,
    pub groups: &'a [String],
}

#[async_trait]
pub trait UserTokenRepository: Send + Sync {
    /// `groups` must already have been capped to the creator's own — see
    /// [`snapshot_pat_groups`]. A repository stores what it is handed; the
    /// subset invariant is decided where the creator's `Identity` is in scope,
    /// which is not here.
    ///
    /// [`snapshot_pat_groups`]: crate::entities::snapshot_pat_groups
    async fn create_token(&self, token: NewUserToken<'_>) -> Result<UserToken, CoreError>;

    /// Look up an active (non-expired, non-revoked) token by its SHA-256 hash.
    async fn find_by_hash(&self, token_hash: &str) -> Result<Option<UserToken>, CoreError>;

    async fn list_for_user(&self, owner: &TokenOwner) -> Result<Vec<UserToken>, CoreError>;

    /// Record that `id` was just presented, and from where. Returns the source
    /// recorded *before* this call (`None` if there was none), read in the
    /// same statement: it is what `token_new_source` compares against, so the
    /// cached row's `last_used_ip` never has to be fresh.
    ///
    /// Best-effort and off the critical path: a failure here must never turn a
    /// valid credential into a rejected one, so callers log and carry on.
    async fn touch_last_used(
        &self,
        id: Uuid,
        source_ip: Option<&str>,
    ) -> Result<Option<String>, CoreError>;

    /// Soft-delete a token. Returns true if a row was revoked.
    ///
    /// Scoped to `owner`, not just to the token id: a caller may only revoke
    /// what it owns, and ownership includes which provider it authenticated
    /// through.
    async fn revoke(&self, id: Uuid, owner: &TokenOwner) -> Result<bool, CoreError>;

    /// RFC 0015-bis §4.4: the group strings any personal access token has ever
    /// carried (`user_tokens.groups`, the creator's groups at creation) whose
    /// [`group_name_key`](crate::entities::group_name_key) is one of `names`.
    /// The only place this instance records a group at all: a sign-in records
    /// none. `None` when this store keeps no token groups.
    async fn groups_on_tokens(&self, names: &[String]) -> Result<Option<Vec<String>>, CoreError> {
        let _ = names;
        Ok(None)
    }

    /// RFC 0015-bis §4.5: `(principal, group)` for every group a **live**
    /// (unrevoked, unexpired) token of one of `principals` (`<provider>:<id>`)
    /// carries — access that outlives a removal of the user's own membership.
    /// `None` when this store keeps no token groups.
    async fn live_token_groups(
        &self,
        principals: &[String],
    ) -> Result<Option<Vec<(String, String)>>, CoreError> {
        let _ = principals;
        Ok(None)
    }

    /// RFC 0015-bis §4.3: whether `owner` holds or ever held a personal access
    /// token, in any state. One exact lookup. `false` for a store that keeps none.
    async fn token_owner_seen(&self, owner: &TokenOwner) -> Result<bool, CoreError> {
        let _ = owner;
        Ok(false)
    }

    /// RFC 0015-bis §4.4: up to `limit` token owners (`<provider>:<id>`) whose
    /// principal or bare id starts with `prefix`, ignoring case — the member
    /// lookup's second source. Empty for a store that keeps none.
    async fn token_owners_matching(
        &self,
        prefix: &str,
        limit: u64,
    ) -> Result<Vec<String>, CoreError> {
        let _ = (prefix, limit);
        Ok(Vec::new())
    }
}
