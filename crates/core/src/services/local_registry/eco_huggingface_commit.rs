//! The commit of a hosted Hugging Face repository (RFC 0058 §5.6 P3, P4):
//! `POST /api/{rt}/{repo}/commit/{rev}`, read as a stream of NDJSON lines.
//!
//! [`LocalRegistryService::hf_commit_begin`] judges the `header` line before
//! any file line is read (grants, tombstone, quota, the parent check, §14
//! q56); [`LocalRegistryService::hf_commit_line`] takes one operation at a
//! time and writes a regular file straight to its content key;
//! [`LocalRegistryService::hf_commit_finish`] assembles the trees, keeps the
//! `.gitattributes` covering every LFS path of the commit (§14 q25) and moves
//! the branch in one transaction, idempotent on (branch, parent, header,
//! operations).
//!
//! The quota a commit reserves at its header is a row of its own, an open
//! upload token with no `oid`: settled once by the finish or the abort that
//! deletes it, or refunded by the sweep when it expires, so a request dropped
//! mid-body leaks nothing. A regular file a commit writes is tracked by a
//! completed upload row reserving nothing (the header row holds its bytes),
//! so the unreferenced sweep ([`LocalRegistryService::hf_sweep`]) removes it
//! if no commit ever references it.

use std::time::Duration;

use bytes::Bytes;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::eco_huggingface_upload::{is_sha256, principal};
use super::{hf_content_key, hf_part_count, LocalRegistryService, PublishPolicyRequest};
use crate::entities::{HfPathVerdict, Identity, PackageId};
use crate::error::CoreError;
use crate::ports::{
    hash_upload_token, reservation_packages, HfCommit, HfCommitOutcome, HfCommitWrite,
    HfHeldObject, HfRefKind, HfUploadIssue, StorageMeta,
};
use crate::services::protocols::huggingface::{
    git,
    tree_build::{build_tree, TreeBuild, TreeOp},
};

/// The most operations one commit carries (§5.6 P3).
pub const HF_COMMIT_MAX_OPS: usize = 100_000;
/// The longest NDJSON line of a commit: a 1 MiB regular file in base64 and
/// its JSON (§5.6 P3).
pub const HF_COMMIT_LINE_MAX: usize = 1024 * 1024 * 3 / 2;
/// The most regular-file bytes, decoded, one commit writes (§14 q56).
pub const HF_COMMIT_REGULAR_MAX: u64 = 1024 * 1024 * 1024;
/// How long a promoted object no commit references is kept (§14 q34).
pub const HF_UNREFERENCED_AFTER: Duration = Duration::from_secs(24 * 3600);
/// The advisory lock of the replica that runs [`LocalRegistryService::hf_sweep`].
pub const HF_SWEEP_LEADER_KEY: i64 = 0x0058_5ee0_0000;
/// Rows one sweep pass handles per kind, per registry.
const SWEEP_BATCH: u32 = 500;
/// How many times a commit with no `parentCommit` is built again over a
/// branch another commit moved meanwhile, before it is refused as stale.
const STALE_RETRIES: usize = 8;

const GITATTRIBUTES: &str = ".gitattributes";
const MODEL_CARD: &str = "README.md";

/// The `header` line's `value` (`_commit_api.py:_prepare_commit_payload`).
#[derive(Debug, Clone, Default)]
pub struct HfCommitHeader {
    pub summary: String,
    pub description: Option<String>,
    pub parent_commit: Option<String>,
}

/// One operation line, its `file` content already decoded.
#[derive(Debug, Clone)]
pub enum HfCommitOp {
    File {
        path: String,
        content: Bytes,
    },
    LfsFile {
        path: String,
        oid: String,
        size: Option<u64>,
    },
    DeletedFile {
        path: String,
    },
    DeletedFolder {
        path: String,
    },
}

/// Why a commit is refused with `412`: the branch is not where the client
/// said it was.
#[derive(Debug)]
pub enum HfCommitError {
    Stale(String),
    Core(CoreError),
}

