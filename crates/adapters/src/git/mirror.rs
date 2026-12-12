//! `GixMirror`, the [`GitMirror`] of RFC 0056 §5.4, §6.3: storage is the only
//! copy of a mirror. A refresh fetches into memory, writes the pack and its
//! index, then the snapshot, then moves the head row; a request reads the
//! snapshot's packs from storage into memory and answers through
//! `batlehub_git_serve`. No local directory, no on-disk repository.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use gix_hash::ObjectId;
use gix_object::Kind;

use batlehub_core::entities::{
    GitHeadStatus, GitOid, GitPack, GitRef, GitRepo, GitSnapshot, RegistryKind,
};
use batlehub_core::error::CoreError;
use batlehub_core::ports::{
    heartbeat_every, ByteStream, FillId, FillLeases, GitMirror, GitMirrorError, GitObject,
    GitObjectStream, GitProtocol, GitRefView, GitRefreshOutcome, GitRefreshPolicy, GitRequest,
    StorageBackend, StorageMeta, Taken,
};

use super::budget::{BudgetPermit, GitLimits, MAX_OBJECTS, OBJECT_CAP_BYTES, PER_OBJECT_BYTES};
use super::fetch::{fetch, Remote};
use super::head::{HeadLease, PgGitHeads};
use super::layout::{index_key, lease_key, pack_key, repo_prefix, snapshot_key};
use super::packs::{index, IngestBounds, Ingested, OpenIndex, PackSet};
use super::snapshot::{self, MAX_SNAPSHOT_BYTES};
use crate::db::PgFillLeases;
use crate::registry::http_client::UpstreamHttpOptions;

/// More packs than this and a repository is consolidated into one (§14 q7).
pub const MAX_PACKS: usize = 50;

/// Repositories a registry has never mirrored that may be fetched per hour
/// (§14 q24).
pub const FIRST_FETCHES_PER_HOUR: u32 = 20;

/// The consolidated pack is streamed to storage in chunks of this size, at
/// most [`STREAM_CHUNKS`] in flight.
const STREAM_CHUNK: usize = 64 * 1024;
const STREAM_CHUNKS: usize = 2;

/// The longest a failed refresh backs off (§5.4).
const MAX_BACKOFF: Duration = Duration::from_secs(3600);

/// Deeper tag-of-tag chains than this are not followed for a ref's date.
const MAX_TAG_CHAIN: usize = 16;

/// Generations whose held-ancestry answer is kept; the cache is emptied past it.
const HELD_CACHE: usize = 256;

/// Per generation, the held commits an answer was walked for, and the ref
/// tips whose history holds one of them.
type HeldTips = HashMap<(GitRepo, u64), (Vec<GitOid>, Arc<HashSet<GitOid>>)>;

/// The forge credential, sent as a header to the remote's host only.
#[derive(Clone)]
pub enum GitCredential {
    Bearer(String),
    Basic { username: String, password: String },
}

/// How a registry's mirrors reach their forge.
pub struct GixMirrorOptions {
    /// `[git] remote`, or the one derived from the registry's upstream:
    /// `https://` only; repositories are fetched from `{remote}/{repo}.git`.
    pub remote: String,
    pub credential: Option<GitCredential>,
    /// The registry's proxy and CA bundle; its auth fields are not read.
    pub http: UpstreamHttpOptions,
}

/// The mirrors of one forge registry. Cloned to run a consolidation in the
/// background.
#[derive(Clone)]
pub struct GixMirror {
    remote: String,
    headers: Vec<String>,
    http: UpstreamHttpOptions,
    storage: Arc<dyn StorageBackend>,
    heads: PgGitHeads,
    leases: Arc<PgFillLeases>,
    limits: Arc<GitLimits>,
    holder: String,
    consolidate_above: usize,
    held_tips: Arc<Mutex<HeldTips>>,
}

impl GixMirror {
    /// `pool` carries the head rows and the refresh lease, which is always
    /// the Postgres one whatever `[cache]` says (§5.4); `limits` is the
    /// process's, shared by every mirror.
    pub fn new(
        options: GixMirrorOptions,
        storage: Arc<dyn StorageBackend>,
        pool: sqlx::PgPool,
        limits: Arc<GitLimits>,
    ) -> Result<Self, CoreError> {
        let remote = https_remote(&options.remote)?;
        let headers = match &options.credential {
            None => Vec::new(),
            Some(GitCredential::Bearer(token)) => vec![format!("Authorization: Bearer {token}")],
            Some(GitCredential::Basic { username, password }) => {
                use base64::Engine as _;
                let pair = base64::engine::general_purpose::STANDARD
                    .encode(format!("{username}:{password}"));
                vec![format!("Authorization: Basic {pair}")]
            }
        };
        if headers.iter().any(|h| h.contains(['\r', '\n'])) {
            return Err(CoreError::InvalidInput(
                "the git credential holds a line break".into(),
            ));
        }
        Ok(Self {
            remote,
            headers,
            http: options.http,
            storage,
            heads: PgGitHeads::new(pool.clone()),
            leases: Arc::new(PgFillLeases::new(pool)),
            limits,
            holder: format!("git-mirror-{}", std::process::id()),
            consolidate_above: MAX_PACKS,
            held_tips: Arc::default(),
        })
    }

    /// The refresh lease with another time to live (tests).
    pub fn with_lease_ttl(mut self, pool: sqlx::PgPool, ttl: Duration) -> Self {
        self.leases = Arc::new(PgFillLeases::with_ttl(pool, ttl));
        self
    }

    /// Consolidate above `packs` packs rather than [`MAX_PACKS`] (tests).
    pub fn with_consolidate_above(mut self, packs: usize) -> Self {
        self.consolidate_above = packs;
        self
    }

    /// Fold a repository's packs into one when it holds more than
    /// [`MAX_PACKS`], under the refresh lease, as a new generation (§5.4).
    /// `None`: nothing to do.
    pub async fn consolidate(&self, repo: &GitRepo) -> Result<Option<GitSnapshot>, GitMirrorError> {
        let _slot = self.limits.refresh_slot().await?;
        let held = self.hold(repo).await?;
        let result = self.consolidate_held(repo, &held).await;
        held.end(self).await;
        result
    }

