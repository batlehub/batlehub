//! The Hugging Face Hub (RFC 0058 §5.1): the documents `huggingface_hub`
//! reads and the files `resolve` serves, at the Hub's **root** — a
//! `huggingface` upstream is the root, never a path under it.
//!
//! Four repositories `soak-hf/model{0..3}`, each one commit (`main`) of two
//! files: `config.json`, small and in git (its tree entry carries the git blob
//! SHA-1 the proxy verifies a file in git against), and `model.safetensors`,
//! an LFS file of `--artifact-size-kb` whose `resolve` is a `302` to another
//! path here, as the Hub's is to its CDN (same origin, so the proxy's
//! cross-origin resolver, which refuses loopback, is not on this path). Every
//! digest is computed over the bytes served, because the proxy checks them.
//!
//! A fifth, `soak-hf/big`, carries a `model.safetensors` of `--hf-big-bytes`
//! served the way `huggingface.co` and its CDN serve a large file (RFC 0058
//! §13 cases 11–13): `resolve` is a `302` to a signed URL that expires after
//! `--hf-url-ttl-secs`, and the CDN route answers `Range`/`If-Range`, can
//! reset a full-body answer after `--hf-reset-after-bytes`, and counts what it
//! was asked at `GET /_mock/stats`. Its bytes are generated per offset and
//! streamed, so a 6 GiB file costs no memory.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use actix_web::body::{BodySize, MessageBody};
use actix_web::http::Method;
use actix_web::{get, post, route, web, HttpRequest, HttpResponse};
use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::support::{artifact_bytes, delay, sha1_hex, sha256_hex};
use crate::Args;

const ORG: &str = "soak-hf";
const REPOS: usize = 4;
const CONFIG: &str = "config.json";
const WEIGHTS: &str = "model.safetensors";
/// `soak-hf/xet`'s pickle, listed in its tree and never served.
const PICKLE: &str = "pytorch_model.bin";
/// The repository whose `model.safetensors` is the large, CDN-served file.
const BIG: &str = "big";
/// The repository whose `model.safetensors` is served over Xet (`hf_xet.rs`).
pub(super) const XET: &str = "xet";
/// Case 26's own Xet file (`--hf-xet-hp-bytes`), so §6.8's 20 GB is not
/// every Xet case's size.
const XET_HP: &str = "xet-hp";
/// `soak-hf/xet`'s file under a wrong `lfs.oid`, an uploader's bad digest:
/// the Xet hash releases it and the SHA-256 audit fails it (heavy case 35).
const XET_BAD_OID: &str = "xet-badoid";
/// Signs the CDN URLs; a mock has nothing to protect, only a check to fail.
const URL_SECRET: &str = "soak-hf-cdn";
/// How many ranged CDN requests `/_mock/stats` remembers.
const LAST_RANGED: usize = 32;
const CHUNK: u64 = 64 * 1024;

/// A repository of this mock: one of the `model{n}` or [`BIG`].
fn known(name: &str) -> bool {
    name == BIG || name == XET || name == XET_HP || name == XET_BAD_OID || is_model(name)
}

/// `model{n}` for `n` below [`REPOS`].
fn is_model(name: &str) -> bool {
    name.strip_prefix("model")
        .and_then(|n| n.parse::<usize>().ok())
        .is_some_and(|n| n < REPOS && name == format!("model{n}"))
}

/// The one commit of a repository: a fixed 40-hex id.
pub(super) fn commit(name: &str) -> String {
    sha1_hex(format!("{ORG}/{name}").as_bytes())
}

/// `rev` names the commit: `main` or the id itself.
fn at_commit(name: &str, rev: &str) -> bool {
    rev == "main" || rev == commit(name)
}

fn config_bytes(name: &str) -> Vec<u8> {
    format!("{{\"model_type\":\"bert\",\"name\":\"{ORG}/{name}\"}}\n").into_bytes()
}

fn weights(name: &str, args: &Args) -> Vec<u8> {
    artifact_bytes(
        &format!("{ORG}/{name}"),
        WEIGHTS,
        args.artifact_size_kb * 1024,
    )
}

