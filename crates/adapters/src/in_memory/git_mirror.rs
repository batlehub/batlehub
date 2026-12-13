//! [`GitMirror`] held in memory, for the service and route tests (RFC 0056
//! §13): snapshots are set by the test, `refresh` answers what the test
//! scripted and counts its calls, `upload_pack` answers a deterministic text
//! naming what it was asked, so a test can see which refs reached it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use bytes::Bytes;

use batlehub_core::entities::{GitHeadStatus, GitOid, GitRepo, GitSnapshot, RegistryKind};
use batlehub_core::error::CoreError;
use batlehub_core::ports::{
    ByteStream, GitMirror, GitMirrorError, GitObject, GitObjectStream, GitProtocol, GitRefView,
    GitRefreshOutcome, GitRefreshPolicy, GitRequest,
};

use crate::git::layout::snapshot_key;
use crate::git::snapshot;

type Refresh = Result<GitRefreshOutcome, GitMirrorError>;

#[derive(Default)]
pub struct InMemoryGitMirror {
    /// Every generation held, by repository; the last one is the head.
    generations: Mutex<HashMap<GitRepo, Vec<GitSnapshot>>>,
    refresh: Mutex<Option<Refresh>>,
    refresh_calls: AtomicUsize,
    /// The repositories whose last `refresh` was refused as too large.
    too_large: Mutex<std::collections::HashSet<GitRepo>>,
}

impl InMemoryGitMirror {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hold `snapshot` as its repository's head.
    pub fn put(&self, snapshot: GitSnapshot) {
        let mut held = self
            .generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held.entry(snapshot.repo.clone())
            .or_default()
            .push(snapshot);
    }

    /// What every later `refresh` answers; an `Updated` snapshot also becomes
    /// the head. Unset, `refresh` fails with [`GitMirrorError::Upstream`].
    pub fn on_refresh(&self, answer: Refresh) {
        *self
            .refresh
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(answer);
    }

