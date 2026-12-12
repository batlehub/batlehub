//! RFC 0056 §13 end to end: `GixMirror` refreshes from a real upstream — a
//! bare repository served by `git http-backend` behind TLS — into in-memory
//! storage, the refresh lease and head on Postgres, then answers a real
//! `git clone` that `git fsck --strict` accepts. Also: redirects refused, the
//! sweep's grace, orphans, and a removed repository.
//!
//!   DATABASE_URL=postgresql://… cargo test -p batlehub-adapters --test it pg_git_mirror::

use crate::common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::StreamExt;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use batlehub_adapters::db::packages::{PgPackageRepository, PoolOptions};
use batlehub_adapters::git::layout::{pack_key, repo_prefix, snapshot_key};
use batlehub_adapters::git::sweep::sweep;
use batlehub_adapters::git::{GitCredential, GitLimits, GixMirror, GixMirrorOptions, PgGitHeads};
use batlehub_adapters::in_memory::InMemoryStorageBackend;
use batlehub_adapters::registry::http_client::UpstreamHttpOptions;
use batlehub_core::entities::{GitOid, GitRepo, GitSnapshot, RegistryKind};
use batlehub_core::ports::{
    GitAdvertisedRef, GitMirror, GitMirrorError, GitProtocol, GitRefView, GitRefreshOutcome,
    GitRefreshPolicy, GitRequest, StorageBackend, StorageMeta,
};

struct Req {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

type Handler = Arc<dyn Fn(Req) -> BoxFuture<'static, Vec<u8>> + Send + Sync>;

/// One HTTP/1.1 request: `Content-Length` or chunked, gzip undone.
async fn read_request<S: AsyncRead + Unpin>(stream: S) -> Option<Req> {
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    r.read_line(&mut line).await.ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        r.read_line(&mut h).await.ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
    }
    let mut body = Vec::new();
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.contains("chunked"))
    {
        loop {
            let mut size = String::new();
            r.read_line(&mut size).await.ok()?;
            let n = usize::from_str_radix(size.trim(), 16).ok()?;
            let mut chunk = vec![0u8; n + 2];
            r.read_exact(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    } else if let Some(n) = headers.get("content-length") {
        body = vec![0u8; n.parse().ok()?];
        r.read_exact(&mut body).await.ok()?;
    }
    if headers.get("content-encoding").is_some_and(|v| v == "gzip") {
        use std::io::Read as _;
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&body[..])
            .read_to_end(&mut out)
            .ok()?;
        body = out;
    }
    Some(Req {
        method,
        target,
        headers,
        body,
    })
}

async fn answer<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, handler: Handler) {
    let Some(req) = read_request(&mut stream).await else {
        return;
    };
    let response = handler(req).await;
    let _ = stream.write_all(&response).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// Serve `handler` on 127.0.0.1, over TLS when `tls` is given; one request
/// per connection.
async fn serve(tls: Option<TlsAcceptor>, handler: Handler) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (tls, handler) = (tls.clone(), Arc::clone(&handler));
            tokio::spawn(async move {
                match tls {
                    Some(acceptor) => {
                        if let Ok(s) = acceptor.accept(stream).await {
                            answer(s, handler).await;
                        }
                    }
                    None => answer(stream, handler).await,
                }
            });
        }
    });
    port
}

fn response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let mut out = out.into_bytes();
    out.extend_from_slice(body);
    out
}

/// A self-signed `localhost` certificate: the acceptor and the CA file.
fn tls(dir: &Path) -> (TlsAcceptor, String) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("cert");
    let ca = dir.join("ca.pem");
    std::fs::write(&ca, certified.cert.pem()).expect("write ca");
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certified.cert.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                certified.signing_key.serialize_der(),
            )),
        )
        .expect("tls config");
    (
        TlsAcceptor::from(Arc::new(config)),
        ca.to_str().expect("utf-8").to_owned(),
    )
}

/// The upstream forge: `git http-backend` over `root`, recording every
/// `Authorization` it is sent.
fn forge(root: PathBuf, seen: Arc<Mutex<Vec<String>>>) -> Handler {
    Arc::new(move |req: Req| {
        let root = root.clone();
        let seen = Arc::clone(&seen);
        Box::pin(async move {
            seen.lock().expect("lock").push(
                req.headers
                    .get("authorization")
                    .cloned()
                    .unwrap_or_default(),
            );
            let (path, query) = req.target.split_once('?').unwrap_or((&req.target, ""));
            let mut child = tokio::process::Command::new("git")
                .arg("http-backend")
                .env_clear()
                .env("PATH", std::env::var("PATH").unwrap_or_default())
                .env("GIT_PROJECT_ROOT", &root)
                .env("GIT_HTTP_EXPORT_ALL", "1")
                .env("PATH_INFO", path)
                .env("QUERY_STRING", query)
                .env("REQUEST_METHOD", &req.method)
                .env(
                    "CONTENT_TYPE",
                    req.headers.get("content-type").cloned().unwrap_or_default(),
                )
                .env("CONTENT_LENGTH", req.body.len().to_string())
                .env(
                    "GIT_PROTOCOL",
                    req.headers.get("git-protocol").cloned().unwrap_or_default(),
                )
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("git http-backend");
            let mut stdin = child.stdin.take().expect("stdin");
            stdin.write_all(&req.body).await.expect("cgi body");
            stdin.flush().await.expect("flush");
            drop(stdin);
            let out = child.wait_with_output().await.expect("cgi");
            let split = out
                .stdout
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|i| (i, 4))
                .or_else(|| {
                    out.stdout
                        .windows(2)
                        .position(|w| w == b"\n\n")
                        .map(|i| (i, 2))
                })
                .expect("cgi headers");
            let head = String::from_utf8_lossy(&out.stdout[..split.0]).into_owned();
            let body = &out.stdout[split.0 + split.1..];
            let mut status = "200 OK".to_owned();
            let mut headers = Vec::new();
            for line in head.lines() {
                let (k, v) = line.split_once(':').expect("cgi header");
                if k.eq_ignore_ascii_case("status") {
                    status = v.trim().to_owned();
                } else {
                    headers.push((k.trim().to_owned(), v.trim().to_owned()));
                }
            }
            let headers: Vec<(&str, &str)> = headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            response(&status, &headers, body)
        })
    })
}

