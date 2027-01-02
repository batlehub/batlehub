//! Nexus REST ids and continuation tokens (RFC 0059 §4.3).
//!
//! Both are opaque to clients and neither is a capability: an id only names a
//! coordinate, and every read of one re-checks the caller's grant on it.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

const ID_VERSION: &str = "1";
const TOKEN_PREFIX: &str = "c1:";
const SEP: char = '\u{1f}';

/// A component is `(repository, name, version)`, the repository being its
/// Nexus name; an asset adds its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NexusId {
    pub repository: String,
    pub name: String,
    pub version: String,
    pub asset: Option<String>,
}

impl NexusId {
    pub fn component(repository: &str, name: &str, version: &str) -> Self {
        Self {
            repository: repository.to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
            asset: None,
        }
    }

    pub fn with_asset(mut self, path: &str) -> Self {
        self.asset = Some(path.to_owned());
        self
    }

    pub fn encode(&self) -> String {
        let mut raw =
            [ID_VERSION, &self.repository, &self.name, &self.version].join(&SEP.to_string());
        if let Some(asset) = &self.asset {
            raw.push(SEP);
            raw.push_str(asset);
        }
        URL_SAFE_NO_PAD.encode(raw)
    }

    /// `None` for anything this server did not mint, including an id of the
    /// wrong kind: a component id where an asset id is asked and back.
    pub fn decode(id: &str, want_asset: bool) -> Option<Self> {
        let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(id).ok()?).ok()?;
        let parts: Vec<&str> = raw.split(SEP).collect();
        let (repository, name, version, asset) = match parts.as_slice() {
            [ID_VERSION, r, n, v] if !want_asset => (r, n, v, None),
            [ID_VERSION, r, n, v, a] if want_asset && !a.is_empty() => (r, n, v, Some(*a)),
            _ => return None,
        };
        if repository.is_empty() || name.is_empty() || version.is_empty() {
            return None;
        }
        Some(Self {
            repository: (*repository).to_owned(),
            name: (*name).to_owned(),
            version: (*version).to_owned(),
            asset: asset.map(str::to_owned),
        })
    }
}

/// The offset of the next page, as a `continuationToken`.
pub fn encode_token(offset: u64) -> String {
    URL_SAFE_NO_PAD.encode(format!("{TOKEN_PREFIX}{offset}"))
}

pub fn decode_token(token: &str) -> Option<u64> {
    let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(token).ok()?).ok()?;
    raw.strip_prefix(TOKEN_PREFIX)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_keep_their_kind() {
        let c = NexusId::component("mvn", "org.acme:x", "1.0");
        assert_eq!(NexusId::decode(&c.encode(), false), Some(c.clone()));
        assert_eq!(NexusId::decode(&c.encode(), true), None);
        let a = c.with_asset("org/acme/x/1.0/x-1.0.jar");
        assert_eq!(NexusId::decode(&a.encode(), true), Some(a.clone()));
        assert_eq!(NexusId::decode(&a.encode(), false), None);
    }

    #[test]
    fn a_foreign_or_damaged_id_is_refused() {
        for bad in [
            "",
            "!!",
            "bm9wZQ",
            &URL_SAFE_NO_PAD.encode("2\u{1f}r\u{1f}n\u{1f}v"),
        ] {
            assert_eq!(NexusId::decode(bad, false), None, "{bad}");
        }
        let empty = URL_SAFE_NO_PAD.encode("1\u{1f}r\u{1f}\u{1f}v");
        assert_eq!(NexusId::decode(&empty, false), None);
    }

    #[test]
    fn tokens_round_trip() {
        assert_eq!(decode_token(&encode_token(150)), Some(150));
        assert_eq!(decode_token("garbage"), None);
        assert_eq!(decode_token(&URL_SAFE_NO_PAD.encode("c1:-3")), None);
    }
}
