//! The snapshot document, `refs/{generation}.json` (RFC 0056 §5.4).
//!
//! A snapshot read back from storage, or carried by a bundle, is input
//! (§7.3): [`decode`] checks it names the repository and generation it was
//! read as, that every ref name is one git accepts (a NUL or a newline would
//! inject capabilities into a v0 line, §4.2), that every id is 40 hex, and that
//! every pack is a bare checksum — a pack is stored by checksum only, so a
//! snapshot cannot name a key outside its own repository's prefix.

use batlehub_core::entities::{GitOid, GitPack, GitRef, GitRepo, GitSnapshot};
use batlehub_core::ports::GitMirrorError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The largest snapshot written or read (§14 q10).
pub const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

/// The most refs one snapshot holds (§14 q10).
pub const MAX_REFS: usize = 100_000;

const FORMAT: u32 = 1;

/// Why a snapshot is refused. Fixed texts: none quotes the document.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    #[error("snapshot over the size or ref-count bound")]
    TooLarge,
    #[error("snapshot is not valid JSON of this format")]
    Malformed,
    #[error("snapshot names another repository or generation")]
    Mismatch,
    #[error("snapshot holds an invalid ref name")]
    RefName,
    #[error("snapshot holds a duplicate ref")]
    DuplicateRef,
    #[error("snapshot holds an id or pack checksum that is not 40 hex")]
    ObjectId,
    #[error("snapshot's previous generation is not older than itself")]
    Previous,
}

impl From<SnapshotError> for GitMirrorError {
    fn from(e: SnapshotError) -> Self {
        match e {
            SnapshotError::TooLarge => GitMirrorError::TooLarge,
            _ => GitMirrorError::InvalidSnapshot,
        }
    }
}