/// Git's id of a blob: SHA-1 over `blob <len>\0` and the bytes.
pub(super) fn git_blob_oid(bytes: &[u8]) -> String {
    let mut h = Sha1::new(); // NOSONAR -- git's object id is SHA-1 by definition
    h.update(format!("blob {}\0", bytes.len()).as_bytes());
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The two tree entries, in the Hub's `tree` / `paths-info` shape.
fn entries(name: &str, args: &Args, big: &Big) -> Vec<serde_json::Value> {
    let config = config_bytes(name);
    if name == XET_HP {
        let x = &big.xet_hp;
        return vec![
            serde_json::json!({
                "type": "file", "path": CONFIG, "size": config.len(),
                "oid": git_blob_oid(&config),
            }),
            serde_json::json!({
                "type": "file", "path": WEIGHTS, "size": x.size,
                "oid": sha1_hex(WEIGHTS.as_bytes()),
                "lfs": {"oid": x.sha256, "size": x.size, "pointerSize": 134},
                "xetHash": x.file_hash,
            }),
        ];
    }
    if name == XET_BAD_OID {
        return vec![
            serde_json::json!({
                "type": "file", "path": CONFIG, "size": config.len(),
                "oid": git_blob_oid(&config),
            }),
            serde_json::json!({
                "type": "file", "path": WEIGHTS, "size": big.xet.size,
                "oid": sha1_hex(WEIGHTS.as_bytes()),
                "lfs": {"oid": sha256_hex(b"soak-hf-xet a wrong digest"), "size": big.xet.size, "pointerSize": 134},
                "xetHash": big.xet.file_hash,
            }),
        ];
    }
    if name == XET {
        return vec![
            serde_json::json!({
                "type": "file", "path": CONFIG, "size": config.len(),
                "oid": git_blob_oid(&config),
            }),
            serde_json::json!({
                "type": "file", "path": WEIGHTS, "size": big.xet.size,
                "oid": sha1_hex(WEIGHTS.as_bytes()),
                "lfs": {"oid": big.xet.sha256, "size": big.xet.size, "pointerSize": 134},
                "xetHash": big.xet.file_hash,
            }),
            // A pickle above any `xet_above_bytes` (heavy case 27): refused
            // before the CAS, which does not know its hash.
            serde_json::json!({
                "type": "file", "path": PICKLE, "size": big.xet.size,
                "oid": sha1_hex(PICKLE.as_bytes()),
                "lfs": {"oid": sha256_hex(PICKLE.as_bytes()), "size": big.xet.size, "pointerSize": 134},
                "xetHash": sha256_hex(b"soak-hf-xet pickle"),
            }),
        ];
    }
    if name == BIG {
        return vec![
            serde_json::json!({
                "type": "file", "path": CONFIG, "size": config.len(),
                "oid": git_blob_oid(&config),
            }),
            serde_json::json!({
                "type": "file", "path": WEIGHTS, "size": big.size,
                "oid": sha1_hex(WEIGHTS.as_bytes()),
                "lfs": {"oid": big.sha256, "size": big.size, "pointerSize": 134},
            }),
        ];
    }
    let weights = weights(name, args);
    vec![
        serde_json::json!({
            "type": "file", "path": CONFIG, "size": config.len(),
            "oid": git_blob_oid(&config),
        }),
        serde_json::json!({
            "type": "file", "path": WEIGHTS, "size": weights.len(),
            // The pointer's blob id; any 40-hex does, the LFS digest is checked.
            "oid": sha1_hex(WEIGHTS.as_bytes()),
            "lfs": {"oid": sha256_hex(&weights), "size": weights.len(), "pointerSize": 134},
        }),
    ]
}

fn not_found(code: &str) -> HttpResponse {
    HttpResponse::NotFound()
        .insert_header(("X-Error-Code", code))
        .finish()
}

/// `GET /api/models/soak-hf/{name}/revision/{rev}`.
#[route(
    "/api/models/soak-hf/{name}/revision/{rev}",
    method = "GET",
    method = "HEAD"
)]
async fn revision(path: web::Path<(String, String)>, args: web::Data<Args>) -> HttpResponse {
    delay(args.delay_ms).await;
    let (name, rev) = path.into_inner();
    if !known(&name) {
        return not_found("RepoNotFound");
    }
    if !at_commit(&name, &rev) {
        return not_found("RevisionNotFound");
    }
    HttpResponse::Ok().json(serde_json::json!({
        "id": format!("{ORG}/{name}"), "sha": commit(&name),
        "lastModified": "2020-01-02T00:00:00.000Z",
        "gated": false, "private": false,
        "siblings": [{"rfilename": CONFIG}, {"rfilename": WEIGHTS}],
    }))
}

/// `GET /api/models/soak-hf/{name}/tree/{rev}`: one page, no next link.
#[route(
    "/api/models/soak-hf/{name}/tree/{rev}",
    method = "GET",
    method = "HEAD"
)]
async fn tree(
    path: web::Path<(String, String)>,
    args: web::Data<Args>,
    big: web::Data<Big>,
) -> HttpResponse {
    delay(args.delay_ms).await;
    let (name, rev) = path.into_inner();
    if !known(&name) || !at_commit(&name, &rev) {
        return not_found("RevisionNotFound");
    }
    HttpResponse::Ok().json(entries(&name, &args, &big))
}

