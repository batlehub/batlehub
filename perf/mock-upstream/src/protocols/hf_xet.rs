//! The Hub's Xet read side (RFC 0058 §5.4.2): `soak-hf/xet`'s
//! `model.safetensors` of `--hf-xet-bytes`, served as `hf_xet` 1.8.2 reads a
//! Xet file — `xet-read-token`, a CAS `v2/reconstructions` answered by
//! `Range` block, and xorb ranges from signed URLs — so the instance's Xet
//! relay and its heavy cases 20–27 run with no real CAS.
//!
//! The file's bytes are `huggingface.rs`'s `fill`, cut into 64 KiB chunks,
//! [`XORB_CHUNKS`] to a xorb, each chunk serialised in the real chunk format
//! (8-byte header, scheme by chunk index: none, LZ4 frame, byte-grouping-4
//! then LZ4) so the instance's decoder meets all three. A xorb is encoded
//! when a range of it is asked, never held: its chunk offsets are computed
//! once and kept. The file's and xorbs' Xet hashes are made-up 64 hex, which
//! the instance does not check (it checks SHA-256 against `lfs.oid`, §14 q17).
//!
//! The upstream behaviour the relay has to survive: the CAS token and the
//! xorb URLs expire after `--hf-xet-url-ttl-secs` (`401` on the CAS, `403` on a
//! xorb), a xorb URL refuses a request without `Range` or one byte outside
//! its signed range (`403`, as `us.aws.cdn.hf.co` does), and a block past the
//! end is a `416`.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use actix_web::{get, route, web, HttpRequest, HttpResponse};

use super::huggingface::{fill, now, Big};
use crate::support::{host, sha256_hex};
use crate::Args;

/// Chunks of a xorb: 4 MiB of file a xorb, so a small file spans several.
pub const XORB_CHUNKS: u64 = 64;
/// The chunk size: `hf_xet`'s target, and fixed here so offsets are computed.
pub const CHUNK: u64 = 64 * 1024;
const SECRET: &str = "soak-hf-xet";

/// The Xet-served file: its size, digests, xorb hashes and counters.
pub struct XetFile {
    pub size: u64,
    pub sha256: String,
    pub file_hash: String,
    xorbs: Vec<String>,
    by_hash: HashMap<String, u64>,
    /// Per xorb, the offset of each chunk in its serialisation, and its end.
    offsets: Mutex<HashMap<u64, Arc<Vec<u64>>>>,
    pub stats: XetStats,
    /// A fault the xorb host injects (`POST /_mock/hf-xet/fault/{kind}`).
    fault: AtomicU8,
}

/// No fault: every xorb byte is right.
const FAULT_NONE: u8 = 0;
/// One payload byte of an uncompressed chunk of the last xorb flipped, its
/// lengths intact: every chunk decodes (I1) and the file's SHA-256 is wrong
/// (I2, heavy case 23).
const FAULT_FLIP: u8 = 1;
/// The first chunk of the first xorb carries scheme `7` (I1, heavy case 24).
const FAULT_SCHEME7: u8 = 2;

#[derive(Default)]
pub struct XetStats {
    pub token: AtomicU64,
    pub reconstruction: AtomicU64,
    pub xorb: AtomicU64,
    pub unauthorized: AtomicU64,
    pub forbidden: AtomicU64,
}

impl XetStats {
    fn json(&self) -> serde_json::Value {
        let n = |c: &AtomicU64| c.load(Ordering::SeqCst);
        serde_json::json!({
            "token": n(&self.token), "reconstruction": n(&self.reconstruction),
            "xorb": n(&self.xorb), "unauthorized": n(&self.unauthorized),
            "forbidden": n(&self.forbidden),
        })
    }

    pub fn reset(&self) {
        for c in [
            &self.token,
            &self.reconstruction,
            &self.xorb,
            &self.unauthorized,
            &self.forbidden,
        ] {
            c.store(0, Ordering::SeqCst);
        }
    }
}

