//! Hosted Hugging Face repositories on a `local` registry (RFC 0058 §4.2,
//! §5.6): creation with the initial `.gitattributes` commit, branches and
//! tags, and the read side answered from the database and the registry's
//! local key space. The Hub is never asked.
//!
//! A hosted file's bytes live at [`hf_content_key`], by SHA-256, once per
//! registry: every repository and commit that holds the same content shares
//! the key, and only a commit's tree makes it readable.

use bytes::Bytes;
use chrono::Utc;
use sha2::{Digest, Sha256};

use super::LocalRegistryService;
use crate::entities::{Action, CallerNet, HuggingfaceRepoType, Identity, PackageId};
use crate::error::CoreError;
use crate::ports::{
    HfCommit, HfCommitWrite, HfGitEntry, HfGitFile, HfGitTree, HfHeldObject, HfHostedRef,
    HfRefKind, HfRepository, HuggingfaceRepoStore, StorageMeta, StoredArtifact,
};
use crate::services::protocols::huggingface::{git, tree_index::MAX_ENTRIES};

/// The storage key of hosted content of SHA-256 `sha256` (bare lowercase
/// hex) in `registry`'s local key space. `@` is in no Hub repository name,
/// so no package key of the registry can collide with it. The upload chain
/// promotes onto it and the sweep deletes from it.
pub fn hf_content_key(registry: &str, sha256: &str) -> String {
    format!("local:{registry}/@hf/{sha256}")
}

/// A revision of a hosted repository the caller may read.
#[derive(Debug, Clone)]
pub struct HfHostedCommit {
    pub repository: HfRepository,
    pub commit: HfCommit,
    /// The ref `rev` named; `None` when it was a commit id.
    pub kind: Option<HfRefKind>,
    /// `(code, message)` for `X-HF-Warning`: `MUTABLE_REF` on a branch.
    pub warnings: Vec<(String, String)>,
}

/// One entry of a hosted tree listing, its path from the repository root.
#[derive(Debug, Clone)]
pub struct HfHostedEntry {
    pub path: String,
    pub entry: HfGitEntry,
}

fn repo_type_str(kind: HuggingfaceRepoType) -> &'static str {
    match kind {
        HuggingfaceRepoType::Model => "model",
        HuggingfaceRepoType::Dataset => "dataset",
    }
}