/// A name `refs` may hold: one git accepts (`gix_validate`), under
/// `refs/heads/` or `refs/tags/`. Also what a refresh checks every ref the
/// forge advertises against before storing it.
pub fn validate_ref_name(name: &str) -> Result<(), SnapshotError> {
    let namespaced = name
        .strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/tags/"))
        .is_some_and(|rest| !rest.is_empty());
    if namespaced && gix_validate::reference::name(name.as_bytes().into()).is_ok() {
        Ok(())
    } else {
        Err(SnapshotError::RefName)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Doc {
    format: u32,
    registry: String,
    repo: String,
    generation: u64,
    previous: Option<u64>,
    fetched_at: DateTime<Utc>,
    head: Option<String>,
    refs: Vec<RefDoc>,
    packs: Vec<PackDoc>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RefDoc {
    name: String,
    target: String,
    peeled: Option<String>,
    date: Option<DateTime<Utc>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackDoc {
    checksum: String,
    pack_bytes: u64,
    index_bytes: u64,
}

/// The document for `snapshot`, refused when it would break a bound
/// [`decode`] enforces.
pub fn encode(snapshot: &GitSnapshot) -> Result<Vec<u8>, SnapshotError> {
    check(snapshot)?;
    let doc = Doc {
        format: FORMAT,
        registry: snapshot.repo.registry().to_owned(),
        repo: snapshot.repo.path().to_owned(),
        generation: snapshot.generation,
        previous: snapshot.previous,
        fetched_at: snapshot.fetched_at,
        head: snapshot.head.clone(),
        refs: snapshot
            .refs
            .iter()
            .map(|r| RefDoc {
                name: r.name.clone(),
                target: r.target.to_string(),
                peeled: r.peeled.as_ref().map(ToString::to_string),
                date: r.date,
            })
            .collect(),
        packs: snapshot
            .packs
            .iter()
            .map(|p| PackDoc {
                checksum: p.checksum.to_string(),
                pack_bytes: p.pack_bytes,
                index_bytes: p.index_bytes,
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&doc).map_err(|_| SnapshotError::Malformed)?;
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err(SnapshotError::TooLarge);
    }
    Ok(bytes)
}

/// Read the snapshot stored at `repo`'s `refs/{generation}.json`.
pub fn decode(repo: &GitRepo, generation: u64, bytes: &[u8]) -> Result<GitSnapshot, SnapshotError> {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err(SnapshotError::TooLarge);
    }
    let doc: Doc = serde_json::from_slice(bytes).map_err(|_| SnapshotError::Malformed)?;
    if doc.format != FORMAT {
        return Err(SnapshotError::Malformed);
    }
    if doc.registry != repo.registry() || doc.repo != repo.path() || doc.generation != generation {
        return Err(SnapshotError::Mismatch);
    }
    let oid = |s: &str| GitOid::parse(s).map_err(|_| SnapshotError::ObjectId);
    let refs = doc
        .refs
        .into_iter()
        .map(|r| {
            Ok(GitRef {
                target: oid(&r.target)?,
                peeled: r.peeled.as_deref().map(oid).transpose()?,
                name: r.name,
                date: r.date,
            })
        })
        .collect::<Result<Vec<_>, SnapshotError>>()?;
    let packs = doc
        .packs
        .into_iter()
        .map(|p| {
            Ok(GitPack {
                checksum: oid(&p.checksum)?,
                pack_bytes: p.pack_bytes,
                index_bytes: p.index_bytes,
            })
        })
        .collect::<Result<Vec<_>, SnapshotError>>()?;
    let snapshot = GitSnapshot {
        repo: repo.clone(),
        generation: doc.generation,
        previous: doc.previous,
        fetched_at: doc.fetched_at,
        head: doc.head,
        refs,
        packs,
    };
    check(&snapshot)?;
    Ok(snapshot)
}

fn check(snapshot: &GitSnapshot) -> Result<(), SnapshotError> {
    if snapshot.refs.len() > MAX_REFS {
        return Err(SnapshotError::TooLarge);
    }
    if snapshot.previous.is_some_and(|p| p >= snapshot.generation) {
        return Err(SnapshotError::Previous);
    }
    if let Some(head) = &snapshot.head {
        validate_ref_name(head)?;
    }
    let mut seen = std::collections::HashSet::with_capacity(snapshot.refs.len());
    for r in &snapshot.refs {
        validate_ref_name(&r.name)?;
        if !seen.insert(r.name.as_str()) {
            return Err(SnapshotError::DuplicateRef);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use batlehub_core::entities::RegistryKind;

    fn repo() -> GitRepo {
        GitRepo::parse(RegistryKind::Github, "gh", "rbenv/ruby-build").unwrap()
    }

    fn snapshot() -> GitSnapshot {
        let a = GitOid::parse(&"a".repeat(40)).unwrap();
        let b = GitOid::parse(&"b".repeat(40)).unwrap();
        GitSnapshot {
            repo: repo(),
            generation: 7,
            previous: Some(3),
            fetched_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            head: Some("refs/heads/master".into()),
            refs: vec![
                GitRef {
                    name: "refs/heads/master".into(),
                    target: a.clone(),
                    peeled: None,
                    date: None,
                },
                GitRef {
                    name: "refs/tags/v20241225".into(),
                    target: b,
                    peeled: Some(a.clone()),
                    date: DateTime::from_timestamp(1_690_000_000, 0),
                },
            ],
            packs: vec![GitPack {
                checksum: a,
                pack_bytes: 1000,
                index_bytes: 100,
            }],
        }
    }

    fn doc_with(edit: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
        let mut v: serde_json::Value =
            serde_json::from_slice(&encode(&snapshot()).unwrap()).unwrap();
        edit(&mut v);
        serde_json::to_vec(&v).unwrap()
    }

    #[test]
    fn a_snapshot_round_trips() {
        let s = snapshot();
        assert_eq!(decode(&repo(), 7, &encode(&s).unwrap()).unwrap(), s);
    }

    #[test]
    fn ref_names_git_refuses_are_refused_at_read() {
        for bad in [
            "refs/heads/a\nb",
            "refs/heads/a\0b",
            "refs/heads/a b",
            "refs/heads/a..b",
            "refs/heads/a~1",
            "refs/heads/a:b",
            "refs/heads/",
            "refs/pull/1/head",
            "HEAD",
            "refs/tags/v1.lock",
        ] {
            assert_eq!(
                validate_ref_name(bad),
                Err(SnapshotError::RefName),
                "{bad:?}"
            );
            let bytes = doc_with(|v| v["refs"][0]["name"] = bad.into());
            assert_eq!(
                decode(&repo(), 7, &bytes),
                Err(SnapshotError::RefName),
                "{bad:?}"
            );
        }
        let bytes = doc_with(|v| v["head"] = "refs/heads/x\nshallow".into());
        assert_eq!(decode(&repo(), 7, &bytes), Err(SnapshotError::RefName));
    }

    #[test]
    fn a_pack_outside_the_prefix_is_refused() {
        let hex = "c".repeat(40);
        for bad in [
            format!("git/gh/other/repo/-/packs/pack-{hex}.pack"),
            format!("../../other/repo/-/packs/pack-{hex}"),
            format!("pack-{hex}"),
            "C".repeat(41),
        ] {
            let bytes = doc_with(|v| v["packs"][0]["checksum"] = bad.clone().into());
            assert_eq!(
                decode(&repo(), 7, &bytes),
                Err(SnapshotError::ObjectId),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_snapshot_read_as_another_repository_or_generation_is_refused() {
        let bytes = encode(&snapshot()).unwrap();
        let other = GitRepo::parse(RegistryKind::Github, "gh", "pyenv/pyenv").unwrap();
        assert_eq!(decode(&other, 7, &bytes), Err(SnapshotError::Mismatch));
        assert_eq!(decode(&repo(), 8, &bytes), Err(SnapshotError::Mismatch));
        let elsewhere = GitRepo::parse(RegistryKind::Github, "gh2", "rbenv/ruby-build").unwrap();
        assert_eq!(decode(&elsewhere, 7, &bytes), Err(SnapshotError::Mismatch));
    }

    #[test]
    fn malformed_and_oversized_documents_are_refused() {
        assert_eq!(decode(&repo(), 7, b"{"), Err(SnapshotError::Malformed));
        let extra = doc_with(|v| v["extra"] = 1.into());
        assert_eq!(decode(&repo(), 7, &extra), Err(SnapshotError::Malformed));
        let big = vec![b' '; MAX_SNAPSHOT_BYTES + 1];
        assert_eq!(decode(&repo(), 7, &big), Err(SnapshotError::TooLarge));
        let dup = doc_with(|v| v["refs"][1]["name"] = "refs/heads/master".into());
        assert_eq!(decode(&repo(), 7, &dup), Err(SnapshotError::DuplicateRef));
        let back = doc_with(|v| v["previous"] = 7.into());
        assert_eq!(decode(&repo(), 7, &back), Err(SnapshotError::Previous));
        let bad_id = doc_with(|v| v["refs"][0]["target"] = "zz".into());
        assert_eq!(decode(&repo(), 7, &bad_id), Err(SnapshotError::ObjectId));
    }
}