/// `POST /api/models/soak-hf/{name}/paths-info/{rev}`, `paths=` repeated.
#[route("/api/models/soak-hf/{name}/paths-info/{rev}", method = "POST")]
async fn paths_info(
    path: web::Path<(String, String)>,
    body: web::Bytes,
    args: web::Data<Args>,
    big: web::Data<Big>,
) -> HttpResponse {
    delay(args.delay_ms).await;
    let (name, rev) = path.into_inner();
    if !known(&name) || !at_commit(&name, &rev) {
        return not_found("RevisionNotFound");
    }
    let wanted = asked_paths(&body);
    let found: Vec<_> = entries(&name, &args, &big)
        .into_iter()
        .filter(|e| wanted.iter().any(|p| e["path"] == p.as_str()))
        .collect();
    HttpResponse::Ok().json(found)
}

/// The `paths` of a form body. Paths here are plain ASCII names, so `+` and
/// `%XX` are the only escapes a client sends for them; neither occurs.
fn asked_paths(body: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(body)
        .split('&')
        .filter_map(|pair| pair.strip_prefix("paths="))
        .map(str::to_owned)
        .collect()
}

/// `GET /api/models/soak-hf/{name}/refs`.
#[route("/api/models/soak-hf/{name}/refs", method = "GET", method = "HEAD")]
async fn refs(path: web::Path<String>, args: web::Data<Args>) -> HttpResponse {
    delay(args.delay_ms).await;
    let name = path.into_inner();
    if !known(&name) {
        return not_found("RepoNotFound");
    }
    HttpResponse::Ok().json(serde_json::json!({
        "branches": [{"name": "main", "ref": "refs/heads/main", "targetCommit": commit(&name)}],
        "tags": [], "converts": [], "pullRequests": [],
    }))
}

/// `GET /soak-hf/{name}/resolve/{rev}/{path}`: a file in git directly, an
/// LFS file as a `302` to [`lfs`].
#[route(
    "/soak-hf/{name}/resolve/{rev}/{file:.*}",
    method = "GET",
    method = "HEAD"
)]
async fn resolve(
    req: HttpRequest,
    path: web::Path<(String, String, String)>,
    args: web::Data<Args>,
    big: web::Data<Big>,
) -> HttpResponse {
    delay(args.delay_ms).await;
    let (name, rev, file) = path.into_inner();
    if !known(&name) || !at_commit(&name, &rev) {
        return not_found("RevisionNotFound");
    }
    if let Some(x) = big.xet_file(&name).filter(|_| file == WEIGHTS) {
        let sha = commit(&name);
        // The Hub's answer for a Xet file, its bytes over HTTP as well.
        return HttpResponse::Ok()
            .insert_header(("X-Repo-Commit", sha.as_str()))
            .insert_header(("X-Linked-Etag", format!("\"{}\"", x.sha256)))
            .insert_header(("X-Linked-Size", x.size.to_string()))
            .insert_header(("X-Xet-Hash", x.file_hash.as_str()))
            .insert_header((
                "Link",
                format!(
                    "<http://{}/api/models/{ORG}/{name}/xet-read-token/{sha}>; rel=\"xet-auth\"",
                    crate::support::host(&req)
                ),
            ))
            .content_type("application/octet-stream")
            .body(Stream::new(0, x.size, None));
    }
    if name == BIG && file == WEIGHTS {
        let mut stats = big.stats();
        if req.method() == Method::HEAD {
            stats.resolve_head += 1;
        } else {
            stats.resolve_get += 1;
        }
        let expires = now() + args.hf_url_ttl_secs;
        // The Hub's 302 names the LFS object's ETag and size, as here.
        return HttpResponse::Found()
            .insert_header(("X-Repo-Commit", commit(&name)))
            .insert_header(("X-Linked-Etag", big.etag()))
            .insert_header(("X-Linked-Size", big.size.to_string()))
            .insert_header((
                "Location",
                format!(
                    "/_soak-hf-cdn/{BIG}?expires={expires}&sig={}",
                    sign(expires)
                ),
            ))
            .finish();
    }
    match file.as_str() {
        CONFIG => HttpResponse::Ok()
            .insert_header(("X-Repo-Commit", commit(&name)))
            .content_type("application/json")
            .body(config_bytes(&name)),
        WEIGHTS => HttpResponse::Found()
            .insert_header(("X-Repo-Commit", commit(&name)))
            .insert_header(("Location", format!("/_soak-hf-lfs/{name}")))
            .finish(),
        _ => not_found("EntryNotFound"),
    }
}

/// `GET /_soak-hf-lfs/{name}`: the CDN's side of an LFS file.
#[route("/_soak-hf-lfs/{name}", method = "GET", method = "HEAD")]
async fn lfs(path: web::Path<String>, args: web::Data<Args>) -> HttpResponse {
    delay(args.delay_ms).await;
    let name = path.into_inner();
    if !is_model(&name) {
        return HttpResponse::NotFound().finish();
    }
    HttpResponse::Ok()
        .content_type("application/octet-stream")
        .body(weights(&name, &args))
}

