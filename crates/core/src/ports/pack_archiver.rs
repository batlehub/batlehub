//! Reading and repacking caffeine packs (RFC 0055 §4.3–§4.4, §6.1).
//!
//! The port is codec-free: core has `tar` and `serde-saphyr` but neither
//! `zstd` nor `flate2`, so the archive walk lives in
//! `batlehub_adapters::registry::caffeine`. What is shared is here: the caps,
//! the refusals, and the typed `pack.yaml` (caffeine RFC 0001 §4.1), parsed
//! with unknown keys refused as caffeine parses it.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;

const MIB: u64 = 1024 * 1024;

/// Upper bounds on one archive walk: decompressed bytes and entries are
/// counted while reading, so a bomb is refused before it is unpacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackCaps {
    pub compressed_bytes: u64,
    pub unpacked_bytes: u64,
    pub entries: usize,
}

/// A published `.tar.zst` — caffeine's own caps (caffeine RFC 0001 §15 r14).
pub const PUBLISH_CAPS: PackCaps = PackCaps {
    compressed_bytes: 16 * MIB,
    unpacked_bytes: 64 * MIB,
    entries: 5_000,
};

/// A forge source tarball read by an import (RFC 0055 §4.3 import step 4).
/// What is kept under `subdir` is still held to [`PUBLISH_CAPS`].
pub const IMPORT_CAPS: PackCaps = PackCaps {
    compressed_bytes: 64 * MIB,
    unpacked_bytes: 256 * MIB,
    entries: 20_000,
};

/// The largest `pack.yaml` read (RFC 0055 §4.4).
pub const PACK_YAML_MAX_BYTES: u64 = 64 * 1024;

/// The largest root `README.md` prefix kept in [`PackMeta::readme`]; it goes
/// into `index_metadata`, so it is a summary, not the document.
pub const PACK_README_MAX_BYTES: usize = 64 * 1024;

/// A pack's metadata, as it goes into `index_metadata`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackMeta {
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub keywords: Vec<String>,
    pub requires: BTreeMap<String, PackRequire>,
    pub readme: Option<String>,
}

/// One `requires` entry. Only [`PackRequire::Hub`] is publishable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum PackRequire {
    Hub {
        hub: String,
        version: String,
    },
    /// A git source, a path, or a hub entry with no version — refused, kept
    /// as text so the refusal can name it (`git: https://… @ v0.3.0`).
    Other {
        source: String,
    },
}

/// Why a pack is refused. [`PackError::status`] is the HTTP answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackError {
    /// Not a zstd tar (publish) or gzip tar (import), or a corrupt one.
    BadArchive(String),
    /// Above a [`PackCaps`] bound.
    TooLarge(String),
    /// An entry rule, `pack.yaml` or `pipelines/` refusal.
    BadPack(String),
    /// `pack.yaml`'s `name` is not the coordinate's. `subdir` is the import's.
    NameMismatch {
        found: String,
        expected: String,
        subdir: Option<String>,
    },
    /// `pack.yaml`'s `version` is not the coordinate's.
    VersionMismatch { found: String, expected: String },
    /// `requires` entries that are not `{ hub, version }`, every one of them.
    NonHubRequires {
        name: String,
        version: String,
        entries: Vec<(String, String)>,
    },
}

