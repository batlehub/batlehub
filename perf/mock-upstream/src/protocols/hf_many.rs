//! Two Hub datasets of many files (RFC 0058 §6.8 case 32): `soak-hf/many`,
//! one commit of [`MANY`] files, the instance's tree cap, and
//! `soak-hf/many-over`, one more. Each is one flat directory of small
//! files in git, `f0000000.txt` …, whose bytes are `row <i>\n`.
//!
//! The recursive `tree` is paginated as the Hub's is: [`PAGE`] entries a page,
//! the next one named by an absolute `Link: <…?cursor=…>; rel="next"`. Pages
//! are generated, never held, so a million entries cost one page of memory.
//! `GET /_mock/stats/many` counts the walks (first pages, asked without a
//! cursor), the pages and the `paths-info` calls.

use std::sync::atomic::{AtomicU64, Ordering};

use actix_web::{get, route, web, HttpRequest, HttpResponse};

use super::huggingface::git_blob_oid;
use crate::support::{host, sha1_hex};

const ORG: &str = "soak-hf";
/// The instance's per-commit cap (`tree_index::MAX_ENTRIES`).
const MANY: u64 = 1_000_000;
const PAGE: u64 = 1_000;

static TREE_FIRST: AtomicU64 = AtomicU64::new(0);
static TREE_PAGES: AtomicU64 = AtomicU64::new(0);
static PATHS_INFO: AtomicU64 = AtomicU64::new(0);

/// The file count of a dataset of this mock.
fn files(name: &str) -> Option<u64> {
    match name {
        "many" => Some(MANY),
        "many-over" => Some(MANY + 1),
        _ => None,
    }
}

fn commit(name: &str) -> String {
    sha1_hex(format!("datasets/{ORG}/{name}").as_bytes())
}

fn path_of(i: u64) -> String {
    format!("f{i:07}.txt")
}

fn bytes_of(i: u64) -> Vec<u8> {
    format!("row {i}\n").into_bytes()
}

fn entry(i: u64) -> serde_json::Value {
    let bytes = bytes_of(i);
    serde_json::json!({
        "type": "file", "path": path_of(i), "size": bytes.len(),
        "oid": git_blob_oid(&bytes),
    })
}

/// `f<7 digits>.txt` below `n`.
fn index_of(path: &str, n: u64) -> Option<u64> {
    let digits = path.strip_prefix('f')?.strip_suffix(".txt")?;
    let i = (digits.len() == 7).then(|| digits.parse::<u64>().ok())??;
    (i < n).then_some(i)
}

/// The dataset's file count, `rev` naming its commit, or the Hub's `404`.
fn at(name: &str, rev: &str) -> Result<u64, Box<HttpResponse>> {
    let n = files(name).ok_or_else(|| Box::new(not_found("RepoNotFound")))?;
    if rev != "main" && rev != commit(name) {
        return Err(Box::new(not_found("RevisionNotFound")));
    }
    Ok(n)
}

fn not_found(code: &str) -> HttpResponse {
    HttpResponse::NotFound()
        .insert_header(("X-Error-Code", code))
        .finish()
}

#[route(
    "/api/datasets/soak-hf/{name}/revision/{rev}",
    method = "GET",
    method = "HEAD"
)]
async fn revision(path: web::Path<(String, String)>) -> HttpResponse {
    let (name, rev) = path.into_inner();
    if let Err(resp) = at(&name, &rev) {
        return *resp;
    }
    // The Hub lists every file here; ten stand for them, as the instance
    // reads `siblings` through a bounded reader and never needs them all.
    let siblings: Vec<_> = (0..10)
        .map(|i| serde_json::json!({"rfilename": path_of(i)}))
        .collect();
    HttpResponse::Ok().json(serde_json::json!({
        "id": format!("{ORG}/{name}"), "sha": commit(&name),
        "lastModified": "2020-01-02T00:00:00.000Z",
        "gated": false, "private": false, "siblings": siblings,
    }))
}

#[route("/api/datasets/soak-hf/{name}/refs", method = "GET", method = "HEAD")]
async fn refs(path: web::Path<String>) -> HttpResponse {
    let name = path.into_inner();
    if files(&name).is_none() {
        return not_found("RepoNotFound");
    }
    HttpResponse::Ok().json(serde_json::json!({
        "branches": [{"name": "main", "ref": "refs/heads/main", "targetCommit": commit(&name)}],
        "tags": [], "converts": [], "pullRequests": [],
    }))
}