/// `GET /_soak-hf-cdn/big?expires=…&sig=…`: the CDN's side of the large
/// file — `403` once the signature has expired, `Range` and `If-Range` per
/// RFC 9110, `cache-control: no-store` as `cdn.hf.co` answers.
#[route("/_soak-hf-cdn/big", method = "GET", method = "HEAD")]
async fn cdn(req: HttpRequest, args: web::Data<Args>, big: web::Data<Big>) -> HttpResponse {
    delay(args.delay_ms).await;
    let query = |key: &str| {
        req.query_string()
            .split('&')
            .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
    };
    let expires = query("expires").and_then(|e| e.parse::<u64>().ok());
    let signed = expires.is_some_and(|e| query("sig") == Some(sign(e).as_str()) && now() <= e);
    if !signed {
        big.stats().forbidden += 1;
        return HttpResponse::Forbidden().body("Request has expired");
    }
    let header = |name: &str| {
        req.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let (range, if_range) = (header("range"), header("if-range"));
    let etag = big.etag();
    let mut ok = HttpResponse::Ok();
    ok.insert_header(("ETag", etag.as_str()))
        .insert_header(("Accept-Ranges", "bytes"))
        .insert_header(("Cache-Control", "no-store"))
        .content_type("application/octet-stream");
    if req.method() == Method::HEAD {
        big.stats().head += 1;
        return ok.body(Stream::new(0, big.size, None));
    }
    // A mismatching `If-Range` means "the object changed": send all of it.
    let wanted = range
        .as_deref()
        .and_then(parse_range)
        .filter(|_| if_range.as_deref().is_none_or(|v| v == etag));
    let Some((start, last)) = wanted else {
        let cut = args
            .hf_reset_after_bytes
            .filter(|_| args.hf_reset_every || !big.reset_fired.swap(true, Ordering::SeqCst));
        big.stats().full += 1;
        return ok.body(Stream::new(0, big.size, cut));
    };
    let end = last.map_or(big.size, |l| l.saturating_add(1).min(big.size));
    if start >= end {
        return HttpResponse::RangeNotSatisfiable()
            .insert_header(("Content-Range", format!("bytes */{}", big.size)))
            .finish();
    }
    let mut stats = big.stats();
    stats.ranged += 1;
    if stats.last_ranged.len() == LAST_RANGED {
        stats.last_ranged.pop_front();
    }
    stats.last_ranged.push_back((range, if_range));
    drop(stats);
    ok.status(actix_web::http::StatusCode::PARTIAL_CONTENT)
        .insert_header((
            "Content-Range",
            format!("bytes {start}-{}/{}", end - 1, big.size),
        ))
        .body(Stream::new(start, end, None))
}

/// `bytes=N-` or `bytes=N-M`; any other form (suffix, multi-range) is ignored
/// and answered whole, which RFC 9110 allows.
fn parse_range(value: &str) -> Option<(u64, Option<u64>)> {
    let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
    let first = first.parse().ok()?;
    if last.is_empty() {
        return Some((first, None));
    }
    let last = last.parse().ok()?;
    (last >= first).then_some((first, Some(last)))
}

/// The one repository of the Hub's own the mock has besides `soak-hf/*`:
/// a hybrid registry's claim check reads its info (RFC 0058 §6.8 case 18).
const HUB_REPO: &str = "openai-community/gpt2";
/// The operator token `whoami-v2` accepts; any other is revoked.
const GOOD_TOKEN: &str = "hf_mock_good";

/// `GET /api/models/{org}/{name}`, the info document (`model_info`), read by
/// a hybrid registry's claim check for its status: `200` for a repository
/// of this mock, else `401` with no code, as the Hub answers a missing one
/// (RFC 0058 §5.1). Every name asked is recorded in `/_mock/stats`.
#[route("/api/models/{org}/{name}", method = "GET", method = "HEAD")]
async fn info(path: web::Path<(String, String)>, big: web::Data<Big>) -> HttpResponse {
    let (org, name) = path.into_inner();
    let id = format!("{org}/{name}");
    big.stats().hub_info.push(id.clone());
    if (org == ORG && known(&name)) || id == HUB_REPO {
        return HttpResponse::Ok()
            .json(serde_json::json!({"id": id, "sha": sha1_hex(id.as_bytes())}));
    }
    HttpResponse::Unauthorized()
        .insert_header(("X-Error-Message", "Invalid username or password."))
        .finish()
}

/// `GET /api/whoami-v2`: `200` for [`GOOD_TOKEN`], `401` for any other.
#[get("/api/whoami-v2")]
async fn whoami(req: HttpRequest, big: web::Data<Big>) -> HttpResponse {
    big.stats().whoami += 1;
    let good = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {GOOD_TOKEN}"));
    if good {
        HttpResponse::Ok().json(serde_json::json!({"type": "user", "name": "mock"}))
    } else {
        HttpResponse::Unauthorized()
            .insert_header((
                "X-Error-Message",
                "Invalid credentials in Authorization header",
            ))
            .finish()
    }
}

/// Anything else about [`HUB_REPO`]'s organisation: recorded and `404`, so a
/// suite can tell that a claimed name was never asked upstream.
#[route(
    "/api/models/openai-community/{tail:.*}",
    method = "GET",
    method = "HEAD",
    method = "POST"
)]
async fn hub_api_other(req: HttpRequest, big: web::Data<Big>) -> HttpResponse {
    big.stats().hub_other.push(req.path().to_owned());
    not_found("RepoNotFound")
}

