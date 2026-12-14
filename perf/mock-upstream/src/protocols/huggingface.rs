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

use actix_web::{route, web, HttpResponse};
use sha1::{Digest, Sha1};

use crate::support::{artifact_bytes, delay, sha1_hex, sha256_hex};
use crate::Args;

const ORG: &str = "soak-hf";
const REPOS: usize = 4;
const CONFIG: &str = "config.json";
const WEIGHTS: &str = "model.safetensors";

/// `model{n}` for `n` below [`REPOS`]; anything else is not a repository.
fn known(name: &str) -> bool {
    name.strip_prefix("model")
        .and_then(|n| n.parse::<usize>().ok())
        .is_some_and(|n| n < REPOS && name == format!("model{n}"))
}

/// The one commit of a repository: a fixed 40-hex id.
fn commit(name: &str) -> String {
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
    artifact_bytes(&format!("{ORG}/{name}"), WEIGHTS, args.artifact_size_kb * 1024)
}

/// Git's id of a blob: SHA-1 over `blob <len>\0` and the bytes.
fn git_blob_oid(bytes: &[u8]) -> String {
    let mut h = Sha1::new(); // NOSONAR -- git's object id is SHA-1 by definition
    h.update(format!("blob {}\0", bytes.len()).as_bytes());
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The two tree entries, in the Hub's `tree` / `paths-info` shape.
fn entries(name: &str, args: &Args) -> Vec<serde_json::Value> {
    let config = config_bytes(name);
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
#[route("/api/models/soak-hf/{name}/tree/{rev}", method = "GET", method = "HEAD")]
async fn tree(path: web::Path<(String, String)>, args: web::Data<Args>) -> HttpResponse {
    delay(args.delay_ms).await;
    let (name, rev) = path.into_inner();
    if !known(&name) || !at_commit(&name, &rev) {
        return not_found("RevisionNotFound");
    }
    HttpResponse::Ok().json(entries(&name, &args))
}

/// `POST /api/models/soak-hf/{name}/paths-info/{rev}`, `paths=` repeated.
#[route("/api/models/soak-hf/{name}/paths-info/{rev}", method = "POST")]
async fn paths_info(
    path: web::Path<(String, String)>,
    body: web::Bytes,
    args: web::Data<Args>,
) -> HttpResponse {
    delay(args.delay_ms).await;
    let (name, rev) = path.into_inner();
    if !known(&name) || !at_commit(&name, &rev) {
        return not_found("RevisionNotFound");
    }
    let wanted = asked_paths(&body);
    let found: Vec<_> = entries(&name, &args)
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
async fn resolve(path: web::Path<(String, String, String)>, args: web::Data<Args>) -> HttpResponse {
    delay(args.delay_ms).await;
    let (name, rev, file) = path.into_inner();
    if !known(&name) || !at_commit(&name, &rev) {
        return not_found("RevisionNotFound");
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
    if !known(&name) {
        return HttpResponse::NotFound().finish();
    }
    HttpResponse::Ok()
        .content_type("application/octet-stream")
        .body(weights(&name, &args))
}

pub fn configure(cfg: &mut actix_web::web::ServiceConfig) {
    cfg.service(revision)
        .service(tree)
        .service(paths_info)
        .service(refs)
        .service(resolve)
        .service(lfs);
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{test as at, App};

    fn args() -> web::Data<Args> {
        use clap::Parser;
        web::Data::new(Args::parse_from(["mock", "--artifact-size-kb", "1"]))
    }

    #[actix_web::test]
    async fn the_tree_names_the_digests_of_the_bytes_served() {
        let app = at::init_service(App::new().app_data(args()).configure(configure)).await;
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
        let location = resp.headers().get("location").unwrap().to_str().unwrap().to_owned();
        let req = at::TestRequest::get().uri(&location).to_request();
        let weights = at::call_and_read_body(&app, req).await;
        assert_eq!(listed[1]["lfs"]["oid"], sha256_hex(&weights));
        assert_eq!(listed[1]["size"], 1024);
    }

    #[actix_web::test]
    async fn paths_info_answers_the_paths_asked_and_refs_name_main() {
        let app = at::init_service(App::new().app_data(args()).configure(configure)).await;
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

    #[test]
    fn git_blob_ids_match_git() {
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(
            git_blob_oid(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }
}