    /// The merged pack is never held whole beside the packs it is made from:
    /// it is generated once to learn its checksum, which names its key, then
    /// again straight into storage; the held packs are dropped before it is
    /// read back and indexed. So at most one repository's packs, its
    /// bookkeeping and one resolving object are charged at a time, inside the
    /// `2 × max_repo_bytes + 16 MiB` that config validates (§14 q9).
    async fn consolidate_held(
        &self,
        repo: &GitRepo,
        held: &Held,
    ) -> Result<Option<GitSnapshot>, GitMirrorError> {
        let Some(current) = self.head_snapshot(repo).await? else {
            return Ok(None);
        };
        if current.packs.len() <= self.consolidate_above {
            return Ok(None);
        }
        let mut permit = self.limits.charge(current.pack_bytes())?;
        let packs = self.load_packs(repo, &current, &mut permit).await?;
        let in_flight = u64::try_from(STREAM_CHUNK.saturating_mul(STREAM_CHUNKS.saturating_add(1)))
            .unwrap_or(u64::MAX);
        permit.grow(in_flight)?;
        let lost = Arc::clone(&held.lost);
        let (sum, pack_bytes) = {
            let (packs, lost) = (packs.clone(), Arc::clone(&lost));
            tokio::task::spawn_blocking(move || generate_all(&packs, &lost, &mut std::io::sink()))
                .await
                .map_err(|_| GitMirrorError::InvalidSnapshot)??
        };
        let checksum = oid(&sum)?;
        let pk = pack_key(repo, &checksum).map_err(storage_error)?;
        let ik = index_key(repo, &checksum).map_err(storage_error)?;
        for key in [&pk, &ik] {
            self.heads
                .record_publishing(key, held.lease())
                .await
                .map_err(storage_error)?;
        }

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, CoreError>>(STREAM_CHUNKS);
        let generating = tokio::task::spawn_blocking(move || {
            let _held = permit;
            let mut out = Streamed {
                tx: tx.clone(),
                buf: Vec::with_capacity(STREAM_CHUNK),
            };
            let done = generate_all(&packs, &lost, &mut out).and_then(|d| {
                std::io::Write::flush(&mut out).map_err(|_| GitMirrorError::Storage)?;
                Ok(d)
            });
            if done.is_err() {
                // The store must not take a truncated pack for a whole one.
                let _ = tx.blocking_send(Err(CoreError::Storage(
                    "git consolidation: generation failed".into(),
                )));
            }
            done
        });
        let stream: ByteStream = Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
        let stored = self
            .storage
            .store_streaming(&pk, stream, pack_meta(pack_bytes))
            .await;
        let regenerated = generating
            .await
            .map_err(|_| GitMirrorError::InvalidSnapshot)??;
        stored.map_err(storage_error)?;
        if regenerated != (sum, pack_bytes) {
            tracing::error!(%repo, "git mirror: consolidation generated two different packs; the stored one is left to the sweep");
            return Err(GitMirrorError::InvalidSnapshot);
        }

        let mut permit = self.limits.charge(pack_bytes)?;
        let bytes = self
            .read(&pk, Some(pack_bytes), pack_bytes)
            .await?
            .ok_or(GitMirrorError::PackMissing)?;
        let lost = Arc::clone(&held.lost);
        let indexed = tokio::task::spawn_blocking(move || {
            index(
                bytes,
                IngestBounds {
                    room: u64::MAX,
                    held_objects: 0,
                    permit: &mut permit,
                    interrupt: &lost,
                },
            )
        })
        .await
        .map_err(|_| GitMirrorError::InvalidSnapshot)??;
        if indexed.checksum != sum {
            return Err(GitMirrorError::InvalidSnapshot);
        }
        let entry = GitPack {
            checksum,
            pack_bytes,
            index_bytes: len(&indexed.index),
        };
        self.put(&ik, indexed.index).await?;
        let snapshot = self
            .publish(
                repo,
                Some(current.generation),
                current.head.clone(),
                current.refs.clone(),
                vec![entry],
                None,
                held,
            )
            .await?;
        metrics::counter!("batlehub_git_mirror_consolidated_total", "registry" => repo.registry().to_owned())
            .increment(1);
        Ok(Some(snapshot))
    }

    async fn refresh_held(
        &self,
        repo: &GitRepo,
        policy: &GitRefreshPolicy,
        held: &Held,
    ) -> Result<GitRefreshOutcome, GitMirrorError> {
        let current = self.head_snapshot(repo).await?;
        let held_bytes = current.as_ref().map_or(0, GitSnapshot::pack_bytes);
        let room = policy
            .max_repo_bytes
            .checked_sub(held_bytes)
            .ok_or(GitMirrorError::TooLarge)?;
        let mut permit = self.limits.charge(held_bytes)?;
        let packs = match &current {
            Some(c) => self.load_packs(repo, c, &mut permit).await?,
            None => PackSet::default(),
        };
        let haves: Vec<ObjectId> = current
            .iter()
            .flat_map(|c| c.refs.iter())
            .filter_map(|r| ObjectId::from_hex(r.target.as_str().as_bytes()).ok())
            .collect();
        let remote = Remote {
            url: format!("{}/{}.git", self.remote, repo.path()),
            headers: self.headers.clone(),
            http: self.http.clone(),
        };
        let patterns = policy.refs.clone();
        let lost = Arc::clone(&held.lost);
        let (head, refs, ingested) = tokio::task::spawn_blocking(move || {
            let (listed, ingested) = fetch(
                &remote,
                &patterns,
                &packs,
                &haves,
                IngestBounds {
                    room,
                    held_objects: packs.objects(),
                    permit: &mut permit,
                    interrupt: &lost,
                },
            )?;
            let all = match &ingested {
                Some(i) => {
                    let pack =
                        OpenIndex::new("incoming", i.index.clone())?.with_pack(i.pack.clone())?;
                    let all = packs.with(vec![pack]);
                    connected(&all, &packs, listed.refs.iter().map(|(_, id)| *id))?;
                    all
                }
                None => packs,
            };
            let refs = describe(&all, &listed.refs)?;
            drop(permit);
            Ok::<_, GitMirrorError>((listed.head, refs, ingested))
        })
        .await
        .map_err(|_| GitMirrorError::Upstream)??;

        if let Some(c) = current
            .as_ref()
            .filter(|c| ingested.is_none() && c.refs == refs && c.head == head)
        {
            if !self
                .heads
                .touch(repo, c.generation, held.lease())
                .await
                .map_err(storage_error)?
            {
                return Err(GitMirrorError::LeaseLost);
            }
            return Ok(GitRefreshOutcome::Unchanged(GitSnapshot {
                fetched_at: self.row_fetched_at(repo).await?,
                ..c.clone()
            }));
        }
        let kept = current
            .as_ref()
            .map(|c| c.packs.clone())
            .unwrap_or_default();
        self.publish(
            repo,
            current.as_ref().map(|c| c.generation),
            head,
            refs,
            kept,
            ingested,
            held,
        )
        .await
        .map(GitRefreshOutcome::Updated)
    }

