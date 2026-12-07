use serde::Deserialize;

#[cfg(test)]
pub(super) use crate::auth::oidc::JWKS_MIN_REFRESH;
pub(super) use crate::auth::oidc::{jwks_key, JwksCache};

#[derive(Deserialize)]
pub(super) struct OidcDiscovery {
    pub(super) issuer: String,
    pub(super) jwks_uri: String,
}
