//! The plain data of a git mirror (RFC 0056 §5.4, §6.2): what crosses the
//! [`GitMirror`](crate::ports::GitMirror) port. No gix type appears here;
//! ref names are validated where snapshots are read and refreshed, in
//! `batlehub_adapters::git::snapshot`.

use chrono::{DateTime, Utc};

use super::RegistryKind;

/// The most segments a GitLab repository path may have (§7.3).
pub const GIT_MAX_NESTED_SEGMENTS: usize = 20;

/// A mirrored repository: a forge registry and a repository path, lowercased
/// (§14 q17) so one repository is one mirror, one lease and one cap.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GitRepo {
    registry: String,
    path: String,
}

/// Why a repository path is refused. Fixed texts: none echoes the path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitRepoError {
    #[error("git is served only by a forge registry")]
    NotForge,
    #[error("a repository path segment is not [A-Za-z0-9._-]+, or is '.', '..' or '-'")]
    Segment,
    #[error("wrong number of segments in the repository path")]
    SegmentCount,
}

impl GitRepo {
    /// Validate `path` per segment (§7.3) and lowercase it: two segments on
    /// GitHub and Forgejo, 2 to [`GIT_MAX_NESTED_SEGMENTS`] on GitLab, each
    /// `[A-Za-z0-9._-]+` and never `.`, `..` or `-` (so GitLab's `/-/` routes
    /// are never read as a repository). A `.git` suffix is the caller's to strip.
    pub fn parse(kind: RegistryKind, registry: &str, path: &str) -> Result<Self, GitRepoError> {
        if !kind.is_forge() {
            return Err(GitRepoError::NotForge);
        }
        let segments: Vec<&str> = path.split('/').collect();
        let count_ok = if kind == RegistryKind::Gitlab {
            (2..=GIT_MAX_NESTED_SEGMENTS).contains(&segments.len())
        } else {
            segments.len() == 2
        };
        if !count_ok {
            return Err(GitRepoError::SegmentCount);
        }
        let segment_ok = |s: &&str| {
            !s.is_empty()
                && !matches!(*s, "." | ".." | "-")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        if !segments.iter().all(segment_ok) {
            return Err(GitRepoError::Segment);
        }
        Ok(Self {
            registry: registry.to_owned(),
            path: path.to_ascii_lowercase(),
        })
    }

    pub fn registry(&self) -> &str {
        &self.registry
    }

    /// The lowercased repository path, `owner/repo` or `group/…/repo`.
    pub fn path(&self) -> &str {
        &self.path
    }
}

impl std::fmt::Display for GitRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.registry, self.path)
    }
}

/// A SHA-1 as 40 lowercase hex digits: an object id or a pack checksum.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GitOid(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a 40-hex SHA-1")]
pub struct GitOidError;