    /// Write `new`'s pack and index, then the snapshot, then move the head
    /// from `current`: in that order, so no replica reads a snapshot naming a
    /// pack not yet in storage (§5.4).
    #[allow(clippy::too_many_arguments)]
    async fn publish(
        &self,
        repo: &GitRepo,
        current: Option<u64>,
        head: Option<String>,
        refs: Vec<GitRef>,
        mut packs: Vec<GitPack>,
        new: Option<Ingested>,
        held: &Held,
    ) -> Result<GitSnapshot, GitMirrorError> {
        let lease = held.lease();
        if let Some(new) = new.filter(|n| n.objects > 0) {
            let checksum = oid(&new.checksum)?;
            let pk = pack_key(repo, &checksum).map_err(storage_error)?;
            let ik = index_key(repo, &checksum).map_err(storage_error)?;
            for key in [&pk, &ik] {
                self.heads
                    .record_publishing(key, lease)
                    .await
                    .map_err(storage_error)?;
            }
            let entry = GitPack {
                checksum,
                pack_bytes: len(&new.pack),
                index_bytes: len(&new.index),
            };
            // A pack is named by its checksum: rewriting it writes the same bytes.
            self.put(&pk, new.pack).await?;
            self.put(&ik, new.index).await?;
            packs.retain(|p| p.checksum != entry.checksum);
            packs.push(entry);
        }
        if held.lost.load(Ordering::Relaxed) {
            return Err(GitMirrorError::LeaseLost);
        }
        let generation = self.heads.next_generation().await.map_err(storage_error)?;
        let snapshot = GitSnapshot {
            repo: repo.clone(),
            generation,
            previous: current,
            fetched_at: chrono::Utc::now(),
            head,
            refs,
            packs,
        };
        let doc = snapshot::encode(&snapshot)?;
        let sk = snapshot_key(repo, generation).map_err(storage_error)?;
        self.heads
            .record_publishing(&sk, lease)
            .await
            .map_err(storage_error)?;
        let written = self
            .storage
            .store_new(&sk, Bytes::from(doc), json_meta())
            .await
            .map_err(storage_error)?;
        if !written {
            // A sequence number is never handed out twice: something else
            // wrote this key, and the head must not point at it.
            tracing::error!(key = %sk, "git mirror: a fresh snapshot key was already taken");
            return Err(GitMirrorError::Storage);
        }
        let moved = self
            .heads
            .advance(repo, current, generation, lease)
            .await
            .map_err(storage_error)?;
        if !moved {
            // The snapshot stays as an orphan the sweep reclaims (§14 q12).
            return Err(GitMirrorError::LeaseLost);
        }
        if let Err(e) = self.heads.forget_publishing(lease).await {
            tracing::warn!(error = %e, "git mirror: dropping the publishing rows failed; the sweep keeps them a grace longer");
        }
        Ok(GitSnapshot {
            fetched_at: self.row_fetched_at(repo).await?,
            ..snapshot
        })
    }

    /// When the head row says the mirror was last fetched: a refresh that
    /// found nothing new moves only the row, never the snapshot (§5.4).
    async fn row_fetched_at(
        &self,
        repo: &GitRepo,
    ) -> Result<chrono::DateTime<chrono::Utc>, GitMirrorError> {
        self.heads
            .read(repo)
            .await
            .map_err(storage_error)?
            .and_then(|h| h.fetched_at)
            .ok_or(GitMirrorError::LeaseLost)
    }

    async fn put(&self, key: &str, data: Bytes) -> Result<(), GitMirrorError> {
        let meta = StorageMeta {
            content_type: Some("application/octet-stream".into()),
            size: Some(len(&data)),
            checksum: None,
        };
        self.storage
            .store(key, data, meta)
            .await
            .map_err(storage_error)
    }

    /// Take the refresh lease and start its heartbeat.
    async fn hold(&self, repo: &GitRepo) -> Result<Held, GitMirrorError> {
        let key = lease_key(repo);
        let fill = match self
            .leases
            .take(&key, &self.holder)
            .await
            .map_err(storage_error)?
        {
            Taken::Started { fill, .. } => fill,
            Taken::Running(_) => return Err(GitMirrorError::RefreshRunning),
        };
        let lost = Arc::new(AtomicBool::new(false));
        let beat = tokio::spawn(heartbeat(
            Arc::clone(&self.leases),
            key.clone(),
            fill,
            Arc::clone(&lost),
        ));
        Ok(Held {
            key,
            fill,
            lost,
            beat: beat.abort_handle(),
        })
    }

    /// The head's snapshot, `None` when nothing was published.
    async fn head_snapshot(&self, repo: &GitRepo) -> Result<Option<GitSnapshot>, GitMirrorError> {
        let head = self.heads.read(repo).await.map_err(storage_error)?;
        let Some((generation, fetched_at)) =
            head.and_then(|h| h.generation.map(|g| (g, h.fetched_at)))
        else {
            return Ok(None);
        };
        let snapshot = self
            .read_snapshot(repo, generation)
            .await?
            .ok_or(GitMirrorError::InvalidSnapshot)?;
        // The row, not the document: an unchanged refresh moves only the row,
        // and the freshness check must see it or every request refreshes.
        Ok(Some(GitSnapshot {
            fetched_at: fetched_at.unwrap_or(snapshot.fetched_at),
            ..snapshot
        }))
    }

    async fn read_snapshot(
        &self,
        repo: &GitRepo,
        generation: u64,
    ) -> Result<Option<GitSnapshot>, GitMirrorError> {
        let key = snapshot_key(repo, generation).map_err(storage_error)?;
        let Some(bytes) = self.read(&key, None, MAX_SNAPSHOT_BYTES as u64).await? else {
            return Ok(None);
        };
        Ok(Some(snapshot::decode(repo, generation, &bytes)?))
    }

    /// `key`'s bytes, refused past `max`, and unless exactly `exact` when
    /// given.
    async fn read(
        &self,
        key: &str,
        exact: Option<u64>,
        max: u64,
    ) -> Result<Option<Bytes>, GitMirrorError> {
        let Some(stored) = self.storage.retrieve(key).await.map_err(storage_error)? else {
            return Ok(None);
        };
        let mut stream = stored.stream;
        let mut buf = BytesMut::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(storage_error)?;
            if len(&chunk).saturating_add(len(&buf)) > exact.unwrap_or(max) {
                return Err(GitMirrorError::InvalidSnapshot);
            }
            buf.extend_from_slice(&chunk);
        }
        if exact.is_some_and(|n| n != len(&buf)) {
            return Err(GitMirrorError::InvalidSnapshot);
        }
        Ok(Some(buf.freeze()))
    }

    /// Read `snapshot`'s packs into memory: the indexes first, whose object
    /// count is charged before any pack is read (§14 q25). The caller has
    /// charged the packs' own bytes.
    async fn load_packs(
        &self,
        repo: &GitRepo,
        snapshot: &GitSnapshot,
        permit: &mut BudgetPermit,
    ) -> Result<PackSet, GitMirrorError> {
        let mut indexes = Vec::with_capacity(snapshot.packs.len());
        let mut objects = 0u64;
        for p in &snapshot.packs {
            let key = index_key(repo, &p.checksum).map_err(storage_error)?;
            let bytes = self
                .read(&key, Some(p.index_bytes), p.index_bytes)
                .await?
                .ok_or(GitMirrorError::PackMissing)?;
            let index = OpenIndex::new(&key, bytes)?;
            objects = objects.saturating_add(index.objects());
            indexes.push(index);
        }
        if objects > MAX_OBJECTS {
            return Err(GitMirrorError::TooLarge);
        }
        permit.grow(
            objects
                .saturating_mul(PER_OBJECT_BYTES)
                .saturating_add(OBJECT_CAP_BYTES),
        )?;
        let mut packs = Vec::with_capacity(indexes.len());
        for (p, index) in snapshot.packs.iter().zip(indexes) {
            let key = pack_key(repo, &p.checksum).map_err(storage_error)?;
            let bytes = self
                .read(&key, Some(p.pack_bytes), p.pack_bytes)
                .await?
                .ok_or(GitMirrorError::PackMissing)?;
            let pack = index.with_pack(bytes)?;
            if oid(&pack.checksum())? != p.checksum {
                return Err(GitMirrorError::InvalidSnapshot);
            }
            packs.push(pack);
        }
        Ok(PackSet::new(packs))
    }

    /// A v2 `fetch` or a v0 request: the snapshot's packs into memory, then
    /// `answer` run on a blocking thread, inside a generation slot, and
    /// streamed. A v0 negotiation round that sends no pack still walks the
    /// history, so it is charged like a fetch (§14 q9).
    async fn serve_fetch<F>(
        &self,
        snapshot: &GitSnapshot,
        answer: F,
    ) -> Result<ByteStream, GitMirrorError>
    where
        F: FnOnce(PackSet) -> Result<batlehub_git_serve::FetchResponse, batlehub_git_serve::Error>
            + Send
            + 'static,
    {
        let slot = self.limits.generation_slot().await?;
        let mut permit = self.limits.charge(snapshot.pack_bytes())?;
        let packs = self
            .load_packs(&snapshot.repo, snapshot, &mut permit)
            .await?;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, CoreError>>(8);
        let (planned, withheld) = tokio::sync::oneshot::channel::<Option<ObjectId>>();
        let registry = snapshot.repo.registry().to_owned();
        tokio::task::spawn_blocking(move || {
            let _held = (slot, permit);
            let started = Instant::now();
            let mut sent = 0u64;
            let answer = answer(packs);
            let _ = planned.send(match &answer {
                Err(batlehub_git_serve::Error::Withheld(id)) => Some(*id),
                _ => None,
            });
            match answer {
                // The service answers with the verdict's own text.
                Err(batlehub_git_serve::Error::Withheld(_)) => {}
                Err(e) => {
                    let _ = tx.blocking_send(Ok(Bytes::from(e.to_pkt())));
                }
                Ok(chunks) => {
                    for chunk in chunks {
                        match chunk {
                            Ok(bytes) => {
                                sent = sent.saturating_add(len(&bytes));
                                if tx.blocking_send(Ok(Bytes::from(bytes))).is_err() {
                                    break;
                                }
                            }
                            Err(e) => {
                                // Mid-pack: what was sent is an incomplete
                                // pack the client rejects.
                                tracing::error!(error = %e, "git mirror: pack generation failed");
                                break;
                            }
                        }
                    }
                }
            }
            metrics::counter!("batlehub_git_pack_bytes_total", "registry" => registry)
                .increment(sent);
            metrics::histogram!("batlehub_git_pack_generation_seconds")
                .record(started.elapsed().as_secs_f64());
        });
        if let Ok(Some(id)) = withheld.await {
            return Err(GitMirrorError::Withheld(oid(&id)?));
        }
        Ok(Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        })))
    }
}