impl XetFile {
    /// `tag` keeps two files' hashes apart; `""` is `soak-hf/xet`'s.
    pub fn new(size: u64, sha256: String, tag: &str) -> Self {
        let chunks = size.div_ceil(CHUNK);
        let xorbs: Vec<String> = (0..chunks.div_ceil(XORB_CHUNKS))
            .map(|x| sha256_hex(format!("{SECRET}{tag} xorb {x}").as_bytes()))
            .collect();
        let by_hash = xorbs
            .iter()
            .enumerate()
            .map(|(i, h)| (h.clone(), i as u64))
            .collect();
        XetFile {
            size,
            sha256,
            file_hash: xet_hash_of(size),
            xorbs,
            by_hash,
            offsets: Mutex::new(HashMap::new()),
            stats: XetStats::default(),
            fault: AtomicU8::new(FAULT_NONE),
        }
    }

    /// The bytes of chunk `c` of the file.
    fn chunk_data(&self, c: u64) -> Vec<u8> {
        chunk_bytes(self.size, c)
    }

    /// Chunks of xorb `x`, as file chunk indices.
    fn xorb_chunks(&self, x: u64) -> std::ops::Range<u64> {
        let first = x * XORB_CHUNKS;
        first..(first + XORB_CHUNKS).min(self.size.div_ceil(CHUNK))
    }