impl PackError {
    pub fn status(&self) -> u16 {
        match self {
            Self::TooLarge(_) => 413,
            _ => 400,
        }
    }
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadArchive(m) | Self::TooLarge(m) | Self::BadPack(m) => f.write_str(m),
            Self::NameMismatch {
                found,
                expected,
                subdir: Some(dir),
            } => write!(f, "pack.yaml in {dir} is named '{found}', not '{expected}'"),
            Self::NameMismatch {
                found, expected, ..
            } => write!(f, "pack.yaml is named '{found}', not '{expected}'"),
            Self::VersionMismatch { found, expected } => write!(
                f,
                "pack.yaml version {found} does not match the coordinate {expected}"
            ),
            Self::NonHubRequires {
                name,
                version,
                entries,
            } => {
                write!(
                    f,
                    "{name} {version} requires packs this registry does not hold or you cannot see:"
                )?;
                for (dep, source) in entries {
                    write!(
                        f,
                        "\n  {dep} ({source}) — a hub version can only require hub packs"
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for PackError {}

impl From<PackError> for CoreError {
    fn from(e: PackError) -> Self {
        match e {
            PackError::TooLarge(_) => CoreError::PayloadTooLarge(e.to_string()),
            _ => CoreError::InvalidInput(e.to_string()),
        }
    }
}

/// `pack.yaml` as caffeine reads it (caffeine RFC 0001 §4.1, §6.1).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackFile {
    name: Option<String>,
    version: Option<String>,
    description: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
    #[serde(default)]
    requires: Option<BTreeMap<String, RequireEntry>>,
}

/// Every source shape caffeine knows, so a git or path entry is recognised
/// and listed rather than refused as an unknown key.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequireEntry {
    hub: Option<String>,
    version: Option<String>,
    git: Option<String>,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    subdir: Option<String>,
    path: Option<String>,
}

impl RequireEntry {
    fn into_require(self) -> PackRequire {
        match self {
            Self {
                hub: Some(hub),
                version: Some(version),
                git: None,
                git_ref: None,
                subdir: None,
                path: None,
            } => PackRequire::Hub { hub, version },
            Self {
                git: Some(url),
                git_ref,
                ..
            } => PackRequire::Other {
                source: match git_ref {
                    Some(r) => format!("git: {url} @ {r}"),
                    None => format!("git: {url}, no ref"),
                },
            },
            Self { path: Some(p), .. } => PackRequire::Other {
                source: format!("path: {p}"),
            },
            Self { hub: Some(h), .. } => PackRequire::Other {
                source: format!("hub: {h}, no version"),
            },
            _ => PackRequire::Other {
                source: "no source".to_owned(),
            },
        }
    }
}

impl PackMeta {
    /// Parse a root `pack.yaml` already capped at [`PACK_YAML_MAX_BYTES`].
    /// `name` and `version` are required here (a hub version needs both) and
    /// `version` is semver; `requires` may still hold [`PackRequire::Other`]
    /// entries — [`PackMeta::refuse_non_hub`] refuses them.
    pub fn parse(pack_yaml: &[u8], readme: Option<String>) -> Result<Self, PackError> {
        let text = std::str::from_utf8(pack_yaml)
            .map_err(|_| PackError::BadPack("pack.yaml is not UTF-8".to_owned()))?;
        let file: PackFile = serde_saphyr::from_str(text)
            .map_err(|e| PackError::BadPack(format!("pack.yaml: {e}")))?;
        let name = file
            .name
            .filter(|n| !n.is_empty())
            .ok_or_else(|| PackError::BadPack("pack.yaml has no name".to_owned()))?;
        let version = file
            .version
            .ok_or_else(|| PackError::BadPack("pack.yaml has no version".to_owned()))?;
        semver::Version::parse(&version).map_err(|e| {
            PackError::BadPack(format!("pack.yaml version {version} is not semver: {e}"))
        })?;
        Ok(Self {
            name,
            version,
            description: file.description,
            keywords: file.keywords,
            requires: file
                .requires
                .unwrap_or_default()
                .into_iter()
                .map(|(k, v)| (k, v.into_require()))
                .collect(),
            readme,
        })
    }

    /// Refuse every `requires` entry that is not `{ hub, version }`, listing
    /// them all (RFC 0055 §4.4; caffeine RFC 0001 §15 r22).
    pub fn refuse_non_hub(&self) -> Result<(), PackError> {
        let entries: Vec<(String, String)> = self
            .requires
            .iter()
            .filter_map(|(dep, req)| match req {
                PackRequire::Other { source } => Some((dep.clone(), source.clone())),
                PackRequire::Hub { .. } => None,
            })
            .collect();
        if entries.is_empty() {
            return Ok(());
        }
        Err(PackError::NonHubRequires {
            name: self.name.clone(),
            version: self.version.clone(),
            entries,
        })
    }
}

/// A repacked import: the deterministic `.tar.zst` and its metadata.
#[derive(Debug, Clone)]
pub struct RepackedPack {
    pub archive: Vec<u8>,
    pub meta: PackMeta,
}

/// Synchronous and CPU-bound: callers run it under `spawn_blocking`.
pub trait PackArchiver: Send + Sync {
    /// Validate a published `.tar.zst` against `{name}@{version}` under
    /// [`PUBLISH_CAPS`]: every §4.4 row but the `requires`-held check, which
    /// needs the database and is the caller's.
    fn validate(&self, archive: &[u8], name: &str, version: &str) -> Result<PackMeta, PackError>;

    /// Repack a forge source tarball (gzip tar with one top folder, which is
    /// dropped) as a deterministic `.tar.zst` of `subdir`, under
    /// [`IMPORT_CAPS`] while streaming. `name` must equal `pack.yaml`'s; the
    /// version is the file's. The result still crosses [`Self::validate`] on
    /// the publish path.
    fn repack(
        &self,
        source_tar_gz: &[u8],
        subdir: Option<&str>,
        name: &str,
    ) -> Result<RepackedPack, PackError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hub_and_lists_every_other_source() {
        let yaml = b"name: site-care\nversion: 1.4.0\ndescription: d\nkeywords: [web]\nrequires:\n  notify: { hub: notify, version: 2.1.0 }\n  tools: { git: https://x/t, ref: v0.3.0, subdir: tools }\n  local: { path: ../x }\n  bare: { hub: b }\n";
        let meta = PackMeta::parse(yaml, None).expect("parses");
        assert_eq!(
            meta.requires["notify"],
            PackRequire::Hub {
                hub: "notify".into(),
                version: "2.1.0".into()
            }
        );
        let err = meta.refuse_non_hub().expect_err("refused").to_string();
        assert!(err.contains("tools (git: https://x/t @ v0.3.0)"), "{err}");
        assert!(err.contains("local (path: ../x)"), "{err}");
        assert!(err.contains("bare (hub: b, no version)"), "{err}");
        assert!(err.starts_with("site-care 1.4.0 requires packs"), "{err}");
        let json = serde_json::to_value(&meta.requires["notify"]).expect("json");
        assert_eq!(
            json,
            serde_json::json!({"hub": "notify", "version": "2.1.0"})
        );
    }

    #[test]
    fn refuses_unknown_keys_missing_fields_and_non_semver() {
        for yaml in [
            "name: a\nversion: 1.0.0\nextra: 1\n",
            "name: a\nversion: 1.0.0\nrequires:\n  b: { hub: b, version: 1.0.0, foo: 1 }\n",
            "version: 1.0.0\n",
            "name: a\n",
            "name: a\nversion: '1.0'\n",
            "- not a mapping\n",
        ] {
            assert!(
                matches!(
                    PackMeta::parse(yaml.as_bytes(), None),
                    Err(PackError::BadPack(_))
                ),
                "{yaml}"
            );
        }
    }

    #[test]
    fn messages_match_the_rfc_mocks() {
        let e = PackError::VersionMismatch {
            found: "1.4.1".into(),
            expected: "1.4.0".into(),
        };
        assert_eq!(
            e.to_string(),
            "pack.yaml version 1.4.1 does not match the coordinate 1.4.0"
        );
        let e = PackError::NameMismatch {
            found: "notifier".into(),
            expected: "notify".into(),
            subdir: Some("packs/notify".into()),
        };
        assert_eq!(
            e.to_string(),
            "pack.yaml in packs/notify is named 'notifier', not 'notify'"
        );
        assert_eq!(PackError::TooLarge(String::new()).status(), 413);
        assert!(matches!(
            CoreError::from(PackError::TooLarge(String::new())),
            CoreError::PayloadTooLarge(_)
        ));
    }
}