impl GixMirror {
    /// `refs.advertised`, less every ref whose history holds a commit of
    /// `refs.withheld` (§14 q4), `HEAD` with the branch it names. The tips
    /// that hold one are walked once per generation and held set, from the
    /// snapshot's packs, under the generation slot and the byte budget that
    /// bound a fetch: a repository past them is refused, never walked
    /// unbounded.
    async fn advertisement(
        &self,
        snapshot: &GitSnapshot,
        refs: &GitRefView,
    ) -> Result<Vec<batlehub_git_serve::Ref>, GitMirrorError> {
        let advertised = serve_refs(&refs.advertised)?;
        if refs.withheld.is_empty() {
            return Ok(advertised);
        }
        let mut held = refs.withheld.clone();
        held.sort();
        held.dedup();
        let key = (snapshot.repo.clone(), snapshot.generation);
        let cached = self
            .held_tips
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .filter(|(h, _)| *h == held)
            .map(|(_, tips)| Arc::clone(tips));
        let tainted = match cached {
            Some(tips) => tips,
            None => {
                let tips = Arc::new(self.held_tips_of(snapshot, &held).await?);
                let mut cache = self
                    .held_tips
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if cache.len() >= HELD_CACHE {
                    cache.clear();
                }
                cache.insert(key, (held, Arc::clone(&tips)));
                tips
            }
        };
        Ok(refs
            .advertised
            .iter()
            .zip(advertised)
            .filter(|(r, _)| !tainted.contains(r.peeled.as_ref().unwrap_or(&r.target)))
            .map(|(_, r)| r)
            .collect())
    }