impl From<CoreError> for HfCommitError {
    fn from(e: CoreError) -> Self {
        Self::Core(e)
    }
}

/// A commit whose header was admitted, its operations so far.
#[derive(Debug)]
pub struct HfCommitSession {
    registry: String,
    name: String,
    branch: String,
    publisher: String,
    identity: Identity,
    head: HfCommit,
    client_parent: Option<String>,
    /// The head is maybe this very commit, sent again (§5.6 P3).
    replay_candidate: bool,
    message: Vec<u8>,
    ops: Vec<(String, TreeOp)>,
    lfs_paths: Vec<String>,
    /// The `.gitattributes` a `file` line of this commit wrote.
    attributes: Option<Bytes>,
    /// The model card a `file` line wrote (`Some(None)`: deleted, or sent
    /// over LFS, and so unread).
    card: Option<Option<Bytes>>,
    idem: Sha256,
    /// Quota recorded at the header; `charged` of it went to regular files.
    reserved: u64,
    charged: u64,
    /// The token hash of the row holding `reserved` until it is settled.
    reservation: String,
}

fn stale(branch: &str) -> HfCommitError {
    HfCommitError::Stale(format!("the branch '{branch}' moved; fetch and retry"))
}

fn too_large(what: &str) -> CoreError {
    CoreError::PayloadTooLarge(what.to_owned())
}

/// The YAML front matter of a model card: between a first `---` line and
/// the next one.
fn front_matter(text: &str) -> Option<&str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    rest.get(..rest.find("\n---")?)
}

/// Why a model card's front matter is not a YAML mapping, as the Hub's
/// `validate-yaml` answers it; `None` when it is one or when there is none.
/// `create_commit` asks before uploading any file of a commit holding
/// `README.md` (`hf_api.py:_validate_yaml`).
pub fn hf_card_yaml_error(readme: &str) -> Option<String> {
    let yaml = front_matter(readme)?;
    match serde_saphyr::from_str::<Option<std::collections::BTreeMap<String, serde_json::Value>>>(
        yaml,
    ) {
        Ok(_) => None,
        Err(e) => Some(format!(
            "the README.md front matter is not a YAML mapping: {e}"
        )),
    }
}

/// The licence `license:` of a model card's YAML front matter; a list is
/// joined with ` OR `, so it matches no single allowed licence (the
/// proxied card's rule, `card_license`).
pub fn hf_card_license(readme: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum License {
        One(String),
        Many(Vec<String>),
    }
    #[derive(Deserialize)]
    struct Card {
        license: Option<License>,
    }
    let card: Card =
        serde_saphyr::from_str(front_matter(std::str::from_utf8(readme).ok()?)?).ok()?;
    match card.license? {
        License::One(l) if !l.trim().is_empty() => Some(l),
        License::Many(l) if !l.is_empty() => Some(l.join(" OR ")),
        _ => None,
    }
}