#[route("/openai-community/{tail:.*}", method = "GET", method = "HEAD")]
async fn hub_file_other(req: HttpRequest, big: web::Data<Big>) -> HttpResponse {
    big.stats().hub_other.push(req.path().to_owned());
    not_found("RepoNotFound")
}

/// `GET /_mock/stats`: what the CDN and `resolve` of the large file were asked.
#[get("/_mock/stats")]
async fn mock_stats(big: web::Data<Big>) -> HttpResponse {
    let s = big.stats();
    let ranged: Vec<_> = s
        .last_ranged
        .iter()
        .map(|(range, if_range)| serde_json::json!({"range": range, "if_range": if_range}))
        .collect();
    HttpResponse::Ok().json(serde_json::json!({
        "resolve": {"get": s.resolve_get, "head": s.resolve_head},
        "cdn": {
            "full": s.full, "ranged": s.ranged, "head": s.head,
            "forbidden": s.forbidden, "last_ranged": ranged,
        },
        "reset_fired": big.reset_fired.load(Ordering::SeqCst),
        "hub": {"info": s.hub_info, "whoami": s.whoami, "other": s.hub_other},
    }))
}

/// `POST /_mock/stats/reset`: zero the counters and re-arm a one-shot reset.
#[post("/_mock/stats/reset")]
async fn stats_reset(big: web::Data<Big>) -> HttpResponse {
    *big.stats() = Stats::default();
    big.xet.stats.reset();
    big.xet_hp.stats.reset();
    super::hf_many::reset();
    big.reset_fired.store(false, Ordering::SeqCst);
    HttpResponse::NoContent().finish()
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn sign(expires: u64) -> String {
    sha256_hex(format!("{URL_SECRET}/{BIG}/{expires}").as_bytes())
}

#[derive(Default)]
struct Stats {
    resolve_get: u64,
    resolve_head: u64,
    full: u64,
    ranged: u64,
    head: u64,
    forbidden: u64,
    /// `(Range, If-Range)` of the last [`LAST_RANGED`] ranged requests.
    last_ranged: VecDeque<(Option<String>, Option<String>)>,
    /// Every repository whose info document was asked, in order.
    hub_info: Vec<String>,
    whoami: u64,
    /// Every other path asked under [`HUB_REPO`]'s organisation.
    hub_other: Vec<String>,
}

/// The large file: its size and digest, and the counters of its CDN. Built
/// once in `main` and shared by every worker, so the counters are global.
pub struct Big {
    size: u64,
    sha256: String,
    reset_fired: AtomicBool,
    stats: Mutex<Stats>,
    /// `soak-hf/xet`'s file, served over Xet.
    pub(super) xet: super::hf_xet::XetFile,
    /// `soak-hf/xet-hp`'s, case 26's.
    pub(super) xet_hp: super::hf_xet::XetFile,
}

impl Big {
    /// Streams every file once through SHA-256, 1 MiB at a time.
    pub fn new(size: u64, xet_size: u64, xet_hp_size: u64) -> Self {
        let xet_sha = fill_sha256(xet_size);
        let hp_sha = if xet_hp_size == xet_size {
            xet_sha.clone()
        } else {
            fill_sha256(xet_hp_size)
        };
        Big {
            size,
            sha256: fill_sha256(size),
            reset_fired: AtomicBool::new(false),
            stats: Mutex::new(Stats::default()),
            xet: super::hf_xet::XetFile::new(xet_size, xet_sha, ""),
            xet_hp: super::hf_xet::XetFile::new(xet_hp_size, hp_sha, "-hp"),
        }
    }

    /// The Xet file of repository `name`, if it has one.
    pub(super) fn xet_file(&self, name: &str) -> Option<&super::hf_xet::XetFile> {
        match name {
            XET | XET_BAD_OID => Some(&self.xet),
            XET_HP => Some(&self.xet_hp),
            _ => None,
        }
    }

    pub(super) fn xet_files(&self) -> impl Iterator<Item = &super::hf_xet::XetFile> {
        [&self.xet, &self.xet_hp].into_iter()
    }

    fn etag(&self) -> String {
        format!("\"{}\"", self.sha256)
    }

    fn stats(&self) -> std::sync::MutexGuard<'_, Stats> {
        self.stats.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The SHA-256 of the first `size` bytes [`fill`] generates.
fn fill_sha256(size: u64) -> String {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut pos = 0;
    while pos < size {
        let n = (size - pos).min(buf.len() as u64) as usize;
        fill(pos, &mut buf[..n]);
        hasher.update(&buf[..n]);
        pos += n as u64;
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The large file's bytes at `offset`: word `i` is splitmix64 of `i`, so any
/// offset is generated directly — a `Range` from 3 GiB costs no 3 GiB walk.
pub(super) fn fill(offset: u64, buf: &mut [u8]) {
    let mut pos = offset;
    let mut out = buf;
    while !out.is_empty() {
        let word = splitmix64(pos / 8).to_le_bytes();
        let skip = (pos % 8) as usize;
        let n = (8 - skip).min(out.len());
        let (head, rest) = out.split_at_mut(n);
        head.copy_from_slice(&word[skip..skip + n]);
        out = rest;
        pos += n as u64;
    }
}

fn splitmix64(i: u64) -> u64 {
    let mut z = i
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(0x5f3e_8a1b);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Bytes `pos..end` of the large file, generated as they are sent. `cut`,
/// an absolute offset below `end`, ends the body there with an error, which
/// actix turns into a closed connection: the client sees an early end.
struct Stream {
    pos: u64,
    end: u64,
    len: u64,
    cut: Option<u64>,
}

impl Stream {
    fn new(pos: u64, end: u64, cut: Option<u64>) -> Self {
        let cut = cut.filter(|&c| c < end);
        Stream {
            pos,
            end,
            len: end - pos,
            cut,
        }
    }
}

impl MessageBody for Stream {
    type Error = std::io::Error;

    fn size(&self) -> BodySize {
        BodySize::Sized(self.len)
    }

    fn poll_next(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<web::Bytes, Self::Error>>> {
        let this = self.get_mut();
        if this.cut.is_some_and(|c| this.pos >= c) {
            this.cut = None;
            this.pos = this.end;
            return Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "mock-upstream: injected CDN reset",
            ))));
        }
        let stop = this.cut.map_or(this.end, |c| c.min(this.end));
        if this.pos >= stop {
            return Poll::Ready(None);
        }
        let n = (stop - this.pos).min(CHUNK) as usize;
        let mut buf = vec![0u8; n];
        fill(this.pos, &mut buf);
        this.pos += n as u64;
        Poll::Ready(Some(Ok(web::Bytes::from(buf))))
    }
}

pub fn configure(cfg: &mut actix_web::web::ServiceConfig) {
    cfg.service(revision)
        .service(tree)
        .service(paths_info)
        .service(refs)
        .service(resolve)
        .service(lfs)
        .service(cdn)
        .service(whoami)
        .service(info)
        .service(hub_api_other)
        .service(hub_file_other)
        .service(mock_stats)
        .service(stats_reset);
    super::hf_xet::configure(cfg);
    super::hf_many::configure(cfg);
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{test as at, App};

    fn args() -> web::Data<Args> {
        args_with(&[])
    }

    fn args_with(extra: &[&str]) -> web::Data<Args> {
        use clap::Parser;
        let base = [
            "mock",
            "--artifact-size-kb",
            "1",
            "--hf-big-bytes",
            "100003",
        ];
        web::Data::new(Args::parse_from(base.iter().chain(extra)))
    }

    /// An app with `args` and the large file they size.
    macro_rules! app {
        ($args:expr) => {{
            let args = $args;
            let big = web::Data::new(Big::new(
                args.hf_big_bytes,
                args.hf_xet_bytes,
                args.hf_xet_bytes,
            ));
            at::init_service(App::new().app_data(args).app_data(big).configure(configure)).await
        }};
    }

    /// The signed CDN URL `resolve` answers for the large file.
    macro_rules! signed_url {
        ($app:expr) => {{
            let req = at::TestRequest::default()
                .method(Method::HEAD)
                .uri("/soak-hf/big/resolve/main/model.safetensors")
                .to_request();
            let resp = at::call_service($app, req).await;
            assert_eq!(resp.status(), 302);
            let location = resp.headers().get("location").unwrap();
            location.to_str().unwrap().to_owned()
        }};
    }

    #[actix_web::test]
    async fn the_big_files_lfs_oid_is_the_sha256_of_the_streamed_body() {
        let app = app!(args());
        let req = at::TestRequest::get()
            .uri("/api/models/soak-hf/big/tree/main")
            .to_request();
        let listed: Vec<serde_json::Value> = at::call_and_read_body_json(&app, req).await;
        let url = signed_url!(&app);
        let resp = at::call_service(&app, at::TestRequest::get().uri(&url).to_request()).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(resp.headers().get("accept-ranges").unwrap(), "bytes");
        let body = at::read_body(resp).await;
        assert_eq!(body.len(), 100_003);
        assert_eq!(listed[1]["lfs"]["oid"], sha256_hex(&body));
        assert_eq!(listed[1]["size"], 100_003);
    }

    #[actix_web::test]
    async fn a_range_is_a_206_of_the_same_bytes_and_if_range_must_match() {
        let app = app!(args());
        let url = signed_url!(&app);
        let whole =
            at::call_and_read_body(&app, at::TestRequest::get().uri(&url).to_request()).await;
        let etag = format!("\"{}\"", sha256_hex(&whole));

        let req = at::TestRequest::get()
            .uri(&url)
            .insert_header(("Range", "bytes=70001-"))
            .insert_header(("If-Range", etag.as_str()))
            .to_request();
        let resp = at::call_service(&app, req).await;
        assert_eq!(resp.status(), 206);
        assert_eq!(
            resp.headers().get("content-range").unwrap(),
            "bytes 70001-100002/100003"
        );
        assert_eq!(at::read_body(resp).await, whole[70_001..]);

        let req = at::TestRequest::get()
            .uri(&url)
            .insert_header(("Range", "bytes=3-10"))
            .to_request();
        let resp = at::call_service(&app, req).await;
        assert_eq!(
            resp.headers().get("content-range").unwrap(),
            "bytes 3-10/100003"
        );
        assert_eq!(at::read_body(resp).await, whole[3..=10]);

        let req = at::TestRequest::get()
            .uri(&url)
            .insert_header(("Range", "bytes=10-"))
            .insert_header(("If-Range", "\"another-object\""))
            .to_request();
        let resp = at::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(at::read_body(resp).await.len(), 100_003);

        let req = at::TestRequest::get()
            .uri(&url)
            .insert_header(("Range", "bytes=100003-"))
            .to_request();
        assert_eq!(at::call_service(&app, req).await.status(), 416);
    }

    #[actix_web::test]
    async fn an_expired_or_forged_signature_is_a_403() {
        let app = app!(args());
        let past = now() - 1;
        for url in [
            format!("/_soak-hf-cdn/big?expires={past}&sig={}", sign(past)),
            format!("/_soak-hf-cdn/big?expires={}&sig=00", now() + 60),
            "/_soak-hf-cdn/big".to_owned(),
        ] {
            let resp = at::call_service(&app, at::TestRequest::get().uri(&url).to_request()).await;
            assert_eq!(resp.status(), 403, "{url}");
        }
    }

    /// Reads a body to its end or its error: (bytes received, ended in error).
    async fn drain(resp: actix_web::dev::ServiceResponse) -> (usize, bool) {
        let mut body = resp.into_body();
        let mut got = 0;
        loop {
            match std::future::poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
                Some(Ok(chunk)) => got += chunk.len(),
                Some(Err(_)) => return (got, true),
                None => return (got, false),
            }
        }
    }

    #[actix_web::test]
    async fn a_full_body_is_reset_after_k_bytes_once_and_ranges_never() {
        let app = app!(args_with(&["--hf-reset-after-bytes", "70000"]));
        let url = signed_url!(&app);
        let get = |range: Option<&'static str>| {
            let mut req = at::TestRequest::get().uri(&url);
            if let Some(r) = range {
                req = req.insert_header(("Range", r));
            }
            req.to_request()
        };
        assert_eq!(
            drain(at::call_service(&app, get(None)).await).await,
            (70_000, true)
        );
        assert_eq!(
            drain(at::call_service(&app, get(Some("bytes=0-"))).await).await,
            (100_003, false)
        );
        assert_eq!(
            drain(at::call_service(&app, get(None)).await).await,
            (100_003, false)
        );

        let app = app!(args_with(&[
            "--hf-reset-after-bytes",
            "5",
            "--hf-reset-every"
        ]));
        let url = signed_url!(&app);
        for _ in 0..2 {
            let req = at::TestRequest::get().uri(&url).to_request();
            assert_eq!(drain(at::call_service(&app, req).await).await, (5, true));
        }
    }

    #[actix_web::test]
    async fn the_stats_count_resolves_full_and_ranged_gets_and_reset() {
        let app = app!(args());
        let url = signed_url!(&app);
        at::call_service(&app, at::TestRequest::get().uri(&url).to_request()).await;
        let req = at::TestRequest::get()
            .uri(&url)
            .insert_header(("Range", "bytes=42-"))
            .insert_header(("If-Range", "\"x\""))
            .to_request();
        at::call_service(&app, req).await; // If-Range mismatch: a full body
        let req = at::TestRequest::get()
            .uri(&url)
            .insert_header(("Range", "bytes=42-"))
            .to_request();
        at::call_service(&app, req).await;

        let req = at::TestRequest::get().uri("/_mock/stats").to_request();
        let doc: serde_json::Value = at::call_and_read_body_json(&app, req).await;
        assert_eq!(doc["resolve"]["head"], 1);
        assert_eq!(doc["cdn"]["full"], 2);
        assert_eq!(doc["cdn"]["ranged"], 1);
        assert_eq!(
            doc["cdn"]["last_ranged"],
            serde_json::json!([{"range": "bytes=42-", "if_range": null}])
        );

        let req = at::TestRequest::post()
            .uri("/_mock/stats/reset")
            .to_request();
        assert_eq!(at::call_service(&app, req).await.status(), 204);
        let req = at::TestRequest::get().uri("/_mock/stats").to_request();
        let doc: serde_json::Value = at::call_and_read_body_json(&app, req).await;
        assert_eq!(doc["cdn"]["full"], 0);
        assert_eq!(doc["resolve"]["head"], 0);
    }

    #[actix_web::test]
    async fn the_tree_names_the_digests_of_the_bytes_served() {
        let app = app!(args());
        let req = at::TestRequest::get()
            .uri("/api/models/soak-hf/model1/tree/main")
            .to_request();
        let listed: Vec<serde_json::Value> = at::call_and_read_body_json(&app, req).await;
        assert_eq!(listed.len(), 2);

        let req = at::TestRequest::get()
            .uri("/soak-hf/model1/resolve/main/config.json")
            .to_request();
        let config = at::call_and_read_body(&app, req).await;
        assert_eq!(listed[0]["oid"], git_blob_oid(&config));

        let req = at::TestRequest::get()
            .uri("/soak-hf/model1/resolve/main/model.safetensors")
            .to_request();
        let resp = at::call_service(&app, req).await;
        assert_eq!(resp.status(), 302);
        let location = resp
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let req = at::TestRequest::get().uri(&location).to_request();
        let weights = at::call_and_read_body(&app, req).await;
        assert_eq!(listed[1]["lfs"]["oid"], sha256_hex(&weights));
        assert_eq!(listed[1]["size"], 1024);
    }

    #[actix_web::test]
    async fn paths_info_answers_the_paths_asked_and_refs_name_main() {
        let app = app!(args());
        let req = at::TestRequest::post()
            .uri("/api/models/soak-hf/model0/paths-info/main")
            .insert_header(("content-type", "application/x-www-form-urlencoded"))
            .set_payload("paths=config.json&expand=true")
            .to_request();
        let found: Vec<serde_json::Value> = at::call_and_read_body_json(&app, req).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["path"], CONFIG);

        let req = at::TestRequest::get()
            .uri("/api/models/soak-hf/model0/refs")
            .to_request();
        let doc: serde_json::Value = at::call_and_read_body_json(&app, req).await;
        assert_eq!(doc["branches"][0]["targetCommit"], commit("model0"));

        let req = at::TestRequest::get()
            .uri("/api/models/soak-hf/model9/revision/main")
            .to_request();
        assert_eq!(at::call_service(&app, req).await.status(), 404);
    }

    #[actix_web::test]
    async fn the_claim_check_reads_info_and_whoami_and_other_asks_are_recorded() {
        let app = app!(args());
        let status = |uri: &str, auth: Option<&str>| {
            let mut req = at::TestRequest::get().uri(uri);
            if let Some(t) = auth {
                req = req.insert_header(("authorization", format!("Bearer {t}")));
            }
            req.to_request()
        };
        let has = at::call_service(&app, status("/api/models/openai-community/gpt2", None)).await;
        assert_eq!(has.status(), 200);
        let free = at::call_service(&app, status("/api/models/acme/free", None)).await;
        assert_eq!(free.status(), 401);
        assert!(free.headers().get("x-error-code").is_none());
        let good = status("/api/whoami-v2", Some(GOOD_TOKEN));
        assert_eq!(at::call_service(&app, good).await.status(), 200);
        let revoked = status("/api/whoami-v2", Some("hf_revoked"));
        assert_eq!(at::call_service(&app, revoked).await.status(), 401);
        let other = status("/api/models/openai-community/gpt2/revision/main", None);
        assert_eq!(at::call_service(&app, other).await.status(), 404);
        let stats: serde_json::Value =
            at::call_and_read_body_json(&app, status("/_mock/stats", None)).await;
        assert_eq!(
            stats["hub"]["info"],
            serde_json::json!([HUB_REPO, "acme/free"])
        );
        assert_eq!(stats["hub"]["whoami"], 2);
        assert_eq!(
            stats["hub"]["other"],
            serde_json::json!(["/api/models/openai-community/gpt2/revision/main"])
        );
    }

    #[test]
    fn git_blob_ids_match_git() {
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(
            git_blob_oid(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }
}