    /// The tips of `snapshot`'s refs whose history holds a commit of `held`.
    async fn held_tips_of(
        &self,
        snapshot: &GitSnapshot,
        held: &[GitOid],
    ) -> Result<HashSet<GitOid>, GitMirrorError> {
        let held: Vec<ObjectId> = held.iter().map(object_id).collect::<Result<_, _>>()?;
        let all: Vec<batlehub_git_serve::Ref> = snapshot
            .refs
            .iter()
            .map(|r| {
                Ok(batlehub_git_serve::Ref {
                    name: r.name.clone(),
                    target: object_id(&r.target)?,
                    peeled: r.peeled.as_ref().map(object_id).transpose()?,
                    symref_target: None,
                })
            })
            .collect::<Result<_, GitMirrorError>>()?;
        let tip = |r: &batlehub_git_serve::Ref| r.peeled.unwrap_or(r.target);
        let tips: HashSet<ObjectId> = all.iter().map(tip).collect();
        let _slot = self.limits.generation_slot().await?;
        let mut permit = self.limits.charge(snapshot.pack_bytes())?;
        let packs = self
            .load_packs(&snapshot.repo, snapshot, &mut permit)
            .await?;
        let kept = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            batlehub_git_serve::without_held(&packs, all, &held)
        })
        .await
        .map_err(|_| GitMirrorError::Storage)?
        .map_err(|e| {
            tracing::error!(repo = %snapshot.repo, error = %e, "git mirror: the held-ancestry walk failed");
            GitMirrorError::InvalidSnapshot
        })?;
        let kept: HashSet<ObjectId> = kept.iter().map(tip).collect();
        tips.difference(&kept).map(oid).collect()
    }

    /// §5.5: what a bundle carried for `repo`, published as a new generation
    /// under the lease. Nothing the snapshot says about sizes, dates or peeled
    /// commits is kept: every pack is re-indexed and every ref described again
    /// from the packs, so a signer can neither backdate a tag past the age gate
    /// nor under-declare what a fetch acquires.
    async fn import_held(
        &self,
        repo: &GitRepo,
        max_repo_bytes: u64,
        objects: Vec<GitObject>,
        held: &Held,
    ) -> Result<GitSnapshot, GitMirrorError> {
        let refused = |why: &str| {
            tracing::warn!(%repo, why, "git mirror: a bundled mirror was refused");
            GitMirrorError::InvalidSnapshot
        };
        let refs_dir = repo_prefix(repo).map_err(storage_error)? + "refs/";
        let mut docs = objects.iter().filter_map(|o| {
            let n = o.key.strip_prefix(&refs_dir)?.strip_suffix(".json")?;
            Some((n.parse::<u64>().ok()?, o))
        });
        let (generation, doc) = docs.next().ok_or_else(|| refused("no snapshot"))?;
        if docs.next().is_some() {
            return Err(refused("more than one snapshot"));
        }
        let carried = snapshot::decode(repo, generation, &doc.bytes)?;
        let mut expected: HashSet<String> = HashSet::from([doc.key.clone()]);
        let mut wanted = Vec::with_capacity(carried.packs.len());
        for p in &carried.packs {
            let pk = pack_key(repo, &p.checksum).map_err(storage_error)?;
            expected.insert(index_key(repo, &p.checksum).map_err(storage_error)?);
            expected.insert(pk.clone());
            wanted.push((p.checksum.clone(), pk));
        }
        if let Some(stray) = objects.iter().find(|o| !expected.contains(&o.key)) {
            tracing::warn!(%repo, key = %stray.key, "git mirror: a bundled key is not one of the repository's");
            return Err(GitMirrorError::InvalidSnapshot);
        }
        let mut packs: Vec<(GitOid, Bytes)> = Vec::with_capacity(wanted.len());
        for (checksum, pk) in wanted {
            let bytes = objects
                .iter()
                .find(|o| o.key == pk)
                .map(|o| o.bytes.clone())
                .ok_or(GitMirrorError::PackMissing)?;
            packs.push((checksum, bytes));
        }
        let total = packs
            .iter()
            .fold(0u64, |n, (_, b)| n.saturating_add(len(b)));
        if total > max_repo_bytes {
            return Err(GitMirrorError::TooLarge);
        }
        let mut permit = self.limits.charge(total)?;
        let lost = Arc::clone(&held.lost);
        let listed: Vec<(String, ObjectId)> = carried
            .refs
            .iter()
            .map(|r| Ok((r.name.clone(), object_id(&r.target)?)))
            .collect::<Result<_, GitMirrorError>>()?;
        let head = carried
            .head
            .clone()
            .filter(|h| carried.refs.iter().any(|r| &r.name == h));
        let (entries, indexed, refs) = tokio::task::spawn_blocking(move || {
            let mut room = max_repo_bytes;
            let mut objects = 0u64;
            let mut open = Vec::with_capacity(packs.len());
            let mut entries = Vec::with_capacity(packs.len());
            let mut indexed = Vec::with_capacity(packs.len());
            for (checksum, bytes) in packs {
                let pack_bytes = len(&bytes);
                room = room
                    .checked_sub(pack_bytes)
                    .ok_or(GitMirrorError::TooLarge)?;
                let done = index(
                    bytes.clone(),
                    IngestBounds {
                        room,
                        held_objects: objects,
                        permit: &mut permit,
                        interrupt: &lost,
                    },
                )?;
                if oid(&done.checksum)? != checksum {
                    return Err(GitMirrorError::InvalidSnapshot);
                }
                objects = objects.saturating_add(u64::from(done.objects));
                entries.push(GitPack {
                    checksum,
                    pack_bytes,
                    index_bytes: len(&done.index),
                });
                open.push(OpenIndex::new("import", done.index.clone())?.with_pack(bytes)?);
                indexed.push(done.index);
            }
            let all = PackSet::new(open);
            connected(&all, &PackSet::default(), listed.iter().map(|(_, id)| *id))?;
            let refs = describe(&all, &listed)?;
            drop(permit);
            Ok::<_, GitMirrorError>((entries, indexed, refs))
        })
        .await
        .map_err(|_| GitMirrorError::InvalidSnapshot)??;

        let lease = held.lease();
        for (entry, index) in entries.iter().zip(indexed) {
            let pk = pack_key(repo, &entry.checksum).map_err(storage_error)?;
            let ik = index_key(repo, &entry.checksum).map_err(storage_error)?;
            for key in [&pk, &ik] {
                self.heads
                    .record_publishing(key, lease)
                    .await
                    .map_err(storage_error)?;
            }
            let bytes = objects
                .iter()
                .find(|o| o.key == pk)
                .map(|o| o.bytes.clone())
                .ok_or(GitMirrorError::PackMissing)?;
            self.put(&pk, bytes).await?;
            self.put(&ik, index).await?;
        }
        // The row, not its document: an import is how a mirror whose storage
        // lost the document (a restore out of step, §6.10) is put back.
        let current = self
            .heads
            .read(repo)
            .await
            .map_err(storage_error)?
            .and_then(|h| h.generation);
        self.publish(repo, current, head, refs, entries, None, held)
            .await
    }
}

/// What an export still has to read: repositories not yet listed, then the
/// objects of the one being read, each with its exact size when the snapshot
/// gives one.
struct Exporting {
    mirror: GixMirror,
    repos: VecDeque<GitRepo>,
    objects: VecDeque<(GitRepo, String, Option<u64>)>,
}

impl Exporting {
    async fn next(mut self) -> Option<(Result<(GitRepo, GitObject), GitMirrorError>, Self)> {
        loop {
            if let Some((repo, key, exact)) = self.objects.pop_front() {
                let read = self
                    .mirror
                    .read(&key, exact, exact.unwrap_or(MAX_SNAPSHOT_BYTES as u64))
                    .await;
                let item = match read {
                    Ok(Some(bytes)) => Ok((repo, GitObject { key, bytes })),
                    Ok(None) => {
                        tracing::error!(%key, "git export: a pack the snapshot lists is missing");
                        Err(GitMirrorError::PackMissing)
                    }
                    Err(e) => Err(e),
                };
                return Some((item, self));
            }
            let repo = self.repos.pop_front()?;
            match self.listed(&repo).await {
                Ok(objects) => self.objects = objects,
                Err(e) => return Some((Err(e), self)),
            }
        }
    }

    /// The head's packs and indexes, then the snapshot itself, as stored.
    async fn listed(
        &self,
        repo: &GitRepo,
    ) -> Result<VecDeque<(GitRepo, String, Option<u64>)>, GitMirrorError> {
        let head = self.mirror.heads.read(repo).await.map_err(storage_error)?;
        let Some(generation) = head.and_then(|h| h.generation) else {
            return Ok(VecDeque::new());
        };
        let snapshot = self
            .mirror
            .read_snapshot(repo, generation)
            .await?
            .ok_or(GitMirrorError::InvalidSnapshot)?;
        let mut out = VecDeque::new();
        for p in &snapshot.packs {
            let ik = index_key(repo, &p.checksum).map_err(storage_error)?;
            let pk = pack_key(repo, &p.checksum).map_err(storage_error)?;
            out.push_back((repo.clone(), ik, Some(p.index_bytes)));
            out.push_back((repo.clone(), pk, Some(p.pack_bytes)));
        }
        let sk = snapshot_key(repo, generation).map_err(storage_error)?;
        out.push_back((repo.clone(), sk, None));
        Ok(out)
    }
}

/// A refresh lease held, with its heartbeat.
struct Held {
    key: String,
    fill: FillId,
    /// Set when the heartbeat finds the lease gone: every stage stops.
    lost: Arc<AtomicBool>,
    beat: tokio::task::AbortHandle,
}

impl Held {
    fn lease(&self) -> HeadLease<'_> {
        HeadLease {
            key: &self.key,
            fill: self.fill,
        }
    }

    async fn end(self, mirror: &GixMirror) {
        self.beat.abort();
        if let Err(e) = mirror.leases.release(&self.key, self.fill).await {
            tracing::warn!(error = %e, "git mirror: releasing the refresh lease failed; it expires");
        }
    }
}