impl LocalRegistryService {
    /// The `header` line (§5.6 P3): grants, the branch, the parent check,
    /// then `enforce_publish_policy` (tombstone, ownership, quota) with the
    /// regular-file bytes the body can at most carry, `body_len` × ¾ capped at
    /// [`HF_COMMIT_REGULAR_MAX`], reserved now and the unused part refunded
    /// at the end (§14 q29). Nothing is written before this passes.
    pub async fn hf_commit_begin(
        &self,
        (registry, name, branch): (&str, &str, &str),
        header: HfCommitHeader,
        body_len: u64,
        identity: &Identity,
    ) -> Result<HfCommitSession, HfCommitError> {
        self.hf_publishable(registry, name, identity).await?;
        let publisher = principal(identity)?.to_owned();
        let store = self.hf_upload_store().await;
        let head = match store.resolve_ref(registry, name, branch).await? {
            Some(r) if r.kind == HfRefKind::Branch => r.commit,
            Some(_) => {
                return Err(CoreError::InvalidInput(format!(
                    "'{branch}' is a tag of {name}; commit to a branch"
                ))
                .into())
            }
            None if branch.len() == 40 && branch.bytes().all(|b| b.is_ascii_hexdigit()) => {
                return Err(CoreError::InvalidInput(format!(
                    "'{branch}' is a commit id; commit to a branch"
                ))
                .into())
            }
            None => {
                return Err(CoreError::NotFound(format!(
                    "RevisionNotFound: {name} has no branch '{branch}'"
                ))
                .into())
            }
        };
        let head = store
            .get_commit(registry, name, &head)
            .await?
            .ok_or_else(|| CoreError::Database(format!("{name}: commit {head} is missing")))?;
        if let Some(p) = &header.parent_commit {
            if !(p.len() == 40 && p.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) {
                return Err(CoreError::InvalidInput(format!(
                    "parentCommit '{p}' is not a commit id"
                ))
                .into());
            }
        }
        let message = git::commit_message(&header.summary, header.description.as_deref());
        let replay_candidate = head.message == message
            && head.parent.is_some()
            && header
                .parent_commit
                .as_ref()
                .is_none_or(|p| Some(p) == head.parent.as_ref());
        if header
            .parent_commit
            .as_ref()
            .is_some_and(|p| *p != head.sha && !replay_candidate)
        {
            return Err(stale(branch));
        }
        let reserved = (body_len / 4 * 3).min(HF_COMMIT_REGULAR_MAX);
        self.enforce_publish_policy(
            &PublishPolicyRequest {
                registry,
                name,
                // The commit this one builds on: the coordinate a commit is
                // known by is not computed until its last line.
                version: &head.sha,
                artifact_len: reserved,
                signature_bytes: None,
                signature_type: None,
                artifact_key: None,
            },
            identity,
        )
        .await
        .map_err(|e| match e {
            CoreError::QuotaExceeded(why) => CoreError::access_denied(format!(
                "quota exceeded: this commit may carry {reserved} bytes of regular files; {why}"
            )),
            e => e,
        })?;
        let reservation = hash_upload_token(&crate::ports::new_secret_token());
        let issued = store
            .issue_upload_tokens(
                registry,
                &[HfUploadIssue {
                    token_hash: reservation.clone(),
                    repository: name.to_owned(),
                    oid: String::new(),
                    size: 0,
                    publisher: publisher.clone(),
                    staging_key: String::new(),
                    reserved_bytes: reserved,
                }],
                u32::MAX,
            )
            .await;
        if !matches!(issued, Ok(true)) {
            self.hf_refund((registry, name), &publisher, (reserved, 1))
                .await;
            issued?;
            return Err(
                CoreError::Database("the commit's reservation was not recorded".into()).into(),
            );
        }
        let mut idem = Sha256::new();
        idem.update(branch.as_bytes());
        idem.update([0]);
        idem.update(head.sha.as_bytes());
        idem.update([0]);
        idem.update(&message);
        idem.update([0]);
        Ok(HfCommitSession {
            registry: registry.to_owned(),
            name: name.to_owned(),
            branch: branch.to_owned(),
            publisher,
            identity: identity.clone(),
            head,
            client_parent: header.parent_commit,
            replay_candidate,
            message,
            ops: Vec::new(),
            lfs_paths: Vec::new(),
            attributes: None,
            card: None,
            idem,
            reserved,
            charged: 0,
            reservation,
        })
    }

    async fn hf_commit_path(
        &self,
        s: &HfCommitSession,
        path: &str,
        put: bool,
    ) -> Result<(), CoreError> {
        if path.len() > git::MAX_PATH_BYTES {
            return Err(too_large("path above 1 024 bytes"));
        }
        git::validate_commit_path(path)?;
        if !put {
            return Ok(());
        }
        let policy = self.hot.read().await.huggingface.get(&s.registry).cloned();
        if let Some(HfPathVerdict::Refuse(reason)) = policy.map(|p| p.judge_path(path)) {
            return Err(CoreError::access_denied(reason));
        }
        Ok(())
    }