impl GitOid {
    /// Accepts upper- or lowercase hex, stores lowercase.
    pub fn parse(hex: &str) -> Result<Self, GitOidError> {
        if hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Self(hex.to_ascii_lowercase()))
        } else {
            Err(GitOidError)
        }
    }

    /// The null id: the target an unborn `HEAD` is advertised with.
    pub fn null() -> Self {
        Self("0".repeat(40))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for GitOid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One ref of a snapshot, under `refs/heads/` or `refs/tags/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRef {
    pub name: String,
    pub target: GitOid,
    /// For an annotated tag, the commit its chain ends at.
    pub peeled: Option<GitOid>,
    /// A tag's tagger date, else its commit date: what the age gate reads
    /// without opening a pack (§14 q9).
    pub date: Option<DateTime<Utc>>,
}

/// One pack a snapshot needs, with the sizes a fetch acquires from the byte
/// budget before reading it (§14 q9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPack {
    pub checksum: GitOid,
    pub pack_bytes: u64,
    pub index_bytes: u64,
}

/// One generation of a mirror: `refs/{generation}.json` (§5.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSnapshot {
    pub repo: GitRepo,
    /// From a Postgres sequence: no two writers name the same snapshot.
    pub generation: u64,
    /// The generation this one replaced, whose refs a `want` is also checked
    /// against (§14 q18).
    pub previous: Option<u64>,
    pub fetched_at: DateTime<Utc>,
    /// What `HEAD` points at, e.g. `refs/heads/main`; `None` when unborn.
    pub head: Option<String>,
    pub refs: Vec<GitRef>,
    pub packs: Vec<GitPack>,
}

impl GitSnapshot {
    /// The bytes a fetch holds in memory for this snapshot's packs and indexes.
    pub fn pack_bytes(&self) -> u64 {
        self.packs.iter().fold(0u64, |sum, p| {
            sum.saturating_add(p.pack_bytes)
                .saturating_add(p.index_bytes)
        })
    }
}

/// How one repository of a warm job ended (RFC 0056 §14 q19).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum GitWarmResult {
    /// Not reached yet.
    Pending,
    /// A new generation was published.
    Updated,
    /// Refreshed within `branch_ttl_secs`, or nothing new upstream.
    Fresh,
    Failed,
    /// Refused as larger than `max_repo_bytes` or a fixed bound.
    TooLarge,
    /// A glob entry: it names no repository to fetch.
    Skipped,
}

/// One repository of a warm job.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct GitWarmItem {
    /// The repository, or the glob entry skipped.
    pub repo: String,
    pub result: GitWarmResult,
    /// The mirror's pack bytes once warmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// A fixed text: why it failed or was skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A warm job: the mirrors of one registry filled ahead of time, one
/// repository at a time, in the background (RFC 0056 §6.5, §14 q19).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct GitWarmJob {
    pub id: String,
    pub registry: String,
    pub created_at: DateTime<Utc>,
    /// `None` while the job runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    pub items: Vec<GitWarmItem>,
}

/// One repository the mirror has attempted, as its head row stands: what the
/// console's mirror line counts (RFC 0056 §4.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHeadStatus {
    pub repo: GitRepo,
    /// When the snapshot served was fetched; `None` while nothing is held.
    pub fetched_at: Option<DateTime<Utc>>,
    /// The snapshot's pack and index bytes; `0` while nothing is held.
    pub bytes: u64,
    /// The last refresh was refused as larger than `max_repo_bytes` or a
    /// fixed bound (`git.too-large`, §4.3).
    pub too_large: bool,
}

/// A repository whose last refresh was refused as too large.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct GitTooLarge {
    pub repo: String,
    /// The snapshot it is served from, stale; absent when none is held and a
    /// clone answers `ERR … exceeds max_repo_bytes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub served_from: Option<DateTime<Utc>>,
}

/// A registry's git mirrors as the console's registry view shows them (RFC
/// 0056 §4.4): only the entries and repositories the caller may clone.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct GitMirrorStatus {
    pub registry: String,
    /// The `[git] repos` entries the caller may clone.
    pub entries: u32,
    /// The repositories with a snapshot held.
    pub mirrored: u32,
    /// Their snapshots' pack and index bytes.
    pub bytes: u64,
    /// The newest of their fetches; absent while nothing is held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refreshed_at: Option<DateTime<Utc>>,
    /// The repositories refused as too large at their last refresh.
    pub too_large: Vec<GitTooLarge>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mixed_case_path_is_lowercased() {
        let repo = GitRepo::parse(RegistryKind::Github, "gh", "RBenv/Ruby-Build").unwrap();
        assert_eq!(repo.path(), "rbenv/ruby-build");
        assert_eq!(repo.to_string(), "gh/rbenv/ruby-build");
    }

    #[test]
    fn paths_are_validated_per_kind() {
        use GitRepoError::*;
        let gh = |p| GitRepo::parse(RegistryKind::Github, "gh", p).map(|_| ());
        assert_eq!(gh("a/b"), Ok(()));
        assert_eq!(gh("a"), Err(SegmentCount));
        assert_eq!(gh("a/b/c"), Err(SegmentCount));
        for bad in [
            "a/..", "a/.", "a/-", "a/", "a/b c", "a/b\n", "a/b\0", "a/%2e",
        ] {
            assert_eq!(gh(bad), Err(Segment), "{bad:?}");
        }
        let gl = |p| GitRepo::parse(RegistryKind::Gitlab, "gl", p).map(|_| ());
        assert_eq!(gl("group/sub/repo"), Ok(()));
        assert_eq!(gl("group/-/raw"), Err(Segment));
        assert_eq!(gl(&vec!["a"; 21].join("/")), Err(SegmentCount));
        assert_eq!(
            GitRepo::parse(RegistryKind::Npm, "npm", "a/b"),
            Err(NotForge)
        );
    }

    #[test]
    fn oids_are_forty_hex_lowercased() {
        let upper = "A".repeat(40);
        assert_eq!(GitOid::parse(&upper).unwrap().as_str(), "a".repeat(40));
        for bad in [
            "",
            "g".repeat(40).as_str(),
            "a".repeat(39).as_str(),
            "a".repeat(64).as_str(),
        ] {
            assert!(GitOid::parse(bad).is_err(), "{bad}");
        }
    }
}