/// Extend the lease every third of its life; a lease taken over, or one not
/// extended for a whole life, sets `lost` (§5.4).
async fn heartbeat(leases: Arc<PgFillLeases>, key: String, fill: FillId, lost: Arc<AtomicBool>) {
    let ttl = leases.ttl();
    let mut last_good = Instant::now();
    loop {
        tokio::time::sleep(heartbeat_every(ttl)).await;
        match leases.heartbeat(&key, fill).await {
            Ok(true) => last_good = Instant::now(),
            Ok(false) => break,
            Err(e) => {
                tracing::warn!(error = %e, "git mirror: lease heartbeat failed");
                if last_good.elapsed() > ttl {
                    break;
                }
            }
        }
    }
    lost.store(true, Ordering::Relaxed);
}

#[async_trait]
impl GitMirror for GixMirror {
    async fn snapshot(&self, repo: &GitRepo) -> Result<Option<GitSnapshot>, GitMirrorError> {
        self.head_snapshot(repo).await
    }

    async fn snapshot_at(
        &self,
        repo: &GitRepo,
        generation: u64,
    ) -> Result<Option<GitSnapshot>, GitMirrorError> {
        self.read_snapshot(repo, generation).await
    }

    async fn refresh(
        &self,
        repo: &GitRepo,
        policy: &GitRefreshPolicy,
    ) -> Result<GitRefreshOutcome, GitMirrorError> {
        if policy.frozen {
            return self
                .head_snapshot(repo)
                .await?
                .map(GitRefreshOutcome::Unchanged)
                .ok_or(GitMirrorError::Upstream);
        }
        match self.heads.read(repo).await.map_err(storage_error)? {
            // The warm path is admin-only and names its repositories (§14
            // q19): neither the backoff nor the first-fetch quota holds it, or
            // an operator retrying after a fix reads "unreachable" for an hour.
            _ if policy.warm => {}
            Some(head) => backing_off(&head, policy.branch_ttl)?,
            None => {
                if !self
                    .heads
                    .claim_first_fetch(repo, FIRST_FETCHES_PER_HOUR)
                    .await
                    .map_err(storage_error)?
                {
                    tracing::info!(%repo, "git mirror: first fetch refused, the registry's new mirrors for this hour are spent");
                    return Err(GitMirrorError::RateLimited);
                }
            }
        }
        let _slot = self.limits.refresh_slot().await?;
        let held = self.hold(repo).await?;
        let result = self.refresh_held(repo, policy, &held).await;
        held.end(self).await;
        let label = match &result {
            Ok(GitRefreshOutcome::Updated(_)) => "updated",
            Ok(GitRefreshOutcome::Unchanged(_)) => "fresh",
            Err(GitMirrorError::TooLarge) => "too_large",
            Err(_) => "failed",
        };
        metrics::counter!("batlehub_git_mirror_refresh_total", "registry" => repo.registry().to_owned(), "result" => label)
            .increment(1);
        match &result {
            Err(
                e @ (GitMirrorError::TooLarge
                | GitMirrorError::Upstream
                | GitMirrorError::Redirected
                | GitMirrorError::NotFoundUpstream
                | GitMirrorError::Storage
                | GitMirrorError::InvalidSnapshot
                | GitMirrorError::PackMissing),
            ) => {
                if let Err(err) = self.heads.record_failure(repo, &e.to_string()).await {
                    tracing::warn!(error = %err, "git mirror: recording a failed refresh failed");
                }
            }
            Ok(GitRefreshOutcome::Updated(s)) if s.packs.len() > self.consolidate_above => {
                // Off the refresh its waiters are waiting on (§5.4).
                let (this, repo) = (self.clone(), repo.clone());
                tokio::spawn(async move {
                    if let Err(e) = this.consolidate(&repo).await {
                        tracing::warn!(%repo, error = %e, "git mirror: consolidation failed; retried by the sweep");
                    }
                });
            }
            _ => {}
        }
        result
    }

    async fn upload_pack(
        &self,
        snapshot: &GitSnapshot,
        refs: &GitRefView,
        request: GitRequest,
    ) -> Result<ByteStream, GitMirrorError> {
        let once = |bytes: Vec<u8>| -> ByteStream {
            Box::pin(futures::stream::iter([Ok(Bytes::from(bytes))]))
        };
        let (protocol, body) = match request {
            GitRequest::InfoRefs {
                protocol: GitProtocol::V2,
            } => return Ok(once(batlehub_git_serve::advertise_v2())),
            GitRequest::InfoRefs {
                protocol: GitProtocol::V0,
            } => {
                // The smart-HTTP header precedes a v0 ref list (never a v2
                // one), then the list, streamed as it is written (§5.1).
                let head = Bytes::from_static(b"001e# service=git-upload-pack\n0000");
                let list =
                    batlehub_git_serve::advertise_v0(self.advertisement(snapshot, refs).await?)
                        .map(|chunk| -> Result<Bytes, CoreError> {
                            Ok(Bytes::from(chunk.unwrap_or_else(|e| e.to_pkt())))
                        });
                return Ok(Box::pin(futures::stream::iter(
                    std::iter::once(Ok(head)).chain(list),
                )));
            }
            GitRequest::UploadPack { protocol, body } => (protocol, body),
        };
        // A want may also name a tip of the previous generation (§14 q18): a
        // ref no client sees, used only to check wants.
        let mut wantable = serve_refs(&refs.advertised)?;
        let held: Vec<ObjectId> = refs
            .withheld
            .iter()
            .map(object_id)
            .collect::<Result<_, _>>()?;
        for tip in &refs.previous_tips {
            wantable.push(batlehub_git_serve::Ref {
                name: "refs/batlehub/previous".into(),
                target: object_id(tip)?,
                peeled: None,
                symref_target: None,
            });
        }
        match protocol {
            GitProtocol::V0 => {
                // A malformed body is answered before any pack is read.
                match batlehub_git_serve::parse_v0(&body) {
                    Err(e) => return Ok(once(e.to_pkt())),
                    Ok(parsed) => withheld_want(&parsed.wants, &refs.withheld)?,
                }
                self.serve_fetch(snapshot, move |packs| {
                    batlehub_git_serve::upload_pack_v0(&body, &wantable, &held, packs)
                })
                .await
            }
            GitProtocol::V2 => match batlehub_git_serve::parse_request(&body) {
                Err(e) => Ok(once(e.to_pkt())),
                Ok(batlehub_git_serve::Command::LsRefs(args)) => Ok(once(
                    match batlehub_git_serve::ls_refs(
                        &args,
                        &self.advertisement(snapshot, refs).await?,
                    ) {
                        Ok(bytes) => bytes,
                        Err(e) => e.to_pkt(),
                    },
                )),
                Ok(batlehub_git_serve::Command::Fetch(args)) => {
                    withheld_want(&args.wants, &refs.withheld)?;
                    self.serve_fetch(snapshot, move |packs| {
                        batlehub_git_serve::fetch_v2(&args, &wantable, &held, packs)
                    })
                    .await
                }
            },
        }
    }

    async fn export(
        &self,
        registry: &str,
        kind: RegistryKind,
    ) -> Result<GitObjectStream, GitMirrorError> {
        let repos: VecDeque<GitRepo> = self
            .heads
            .list()
            .await
            .map_err(storage_error)?
            .into_iter()
            .filter(|(r, _, h)| r == registry && h.generation.is_some())
            .filter_map(|(r, path, _)| GitRepo::parse(kind, &r, &path).ok())
            .collect();
        let state = Exporting {
            mirror: self.clone(),
            repos,
            objects: VecDeque::new(),
        };
        Ok(Box::pin(futures::stream::unfold(state, Exporting::next)))
    }