/// The mirror served as git smart HTTP, from the head snapshot: what 2c's
/// handler does, minus its policy.
fn served(mirror: Arc<GixMirror>, repo: GitRepo) -> Handler {
    Arc::new(move |req: Req| {
        let (mirror, repo) = (Arc::clone(&mirror), repo.clone());
        Box::pin(async move {
            let protocol = if req
                .headers
                .get("git-protocol")
                .is_some_and(|v| v.contains("version=2"))
            {
                GitProtocol::V2
            } else {
                GitProtocol::V0
            };
            let (request, content_type) = if req.target.contains("/info/refs") {
                (
                    GitRequest::InfoRefs { protocol },
                    "application/x-git-upload-pack-advertisement",
                )
            } else {
                (
                    GitRequest::UploadPack {
                        protocol,
                        body: Bytes::from(req.body),
                    },
                    "application/x-git-upload-pack-result",
                )
            };
            let snapshot = mirror.snapshot(&repo).await.expect("read").expect("head");
            let mut stream = mirror
                .upload_pack(&snapshot, &view(&snapshot), request)
                .await
                .expect("upload-pack");
            let mut body = Vec::new();
            while let Some(chunk) = stream.next().await {
                body.extend_from_slice(&chunk.expect("chunk"));
            }
            response("200 OK", &[("Content-Type", content_type)], &body)
        })
    })
}