    /// Write `bytes` at their content key, tracked by a completed upload row
    /// reserving nothing (the header row holds the quota) so the sweep
    /// reclaims them if no commit ever references them. Always written, never
    /// skipped when present: a sweep that judged the key unreferenced just
    /// before the row landed cannot leave this commit pointing at nothing.
    async fn hf_put_regular(
        &self,
        s: &HfCommitSession,
        bytes: Bytes,
    ) -> Result<(String, u64), CoreError> {
        let sha256 = hex::encode(Sha256::digest(&bytes));
        let size = bytes.len() as u64;
        let key = hf_content_key(&s.registry, &sha256);
        self.hf_upload_store()
            .await
            .record_completed_upload(
                &s.registry,
                &HfUploadIssue {
                    token_hash: hash_upload_token(&uuid::Uuid::new_v4().to_string()),
                    repository: s.name.clone(),
                    oid: sha256.clone(),
                    size,
                    publisher: s.publisher.clone(),
                    staging_key: String::new(),
                    reserved_bytes: 0,
                },
            )
            .await?;
        self.storage
            .store(
                &key,
                bytes,
                StorageMeta {
                    content_type: Some("application/octet-stream".to_owned()),
                    size: Some(size),
                    checksum: Some(sha256.clone()),
                },
            )
            .await?;
        Ok((sha256, size))
    }