    async fn import(
        &self,
        repo: &GitRepo,
        max_repo_bytes: u64,
        objects: Vec<GitObject>,
    ) -> Result<GitSnapshot, GitMirrorError> {
        let _slot = self.limits.refresh_slot().await?;
        let held = self.hold(repo).await?;
        let result = self.import_held(repo, max_repo_bytes, objects, &held).await;
        held.end(self).await;
        let label = match &result {
            Ok(_) => "updated",
            Err(GitMirrorError::TooLarge) => "too_large",
            Err(_) => "failed",
        };
        metrics::counter!("batlehub_git_mirror_refresh_total", "registry" => repo.registry().to_owned(), "result" => label)
            .increment(1);
        result
    }

    /// A snapshot that cannot be read counts as mirrored with no bytes: the
    /// line is a summary, and a clone of it reports the error itself.
    async fn heads(
        &self,
        registry: &str,
        kind: RegistryKind,
    ) -> Result<Vec<GitHeadStatus>, GitMirrorError> {
        let too_large = GitMirrorError::TooLarge.to_string();
        let mut out = Vec::new();
        for (r, path, head) in self.heads.list().await.map_err(storage_error)? {
            if r != registry {
                continue;
            }
            let Ok(repo) = GitRepo::parse(kind, &r, &path) else {
                continue;
            };
            let bytes = match head.generation {
                Some(g) => self
                    .read_snapshot(&repo, g)
                    .await
                    .ok()
                    .flatten()
                    .map_or(0, |s| s.pack_bytes()),
                None => 0,
            };
            out.push(GitHeadStatus {
                fetched_at: head.generation.and(head.fetched_at),
                bytes,
                too_large: head.last_error.as_deref() == Some(too_large.as_str()),
                repo,
            });
        }
        Ok(out)
    }
}

/// [`GitMirrorError::Withheld`] for the first of `wants` a verdict holds.
fn withheld_want(wants: &[ObjectId], withheld: &[GitOid]) -> Result<(), GitMirrorError> {
    match withheld
        .iter()
        .find(|h| ObjectId::from_hex(h.as_str().as_bytes()).is_ok_and(|held| wants.contains(&held)))
    {
        Some(h) => Err(GitMirrorError::Withheld(h.clone())),
        None => Ok(()),
    }
}

/// Whether a failed refresh is still waiting out its backoff: as long as
/// it has been since the last success, at least `branch_ttl` (so a failed
/// first fetch is remembered that long, §14 q24) and at most an hour.
fn backing_off(head: &super::GitHead, branch_ttl: Duration) -> Result<(), GitMirrorError> {
    let (Some(_), Some(attempt)) = (&head.last_error, head.last_attempt) else {
        return Ok(());
    };
    let since_success = head
        .fetched_at
        .and_then(|ok| (attempt - ok).to_std().ok())
        .unwrap_or_default();
    let wait = since_success.clamp(branch_ttl.min(MAX_BACKOFF), MAX_BACKOFF);
    let waited = (chrono::Utc::now() - attempt).to_std().unwrap_or_default();
    if waited < wait {
        Err(GitMirrorError::BackingOff)
    } else {
        Ok(())
    }
}