/// `tree/{rev}?recursive=true[&cursor=<page>]`: one page of [`PAGE`].
#[route(
    "/api/datasets/soak-hf/{name}/tree/{rev}",
    method = "GET",
    method = "HEAD"
)]
async fn tree(req: HttpRequest, path: web::Path<(String, String)>) -> HttpResponse {
    let (name, rev) = path.into_inner();
    let n = match at(&name, &rev) {
        Ok(n) => n,
        Err(resp) => return *resp,
    };
    let page = req
        .query_string()
        .split('&')
        .find_map(|pair| pair.strip_prefix("cursor="))
        .and_then(|c| c.parse::<u64>().ok());
    if page.is_none() {
        TREE_FIRST.fetch_add(1, Ordering::Relaxed);
    }
    TREE_PAGES.fetch_add(1, Ordering::Relaxed);
    let page = page.unwrap_or(0);
    let start = page.saturating_mul(PAGE).min(n);
    let end = start.saturating_add(PAGE).min(n);
    let entries: Vec<_> = (start..end).map(entry).collect();
    let mut ok = HttpResponse::Ok();
    if end < n {
        ok.insert_header((
            "Link",
            format!(
                "<http://{}/api/datasets/{ORG}/{name}/tree/{rev}?recursive=true&cursor={}>; rel=\"next\"",
                host(&req),
                page + 1
            ),
        ));
    }
    ok.json(entries)
}

#[route("/api/datasets/soak-hf/{name}/paths-info/{rev}", method = "POST")]
async fn paths_info(path: web::Path<(String, String)>, body: web::Bytes) -> HttpResponse {
    let (name, rev) = path.into_inner();
    let n = match at(&name, &rev) {
        Ok(n) => n,
        Err(resp) => return *resp,
    };
    PATHS_INFO.fetch_add(1, Ordering::Relaxed);
    let found: Vec<_> = String::from_utf8_lossy(&body)
        .split('&')
        .filter_map(|pair| pair.strip_prefix("paths="))
        .filter_map(|p| index_of(p, n))
        .map(entry)
        .collect();
    HttpResponse::Ok().json(found)
}

#[route(
    "/datasets/soak-hf/{name}/resolve/{rev}/{file}",
    method = "GET",
    method = "HEAD"
)]
async fn resolve(path: web::Path<(String, String, String)>) -> HttpResponse {
    let (name, rev, file) = path.into_inner();
    let n = match at(&name, &rev) {
        Ok(n) => n,
        Err(resp) => return *resp,
    };
    match index_of(&file, n) {
        Some(i) => HttpResponse::Ok()
            .insert_header(("X-Repo-Commit", commit(&name)))
            .content_type("text/plain")
            .body(bytes_of(i)),
        None => not_found("EntryNotFound"),
    }
}

#[get("/_mock/stats/many")]
async fn stats() -> HttpResponse {
    HttpResponse::Ok().json(serde_json::json!({
        "tree_first": TREE_FIRST.load(Ordering::Relaxed),
        "tree_pages": TREE_PAGES.load(Ordering::Relaxed),
        "paths_info": PATHS_INFO.load(Ordering::Relaxed),
    }))
}

/// Zeroed by `POST /_mock/stats/reset` with the rest of the Hub's counters.
pub(super) fn reset() {
    for c in [&TREE_FIRST, &TREE_PAGES, &PATHS_INFO] {
        c.store(0, Ordering::Relaxed);
    }
}

pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(revision)
        .service(refs)
        .service(tree)
        .service(paths_info)
        .service(resolve)
        .service(stats);
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{test as at, App};

    #[actix_web::test]
    async fn the_tree_is_paged_to_the_last_entry_and_resolve_matches_its_oid() {
        let app = at::init_service(App::new().configure(configure)).await;
        let last = (MANY + 1) / PAGE;
        let req = at::TestRequest::get()
            .uri(&format!(
                "/api/datasets/soak-hf/many-over/tree/main?recursive=true&cursor={last}"
            ))
            .to_request();
        let resp = at::call_service(&app, req).await;
        assert!(
            resp.headers().get("link").is_none(),
            "the last page links nowhere"
        );
        let page: Vec<serde_json::Value> = at::read_body_json(resp).await;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["path"], path_of(MANY));
        let req = at::TestRequest::get()
            .uri("/api/datasets/soak-hf/many/tree/main?recursive=true")
            .to_request();
        let resp = at::call_service(&app, req).await;
        let link = resp
            .headers()
            .get("link")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(link.contains("cursor=1>"), "{link}");
        let page: Vec<serde_json::Value> = at::read_body_json(resp).await;
        assert_eq!(page.len() as u64, PAGE);
        let req = at::TestRequest::get()
            .uri("/datasets/soak-hf/many/resolve/main/f0000007.txt")
            .to_request();
        let body = at::call_and_read_body(&app, req).await;
        assert_eq!(git_blob_oid(&body), page[7]["oid"]);
    }
}
