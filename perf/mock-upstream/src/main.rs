//! Mock upstream registry for BatleHub's performance and soak suites.
//!
//! One process that speaks every registry protocol the soak drives, so a run
//! offers thousands of requests a minute for an hour without pointing any of
//! them at somebody else's registry.
//!
//! **What this is and is not.** Each module here answers what the *proxy's*
//! client parses — the document shapes, the digests it verifies, the
//! self-referential URLs it rewrites — and no more. It is not a registry a real
//! package manager could install from, and it is not trying to be: that is
//! `tests/heavy/closed_world.sh`, which drives the actual clients. The division
//! is deliberate, and it is what makes covering twenty-odd kinds here cost a
//! few routes each instead of a fixture tree.
//!
//! What a soak needs from an upstream is narrow and all three parts matter:
//!
//!   - **parseable** — a document the proxy cannot read measures an error path;
//!   - **verifiable** — every digest a format names is computed from the bytes
//!     that will be served, because the proxy checks them (`support.rs` says
//!     what happened when they were random);
//!   - **stationary** — the same coordinate answers the same bytes forever, so
//!     a cache hit and a cache miss are not distinguishable by content.

use actix_web::{get, web, App, HttpResponse, HttpServer};
use clap::Parser;

mod protocols;
mod support;

#[derive(Parser, Clone)]
#[command(about = "Mock upstream registry for BatleHub performance tests")]
struct Args {
    #[arg(long, default_value = "9999")]
    port: u16,

    /// Simulated upstream latency in milliseconds
    #[arg(long, default_value = "0")]
    delay_ms: u64,

    /// Fake artifact size in kilobytes
    #[arg(long, default_value = "512")]
    artifact_size_kb: usize,

    /// Packages in the generated RubyGems compact index, and versions of each.
    ///
    /// RFC 0015 §11.7 arm 1 is "today — unfiltered, shared cache", which on this
    /// server is the *proxy* path: the upstream document is cached under an
    /// identity-blind key and served to everyone. That arm needs an upstream
    /// document of the same size as the local corpus arm 2 builds, or the two
    /// numbers describe different documents and comparing them says nothing.
    /// These two flags mirror `corpus-seed --size`.
    #[arg(long, default_value = "1000")]
    gems: usize,

    #[arg(long, default_value = "5")]
    gem_versions: usize,

    /// Entries in the generated conda `repodata.json`.
    ///
    /// The soak wants this small — its conda arm is one of twenty-odd and the
    /// document is not what it is measuring. `perf:conda:upstream` wants it
    /// channel-shaped (conda-forge's `linux-64` names ~1.4 million), because
    /// what scenario 12 measures is what *size* costs the filtering path.
    #[arg(long, default_value = "200")]
    conda_packages: usize,

    /// Size of the package bytes a conda index entry's sha256 is computed over.
    ///
    /// Defaults to `--artifact-size-kb`. Lower it when raising
    /// `--conda-packages`: the digest in the index is the real digest of the
    /// bytes the package route serves — the proxy verifies it — so every entry
    /// costs one hash of this size when the index is built.
    #[arg(long)]
    conda_artifact_kb: Option<usize>,

    /// Entries in the generated `APKINDEX`.
    ///
    /// The soak's apk arm reads one entry's `t:` per `.apk` request, so this
    /// only has to cover the coordinate space the arm walks. A real Alpine
    /// repository is ~5 600; the default here is the soak's space, not the
    /// mirror's, because the index is not what the soak is measuring.
    #[arg(long, default_value = "64")]
    apk_packages: usize,

    /// Size in bytes of the large LFS file `soak-hf/big/model.safetensors`
    /// (RFC 0058 §13 cases 11–13). Streamed, never held: its SHA-256 is
    /// computed once at startup by streaming it: ~6 s/GiB in a release build
    /// (38 s for 6 GiB measured), during which `/health` does not answer yet.
    /// The default is the size `perf/k6/soak_arms.js` expects, so every
    /// script running the soak arms (soak, breaking point, profile) agrees.
    #[arg(long, default_value = "67108864")]
    hf_big_bytes: u64,

    /// Lifetime of the signed CDN URL `resolve` hands out for the large file;
    /// past it the CDN route answers `403`.
    #[arg(long, default_value = "3600")]
    hf_url_ttl_secs: u64,

    /// Lifetime of the CAS token and the signed xorb URLs a reconstruction
    /// hands out, the Hub's hour by default: kept apart from
    /// `--hf-url-ttl-secs`, which a suite shortens for the CDN, because a
    /// 16 GB block cannot be fetched inside that.
    #[arg(long, default_value = "3600")]
    hf_xet_url_ttl_secs: u64,

    /// Reset the connection after this many bytes of a full-body (non-ranged)
    /// CDN answer for the large file. Once, unless `--hf-reset-every`.
    #[arg(long)]
    hf_reset_after_bytes: Option<u64>,

    /// Cut every full-body answer, not only the first.
    #[arg(long)]
    hf_reset_every: bool,

    /// Size in bytes of `soak-hf/xet/model.safetensors`, served over the
    /// mock CAS (RFC 0058 §5.4.2, heavy cases 20–27). Hashed at startup like
    /// `--hf-big-bytes`; xorbs are encoded per request, never held.
    #[arg(long, default_value = "9000001")]
    hf_xet_bytes: u64,

    /// Size in bytes of `soak-hf/xet-hp/model.safetensors`, heavy case 26's
    /// file (§6.8: 20 GB), so the other Xet cases keep `--hf-xet-bytes`.
    /// Defaults to `--hf-xet-bytes`.
    #[arg(long)]
    hf_xet_hp_bytes: Option<u64>,
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let args = Args::parse();
    println!(
        "mock-upstream listening on :{} delay={}ms artifact={}KB",
        args.port, args.delay_ms, args.artifact_size_kb
    );

    let args = web::Data::new(args);
    let port = args.port;
    // Built on first request, per platform, and shared by every worker thread:
    // a channel-sized index is seconds of CPU to generate and the whole point
    // is that generating it is not what gets measured.
    let repodata = web::Data::new(protocols::conda::RepodataCache::default());
    let started = std::time::Instant::now();
    let hf_big = web::Data::new(protocols::huggingface::Big::new(
        args.hf_big_bytes,
        args.hf_xet_bytes,
        args.hf_xet_hp_bytes.unwrap_or(args.hf_xet_bytes),
    ));
    println!(
        "hf big file: {} bytes, sha256 in {:.1}s",
        args.hf_big_bytes,
        started.elapsed().as_secs_f64()
    );

    HttpServer::new(move || {
        App::new()
            .app_data(args.clone())
            .app_data(repodata.clone())
            .app_data(hf_big.clone())
            .service(health)
            .configure(protocols::configure)
    })
    .bind(("0.0.0.0", port))?
    .run()
    .await
}

/// `GET /health` — what the harness waits for before starting the load.
#[get("/health")]
async fn health() -> HttpResponse {
    HttpResponse::Ok().body("ok")
}