    /// One operation line of an admitted commit.
    pub async fn hf_commit_line(
        &self,
        s: &mut HfCommitSession,
        op: HfCommitOp,
    ) -> Result<(), CoreError> {
        if s.ops.len() >= HF_COMMIT_MAX_OPS {
            return Err(too_large("commit above 100 000 operations"));
        }
        match op {
            HfCommitOp::File { path, .. } | HfCommitOp::LfsFile { path, .. }
                if path != GITATTRIBUTES && path.ends_with(&format!("/{GITATTRIBUTES}")) =>
            {
                return Err(CoreError::InvalidInput(format!(
                    "{path}: a hosted repository holds one {GITATTRIBUTES}, at its root: it \
                     marks the LFS files"
                )));
            }
            HfCommitOp::LfsFile { path, .. } if path == GITATTRIBUTES => {
                return Err(CoreError::InvalidInput(format!(
                    "{GITATTRIBUTES} is a regular file: git reads it from the tree, not from LFS"
                )));
            }
            HfCommitOp::File { path, content } => {
                self.hf_commit_path(s, &path, true).await?;
                let size = content.len() as u64;
                if s.charged + size > HF_COMMIT_REGULAR_MAX {
                    return Err(too_large(
                        "regular files above 1 GiB in one commit; split it into several commits",
                    ));
                }
                if s.charged + size > s.reserved {
                    return Err(CoreError::InvalidInput(
                        "the regular files decode to more bytes than the body carried".to_owned(),
                    ));
                }
                s.charged += size;
                if path == GITATTRIBUTES {
                    s.attributes = Some(content.clone());
                } else if path == MODEL_CARD {
                    s.card = Some(Some(content.clone()));
                }
                let blob = git::blob_id(&content);
                let (sha256, size) = self.hf_put_regular(s, content).await?;
                s.idem.update(format!("file\0{path}\0{sha256}\n"));
                s.ops.push((
                    path,
                    TreeOp::Put {
                        blob,
                        file: crate::ports::HfGitFile {
                            sha256,
                            size,
                            lfs: false,
                        },
                    },
                ));
            }
            HfCommitOp::LfsFile { path, oid, size } => {
                self.hf_commit_path(s, &path, true).await?;
                if !is_sha256(&oid) {
                    return Err(CoreError::InvalidInput(format!(
                        "lfsFile {path}: '{oid}' is not a lowercase hex SHA-256"
                    )));
                }
                let store = self.hf_upload_store().await;
                let mine = store
                    .completed_upload(&s.registry, &s.name, &s.publisher, &oid)
                    .await?
                    .is_some();
                if !mine
                    && !self
                        .hf_readable_holder(&s.registry, &oid, &s.identity)
                        .await?
                {
                    return Err(CoreError::access_denied(format!(
                        "lfsFile {path}: {oid} was neither uploaded by you to this repository \
                         nor is held in a repository you can read; upload it first"
                    )));
                }
                let held = self
                    .storage
                    .size(&hf_content_key(&s.registry, &oid))
                    .await?
                    .ok_or_else(|| {
                        CoreError::Conflict(format!(
                            "lfsFile {path}: the content of {oid} is gone; upload it again"
                        ))
                    })?;
                if size.is_some_and(|d| d != held) {
                    return Err(CoreError::InvalidInput(format!(
                        "lfsFile {path}: {oid} is {held} bytes, not {}",
                        size.unwrap_or_default()
                    )));
                }
                if path == MODEL_CARD {
                    // shortcut: a model card above 1 MiB is not read for its
                    // licence; read it from storage if one is ever seen.
                    s.card = Some(None);
                }
                s.idem.update(format!("lfs\0{path}\0{oid}\0{held}\n"));
                s.lfs_paths.push(path.clone());
                s.ops.push((
                    path,
                    TreeOp::Put {
                        blob: git::blob_id(git::lfs_pointer(&oid, held).as_bytes()),
                        file: crate::ports::HfGitFile {
                            sha256: oid,
                            size: held,
                            lfs: true,
                        },
                    },
                ));
            }
            HfCommitOp::DeletedFile { path } | HfCommitOp::DeletedFolder { path }
                if path == GITATTRIBUTES =>
            {
                return Err(CoreError::InvalidInput(
                    "a hosted repository keeps its .gitattributes: it marks the LFS files"
                        .to_owned(),
                ));
            }
            HfCommitOp::DeletedFile { path } => {
                self.hf_commit_path(s, &path, false).await?;
                if path == MODEL_CARD {
                    s.card = Some(None);
                }
                s.idem.update(format!("del\0{path}\n"));
                s.ops.push((path, TreeOp::Delete));
            }
            HfCommitOp::DeletedFolder { path } => {
                // `CommitOperationDelete` spells a folder with its trailing `/`.
                let path = path.strip_suffix('/').unwrap_or(&path).to_owned();
                if path == GITATTRIBUTES {
                    return Err(CoreError::InvalidInput(format!(
                        "a hosted repository keeps its {GITATTRIBUTES}: it marks the LFS files"
                    )));
                }
                self.hf_commit_path(s, &path, false).await?;
                s.idem.update(format!("delf\0{path}\n"));
                s.ops.push((path, TreeOp::DeleteFolder));
            }
        }
        Ok(())
    }

    /// The `.gitattributes` the commit's tree will hold, before the LFS paths
    /// are checked: the one the commit wrote, refused unless it still covers
    /// every LFS path `base`'s did, else `base`'s.
    async fn hf_base_attributes(
        &self,
        s: &HfCommitSession,
        base: &HfCommit,
    ) -> Result<String, CoreError> {
        let current = self
            .hf_tree_attributes(&s.registry, &s.name, &base.tree)
            .await?;
        let Some(bytes) = &s.attributes else {
            return Ok(current);
        };
        let replaced = String::from_utf8_lossy(bytes).into_owned();
        if !git::keeps_lfs_coverage(&current, &replaced) {
            return Err(CoreError::InvalidInput(format!(
                "{GITATTRIBUTES}: the new file must keep every filter line of the current one, \
                 in order, and add only filter=lfs lines, or a file already stored in LFS \
                 would stop being marked as such"
            )));
        }
        Ok(replaced)
    }