fn is_commit_id(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

fn repo_not_found(registry: &str, name: &str) -> CoreError {
    CoreError::NotFound(format!(
        "RepoNotFound: {name} is not a repository of registry '{registry}'"
    ))
}

/// A branch or tag name this registry stores: what `git check-ref-format`
/// accepts, minus a commit-shaped name (a revision of 40 hex is read as a
/// commit, so such a ref could never be named) and `refs/`, which the Hub
/// keeps for its own pull requests and conversions.
pub fn validate_ref_name(name: &str) -> Result<(), CoreError> {
    let bad = |why: &str| Err(CoreError::InvalidInput(format!("ref name {name:?}: {why}")));
    if name.is_empty() || name.len() > 255 {
        return bad("empty or longer than 255 bytes");
    }
    if is_commit_id(name) {
        return bad("40 hex digits name a commit");
    }
    if name.starts_with("refs/") || name == "HEAD" {
        return bad("reserved");
    }
    if name.contains("..")
        || name.contains("@{")
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name
            .chars()
            .any(|c| c.is_control() || " ~^:?*[\\".contains(c))
    {
        return bad("not a valid git ref name");
    }
    if name
        .split('/')
        .any(|seg| seg.is_empty() || seg.starts_with('.'))
    {
        return bad("an empty segment, or one starting with '.'");
    }
    Ok(())
}

impl LocalRegistryService {
    async fn hf_store(&self) -> std::sync::Arc<dyn HuggingfaceRepoStore> {
        self.hot.read().await.huggingface_hosted.clone()
    }

    /// The grant on `name` for `action`, before anything about the
    /// repository is read, so its existence is not told to a caller with no
    /// grant on it.
    async fn hf_grant(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
        action: Action,
    ) -> Result<(), CoreError> {
        let pkg = PackageId::new(registry, name, "*");
        crate::services::authz::authorize_grants_public(&self.hot, &pkg, identity, action).await?;
        crate::services::authz::authorize_name(&self.hot, &pkg, identity, action).await
    }

    /// What `create` checks before anything else: the name, the grant to
    /// publish it, its tombstone (RFC 0016: a deleted repository's name stays
    /// spent), the namespace and the repository's owners. `true` when the repository already exists here, so a hybrid
    /// registry's claim check (§5.7), which runs between this and
    /// [`Self::hf_create_repo`], is skipped for `create_repo(exist_ok=True)`.
    pub async fn hf_create_precheck(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
    ) -> Result<bool, CoreError> {
        super::validate_package_name(name)?;
        if name != name.to_ascii_lowercase() {
            return Err(CoreError::InvalidInput(format!(
                "'{name}': a hosted repository is named in lower case, as the Hub matches \
                 a name whatever its case"
            )));
        }
        self.authorize_write(registry, name, "", identity, Action::ReleasesPublish)
            .await?;
        if identity.user_id.is_none() {
            return Err(CoreError::Auth(
                "creating a repository needs this instance's token".to_owned(),
            ));
        }
        if let Some(ts) = self
            .backend
            .list_tombstones(registry, Some(name))
            .await?
            .first()
        {
            return Err(CoreError::Conflict(format!(
                "'{name}' was deleted on {} in registry '{registry}'; a deleted repository's \
                 name is never used again: create it under another name",
                ts.deleted_at.format("%Y-%m-%d")
            )));
        }
        self.hf_owner_gate(registry, name, identity).await?;
        self.hf_is_hosted(registry, name).await
    }

    /// The namespace and the owners of `name` (RFC 0058 §16): the creator
    /// owns a hosted repository, and only an owner (or an administrator, as
    /// for a delete) writes to it.
    pub(super) async fn hf_owner_gate(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
    ) -> Result<(), CoreError> {
        if identity.is_admin() {
            return Ok(());
        }
        self.check_name_publishable(registry, name, identity).await
    }

    /// Whether `name` was created on `registry`, deleted since or not: on a
    /// hybrid registry, the side every read and write of the repository is
    /// answered from (§5.7), so a deleted one answers `404` and never falls
    /// through to the Hub. A routing fact, told before any grant: each side
    /// runs its own.
    pub async fn hf_is_hosted(&self, registry: &str, name: &str) -> Result<bool, CoreError> {
        self.hf_store().await.owns_name(registry, name).await
    }

    /// The Hugging Face half of [`Self::delete_version`], which has
    /// authorized `releases:delete` and audits it: the RFC 0016 tombstone
    /// first, at `main`'s head, then the repository's rows (the store releases
    /// its content to the unreferenced sweep), then its open upload tokens'
    /// staging and reservations. `false` when there is no such repository.
    /// A repository is deleted whole, so `version` is `*` (or empty).
    pub(super) async fn hf_delete_repository(
        &self,
        registry: &str,
        name: &str,
        version: &str,
        identity: &Identity,
    ) -> Result<bool, CoreError> {
        if !matches!(version, "" | "*") {
            return Err(CoreError::InvalidInput(format!(
                "a Hugging Face repository is deleted whole, never one revision: \
                 name the version '*' ({name}@*)"
            )));
        }
        let store = self.hf_store().await;
        if store.repository(registry, name).await?.is_none() {
            return Ok(false);
        }
        let head = store
            .resolve_ref(registry, name, "main")
            .await?
            .map_or_else(|| "*".to_owned(), |r| r.commit);
        self.backend
            .record_tombstone(registry, name, &head, identity.user_id.as_deref())
            .await?;
        let Some(open) = store.delete_repository(registry, name).await? else {
            return Ok(false);
        };
        for t in open {
            self.hf_release_open(&t).await;
        }
        Ok(true)
    }

    /// A hosted repository created `private` (RFC 0058 §16): readable by an
    /// administrator, an owner, or a grant written on the repository itself,
    /// as a `private` package is; never by an inherited read.
    pub(super) async fn hf_check_private(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
    ) -> Result<(), CoreError> {
        if identity.is_admin() || !self.hot.read().await.huggingface.contains_key(registry) {
            return Ok(());
        }
        let private = self
            .hf_store()
            .await
            .repository(registry, name)
            .await?
            .is_some_and(|r| r.private);
        if !private {
            return Ok(());
        }
        if let Some(ownership) = &self.ownership {
            if !ownership.list_owners(registry, name).await?.is_empty()
                && ownership.can_publish(registry, name, identity).await?
            {
                return Ok(());
            }
        }
        if self
            .authorizer()
            .subject_holds_local_read_grant(registry, name, identity)
            .await?
        {
            return Ok(());
        }
        Err(CoreError::credential_denied(
            "repository is private; only its owners and grants written on it read it",
        ))
    }

    /// Whether `identity` may create a name the Hub has
    /// (`huggingface:repo:claim`, §5.7).
    pub async fn holds_hf_claim(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
    ) -> Result<bool, CoreError> {
        match self
            .authorize_write(registry, name, "", identity, Action::HuggingfaceRepoClaim)
            .await
        {
            Ok(()) => Ok(true),
            Err(CoreError::AccessDenied(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// A write into `name` on a hybrid registry that did not create it: the
    /// grant to publish first, so the answer tells a caller with none nothing
    /// about which names are hosted, then the refusal with its reason.
    pub async fn hf_refuse_hub_owned(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
    ) -> Result<(), CoreError> {
        super::validate_package_name(name)?;
        self.authorize_write(registry, name, "", identity, Action::ReleasesPublish)
            .await?;
        if self.hf_is_hosted(registry, name).await? {
            return Ok(());
        }
        Err(CoreError::access_denied(format!(
            "'{name}' was not created on registry '{registry}': on this hybrid registry it is \
             the Hub's repository, which is read-only here; create it here first (a name the \
             Hub has needs huggingface:repo:claim)"
        )))
    }

    /// `POST /api/repos/create` (§4.4): the repository with its initial
    /// commit on `main`, a `.gitattributes` as the Hub writes it, authored by
    /// the publisher's pseudonym (§5.6 P4). `false` when it exists.
    ///
    /// On a hybrid registry the caller runs the claim check (§5.7) between
    /// [`Self::hf_create_precheck`] and this.
    pub async fn hf_create_repo(
        &self,
        registry: &str,
        name: &str,
        repo_type: HuggingfaceRepoType,
        private: bool,
        identity: &Identity,
    ) -> Result<bool, CoreError> {
        if self.hf_create_precheck(registry, name, identity).await? {
            return Ok(false);
        }
        let principal = identity.user_id.as_deref().ok_or_else(|| {
            CoreError::Auth("creating a repository needs this instance's token".to_owned())
        })?;
        let store = self.hf_store().await;
        let rt = repo_type_str(repo_type);
        let attributes = git::initial_gitattributes(rt).as_bytes();
        let sha256 = hex::encode(Sha256::digest(attributes));
        let size = attributes.len() as u64;
        // Content-addressed: already there is the same bytes.
        self.storage
            .store_new(
                &hf_content_key(registry, &sha256),
                Bytes::from_static(attributes),
                StorageMeta {
                    content_type: Some("text/plain".to_owned()),
                    size: Some(size),
                    checksum: Some(sha256.clone()),
                },
            )
            .await?;
        let entry = HfGitEntry {
            name: ".gitattributes".to_owned(),
            oid: git::blob_id(attributes),
            file: Some(HfGitFile {
                sha256: sha256.clone(),
                size,
                lfs: false,
            }),
        };
        let tree = git::tree_id(std::slice::from_ref(&entry))?;
        let now = Utc::now();
        let mut commit = HfCommit {
            sha: String::new(),
            parent: None,
            tree: tree.clone(),
            pseudonym: store.publisher_pseudonym(principal).await?,
            committed_at: now.timestamp(),
            message: git::commit_message("initial commit", None),
        };
        commit.sha = git::commit_id(&commit, registry);
        let write = HfCommitWrite {
            commit,
            trees: vec![HfGitTree {
                sha: tree,
                entries: vec![entry],
            }],
            objects: vec![HfHeldObject { sha256, size }],
            idempotency_key: "initial".to_owned(),
            publisher: principal.to_owned(),
        };
        let repository = HfRepository {
            repository: name.to_owned(),
            repo_type: rt.to_owned(),
            private,
            created_at: now,
        };
        let created = store
            .create_repository(registry, &repository, &write)
            .await?;
        // The creator owns it, as a first publish owns a package: every later
        // commit, ref and delete asks `can_publish`.
        self.register_initial_owner(created, registry, name, identity)
            .await;
        Ok(created)
    }

    /// `POST …/branch/{name}` (`at` the client's `startingPoint`, else
    /// `main`) and `POST …/tag/{revision}` (§4.4): `false` when the name is
    /// taken by a branch or a tag.
    pub async fn hf_create_ref(
        &self,
        registry: &str,
        name: &str,
        (kind, ref_name): (HfRefKind, &str),
        at: Option<&str>,
        identity: &Identity,
    ) -> Result<bool, CoreError> {
        super::validate_package_name(name)?;
        self.authorize_write(registry, name, "", identity, Action::ReleasesPublish)
            .await?;
        self.hf_owner_gate(registry, name, identity).await?;
        validate_ref_name(ref_name)?;
        let store = self.hf_store().await;
        if store.repository(registry, name).await?.is_none() {
            return Err(repo_not_found(registry, name));
        }
        let at = at.unwrap_or("main");
        let (commit, _) = Self::hf_resolve(store.as_ref(), registry, name, at)
            .await?
            .ok_or_else(|| {
                CoreError::NotFound(format!("RevisionNotFound: {name} has no revision '{at}'"))
            })?;
        store
            .create_ref(registry, name, kind, ref_name, &commit)
            .await
    }

    async fn hf_resolve(
        store: &dyn HuggingfaceRepoStore,
        registry: &str,
        name: &str,
        rev: &str,
    ) -> Result<Option<(String, Option<HfRefKind>)>, CoreError> {
        if is_commit_id(rev) {
            let sha = rev.to_ascii_lowercase();
            let found = store.get_commit(registry, name, &sha).await?;
            return Ok(found.map(|_| (sha, None)));
        }
        let found = store.resolve_ref(registry, name, rev).await?;
        Ok(found.map(|r| (r.commit, Some(r.kind))))
    }

    /// The repository, once the grant for `action` admits the caller.
    pub async fn hf_hosted_repository(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
        action: Action,
    ) -> Result<HfRepository, CoreError> {
        super::validate_package_name(name)?;
        self.hf_grant(registry, name, identity, action).await?;
        self.check_visibility(registry, name, identity).await?;
        self.hf_store()
            .await
            .repository(registry, name)
            .await?
            .ok_or_else(|| repo_not_found(registry, name))
    }

    /// Every branch and tag of an admitted repository.
    pub async fn hf_hosted_refs(
        &self,
        registry: &str,
        name: &str,
    ) -> Result<Vec<HfHostedRef>, CoreError> {
        self.hf_store().await.list_refs(registry, name).await
    }

    /// `rev` of the hosted repository `name`, judged as a local read: the
    /// grant on the name, a block on the ref's name, then the local read
    /// funnel ([`Self::authorize_artifact_read`]: `validate_coordinate`, the
    /// rule chain on the commit, visibility) at the commit.
    pub async fn hf_hosted_commit(
        &self,
        registry: &str,
        name: &str,
        rev: &str,
        (action, identity, net): (Action, &Identity, &CallerNet),
    ) -> Result<HfHostedCommit, CoreError> {
        super::validate_path_safe("revision", rev)?;
        let repository = self
            .hf_hosted_repository(registry, name, identity, action)
            .await?;
        if !is_commit_id(rev) {
            if let Some(repo) = &self.package_repo {
                if repo
                    .blocked_versions(registry, name)
                    .await?
                    .iter()
                    .any(|v| v == rev)
                {
                    return Err(CoreError::access_denied(format!(
                        "blocked: ref '{rev}' of {name} is blocked on registry '{registry}'"
                    )));
                }
            }
        }
        let store = self.hf_store().await;
        let (sha, kind) = Self::hf_resolve(store.as_ref(), registry, name, rev)
            .await?
            .ok_or_else(|| {
                CoreError::NotFound(format!("RevisionNotFound: {name} has no revision '{rev}'"))
            })?;
        self.authorize_artifact_read(registry, name, &sha, action, identity, net)
            .await?;
        let commit = store
            .get_commit(registry, name, &sha)
            .await?
            .ok_or_else(|| CoreError::Database(format!("{name}: commit {sha} is missing")))?;
        // The gates the no-row chain above leaves out (`verdict_gate`, so the
        // first-sight hold of the commit; `release_age`), on the commit's own
        // time.
        //
        // shortcut: the chain's other rules run a second time; give the funnel
        // a metadata argument if a hosted read's cost shows it.
        let metadata = crate::entities::PackageMetadata {
            id: PackageId::new(registry, name, &sha),
            published_at: chrono::DateTime::from_timestamp(commit.committed_at, 0),
            download_url: None,
            checksum: None,
            is_signed: None,
            extra: serde_json::Value::Null,
            cache_control: None,
        };
        crate::services::authz::authorize_read_against_coded(
            &self.hot, &metadata, identity, action, &mut None,
        )
        .await?;
        let mut warnings = Vec::new();
        if kind == Some(HfRefKind::Branch) {
            let refs = self
                .hot
                .read()
                .await
                .forge_refs
                .get(registry)
                .copied()
                .unwrap_or_default();
            let message = format!(
                "MUTABLE_REF: '{rev}' is a branch, served at commit {sha}; what it names can \
                 change under the same coordinate"
            );
            if refs.mutable_refs == crate::entities::RefAction::Deny {
                return Err(CoreError::access_denied(format!(
                    "blocked: '{rev}' is a branch; registry '{registry}' serves only a commit \
                     or a tag ({message})"
                )));
            }
            warnings.push(("MUTABLE_REF".to_owned(), message));
        }
        Ok(HfHostedCommit {
            repository,
            commit,
            kind,
            warnings,
        })
    }

    /// The registry's size limit on a hosted file, known from the tree
    /// before any byte is read, as on the proxy side.
    pub async fn hf_within_limit(
        &self,
        registry: &str,
        path: &str,
        size: u64,
    ) -> Result<(), CoreError> {
        let limit =
            crate::services::proxy::handle::artifact_limit(&*self.hot.read().await, registry);
        if size > limit {
            return Err(CoreError::access_denied(format!(
                "{path} is {size} bytes, above the {limit}-byte limit of registry '{registry}'"
            )));
        }
        Ok(())
    }

    /// One tree's entries; a tree with no rows is the empty tree or missing,
    /// and only the first is an answer.
    async fn hf_tree(
        store: &dyn HuggingfaceRepoStore,
        (registry, name): (&str, &str),
        sha: &str,
    ) -> Result<Vec<HfGitEntry>, CoreError> {
        let entries = store.get_tree(registry, name, sha).await?;
        if entries.is_empty() && sha != git::EMPTY_TREE {
            return Err(CoreError::Database(format!("tree {sha} is missing")));
        }
        Ok(entries)
    }

    /// The entry at `path` of the tree `root` of repository `name`, a
    /// segment at a time.
    pub async fn hf_hosted_entry(
        &self,
        (registry, name): (&str, &str),
        root: &str,
        path: &str,
    ) -> Result<Option<HfGitEntry>, CoreError> {
        let store = self.hf_store().await;
        let mut tree = root.to_owned();
        let mut segments = path.split('/').peekable();
        while let Some(seg) = segments.next() {
            let Some(entry) = store.get_tree_entry(registry, name, &tree, seg).await? else {
                return Ok(None);
            };
            if segments.peek().is_none() {
                return Ok(Some(entry));
            }
            if entry.file.is_some() {
                return Ok(None);
            }
            tree = entry.oid;
        }
        Ok(None)
    }

    /// The entries under `dir` (the root when `None`) of the tree `root`, in
    /// git order, every level when `recursive`; `None` when `dir` is not a
    /// directory of it.
    ///
    /// shortcut: the whole listing is assembled for each page of a `tree`;
    /// page from a stored cursor once a hosted repository holds more files
    /// than one request should walk.
    pub async fn hf_hosted_listing(
        &self,
        (registry, name): (&str, &str),
        root: &str,
        dir: Option<&str>,
        recursive: bool,
    ) -> Result<Option<Vec<HfHostedEntry>>, CoreError> {
        let start = match dir {
            None => root.to_owned(),
            Some(dir) => match self.hf_hosted_entry((registry, name), root, dir).await? {
                Some(e) if e.file.is_none() => e.oid,
                _ => return Ok(None),
            },
        };
        let store = self.hf_store().await;
        let mut out = Vec::new();
        let first = Self::hf_tree(store.as_ref(), (registry, name), &start).await?;
        // Depth first, so a directory's contents follow it.
        let mut stack = vec![(
            dir.map(|d| format!("{d}/")).unwrap_or_default(),
            first.into_iter(),
        )];
        while let Some((prefix, entries)) = stack.last_mut() {
            let Some(entry) = entries.next() else {
                stack.pop();
                continue;
            };
            let path = format!("{prefix}{}", entry.name);
            let sub = (recursive && entry.file.is_none()).then(|| entry.oid.clone());
            out.push(HfHostedEntry {
                path: path.clone(),
                entry,
            });
            if out.len() as u64 > MAX_ENTRIES {
                return Err(CoreError::access_denied(format!(
                    "this tree has more than {MAX_ENTRIES} entries, more than this instance lists"
                )));
            }
            if let Some(sub) = sub {
                let entries = Self::hf_tree(store.as_ref(), (registry, name), &sub).await?;
                stack.push((format!("{path}/"), entries.into_iter()));
            }
        }
        Ok(Some(out))
    }

    /// The bytes of a hosted file from `offset` on, its read recorded as a
    /// download of `name` at the commit. The caller passed the commit through
    /// [`Self::hf_hosted_commit`], the funnel's gates.
    pub async fn hf_hosted_open(
        &self,
        commit: &HfHostedCommit,
        (registry, path, file): (&str, &str, &HfGitFile),
        offset: u64,
        (identity, net): (&Identity, &CallerNet),
    ) -> Result<StoredArtifact, CoreError> {
        let key = hf_content_key(registry, &file.sha256);
        let stored = self
            .storage
            .retrieve_from(&key, offset)
            .await?
            .ok_or_else(|| {
                CoreError::Storage(format!(
                    "{path} of {} at {}: content {} is missing",
                    commit.repository.repository, commit.commit.sha, file.sha256
                ))
            })?;
        let pkg = PackageId::new(registry, &commit.repository.repository, &commit.commit.sha)
            .with_artifact(path);
        self.record_download(pkg, identity, net, None).await;
        Ok(stored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_names_follow_git_and_never_look_like_a_commit() {
        for ok in ["main", "v1.0", "feature/x", "release-2026.12"] {
            assert!(validate_ref_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "a..b",
            "a b",
            "x.lock",
            "refs/pr/1",
            "a//b",
            "/a",
            "a/",
            ".hidden",
            "a:b",
            "0123456789abcdef0123456789abcdef01234567",
        ] {
            assert!(validate_ref_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn content_keys_are_per_registry_and_by_sha256() {
        assert_eq!(hf_content_key("hf", "ab"), "local:hf/@hf/ab");
    }
}