/// The `remote` a mirror fetches from: `https://`, a host, no credential,
/// query or fragment; without its trailing `/`.
fn https_remote(remote: &str) -> Result<String, CoreError> {
    let bad = |why: &str| CoreError::InvalidInput(format!("git remote {why}"));
    let url = reqwest::Url::parse(remote).map_err(|_| bad("is not a URL"))?;
    if url.scheme() != "https" {
        return Err(bad(
            "must be https:// (the fetch carries the forge credential)",
        ));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(bad("has no host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad("must not carry a credential"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad("must not carry a query or fragment"));
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// Every object `tips` reach is in `all`; the walk stops at what `held`
/// already holds, which an earlier refresh checked the same way (§5.4).
fn connected(
    all: &PackSet,
    held: &PackSet,
    tips: impl Iterator<Item = ObjectId>,
) -> Result<(), GitMirrorError> {
    use gix_pack::Find as _;
    let mut seen = HashSet::new();
    let mut queue: Vec<ObjectId> = tips.collect();
    let mut buf = Vec::new();
    let broken = || {
        tracing::warn!("git mirror: the fetched pack is not connected to what is held");
        GitMirrorError::Upstream
    };
    while let Some(id) = queue.pop() {
        if held.contains(&id) || !seen.insert(id) {
            continue;
        }
        let Some((data, _)) = all.try_find(&id, &mut buf).map_err(|_| broken())? else {
            return Err(broken());
        };
        match data.kind {
            Kind::Commit => {
                let mut commit = gix_object::CommitRefIter::from_bytes(data.data, data.object_hash);
                queue.push(commit.tree_id().map_err(|_| broken())?);
                queue.extend(commit.parent_ids());
            }
            Kind::Tree => {
                for entry in gix_object::TreeRefIter::from_bytes(data.data, data.object_hash) {
                    let entry = entry.map_err(|_| broken())?;
                    // A submodule's commit lives in another repository.
                    if !entry.mode.is_commit() {
                        queue.push(entry.oid.to_owned());
                    }
                }
            }
            Kind::Tag => {
                queue.push(
                    gix_object::TagRefIter::from_bytes(data.data, data.object_hash)
                        .target_id()
                        .map_err(|_| broken())?,
                );
            }
            Kind::Blob => {}
        }
    }
    Ok(())
}

/// The snapshot's refs: each target, the commit (or object) a tag chain
/// ends at, and the date the age gate reads — the first tag's tagger date,
/// else the commit's committer date (§14 q9).
fn describe(all: &PackSet, listed: &[(String, ObjectId)]) -> Result<Vec<GitRef>, GitMirrorError> {
    use gix_pack::Find as _;
    let mut buf = Vec::new();
    let mut out = Vec::with_capacity(listed.len());
    for (name, target) in listed {
        let missing = || {
            tracing::warn!("git mirror: a ref names an object the mirror does not hold");
            GitMirrorError::Upstream
        };
        let mut id = *target;
        let mut peeled = None;
        let mut date = None;
        for depth in 0..=MAX_TAG_CHAIN {
            let (data, _) = all
                .try_find(&id, &mut buf)
                .map_err(|_| missing())?
                .ok_or_else(missing)?;
            match data.kind {
                Kind::Tag if depth < MAX_TAG_CHAIN => {
                    let tag = gix_object::TagRefIter::from_bytes(data.data, data.object_hash);
                    if date.is_none() && depth == 0 {
                        date = tag
                            .tagger()
                            .ok()
                            .flatten()
                            .and_then(|s| chrono::DateTime::from_timestamp(s.seconds(), 0));
                    }
                    id = tag.target_id().map_err(|_| missing())?;
                    peeled = Some(id);
                }
                Kind::Commit => {
                    if date.is_none() {
                        date = gix_object::CommitRefIter::from_bytes(data.data, data.object_hash)
                            .committer()
                            .ok()
                            .and_then(|s| chrono::DateTime::from_timestamp(s.seconds(), 0));
                    }
                    break;
                }
                _ => break,
            }
        }
        out.push(GitRef {
            name: name.clone(),
            target: oid(target)?,
            peeled: peeled.as_ref().map(oid).transpose()?,
            date,
        });
    }
    Ok(out)
}

/// One pack holding every object of `packs`, entries copied (deltas whose
/// base sits in another pack are written whole, §5.4), written to `out`:
/// its checksum and length. Deterministic for the same `packs`, which is what
/// lets consolidation generate it twice.
fn generate_all(
    packs: &PackSet,
    interrupt: &AtomicBool,
    out: &mut dyn std::io::Write,
) -> Result<(ObjectId, u64), GitMirrorError> {
    use gix_pack::data::output;
    let failed = |e: gix_error::Error| {
        tracing::warn!(error = %e, "git mirror: consolidation could not copy the packs");
        GitMirrorError::InvalidSnapshot
    };
    let ids = packs.ids();
    let (counts, _) = output::count::objects(
        packs.clone(),
        Box::new(ids.into_iter().map(Ok)),
        &gix_utils::progress::Discard,
        interrupt,
        output::count::objects::Options {
            thread_limit: Some(1),
            input_object_expansion: output::count::objects::ObjectExpansion::AsIs,
            ..Default::default()
        },
    )
    .map_err(failed)?;
    let count = u32::try_from(counts.len()).map_err(|_| GitMirrorError::TooLarge)?;
    let entries = output::entry::iter_from_counts(
        counts,
        packs.clone(),
        Box::new(gix_utils::progress::Discard),
        output::entry::iter_from_counts::Options {
            thread_limit: Some(1),
            allow_thin_pack: false,
            ..Default::default()
        },
    )
    .map_err(failed)?;
    let mut counted = Counted { inner: out, n: 0 };
    let mut writer = output::bytes::FromEntriesIter::new(
        gix_parallel::InOrderIter::from(entries),
        &mut counted,
        count,
        gix_pack::data::Version::V2,
        gix_hash::Kind::Sha1,
    );
    for step in writer.by_ref() {
        step.map_err(|e| {
            if e.downcast_any_ref::<std::io::Error>().is_some() {
                GitMirrorError::Storage
            } else {
                failed(e)
            }
        })?;
    }
    let sum = writer.digest().ok_or(GitMirrorError::InvalidSnapshot)?;
    drop(writer);
    Ok((sum, counted.n))
}

/// A writer that counts what passes through it.
struct Counted<'a> {
    inner: &'a mut dyn std::io::Write,
    n: u64,
}

impl std::io::Write for &mut Counted<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(data)?;
        self.n = self
            .n
            .saturating_add(len(data.get(..written).unwrap_or(data)));
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// The consolidated pack on its way to storage, in [`STREAM_CHUNK`]s.
struct Streamed {
    tx: tokio::sync::mpsc::Sender<Result<Bytes, CoreError>>,
    buf: Vec<u8>,
}

impl Streamed {
    fn send(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = Bytes::from(std::mem::replace(
            &mut self.buf,
            Vec::with_capacity(STREAM_CHUNK),
        ));
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| std::io::Error::other("the store stopped reading"))
    }
}

impl std::io::Write for Streamed {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= STREAM_CHUNK {
            self.send()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send()
    }
}

fn serve_refs(
    refs: &[batlehub_core::ports::GitAdvertisedRef],
) -> Result<Vec<batlehub_git_serve::Ref>, GitMirrorError> {
    refs.iter()
        .map(|r| {
            Ok(batlehub_git_serve::Ref {
                name: r.name.clone(),
                target: object_id(&r.target)?,
                peeled: r.peeled.as_ref().map(object_id).transpose()?,
                symref_target: r.symref_target.clone(),
            })
        })
        .collect()
}

fn oid(id: &ObjectId) -> Result<GitOid, GitMirrorError> {
    GitOid::parse(&id.to_hex().to_string()).map_err(|_| GitMirrorError::InvalidSnapshot)
}

fn object_id(id: &GitOid) -> Result<ObjectId, GitMirrorError> {
    ObjectId::from_hex(id.as_str().as_bytes()).map_err(|_| GitMirrorError::InvalidSnapshot)
}

fn len(b: &[u8]) -> u64 {
    u64::try_from(b.len()).unwrap_or(u64::MAX)
}

fn pack_meta(size: u64) -> StorageMeta {
    StorageMeta {
        content_type: Some("application/octet-stream".into()),
        size: Some(size),
        checksum: None,
    }
}

fn json_meta() -> StorageMeta {
    StorageMeta {
        content_type: Some("application/json".into()),
        size: None,
        checksum: None,
    }
}

fn storage_error(e: CoreError) -> GitMirrorError {
    tracing::warn!(error = %e, "git mirror: storage or database failed");
    GitMirrorError::Storage
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_https_remote_is_accepted() {
        assert_eq!(
            https_remote("https://github.com/").unwrap(),
            "https://github.com"
        );
        assert_eq!(
            https_remote("https://gitlab.example/sub").unwrap(),
            "https://gitlab.example/sub"
        );
        for bad in [
            "http://github.com",
            "ssh://git@github.com",
            "file:///srv/git",
            "https://user:pw@github.com",
            "https://github.com?x=1",
            "github.com",
        ] {
            assert!(https_remote(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_backoff_grows_with_the_time_since_the_last_success() {
        let now = chrono::Utc::now();
        let ttl = Duration::from_secs(60);
        let head = |ok_ago: Option<i64>, attempt_ago: i64| super::super::GitHead {
            generation: None,
            fetched_at: ok_ago.map(|s| now - chrono::Duration::seconds(s)),
            last_attempt: Some(now - chrono::Duration::seconds(attempt_ago)),
            last_error: Some("upstream unreachable".into()),
        };
        // A failed first fetch is remembered for branch_ttl (q24).
        assert_eq!(
            backing_off(&head(None, 30), ttl),
            Err(GitMirrorError::BackingOff)
        );
        assert_eq!(backing_off(&head(None, 61), ttl), Ok(()));
        // Ten minutes since the last success: wait as long again.
        assert_eq!(
            backing_off(&head(Some(900), 300), ttl),
            Err(GitMirrorError::BackingOff)
        );
        assert_eq!(backing_off(&head(Some(900), 601), ttl), Ok(()));
        // Capped at an hour.
        assert_eq!(backing_off(&head(Some(86_400), 3_601), ttl), Ok(()));
        let fine = super::super::GitHead {
            last_error: None,
            ..head(Some(1), 1)
        };
        assert_eq!(backing_off(&fine, ttl), Ok(()));
    }

    #[test]
    fn a_held_want_is_refused_by_its_commit() {
        let a = "a".repeat(40);
        let b = "B".repeat(40);
        let oid = |h: &str| ObjectId::from_hex(h.as_bytes()).unwrap();
        let held = [GitOid::parse(&b).unwrap()];
        assert_eq!(withheld_want(&[oid(&a)], &held), Ok(()));
        assert_eq!(
            withheld_want(&[oid(&a), oid(&b)], &held),
            Err(GitMirrorError::Withheld(GitOid::parse(&b).unwrap()))
        );
        assert_eq!(withheld_want(&[oid(&b)], &[]), Ok(()));
    }
}