    /// The `.gitattributes` of `tree`, empty when it holds none.
    async fn hf_tree_attributes(
        &self,
        registry: &str,
        name: &str,
        tree: &str,
    ) -> Result<String, CoreError> {
        let Some(file) = self
            .hf_hosted_entry((registry, name), tree, GITATTRIBUTES)
            .await?
            .and_then(|e| e.file)
            .filter(|f| !f.lfs)
        else {
            return Ok(String::new());
        };
        let key = hf_content_key(registry, &file.sha256);
        let stored = self
            .storage
            .retrieve(&key)
            .await?
            .ok_or_else(|| CoreError::Storage(format!("{GITATTRIBUTES}: {key} is missing")))?;
        let bytes = crate::ports::collect_byte_stream(stored.stream).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The trees of the commit over `base`, its `.gitattributes` covering
    /// every LFS path the commit adds, and the content it references.
    async fn hf_assemble(
        &self,
        s: &HfCommitSession,
        base: &HfCommit,
    ) -> Result<(TreeBuild, Vec<HfHeldObject>), CoreError> {
        let mut ops = s.ops.clone();
        let attributes = self.hf_base_attributes(s, base).await?;
        if let Some(text) = git::cover_lfs(&attributes, s.lfs_paths.iter().map(String::as_str)) {
            let bytes = Bytes::from(text.into_bytes());
            let blob = git::blob_id(&bytes);
            // Written by the instance, charged to no one.
            let (sha256, size) = self.hf_put_regular(s, bytes).await?;
            ops.push((
                GITATTRIBUTES.to_owned(),
                TreeOp::Put {
                    blob,
                    file: crate::ports::HfGitFile {
                        sha256,
                        size,
                        lfs: false,
                    },
                },
            ));
        }
        let mut seen = std::collections::HashSet::new();
        let mut objects: Vec<HfHeldObject> = Vec::new();
        for (_, op) in &ops {
            if let TreeOp::Put { file, .. } = op {
                if seen.insert(file.sha256.clone()) {
                    objects.push(HfHeldObject {
                        sha256: file.sha256.clone(),
                        size: file.size,
                    });
                }
            }
        }
        let store = self.hf_upload_store().await;
        let build = build_tree(
            store.as_ref(),
            (&s.registry, &s.name),
            Some(&base.tree),
            ops,
        )
        .await?;
        Ok((build, objects))
    }

    /// The end of the body: the commit, or the one this request already
    /// made. The header's reservation is settled whatever the outcome.
    pub async fn hf_commit_finish(&self, s: HfCommitSession) -> Result<String, HfCommitError> {
        let result = self.hf_commit_write(&s).await;
        self.hf_commit_settle(&s, matches!(result, Ok((_, true))))
            .await;
        result.map(|(sha, _)| sha)
    }

    /// Give back what a commit refused mid-body reserved; its regular files
    /// reserved nothing of their own, and the sweep removes them.
    pub async fn hf_commit_abort(&self, s: HfCommitSession) {
        self.hf_commit_settle(&s, false).await;
    }

    /// Settle the header's reservation once: whoever deletes its row refunds
    /// it. A commit made keeps what its regular files used and its package;
    /// any other outcome gives everything back. A row already gone was
    /// refunded by the sweep (expired) or a repository delete.
    async fn hf_commit_settle(&self, s: &HfCommitSession, created: bool) {
        match self
            .hf_upload_store()
            .await
            .delete_upload_token(&s.reservation)
            .await
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                // The row expires and the sweep refunds it whole.
                tracing::warn!(registry = %s.registry, error = %e, "huggingface commit: reservation unsettled");
                return;
            }
        }
        let usage = match created {
            true => (s.reserved - s.charged, 0),
            false => (s.reserved, 1),
        };
        self.hf_refund((&s.registry, &s.name), &s.publisher, usage)
            .await;
    }

    /// The commit's id, and whether this request made it.
    async fn hf_commit_write(&self, s: &HfCommitSession) -> Result<(String, bool), HfCommitError> {
        if s.ops.is_empty() {
            return Err(CoreError::InvalidInput(
                "a commit carries at least one operation after its header".to_owned(),
            )
            .into());
        }
        let store = self.hf_upload_store().await;
        let (registry, name) = (s.registry.as_str(), s.name.as_str());
        if s.replay_candidate {
            if let Some(parent) = &s.head.parent {
                let parent = store
                    .get_commit(registry, name, parent)
                    .await?
                    .ok_or_else(|| CoreError::Database(format!("{name}: {parent} is missing")))?;
                // A failure means the operations do not apply to the parent:
                // not this commit sent again.
                if let Ok((build, _)) = self.hf_assemble(s, &parent).await {
                    if build.root == s.head.tree {
                        return Ok((s.head.sha.clone(), false));
                    }
                }
            }
            if s.client_parent.as_ref().is_some_and(|p| *p != s.head.sha) {
                return Err(stale(&s.branch));
            }
        }
        let mut base = s.head.clone();
        for _ in 0..STALE_RETRIES {
            let (build, objects) = self.hf_assemble(s, &base).await?;
            let mut commit = HfCommit {
                sha: String::new(),
                parent: Some(base.sha.clone()),
                tree: build.root,
                pseudonym: store.publisher_pseudonym(&s.publisher).await?,
                committed_at: chrono::Utc::now().timestamp(),
                message: s.message.clone(),
            };
            commit.sha = git::commit_id(&commit, registry);
            let sha = commit.sha.clone();
            let write = HfCommitWrite {
                commit,
                trees: build.trees,
                objects,
                idempotency_key: hex::encode(s.idem.clone().finalize()),
                publisher: s.publisher.clone(),
            };
            match store
                .commit(registry, name, &s.branch, &base.sha, &write)
                .await?
            {
                HfCommitOutcome::Created => {}
                HfCommitOutcome::Replayed(sha) => return Ok((sha, false)),
                // No parentCommit: the client asked for the branch's head,
                // whichever it is by now (§14 q56).
                HfCommitOutcome::StaleParent { head } if s.client_parent.is_none() => {
                    base = store
                        .get_commit(registry, name, &head)
                        .await?
                        .ok_or_else(|| CoreError::Database(format!("{name}: {head} is missing")))?;
                    continue;
                }
                HfCommitOutcome::StaleParent { .. } => return Err(stale(&s.branch)),
                HfCommitOutcome::NoBranch => {
                    return Err(CoreError::NotFound(format!(
                        "RevisionNotFound: {name} has no branch '{}'",
                        s.branch
                    ))
                    .into())
                }
            }
            let package = PackageId::new(registry, name, &sha);
            self.first_sight_after_publish(&package).await;
            self.hf_record_license(s, &base.sha, &package).await;
            if let Some(cache) = &self.explore_cache {
                cache.invalidate(Some(registry)).await;
            }
            return Ok((sha, true));
        }
        Err(stale(&s.branch))
    }

    /// The model card's licence at the new commit, where `license_gate` and
    /// the Explorer read it: the card this commit wrote, else the parent's.
    async fn hf_record_license(&self, s: &HfCommitSession, parent: &str, package: &PackageId) {
        let Some(sbom) = &self.sbom else { return };
        let license = match &s.card {
            Some(card) => card.as_deref().and_then(hf_card_license),
            None => sbom
                .repo
                .get_license_for_coordinate(&s.registry, &s.name, parent)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(package = %package, error = %e, "huggingface commit: parent licence unread");
                    None
                }),
        };
        let Some(license) = license else { return };
        let key = super::artifact_storage_key(&s.registry, &s.name, &package.version);
        if let Err(e) = sbom
            .record_declared_license(package, ("huggingface", &key), &license)
            .await
        {
            tracing::warn!(package = %package, error = %e, "huggingface commit: licence not recorded");
        }
    }

    /// Drop the staging of an open token its store deleted (expired, or its
    /// repository deleted) and refund its reservation.
    pub(super) async fn hf_release_open(&self, t: &crate::ports::HfUploadToken) {
        if !t.staging_key.is_empty() {
            if let Err(e) = self
                .storage
                .delete_segments(&t.staging_key, hf_part_count(t.size))
                .await
            {
                tracing::warn!(registry = %t.registry, error = %e, "huggingface: staging not deleted");
            }
        }
        self.hf_refund(
            (&t.registry, &t.repository),
            &t.publisher,
            (t.reserved_bytes, reservation_packages(t)),
        )
        .await;
    }

    /// [`Self::hf_sweep`] on every huggingface registry.
    pub async fn hf_sweep_all(&self) -> usize {
        let registries: Vec<String> = self.hot.read().await.huggingface.keys().cloned().collect();
        let mut removed = 0;
        for registry in registries {
            removed += self.hf_sweep(&registry, HF_UNREFERENCED_AFTER).await;
        }
        removed
    }

    /// The unreferenced-content sweep of one registry (§5.6 P3, §14 q34):
    /// expired, never completed uploads lose their staging and their
    /// reservation; completed uploads (and regular files of commits) older
    /// than `older_than` are dropped, their content with them unless a commit
    /// or a younger upload references it. Returns the content keys removed.
    ///
    /// Race: an upload of the same object completing between the listing and
    /// the delete is not seen. Completion promotes only onto an absent key,
    /// so its token would name deleted content until the commit, which
    /// checks the key's size and refuses with "upload it again"; a commit
    /// already past that check in the same instant is the window left.
    pub async fn hf_sweep(&self, registry: &str, older_than: Duration) -> usize {
        let store = self.hf_upload_store().await;
        match store.expire_upload_tokens(registry, SWEEP_BATCH).await {
            Ok(expired) => {
                for t in expired {
                    self.hf_release_open(&t).await;
                }
            }
            Err(e) => tracing::warn!(registry, error = %e, "huggingface sweep: expiry failed"),
        }
        let items = match store
            .sweepable_uploads(registry, older_than, SWEEP_BATCH)
            .await
        {
            Ok(items) => items,
            Err(e) => {
                tracing::warn!(registry, error = %e, "huggingface sweep: listing failed");
                return 0;
            }
        };
        let mut removed = 0;
        for item in items {
            let t = item.token;
            if !item.referenced {
                match self.storage.delete(&hf_content_key(registry, &t.oid)).await {
                    Ok(true) => removed += 1,
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(registry, error = %e, "huggingface sweep: content not deleted");
                        continue;
                    }
                }
            }
            match store.delete_upload_token(&t.token_hash).await {
                // A deleted repository's released content has no publisher:
                // nothing was reserved for it.
                Ok(true) => {
                    self.hf_refund(
                        (registry, &t.repository),
                        &t.publisher,
                        (t.reserved_bytes, 0),
                    )
                    .await;
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(registry, error = %e, "huggingface sweep: upload row not deleted");
                }
            }
        }
        if removed > 0 {
            tracing::info!(
                registry,
                removed,
                "huggingface sweep: removed unreferenced content"
            );
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_licence_is_read_from_the_front_matter() {
        let card = b"---\nlicense: apache-2.0\ntags: [a, b]\n---\n# Model\n";
        assert_eq!(hf_card_license(card).as_deref(), Some("apache-2.0"));
        let many = b"---\r\nlicense:\r\n  - mit\r\n  - other\r\n---\r\n";
        assert_eq!(hf_card_license(many).as_deref(), Some("mit OR other"));
        assert_eq!(hf_card_license(b"# no front matter\nlicense: mit\n"), None);
        assert_eq!(hf_card_license(b"---\ntags: [x]\n---\n"), None);
        assert_eq!(hf_card_license(b"---\nlicense: [unclosed\n---\n"), None);
        assert_eq!(
            hf_card_yaml_error("---\nlicense: mit\ntags: [a]\n---\n# x\n"),
            None
        );
        assert_eq!(hf_card_yaml_error("# no front matter\n"), None);
        assert!(hf_card_yaml_error("---\nlicense: [unclosed\n---\n").is_some());
        assert!(hf_card_yaml_error("---\n- a list\n---\n").is_some());
    }
}