    fn offsets(&self, x: u64) -> Arc<Vec<u64>> {
        if let Some(o) = self.lock().get(&x) {
            return Arc::clone(o);
        }
        let mut acc = vec![0u64];
        for c in self.xorb_chunks(x) {
            let len = encode_chunk(c, &self.chunk_data(c)).len() as u64;
            acc.push(acc.last().copied().unwrap_or(0) + len);
        }
        let acc = Arc::new(acc);
        self.lock().insert(x, Arc::clone(&acc));
        acc
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<Vec<u64>>>> {
        self.offsets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bytes `a..=b` of xorb `x`'s serialisation.
    fn xorb_bytes(&self, x: u64, a: u64, b: u64) -> Vec<u8> {
        let offsets = self.offsets(x);
        let mut out = Vec::new();
        for (i, c) in self.xorb_chunks(x).enumerate() {
            let (s, e) = (offsets[i], offsets[i + 1]);
            if e <= a || s > b {
                continue;
            }
            let mut enc = encode_chunk(c, &self.chunk_data(c));
            self.inject(x, c, &mut enc);
            let from = a.saturating_sub(s) as usize;
            let to = ((b + 1).min(e) - s) as usize;
            out.extend_from_slice(&enc[from..to]);
        }
        out
    }
}

impl XetFile {
    /// Apply the armed fault to chunk `c` of xorb `x`, serialised in `enc`;
    /// lengths are never changed, so the offsets stay right.
    fn inject(&self, x: u64, c: u64, enc: &mut [u8]) {
        let last = self.xorbs.len() as u64 - 1;
        match self.fault.load(Ordering::SeqCst) {
            // The first uncompressed chunk of the last xorb, else its first.
            FAULT_FLIP if x == last => {
                let all = self.xorb_chunks(x);
                let target = all.clone().find(|c| c % 3 == 0).unwrap_or(all.start);
                if c == target && enc.len() > 8 {
                    enc[8] ^= 0xff;
                }
            }
            FAULT_SCHEME7 if x == 0 && c == 0 => enc[4] = 7,
            _ => {}
        }
    }
}

/// The bytes of chunk `c` of a file of `size` bytes.
fn chunk_bytes(size: u64, c: u64) -> Vec<u8> {
    let start = c * CHUNK;
    let end = (start + CHUNK).min(size);
    let mut buf = vec![0u8; (end - start) as usize];
    fill(start, &mut buf);
    buf
}

/// The real `xetHash` of a file of `size` bytes, its chunks hashed on every
/// core: the instance verifies the file against it (RFC 0058 §14 q60).
fn xet_hash_of(size: u64) -> String {
    let chunks = size.div_ceil(CHUNK);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let per = chunks.div_ceil(cores).max(1);
    let leaves = std::thread::scope(|s| {
        let parts: Vec<_> = (0..chunks)
            .step_by(per as usize)
            .map(|first| {
                s.spawn(move || {
                    (first..(first + per).min(chunks))
                        .map(|c| {
                            let data = chunk_bytes(size, c);
                            (super::xet_hash::chunk_hash(&data), data.len() as u64)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        parts
            .into_iter()
            .flat_map(|p| p.join().expect("a chunk-hash thread"))
            .collect()
    });
    super::xet_hash::file_hash(leaves)
}

/// One chunk in the xorb chunk format, its scheme chosen by its index.
pub fn encode_chunk(c: u64, data: &[u8]) -> Vec<u8> {
    let lz4 = |d: &[u8]| {
        let mut enc = lz4_flex::frame::FrameEncoder::new(Vec::new());
        enc.write_all(d).expect("writing to a Vec");
        enc.finish().expect("finishing a frame into a Vec")
    };
    let (scheme, payload) = match c % 3 {
        0 => (0u8, data.to_vec()),
        1 => (1, lz4(data)),
        _ => {
            let grouped: Vec<u8> = (0..4)
                .flat_map(|k| data.iter().skip(k).step_by(4).copied())
                .collect();
            (2, lz4(&grouped))
        }
    };
    let mut out = vec![0u8];
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes()[..3]);
    out.push(scheme);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()[..3]);
    out.extend(payload);
    out
}

fn sign(what: &str) -> String {
    sha256_hex(format!("{SECRET}/{what}").as_bytes())
}

/// `{exp}.{sig}`: a CAS token that is only good until `exp`.
fn cas_token(exp: u64) -> String {
    format!("{exp}.{}", sign(&format!("cas/{exp}")))
}

fn cas_token_ok(req: &HttpRequest) -> bool {
    let Some(token) = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    token
        .split_once('.')
        .and_then(|(exp, _)| exp.parse::<u64>().ok())
        .is_some_and(|exp| now() <= exp && token == cas_token(exp))
}

/// `bytes=S-E`, the only form `hf_xet` and the instance send.
fn closed_range(req: &HttpRequest) -> Option<(u64, u64)> {
    let v = req.headers().get("range")?.to_str().ok()?;
    let (s, e) = v.strip_prefix("bytes=")?.split_once('-')?;
    let (s, e) = (s.parse().ok()?, e.parse().ok()?);
    (s <= e).then_some((s, e))
}

/// `GET /api/models/soak-hf/{xet|xet-hp}/xet-read-token/{sha}`: both forms
/// the Hub sends, the headers Python reads and the body the Rust refresher
/// reads.
#[get("/api/models/soak-hf/{name}/xet-read-token/{sha}")]
async fn read_token(
    req: HttpRequest,
    path: web::Path<(String, String)>,
    args: web::Data<Args>,
    big: web::Data<Big>,
) -> HttpResponse {
    let (name, sha) = path.into_inner();
    let Some(f) = big
        .xet_file(&name)
        .filter(|_| sha == super::huggingface::commit(&name))
    else {
        return HttpResponse::NotFound()
            .insert_header(("X-Error-Code", "RevisionNotFound"))
            .finish();
    };
    f.stats.token.fetch_add(1, Ordering::SeqCst);
    let exp = now() + args.hf_xet_url_ttl_secs;
    let (cas_url, token) = (
        format!("http://{}/_soak-hf-cas", host(&req)),
        cas_token(exp),
    );
    HttpResponse::Ok()
        .insert_header(("X-Xet-Cas-Url", cas_url.as_str()))
        .insert_header(("X-Xet-Access-Token", token.as_str()))
        .insert_header(("X-Xet-Token-Expiration", exp.to_string()))
        .json(serde_json::json!({"casUrl": cas_url, "accessToken": token, "exp": exp}))
}

/// `GET /_soak-hf-cas/v2/reconstructions/{file_hash}`, `Range: bytes=S-E`.
#[get("/_soak-hf-cas/v2/reconstructions/{hash}")]
async fn reconstruction(
    req: HttpRequest,
    hash: web::Path<String>,
    args: web::Data<Args>,
    big: web::Data<Big>,
) -> HttpResponse {
    if !cas_token_ok(&req) {
        big.xet.stats.unauthorized.fetch_add(1, Ordering::SeqCst);
        return HttpResponse::Unauthorized().finish();
    }
    let Some(f) = big.xet_files().find(|f| f.file_hash == *hash) else {
        return HttpResponse::NotFound().finish();
    };
    let (s, e) = match req.headers().get("range") {
        None => (0, f.size.saturating_sub(1)),
        Some(_) => match closed_range(&req) {
            Some(r) => r,
            None => return HttpResponse::BadRequest().finish(),
        },
    };
    if s >= f.size {
        return HttpResponse::RangeNotSatisfiable().finish();
    }
    f.stats.reconstruction.fetch_add(1, Ordering::SeqCst);
    let e = e.min(f.size - 1);
    let (c0, c1) = (s / CHUNK, e / CHUNK);
    let exp = now() + args.hf_xet_url_ttl_secs;
    let (mut terms, mut xorbs) = (Vec::new(), serde_json::Map::new());
    for x in c0 / XORB_CHUNKS..=c1 / XORB_CHUNKS {
        let all = f.xorb_chunks(x);
        let (first, last) = (c0.max(all.start), c1.min(all.end - 1));
        let (i, j) = (first - all.start, last + 1 - all.start);
        let offsets = f.offsets(x);
        let (bs, be) = (offsets[i as usize], offsets[j as usize] - 1);
        let unpacked = ((last + 1) * CHUNK).min(f.size) - first * CHUNK;
        let hash = &f.xorbs[x as usize];
        terms.push(serde_json::json!({
            "hash": hash, "unpacked_length": unpacked, "range": {"start": i, "end": j},
        }));
        let sig = sign(&format!("{hash}/{bs}-{be}/{exp}"));
        xorbs.insert(
            hash.clone(),
            serde_json::json!([{
                "url": format!(
                    "http://{}/_soak-hf-xorb/{hash}?r={bs}-{be}&expires={exp}&sig={sig}",
                    host(&req)
                ),
                "ranges": [{"chunks": {"start": i, "end": j}, "bytes": {"start": bs, "end": be}}],
            }]),
        );
    }
    HttpResponse::Ok().json(serde_json::json!({
        "offset_into_first_range": s - c0 * CHUNK, "terms": terms, "xorbs": xorbs,
    }))
}

/// `GET /_soak-hf-xorb/{hash}?r=…&expires=…&sig=…`, `Range` inside `r`.
#[route("/_soak-hf-xorb/{hash}", method = "GET")]
async fn xorb(req: HttpRequest, hash: web::Path<String>, big: web::Data<Big>) -> HttpResponse {
    let f = big
        .xet_files()
        .find(|f| f.by_hash.contains_key(hash.as_str()))
        .unwrap_or(&big.xet);
    let query = |key: &str| {
        req.query_string()
            .split('&')
            .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
    };
    let signed = (|| {
        let (r, exp) = (query("r")?, query("expires")?);
        let (bs, be) = r.split_once('-')?;
        let (bs, be, exp) = (
            bs.parse::<u64>().ok()?,
            be.parse::<u64>().ok()?,
            exp.parse::<u64>().ok()?,
        );
        let ok = query("sig")? == sign(&format!("{hash}/{bs}-{be}/{exp}")) && now() <= exp;
        ok.then_some((bs, be))
    })();
    let wanted = closed_range(&req);
    let (Some((bs, be)), Some((a, b)), Some(&x)) = (signed, wanted, f.by_hash.get(hash.as_str()))
    else {
        f.stats.forbidden.fetch_add(1, Ordering::SeqCst);
        return HttpResponse::Forbidden().body("Request has expired or is outside its range");
    };
    if a < bs || b > be {
        f.stats.forbidden.fetch_add(1, Ordering::SeqCst);
        return HttpResponse::Forbidden().body("Range outside the signed range");
    }
    f.stats.xorb.fetch_add(1, Ordering::SeqCst);
    let total = f.offsets(x).last().copied().unwrap_or(0);
    HttpResponse::PartialContent()
        .insert_header(("Content-Range", format!("bytes {a}-{b}/{total}")))
        .content_type("application/octet-stream")
        .body(f.xorb_bytes(x, a, b))
}

/// `GET /_mock/stats/xet`: what the CAS and the xorb host were asked.
#[get("/_mock/stats/xet")]
async fn xet_stats(big: web::Data<Big>) -> HttpResponse {
    HttpResponse::Ok().json(big.xet.stats.json())
}

/// `POST /_mock/hf-xet/fault/{none|flip|scheme7}`: arm a fault on the xorb
/// host, or clear it ("the mock is fixed").
#[actix_web::post("/_mock/hf-xet/fault/{kind}")]
async fn fault(kind: web::Path<String>, big: web::Data<Big>) -> HttpResponse {
    let f = match kind.as_str() {
        "none" => FAULT_NONE,
        "flip" => FAULT_FLIP,
        "scheme7" => FAULT_SCHEME7,
        _ => return HttpResponse::BadRequest().body("none, flip or scheme7"),
    };
    big.xet.fault.store(f, Ordering::SeqCst);
    HttpResponse::NoContent().finish()
}

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(read_token)
        .service(reconstruction)
        .service(xorb)
        .service(xet_stats)
        .service(fault);
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{test as at, App};
    use std::io::Read;

    /// Decode a xorb range the way `hf_xet` does: header, payload, scheme.
    fn decode(mut range: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        while !range.is_empty() {
            let len = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], 0]) as usize;
            let (c, scheme, u) = (len(&range[1..4]), range[4], len(&range[5..8]));
            assert_eq!(range[0], 0);
            let payload = &range[8..8 + c];
            let mut data = Vec::new();
            match scheme {
                0 => data.extend_from_slice(payload),
                _ => {
                    lz4_flex::frame::FrameDecoder::new(payload)
                        .read_to_end(&mut data)
                        .unwrap();
                }
            }
            if scheme == 2 {
                let n = data.len();
                let mut starts = [0usize; 4];
                for k in 1..4 {
                    starts[k] = starts[k - 1] + n / 4 + usize::from(k - 1 < n % 4);
                }
                data = (0..n).map(|i| data[starts[i % 4] + i / 4]).collect();
            }
            assert_eq!(data.len(), u);
            out.extend(data);
            range = &range[8 + c..];
        }
        out
    }

    fn app_data(extra: &[&str]) -> (web::Data<Args>, web::Data<Big>) {
        use clap::Parser;
        let base = ["mock", "--hf-big-bytes", "1000"];
        let args = Args::parse_from(base.iter().chain(extra));
        let big = Big::new(args.hf_big_bytes, args.hf_xet_bytes, args.hf_xet_bytes);
        (web::Data::new(args), web::Data::new(big))
    }

    macro_rules! get {
        ($app:expr, $uri:expr, $($h:expr),*) => {{
            let req = at::TestRequest::get().uri($uri)$(.insert_header($h))*.to_request();
            at::call_service($app, req).await
        }};
    }

    #[actix_web::test]
    async fn a_client_reconstructs_the_file_whose_sha256_the_tree_names() {
        let (args, big) = app_data(&["--hf-xet-bytes", "9000001"]);
        let app = at::init_service(
            App::new()
                .app_data(args)
                .app_data(big)
                .configure(super::super::huggingface::configure),
        )
        .await;
        let tree: Vec<serde_json::Value> = at::call_and_read_body_json(
            &app,
            at::TestRequest::get()
                .uri("/api/models/soak-hf/xet/tree/main")
                .to_request(),
        )
        .await;
        let entry = &tree[1];
        let sha = super::super::huggingface::commit(super::super::huggingface::XET);
        let resp = get!(
            &app,
            &format!("/api/models/soak-hf/xet/xet-read-token/{sha}"),
        );
        assert!(resp.headers().contains_key("x-xet-access-token"));
        let tok: serde_json::Value = at::read_body_json(resp).await;
        let auth = (
            "authorization",
            format!("Bearer {}", tok["accessToken"].as_str().unwrap()),
        );
        let cas = tok["casUrl"]
            .as_str()
            .unwrap()
            .replace("http://localhost:8080", "");
        let rec_uri = format!(
            "{cas}/v2/reconstructions/{}",
            entry["xetHash"].as_str().unwrap()
        );

        // Two blocks, cut mid-chunk, as `hf_xet` asks them.
        let mut file = Vec::new();
        for (s, e) in [(0u64, 5_000_000u64), (5_000_001, 9_000_000)] {
            let resp = get!(
                &app,
                &rec_uri,
                auth.clone(),
                ("range", format!("bytes={s}-{e}"))
            );
            assert_eq!(resp.status(), 200);
            let doc: serde_json::Value = at::read_body_json(resp).await;
            let mut block = Vec::new();
            for t in doc["terms"].as_array().unwrap() {
                let f = &doc["xorbs"][t["hash"].as_str().unwrap()][0];
                let url = f["url"]
                    .as_str()
                    .unwrap()
                    .replace("http://localhost:8080", "");
                let r = &f["ranges"][0]["bytes"];
                let range = format!("bytes={}-{}", r["start"], r["end"]);
                let resp = get!(&app, &url, ("range", range));
                assert_eq!(resp.status(), 206);
                let data = decode(&at::read_body(resp).await);
                assert_eq!(data.len() as u64, t["unpacked_length"].as_u64().unwrap());
                block.extend(data);
            }
            let skip = doc["offset_into_first_range"].as_u64().unwrap() as usize;
            file.extend_from_slice(&block[skip..skip + (e - s + 1) as usize]);
        }
        assert_eq!(file.len(), 9_000_001);
        assert_eq!(entry["lfs"]["oid"], sha256_hex(&file));

        let past = get!(
            &app,
            &rec_uri,
            auth.clone(),
            ("range", "bytes=9000001-9000002")
        );
        assert_eq!(past.status(), 416);
        let anon = get!(&app, &rec_uri,);
        assert_eq!(anon.status(), 401);
        let stats: serde_json::Value = at::call_and_read_body_json(
            &app,
            at::TestRequest::get().uri("/_mock/stats/xet").to_request(),
        )
        .await;
        assert_eq!(stats["reconstruction"], 2);
        assert_eq!(stats["unauthorized"], 1);
    }

    #[actix_web::test]
    async fn a_xorb_url_refuses_no_range_a_range_outside_it_and_a_forgery() {
        let (args, big) = app_data(&["--hf-xet-bytes", "300000"]);
        let app = at::init_service(
            App::new()
                .app_data(args)
                .app_data(big.clone())
                .configure(super::super::huggingface::configure),
        )
        .await;
        let hash = big.xet.xorbs[0].clone();
        let exp = now() + 60;
        let url = |bs: u64, be: u64, sig: &str| {
            format!("/_soak-hf-xorb/{hash}?r={bs}-{be}&expires={exp}&sig={sig}")
        };
        let good = url(0, 99, &sign(&format!("{hash}/0-99/{exp}")));
        assert_eq!(get!(&app, &good, ("range", "bytes=0-99")).status(), 206);
        assert_eq!(get!(&app, &good, ("range", "bytes=10-20")).status(), 206);
        assert_eq!(get!(&app, &good,).status(), 403);
        assert_eq!(get!(&app, &good, ("range", "bytes=0-100")).status(), 403);
        let forged = url(0, 999, &sign(&format!("{hash}/0-99/{exp}")));
        assert_eq!(get!(&app, &forged, ("range", "bytes=0-999")).status(), 403);
        assert_eq!(big.xet.stats.forbidden.load(Ordering::SeqCst), 3);
    }
}
