//! Typed views of the Hub's JSON documents (RFC 0058 §5.1).
//!
//! The document itself travels as the `serde_json::Value` it was parsed into,
//! every field the instance does not interpret included, so a relay changes
//! only what a filter removes. These structs read the fields the instance does
//! interpret, out of that value; nothing is re-serialised from them.

use batlehub_core::ports::{HfRef, HfTreeEntry};
use serde::Deserialize;

/// `GET /api/{models,datasets}/{repo}/revision/{rev}`.
#[derive(Debug, Deserialize)]
pub(super) struct RevisionView {
    pub sha: String,
    #[serde(rename = "lastModified", default)]
    pub last_modified: Option<String>,
}

/// One entry of `tree` or `paths-info`.
#[derive(Debug, Deserialize)]
pub(super) struct TreeEntryView {
    #[serde(rename = "type")]
    pub kind: String,
    pub path: String,
    #[serde(default)]
    pub oid: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub lfs: Option<LfsView>,
    #[serde(rename = "xetHash", default)]
    pub xet_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct LfsView {
    pub oid: String,
    #[serde(default)]
    pub size: Option<u64>,
}

impl TreeEntryView {
    /// The file as an index row; `None` for a directory, or a file entry
    /// missing the blob id every Hub file has.
    pub fn into_entry(self) -> Option<HfTreeEntry> {
        if self.kind != "file" {
            return None;
        }
        let size = self.lfs.as_ref().and_then(|l| l.size).or(self.size)?;
        Some(HfTreeEntry {
            path: self.path,
            size,
            git_oid: self.oid?,
            lfs_oid: self.lfs.map(|l| l.oid),
            xet_hash: self.xet_hash,
        })
    }
}

/// `GET /api/{models,datasets}/{repo}/refs?include_prs=1`.
#[derive(Debug, Deserialize)]
pub(super) struct RefsView {
    #[serde(default)]
    pub branches: Vec<RefView>,
    #[serde(default)]
    pub tags: Vec<RefView>,
    #[serde(rename = "pullRequests", default)]
    pub pull_requests: Vec<RefView>,
    #[serde(default)]
    pub converts: Vec<RefView>,
}

#[derive(Debug, Deserialize)]
pub(super) struct RefView {
    pub name: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    #[serde(rename = "targetCommit")]
    pub target_commit: String,
}

impl From<RefView> for HfRef {
    fn from(r: RefView) -> Self {
        Self {
            name: r.name,
            git_ref: r.git_ref,
            target_commit: r.target_commit,
        }
    }
}