    /// How many times `refresh` was called: a refused request must not fetch.
    pub fn refresh_calls(&self) -> usize {
        self.refresh_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl GitMirror for InMemoryGitMirror {
    async fn snapshot(&self, repo: &GitRepo) -> Result<Option<GitSnapshot>, GitMirrorError> {
        let held = self
            .generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(held.get(repo).and_then(|g| g.last()).cloned())
    }

    async fn snapshot_at(
        &self,
        repo: &GitRepo,
        generation: u64,
    ) -> Result<Option<GitSnapshot>, GitMirrorError> {
        let held = self
            .generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(held
            .get(repo)
            .and_then(|g| g.iter().find(|s| s.generation == generation))
            .cloned())
    }

    async fn refresh(
        &self,
        repo: &GitRepo,
        _policy: &GitRefreshPolicy,
    ) -> Result<GitRefreshOutcome, GitMirrorError> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        let answer = self
            .refresh
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or(Err(GitMirrorError::Upstream));
        if let Ok(GitRefreshOutcome::Updated(s)) = &answer {
            self.put(s.clone());
        }
        let mut too_large = self
            .too_large
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &answer {
            Err(GitMirrorError::TooLarge) => too_large.insert(repo.clone()),
            Ok(_) => too_large.remove(repo),
            Err(_) => false,
        };
        answer
    }

    /// `info/refs v0|v2 gen {n}` then one `{target} {name}` line per
    /// advertised ref and one `previous {oid}` per previous-generation tip; an
    /// upload-pack answers `upload-pack v0|v2 gen {n}`, the same lines, then
    /// the request body.
    async fn upload_pack(
        &self,
        snapshot: &GitSnapshot,
        refs: &GitRefView,
        request: GitRequest,
    ) -> Result<ByteStream, GitMirrorError> {
        let version = |p: GitProtocol| match p {
            GitProtocol::V0 => "v0",
            GitProtocol::V2 => "v2",
        };
        // As the real mirror refuses it: a want line naming a held commit.
        if let GitRequest::UploadPack { body, .. } = &request {
            let wanted = |h: &&GitOid| {
                let line = format!("want {h}");
                body.windows(line.len()).any(|w| w == line.as_bytes())
            };
            if let Some(h) = refs.withheld.iter().find(wanted) {
                return Err(GitMirrorError::Withheld(h.clone()));
            }
        }
        let (mut out, body) = match request {
            GitRequest::InfoRefs { protocol } => (
                format!(
                    "info/refs {} gen {}\n",
                    version(protocol),
                    snapshot.generation
                ),
                Bytes::new(),
            ),
            GitRequest::UploadPack { protocol, body } => (
                format!(
                    "upload-pack {} gen {}\n",
                    version(protocol),
                    snapshot.generation
                ),
                body,
            ),
        };
        for r in &refs.advertised {
            out.push_str(&format!("{} {}\n", r.target, r.name));
        }
        for tip in &refs.previous_tips {
            out.push_str(&format!("previous {tip}\n"));
        }
        let chunks: Vec<Result<Bytes, CoreError>> = vec![Ok(Bytes::from(out)), Ok(body)];
        Ok(Box::pin(futures::stream::iter(chunks)))
    }

    /// Each head of `registry` as its snapshot document alone: the snapshots
    /// a test holds list no packs.
    async fn export(
        &self,
        registry: &str,
        _kind: RegistryKind,
    ) -> Result<GitObjectStream, GitMirrorError> {
        let heads: Vec<GitSnapshot> = {
            let held = self
                .generations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held.iter()
                .filter(|(repo, _)| repo.registry() == registry)
                .filter_map(|(_, g)| g.last().cloned())
                .collect()
        };
        let items: Vec<Result<(GitRepo, GitObject), GitMirrorError>> = heads
            .into_iter()
            .map(|s| {
                let key = snapshot_key(&s.repo, s.generation)
                    .map_err(|_| GitMirrorError::InvalidSnapshot)?;
                let bytes = Bytes::from(snapshot::encode(&s)?);
                Ok((s.repo, GitObject { key, bytes }))
            })
            .collect();
        Ok(Box::pin(futures::stream::iter(items)))
    }

    /// Every repository held or refused as too large, the head's time and
    /// bytes from its last generation.
    async fn heads(
        &self,
        registry: &str,
        _kind: RegistryKind,
    ) -> Result<Vec<GitHeadStatus>, GitMirrorError> {
        let held = self
            .generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let too_large = self
            .too_large
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut repos: Vec<&GitRepo> = held.keys().chain(too_large.iter()).collect();
        repos.sort();
        repos.dedup();
        Ok(repos
            .into_iter()
            .filter(|r| r.registry() == registry)
            .map(|r| {
                let head = held.get(r).and_then(|g| g.last());
                GitHeadStatus {
                    repo: r.clone(),
                    fetched_at: head.map(|s| s.fetched_at),
                    bytes: head.map_or(0, GitSnapshot::pack_bytes),
                    too_large: too_large.contains(r),
                }
            })
            .collect())
    }

    /// The one snapshot document carried, as the next generation; any other
    /// object is refused, as a pack would be that the snapshot does not list.
    async fn import(
        &self,
        repo: &GitRepo,
        _max_repo_bytes: u64,
        objects: Vec<GitObject>,
    ) -> Result<GitSnapshot, GitMirrorError> {
        let [doc] = objects.as_slice() else {
            return Err(GitMirrorError::InvalidSnapshot);
        };
        let generation = doc
            .key
            .rsplit('/')
            .next()
            .and_then(|n| n.strip_suffix(".json"))
            .and_then(|n| n.parse::<u64>().ok())
            .ok_or(GitMirrorError::InvalidSnapshot)?;
        if snapshot_key(repo, generation).ok().as_deref() != Some(doc.key.as_str()) {
            return Err(GitMirrorError::InvalidSnapshot);
        }
        let carried = snapshot::decode(repo, generation, &doc.bytes)?;
        let current = self.snapshot(repo).await?;
        let next = current
            .as_ref()
            .map_or(1, |c| c.generation.saturating_add(1));
        let imported = GitSnapshot {
            generation: next,
            previous: current.map(|c| c.generation),
            fetched_at: chrono::Utc::now(),
            ..carried
        };
        self.put(imported.clone());
        Ok(imported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use batlehub_core::entities::{GitOid, RegistryKind};
    use batlehub_core::ports::GitAdvertisedRef;
    use futures::StreamExt;

    fn snapshot(generation: u64) -> GitSnapshot {
        GitSnapshot {
            repo: GitRepo::parse(RegistryKind::Github, "gh", "o/r").unwrap(),
            generation,
            previous: None,
            fetched_at: chrono::Utc::now(),
            head: None,
            refs: Vec::new(),
            packs: Vec::new(),
        }
    }

    #[tokio::test]
    async fn refresh_is_scripted_and_counted() {
        let mirror = InMemoryGitMirror::new();
        let repo = snapshot(1).repo;
        let policy = GitRefreshPolicy {
            refs: vec!["refs/heads/*".into()],
            max_repo_bytes: 1,
            frozen: false,
            branch_ttl: std::time::Duration::from_secs(60),
            warm: false,
        };
        assert_eq!(
            mirror.refresh(&repo, &policy).await,
            Err(GitMirrorError::Upstream)
        );
        mirror.put(snapshot(1));
        mirror.on_refresh(Ok(GitRefreshOutcome::Updated(snapshot(2))));
        assert!(mirror.refresh(&repo, &policy).await.is_ok());
        assert_eq!(mirror.refresh_calls(), 2);
        assert_eq!(mirror.snapshot(&repo).await.unwrap().unwrap().generation, 2);
        assert_eq!(
            mirror
                .snapshot_at(&repo, 1)
                .await
                .unwrap()
                .unwrap()
                .generation,
            1
        );
        assert_eq!(mirror.snapshot_at(&repo, 9).await.unwrap(), None);
    }

    #[tokio::test]
    async fn upload_pack_names_what_it_was_asked() {
        let mirror = InMemoryGitMirror::new();
        let refs = GitRefView {
            advertised: vec![GitAdvertisedRef {
                name: "refs/heads/main".into(),
                target: GitOid::parse(&"a".repeat(40)).unwrap(),
                peeled: None,
                symref_target: None,
            }],
            previous_tips: Vec::new(),
            withheld: Vec::new(),
        };
        let request = GitRequest::UploadPack {
            protocol: GitProtocol::V2,
            body: Bytes::from_static(b"0000"),
        };
        let stream = mirror
            .upload_pack(&snapshot(3), &refs, request)
            .await
            .unwrap();
        let bytes: Vec<u8> = stream.map(|c| c.unwrap().to_vec()).concat().await;
        let a = "a".repeat(40);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("upload-pack v2 gen 3\n{a} refs/heads/main\n0000")
        );
    }
}