fn view(s: &GitSnapshot) -> GitRefView {
    let mut advertised = Vec::new();
    if let Some(head) = &s.head {
        if let Some(r) = s.refs.iter().find(|r| &r.name == head) {
            advertised.push(GitAdvertisedRef {
                name: "HEAD".into(),
                target: r.target.clone(),
                peeled: None,
                symref_target: Some(head.clone()),
            });
        }
    }
    advertised.extend(s.refs.iter().map(|r| GitAdvertisedRef {
        name: r.name.clone(),
        target: r.target.clone(),
        peeled: r.peeled.clone(),
        symref_target: None,
    }));
    GitRefView {
        advertised,
        previous_tips: Vec::new(),
        withheld: Vec::new(),
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .args(["-c", "init.defaultBranch=main", "-c", "protocol.version=2"])
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A commit changing a few lines of a large file, so the next pack carries
/// deltas against what the mirror already holds (a thin pack).
fn commit(work: &Path, round: usize) {
    let mut text = String::new();
    for i in 0..4000 {
        text.push_str(&format!("line {i} of a file large enough to delta\n"));
    }
    text.push_str(&format!("round {round}\n"));
    std::fs::write(work.join("big.txt"), text).expect("write");
    std::fs::write(work.join(format!("f{round}.txt")), format!("{round}\n")).expect("write");
    git(work, &["add", "-A"]);
    git(work, &["commit", "-q", "-m", &format!("round {round}")]);
    git(work, &["push", "-q", "origin", "main", "--tags"]);
}

struct Fixture {
    tmp: PathBuf,
    work: PathBuf,
    port: u16,
    ca: String,
    seen: Arc<Mutex<Vec<String>>>,
}

async fn upstream(name: &str) -> Fixture {
    let tmp = std::env::temp_dir().join(format!("{name}-{}", uuid::Uuid::new_v4().simple()));
    let bare = tmp.join("root/acme/widget.git");
    std::fs::create_dir_all(&bare).expect("mkdir");
    git(&bare, &["init", "-q", "--bare"]);
    let work = tmp.join("work");
    std::fs::create_dir_all(&work).expect("mkdir");
    git(&work, &["init", "-q"]);
    git(
        &work,
        &["remote", "add", "origin", bare.to_str().expect("utf-8")],
    );
    commit(&work, 0);
    git(&work, &["tag", "-a", "v1.0.0", "-m", "first"]);
    git(&work, &["push", "-q", "origin", "--tags"]);
    let (acceptor, ca) = tls(&tmp);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let port = serve(Some(acceptor), forge(tmp.join("root"), Arc::clone(&seen))).await;
    Fixture {
        tmp,
        work,
        port,
        ca,
        seen,
    }
}

struct Db {
    pool: sqlx::PgPool,
    name: String,
}

async fn db() -> Option<Db> {
    let Some((url, name)) = common::fresh_database("git_mirror").await else {
        eprintln!("skipping: DATABASE_URL is not set");
        return None;
    };
    let repo = PgPackageRepository::new(
        &url,
        PoolOptions {
            max_connections: 4,
            min_connections: 0,
            acquire_timeout_secs: 10,
        },
    )
    .await
    .expect("connect");
    repo.run_migrations().await.expect("migrations");
    Some(Db {
        pool: repo.pool(),
        name,
    })
}

fn policy() -> GitRefreshPolicy {
    GitRefreshPolicy {
        refs: vec!["refs/heads/*".into(), "refs/tags/*".into()],
        max_repo_bytes: 64 * 1024 * 1024,
        frozen: false,
        branch_ttl: Duration::from_secs(60),
        warm: false,
    }
}

fn mirror(
    port: u16,
    ca: &str,
    storage: Arc<InMemoryStorageBackend>,
    pool: sqlx::PgPool,
) -> GixMirror {
    mirror_with(port, ca, storage, pool, GitLimits::new(256 * 1024 * 1024))
}

fn mirror_with(
    port: u16,
    ca: &str,
    storage: Arc<InMemoryStorageBackend>,
    pool: sqlx::PgPool,
    limits: Arc<GitLimits>,
) -> GixMirror {
    GixMirror::new(
        GixMirrorOptions {
            remote: format!("https://localhost:{port}/"),
            credential: Some(GitCredential::Bearer("forge-token".into())),
            http: UpstreamHttpOptions {
                ca_cert_path: Some(ca.to_owned()),
                ..Default::default()
            },
        },
        storage,
        pool,
        limits,
    )
    .expect("mirror")
}

fn widget() -> GitRepo {
    GitRepo::parse(RegistryKind::Github, "gh", "acme/widget").expect("repo")
}

fn updated(outcome: GitRefreshOutcome) -> GitSnapshot {
    match outcome {
        GitRefreshOutcome::Updated(s) => s,
        GitRefreshOutcome::Unchanged(_) => panic!("expected a new generation"),
    }
}

// The clone is a blocking subprocess: the served mirror needs another worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_upstream_is_mirrored_and_cloned_from_storage_alone() {
    let Some(db) = db().await else { return };
    let up = upstream("git-mirror-e2e").await;
    let storage = InMemoryStorageBackend::new();
    let mirror = Arc::new(mirror(
        up.port,
        &up.ca,
        Arc::clone(&storage),
        db.pool.clone(),
    ));
    let repo = widget();

    let first = updated(
        mirror
            .refresh(&repo, &policy())
            .await
            .expect("first refresh"),
    );
    assert_eq!(first.head.as_deref(), Some("refs/heads/main"));
    assert_eq!(first.packs.len(), 1);
    let tag = first
        .refs
        .iter()
        .find(|r| r.name == "refs/tags/v1.0.0")
        .expect("tag mirrored");
    assert!(tag.peeled.is_some() && tag.date.is_some());
    assert!(
        up.seen
            .lock()
            .expect("lock")
            .iter()
            .all(|a| a == "Bearer forge-token"),
        "the forge credential reached its host on every request"
    );

    // Nothing new: no generation is written.
    match mirror
        .refresh(&repo, &policy())
        .await
        .expect("idle refresh")
    {
        GitRefreshOutcome::Unchanged(s) => assert_eq!(s.generation, first.generation),
        GitRefreshOutcome::Updated(_) => panic!("nothing moved upstream"),
    }
    // What the service's freshness check reads moved with it, or every
    // request after the first TTL would refresh again.
    let idle = mirror.snapshot(&repo).await.expect("read").expect("head");
    assert!(
        idle.fetched_at > first.fetched_at,
        "fetched_at is the row's"
    );

    // A small change: a thin pack completed against what is held.
    commit(&up.work, 1);
    let second = updated(
        mirror
            .refresh(&repo, &policy())
            .await
            .expect("second refresh"),
    );
    assert_eq!(second.previous, Some(first.generation));
    assert_eq!(second.packs.len(), 2);
    assert_eq!(
        mirror.snapshot(&repo).await.expect("read"),
        Some(second.clone()),
        "the head moved"
    );

    // A real client, protocol v2, served from the snapshot's packs alone.
    let port = serve(None, served(Arc::clone(&mirror), repo.clone())).await;
    let clone = up.tmp.join("clone");
    git(
        &up.tmp,
        &[
            "clone",
            "-q",
            &format!("http://127.0.0.1:{port}/acme/widget.git"),
            clone.to_str().expect("utf-8"),
        ],
    );
    git(&clone, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(
        git(&clone, &["rev-parse", "HEAD"]),
        git(&up.work, &["rev-parse", "HEAD"])
    );
    assert_eq!(git(&clone, &["tag"]), "v1.0.0");

    // Protocol v0 (libgit2's, so cargo's), and depth-1 clones in both
    // versions, from the same packs (RFC 0056 phase 3).
    let url = format!("http://127.0.0.1:{port}/acme/widget.git");
    let v0 = up.tmp.join("clone-v0");
    let v0_dir = v0.to_str().expect("utf-8");
    git(
        &up.tmp,
        &["-c", "protocol.version=0", "clone", "-q", &url, v0_dir],
    );
    git(&v0, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(
        git(&v0, &["rev-parse", "HEAD"]),
        git(&up.work, &["rev-parse", "HEAD"])
    );
    assert_eq!(git(&v0, &["tag"]), "v1.0.0");
    for version in ["0", "2"] {
        let shallow = up.tmp.join(format!("shallow-v{version}"));
        let dir = shallow.to_str().expect("utf-8");
        let protocol = format!("protocol.version={version}");
        git(
            &up.tmp,
            &["-c", &protocol, "clone", "-q", "--depth", "1", &url, dir],
        );
        git(&shallow, &["fsck", "--strict", "--no-dangling"]);
        assert_eq!(git(&shallow, &["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(
            git(&shallow, &["rev-parse", "HEAD"]),
            git(&up.work, &["rev-parse", "HEAD"])
        );
    }

    // A second refresh round, then the sweep.
    commit(&up.work, 2);
    let third = updated(
        mirror
            .refresh(&repo, &policy())
            .await
            .expect("third refresh"),
    );
    let heads = PgGitHeads::new(db.pool.clone());
    let orphan = snapshot_key(&repo, third.generation + 1000).expect("key");
    let stray = pack_key(&repo, &GitOid::parse(&"ab".repeat(20)).expect("oid")).expect("key");
    for key in [&orphan, &stray] {
        storage
            .store(key, Bytes::from_static(b"x"), StorageMeta::default())
            .await
            .expect("store");
    }
    let listed = |storage: Arc<InMemoryStorageBackend>, repo: GitRepo| async move {
        storage
            .list_keys(&repo_prefix(&repo).expect("prefix"))
            .await
            .expect("list")
    };
    let first_key = snapshot_key(&repo, first.generation).expect("key");

    let report = sweep(&heads, storage.as_ref(), Duration::from_secs(3600), &|_| {
        None
    })
    .await;
    assert_eq!(report.deleted, 2, "the orphan and the stray pack");
    let keys = listed(Arc::clone(&storage), repo.clone()).await;
    assert!(!keys.contains(&orphan) && !keys.contains(&stray));
    assert!(
        keys.contains(&first_key),
        "superseded within the grace: kept"
    );

    let report = sweep(&heads, storage.as_ref(), Duration::ZERO, &|_| None).await;
    assert_eq!(report.deleted, 1, "the first snapshot only");
    let keys = listed(Arc::clone(&storage), repo.clone()).await;
    assert!(!keys.contains(&first_key));
    for g in [second.generation, third.generation] {
        assert!(keys.contains(&snapshot_key(&repo, g).expect("key")));
    }
    for p in &third.packs {
        assert!(
            keys.contains(&pack_key(&repo, &p.checksum).expect("key")),
            "the head's packs are never swept"
        );
    }
    // The head still serves.
    let snapshot = mirror.snapshot(&repo).await.expect("read").expect("head");
    assert_eq!(snapshot, third);

    // Dropped from `repos`, idle past its grace: deleted whole.
    let report = sweep(&heads, storage.as_ref(), Duration::ZERO, &|_| {
        Some(Duration::ZERO)
    })
    .await;
    assert_eq!(report.removed, vec![repo.clone()]);
    assert!(listed(Arc::clone(&storage), repo.clone()).await.is_empty());
    assert_eq!(mirror.snapshot(&repo).await.expect("read"), None);

    let _ = std::fs::remove_dir_all(&up.tmp);
    db.pool.close().await;
    common::drop_database(&db.name).await;
}

#[tokio::test]
async fn a_redirecting_upstream_is_refused() {
    let Some(db) = db().await else { return };
    let tmp = std::env::temp_dir().join(format!("git-redirect-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let (acceptor, ca) = tls(&tmp);
    let port = serve(
        Some(acceptor),
        Arc::new(|_req: Req| {
            Box::pin(async {
                response(
                    "302 Found",
                    &[("Location", "https://localhost:1/elsewhere.git/info/refs")],
                    b"",
                )
            })
        }),
    )
    .await;
    let mirror = mirror(port, &ca, InMemoryStorageBackend::new(), db.pool.clone());
    assert_eq!(
        mirror.refresh(&widget(), &policy()).await.err(),
        Some(GitMirrorError::Redirected)
    );
    // The failure is recorded: the next refresh backs off (§5.4).
    assert_eq!(
        mirror.refresh(&widget(), &policy()).await.err(),
        Some(GitMirrorError::BackingOff)
    );
    let _ = std::fs::remove_dir_all(&tmp);
    db.pool.close().await;
    common::drop_database(&db.name).await;
}

/// Bytes that do not compress or delta, so a pack's size is what it holds.
fn noise(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn clone_and_check(tmp: &Path, port: u16, dir: &str, work: &Path) {
    let clone = tmp.join(dir);
    git(
        tmp,
        &[
            "clone",
            "-q",
            &format!("http://127.0.0.1:{port}/acme/widget.git"),
            clone.to_str().expect("utf-8"),
        ],
    );
    git(&clone, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(
        git(&clone, &["rev-parse", "HEAD"]),
        git(work, &["rev-parse", "HEAD"])
    );
}

// §5.4, §14 q7, q9, q12: packs folded into one under the budget config
// validates, served, and the folded packs leave only through the sweep's grace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consolidation_folds_the_packs_within_the_validated_budget() {
    let Some(db) = db().await else { return };
    let up = upstream("git-consolidate").await;
    // A repository whose size is its pack bytes, so the budget below binds.
    std::fs::write(up.work.join("noise.bin"), noise(4 * 1024 * 1024)).expect("write");
    git(&up.work, &["add", "-A"]);
    git(&up.work, &["commit", "-q", "-m", "noise"]);
    git(&up.work, &["push", "-q", "origin", "main"]);
    let storage = InMemoryStorageBackend::new();
    let mirror = Arc::new(mirror(
        up.port,
        &up.ca,
        Arc::clone(&storage),
        db.pool.clone(),
    ));
    let repo = widget();
    updated(mirror.refresh(&repo, &policy()).await.expect("refresh"));
    for round in 1..=2 {
        commit(&up.work, round);
        updated(mirror.refresh(&repo, &policy()).await.expect("refresh"));
    }
    let before = mirror.snapshot(&repo).await.expect("read").expect("head");
    assert_eq!(before.packs.len(), 3, "below MAX_PACKS nothing folds");

    // At max_repo_bytes = the repository, the budget config accepts is
    // 2 × max_repo_bytes + 16 MiB: consolidation must fit it.
    let max_repo_bytes = before.pack_bytes();
    let budget = 2 * max_repo_bytes + 16 * 1024 * 1024;
    let limits = GitLimits::new(budget);
    let folding = mirror_with(
        up.port,
        &up.ca,
        Arc::clone(&storage),
        db.pool.clone(),
        Arc::clone(&limits),
    )
    .with_consolidate_above(2);
    let folded = folding
        .consolidate(&repo)
        .await
        .expect("consolidate within the budget")
        .expect("three packs fold");
    assert_eq!(limits.in_use(), 0, "every charge given back");
    assert_eq!(folded.packs.len(), 1);
    assert_eq!(folded.previous, Some(before.generation));
    assert_eq!(
        (folded.head.clone(), folded.refs.clone()),
        (before.head.clone(), before.refs.clone())
    );
    assert_eq!(
        folding.consolidate(&repo).await.expect("again"),
        None,
        "one pack is nothing to fold"
    );

    let port = serve(None, served(Arc::clone(&mirror), repo.clone())).await;
    clone_and_check(&up.tmp, port, "folded", &up.work);

    let heads = PgGitHeads::new(db.pool.clone());
    let keys = |storage: Arc<InMemoryStorageBackend>| async move {
        storage
            .list_keys(&repo_prefix(&widget()).expect("prefix"))
            .await
            .expect("list")
    };
    let old: Vec<String> = before
        .packs
        .iter()
        .map(|p| pack_key(&repo, &p.checksum).expect("key"))
        .collect();
    sweep(&heads, storage.as_ref(), Duration::from_secs(3600), &|_| {
        None
    })
    .await;
    let held = keys(Arc::clone(&storage)).await;
    assert!(
        old.iter().all(|k| held.contains(k)),
        "the head's previous still needs them"
    );

    // Superseded once more: the folded-away packs are kept for the grace…
    commit(&up.work, 3);
    let after = updated(mirror.refresh(&repo, &policy()).await.expect("refresh"));
    assert_eq!(after.packs.len(), 2, "the folded pack and the new one");
    sweep(&heads, storage.as_ref(), Duration::from_secs(3600), &|_| {
        None
    })
    .await;
    let held = keys(Arc::clone(&storage)).await;
    assert!(old.iter().all(|k| held.contains(k)), "within the grace");
    // …and leave once it has passed.
    sweep(&heads, storage.as_ref(), Duration::ZERO, &|_| None).await;
    let held = keys(Arc::clone(&storage)).await;
    assert!(old.iter().all(|k| !held.contains(k)), "past the grace");
    for p in &after.packs {
        assert!(held.contains(&pack_key(&repo, &p.checksum).expect("key")));
    }
    clone_and_check(&up.tmp, port, "after-sweep", &up.work);

    let _ = std::fs::remove_dir_all(&up.tmp);
    db.pool.close().await;
    common::drop_database(&db.name).await;
}

// §14 q24: at most FIRST_FETCHES_PER_HOUR new mirrors a registry per hour,
// counted on Postgres before any upstream request; a repository that already
// has a row — a remembered failure included — does not count again.
#[tokio::test]
async fn first_fetches_past_the_hourly_quota_reach_no_upstream() {
    let Some(db) = db().await else { return };
    let up = upstream("git-quota").await;
    let mirror = mirror(
        up.port,
        &up.ca,
        InMemoryStorageBackend::new(),
        db.pool.clone(),
    );
    let heads = PgGitHeads::new(db.pool.clone());
    let other = |i: u32| {
        GitRepo::parse(RegistryKind::Github, "gh", &format!("acme/other-{i}")).expect("repo")
    };
    for i in 0..batlehub_adapters::git::FIRST_FETCHES_PER_HOUR {
        assert!(heads.claim_first_fetch(&other(i), 20).await.expect("claim"));
    }
    assert!(
        heads.claim_first_fetch(&other(0), 20).await.expect("claim"),
        "a repository with a row is not a first fetch"
    );
    assert_eq!(
        mirror.refresh(&widget(), &policy()).await.err(),
        Some(GitMirrorError::RateLimited)
    );
    assert!(
        up.seen.lock().expect("lock").is_empty(),
        "nothing reached the forge"
    );
    let elsewhere = GitRepo::parse(RegistryKind::Github, "gh2", "acme/widget").expect("repo");
    assert!(
        heads
            .claim_first_fetch(&elsewhere, 20)
            .await
            .expect("claim"),
        "the quota is per registry"
    );

    // An hour later the quota is free again.
    sqlx::query("UPDATE git_mirror_heads SET first_attempt = NOW() - INTERVAL '2 hours'")
        .execute(&db.pool)
        .await
        .expect("age the claims");
    updated(mirror.refresh(&widget(), &policy()).await.expect("refresh"));

    let _ = std::fs::remove_dir_all(&up.tmp);
    db.pool.close().await;
    common::drop_database(&db.name).await;
}

// §14 q19, q24: the admin warm path is not counted against the hourly quota.
#[tokio::test]
async fn a_warm_refresh_is_exempt_from_the_first_fetch_quota() {
    let Some(db) = db().await else { return };
    let up = upstream("git-warm-quota").await;
    let mirror = mirror(
        up.port,
        &up.ca,
        InMemoryStorageBackend::new(),
        db.pool.clone(),
    );
    let heads = PgGitHeads::new(db.pool.clone());
    for i in 0..batlehub_adapters::git::FIRST_FETCHES_PER_HOUR {
        let other =
            GitRepo::parse(RegistryKind::Github, "gh", &format!("acme/other-{i}")).expect("repo");
        assert!(heads.claim_first_fetch(&other, 20).await.expect("claim"));
    }
    assert_eq!(
        mirror.refresh(&widget(), &policy()).await.err(),
        Some(GitMirrorError::RateLimited)
    );
    let warm = GitRefreshPolicy {
        warm: true,
        ..policy()
    };
    updated(
        mirror
            .refresh(&widget(), &warm)
            .await
            .expect("warm refresh"),
    );
    let _ = std::fs::remove_dir_all(&up.tmp);
    db.pool.close().await;
    common::drop_database(&db.name).await;
}

/// Storage that stops at the first `.pack` it is asked to store while
/// `armed`, until released: an import caught between its packs and its head.
struct Gated {
    inner: Arc<InMemoryStorageBackend>,
    armed: std::sync::atomic::AtomicBool,
    paused: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl StorageBackend for Gated {
    async fn store(
        &self,
        key: &str,
        data: Bytes,
        meta: StorageMeta,
    ) -> Result<(), batlehub_core::error::CoreError> {
        let stop =
            key.ends_with(".pack") && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst);
        self.inner.store(key, data, meta).await?;
        if stop {
            self.paused.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
    async fn retrieve(
        &self,
        key: &str,
    ) -> Result<Option<batlehub_core::ports::StoredArtifact>, batlehub_core::error::CoreError> {
        self.inner.retrieve(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool, batlehub_core::error::CoreError> {
        self.inner.exists(key).await
    }
    async fn delete(&self, key: &str) -> Result<bool, batlehub_core::error::CoreError> {
        self.inner.delete(key).await
    }
    async fn delete_by_prefix(
        &self,
        prefix: &str,
    ) -> Result<usize, batlehub_core::error::CoreError> {
        self.inner.delete_by_prefix(prefix).await
    }
    async fn stat_by_prefix(
        &self,
        prefix: &str,
    ) -> Result<(u64, u64), batlehub_core::error::CoreError> {
        self.inner.stat_by_prefix(prefix).await
    }
    async fn list_keys(
        &self,
        prefix: &str,
    ) -> Result<Vec<String>, batlehub_core::error::CoreError> {
        self.inner.list_keys(prefix).await
    }
}

async fn exported(
    mirror: &GixMirror,
    registry: &str,
) -> Vec<(GitRepo, batlehub_core::ports::GitObject)> {
    let mut stream = mirror
        .export(registry, RegistryKind::Github)
        .await
        .expect("export");
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        out.push(item.expect("object"));
    }
    out
}

/// The export's objects as the disconnected registry `air` names them.
fn moved(
    objects: &[(GitRepo, batlehub_core::ports::GitObject)],
) -> Vec<batlehub_core::ports::GitObject> {
    objects
        .iter()
        .map(|(_, o)| batlehub_core::ports::GitObject {
            key: o.key.replacen("git/gh/", "git/air/", 1),
            bytes: o.bytes.clone(),
        })
        .collect()
}

// §5.5, §13: a mirror exported, carried and imported is cloned from the
// disconnected side's storage alone; what the snapshot says about sizes and
// dates is recomputed from the packs, never trusted; a key outside the
// repository is refused; and a sweep running while an import is between its
// packs and its head leaves the imported packs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exported_mirror_imports_with_its_facts_recomputed() {
    let Some(db) = db().await else { return };
    let up = upstream("git-carry").await;
    let connected = mirror(
        up.port,
        &up.ca,
        InMemoryStorageBackend::new(),
        db.pool.clone(),
    );
    let repo = widget();
    let first = updated(connected.refresh(&repo, &policy()).await.expect("refresh"));
    let objects = exported(&connected, "gh").await;
    assert_eq!(objects.len(), 3, "index, pack, snapshot");
    assert!(objects.iter().all(|(r, _)| r == &repo));

    let air = GitRepo::parse(RegistryKind::Github, "air", "acme/widget").expect("repo");
    let storage = InMemoryStorageBackend::new();
    // A dead remote: an air-gapped side never fetches.
    let disconnected = mirror(1, &up.ca, Arc::clone(&storage), db.pool.clone());

    // A signer's lies: every size 1, every date 1970, a peeled commit invented.
    let lying: Vec<_> = moved(&objects)
        .into_iter()
        .map(|mut o| {
            if o.key.ends_with(".json") {
                let mut doc: serde_json::Value = serde_json::from_slice(&o.bytes).expect("doc");
                doc["registry"] = "air".into();
                for p in doc["packs"].as_array_mut().expect("packs") {
                    p["pack_bytes"] = 1.into();
                    p["index_bytes"] = 1.into();
                }
                for r in doc["refs"].as_array_mut().expect("refs") {
                    r["date"] = "1970-01-01T00:00:00Z".into();
                    r["peeled"] = "f".repeat(40).into();
                }
                o.bytes = Bytes::from(serde_json::to_vec(&doc).expect("json"));
            }
            o
        })
        .collect();

    // A key outside the repository: refused, nothing published.
    let mut stray = lying.clone();
    stray.push(batlehub_core::ports::GitObject {
        key: "git/air/acme/other/-/packs/pack-x.pack".into(),
        bytes: Bytes::from_static(b"x"),
    });
    assert_eq!(
        disconnected.import(&air, 64 << 20, stray).await.err(),
        Some(GitMirrorError::InvalidSnapshot)
    );
    assert_eq!(disconnected.snapshot(&air).await.expect("read"), None);
    // Over max_repo_bytes: refused.
    assert_eq!(
        disconnected.import(&air, 16, lying.clone()).await.err(),
        Some(GitMirrorError::TooLarge)
    );

    let imported = disconnected
        .import(&air, 64 << 20, lying)
        .await
        .expect("import");
    assert_eq!(
        imported.refs, first.refs,
        "dates and peeled commits recomputed"
    );
    assert_eq!(imported.packs, first.packs, "sizes recomputed");
    assert_ne!(
        imported.generation, first.generation,
        "a fresh local generation"
    );

    // A second, later export imported while a sweep runs past its grace.
    commit(&up.work, 1);
    let second = updated(connected.refresh(&repo, &policy()).await.expect("refresh"));
    let objects = moved(&exported(&connected, "gh").await)
        .into_iter()
        .map(|mut o| {
            if o.key.ends_with(".json") {
                let mut doc: serde_json::Value = serde_json::from_slice(&o.bytes).expect("doc");
                doc["registry"] = "air".into();
                o.bytes = Bytes::from(serde_json::to_vec(&doc).expect("json"));
            }
            o
        })
        .collect::<Vec<_>>();
    let gated = Arc::new(Gated {
        inner: Arc::clone(&storage),
        armed: std::sync::atomic::AtomicBool::new(true),
        paused: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let gated_mirror = GixMirror::new(
        GixMirrorOptions {
            remote: "https://localhost:1/".into(),
            credential: None,
            http: UpstreamHttpOptions::default(),
        },
        Arc::clone(&gated) as Arc<dyn StorageBackend>,
        db.pool.clone(),
        GitLimits::new(256 * 1024 * 1024),
    )
    .expect("mirror");
    let importing = {
        let air = air.clone();
        tokio::spawn(async move { gated_mirror.import(&air, 64 << 20, objects).await })
    };
    gated.paused.notified().await;
    let heads = PgGitHeads::new(db.pool.clone());
    sweep(&heads, storage.as_ref(), Duration::ZERO, &|_| None).await;
    gated.release.notify_one();
    let after = importing.await.expect("task").expect("import");
    assert_eq!(after.packs, second.packs);
    let keys = storage
        .list_keys(&repo_prefix(&air).expect("prefix"))
        .await
        .expect("list");
    for p in &after.packs {
        assert!(
            keys.contains(&pack_key(&air, &p.checksum).expect("key")),
            "an imported pack outlived a sweep run during the import"
        );
    }

    let port = serve(None, served(Arc::new(disconnected), air.clone())).await;
    clone_and_check(&up.tmp, port, "imported", &up.work);

    let _ = std::fs::remove_dir_all(&up.tmp);
    db.pool.close().await;
    common::drop_database(&db.name).await;
}

// §6.10: the head row lives in Postgres and the snapshot in storage. An
// import into a side whose row names a generation its storage does not hold
// (a restore out of step; two instances sharing one database, as the heavy
// air-gap phase does) supersedes that row instead of refusing the mirror.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_supersedes_a_head_whose_snapshot_storage_lost() {
    let Some(db) = db().await else { return };
    let up = upstream("git-carry-restore").await;
    let connected = mirror(
        up.port,
        &up.ca,
        InMemoryStorageBackend::new(),
        db.pool.clone(),
    );
    let repo = widget();
    let first = updated(connected.refresh(&repo, &policy()).await.expect("refresh"));
    let objects: Vec<_> = exported(&connected, "gh")
        .await
        .into_iter()
        .map(|(_, o)| o)
        .collect();

    // The same registry, the same database, an empty storage: the row is
    // there, its document is not.
    let restored = mirror(1, &up.ca, InMemoryStorageBackend::new(), db.pool.clone());
    let imported = restored
        .import(&repo, 64 << 20, objects)
        .await
        .expect("import over a head without its document");
    assert!(imported.generation > first.generation);
    assert_eq!(imported.previous, Some(first.generation));
    assert_eq!(imported.refs, first.refs);
    let served = restored
        .snapshot(&repo)
        .await
        .expect("snapshot")
        .expect("head");
    assert_eq!(served.generation, imported.generation);
}

// §14 q19: a failed refresh backs the client path off, but a warm, admin-only
// and naming its repository, goes to the upstream and reports what it found
// there — not "backing off" read as "unreachable".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_is_not_held_by_the_backoff_of_a_failed_refresh() {
    let Some(db) = db().await else { return };
    let up = upstream("git-warm-backoff").await;
    let dead = mirror(1, &up.ca, InMemoryStorageBackend::new(), db.pool.clone());
    let repo = widget();
    let warm = GitRefreshPolicy {
        warm: true,
        ..policy()
    };
    assert_eq!(
        dead.refresh(&repo, &warm).await.err(),
        Some(GitMirrorError::Upstream)
    );
    assert_eq!(
        dead.refresh(&repo, &policy()).await.err(),
        Some(GitMirrorError::BackingOff),
        "the client path waits the failure out"
    );
    let live = mirror(
        up.port,
        &up.ca,
        InMemoryStorageBackend::new(),
        db.pool.clone(),
    );
    updated(
        live.refresh(&repo, &warm)
            .await
            .expect("a warm past the backoff"),
    );
}

fn pkts(lines: &[&str]) -> Bytes {
    let mut out = Vec::new();
    for l in lines {
        match *l {
            "0000" | "0001" => out.extend_from_slice(l.as_bytes()),
            _ => out.extend_from_slice(format!("{:04x}{l}\n", l.len() + 5).as_bytes()),
        }
    }
    Bytes::from(out)
}

async fn served_text(
    mirror: &GixMirror,
    snapshot: &GitSnapshot,
    view: &GitRefView,
    request: GitRequest,
) -> Result<String, GitMirrorError> {
    let mut stream = mirror.upload_pack(snapshot, view, request).await?;
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        body.extend_from_slice(&chunk.expect("chunk"));
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// RFC 0056 §16.6: a hold is on the history, not on the commit alone. `main`
/// descends from the held commit, so it leaves both advertisements and a
/// fetch of it is refused, unless the shallow cut keeps the held commit out;
/// the tag before the hold is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_commit_withholds_its_descendants() {
    let Some(db) = db().await else { return };
    let up = upstream("git-held-ancestry").await;
    commit(&up.work, 1);
    let held = git(&up.work, &["rev-parse", "HEAD"]);
    commit(&up.work, 2);
    let tip = git(&up.work, &["rev-parse", "HEAD"]);
    let tag = git(&up.work, &["rev-parse", "v1.0.0"]);
    let mirror = mirror(
        up.port,
        &up.ca,
        InMemoryStorageBackend::new(),
        db.pool.clone(),
    );
    let snapshot = updated(mirror.refresh(&widget(), &policy()).await.expect("refresh"));
    let mut view = view(&snapshot);
    view.withheld = vec![GitOid::parse(&held).expect("oid")];
    let withheld = Some(GitMirrorError::Withheld(GitOid::parse(&held).expect("oid")));

    let ls = pkts(&["command=ls-refs", "0001", "symrefs", "peel", "0000"]);
    for request in [
        GitRequest::UploadPack {
            protocol: GitProtocol::V2,
            body: ls,
        },
        GitRequest::InfoRefs {
            protocol: GitProtocol::V0,
        },
    ] {
        let listed = served_text(&mirror, &snapshot, &view, request)
            .await
            .expect("listed");
        assert!(listed.contains("refs/tags/v1.0.0"), "{listed}");
        assert!(!listed.contains("refs/heads/main"), "{listed}");
        assert!(!listed.contains("HEAD"), "HEAD goes with main: {listed}");
    }

    let fetch = |extra: &[&str], want: &str| {
        let want = format!("want {want}");
        let mut lines = vec!["command=fetch", "0001", "ofs-delta", "done", want.as_str()];
        lines.extend_from_slice(extra);
        lines.push("0000");
        GitRequest::UploadPack {
            protocol: GitProtocol::V2,
            body: pkts(&lines),
        }
    };
    let refused = |r: Result<String, GitMirrorError>| r.err();
    assert_eq!(
        refused(served_text(&mirror, &snapshot, &view, fetch(&[], &tip)).await),
        withheld,
        "a want of a descendant carries the held commit"
    );
    let shallow = served_text(&mirror, &snapshot, &view, fetch(&["deepen 1"], &tip))
        .await
        .expect("above the cut");
    assert!(shallow.contains("packfile"), "{shallow}");
    assert!(served_text(&mirror, &snapshot, &view, fetch(&[], &tag))
        .await
        .expect("the tag before the hold")
        .contains("packfile"));
    let v0 = GitRequest::UploadPack {
        protocol: GitProtocol::V0,
        body: pkts(&[
            &format!("want {tip} multi_ack_detailed side-band-64k ofs-delta"),
            "0000",
            "done",
        ]),
    };
    assert_eq!(
        refused(served_text(&mirror, &snapshot, &view, v0).await),
        withheld
    );

    // Nothing held: main is listed again (the walk's answer is per held set).
    view.withheld.clear();
    let listed = served_text(
        &mirror,
        &snapshot,
        &view,
        GitRequest::InfoRefs {
            protocol: GitProtocol::V0,
        },
    )
    .await
    .expect("listed");
    assert!(listed.contains("refs/heads/main"), "{listed}");
}
