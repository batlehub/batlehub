use futures::TryStreamExt;
use mockito::Matcher;

use super::client::HuggingfaceRegistryClient;
use crate::registry::http_client::{upstream_client, UpstreamHttpOptions};
use batlehub_core::{
    entities::{PackageId, RefKind},
    error::CoreError,
    ports::{ForgeRegistry, HfError, HfTreeQuery, HuggingfaceUpstream, RegistryClient},
};

const SHA: &str = "607a30d783dfa663caf39e06633721c8d4cfcd7e";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const LFS_OID: &str = "248dfc3911869ec493c76e65bf2fcf7f615828b0254c12b473182f0f81d3a707";
// `printf 'hello\n' | git hash-object --stdin`
const BLOB: &str = "ce013625030ba8dba906f756967f9e9ca394464a";

/// The Hub and its CDN as hostnames pinned to the mock servers, so the hop
/// between them is cross-origin and goes through the public-only resolver
/// (a `127.0.0.1` literal upstream would be the on-prem case).
fn client(
    hub: &mockito::Server,
    cdn: Option<&mockito::Server>,
) -> (HuggingfaceRegistryClient, String) {
    let hub_addr = hub.socket_address();
    let cdn_addr = cdn.map(mockito::Server::socket_address);
    let http = upstream_client(
        move || {
            let b = reqwest::Client::builder().resolve("hub.test", hub_addr);
            match cdn_addr {
                Some(a) => b.resolve("cdn.test", a),
                None => b,
            }
        },
        10,
        &UpstreamHttpOptions {
            bearer_token: Some("hf-secret".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let base = format!("http://hub.test:{}", hub_addr.port());
    (
        HuggingfaceRegistryClient::from_parts(
            &base,
            "hf",
            http,
            None,
            super::super::http_client::no_redirect_client_pair(&UpstreamHttpOptions::default())
                .unwrap(),
            super::xet::Xet::new(&UpstreamHttpOptions::default()).unwrap(),
        ),
        base,
    )
}

fn file(name: &str, path: &str) -> PackageId {
    PackageId {
        artifact: Some(path.into()),
        ..PackageId::new("hf", name, SHA)
    }
}

fn refs_body() -> String {
    serde_json::json!({
        "branches": [
            {"name": "main", "ref": "refs/heads/main", "targetCommit": SHA},
            {"name": "v1", "ref": "refs/heads/v1", "targetCommit": SHA_B}
        ],
        "converts": [{"name": "parquet", "ref": "refs/convert/parquet", "targetCommit": SHA_B}],
        "tags": [{"name": "v1", "ref": "refs/tags/v1", "targetCommit": SHA}],
        "pullRequests": [{"name": "refs/pr/1", "ref": "refs/pr/1", "targetCommit": SHA_B}]
    })
    .to_string()
}

fn revision_body() -> String {
    serde_json::json!({
        "id": "openai-community/gpt2",
        "sha": SHA,
        "lastModified": "2024-02-19T10:57:45.000Z",
        "gated": false,
        "private": false,
        "siblings": [{"rfilename": "config.json"}],
        "cardData": {"license": "mit"}
    })
    .to_string()
}

#[tokio::test]
async fn refs_resolve_tag_first_then_branch_and_pull_request() {
    let mut hub = mockito::Server::new_async().await;
    let _refs = hub
        .mock("GET", "/api/models/o/r/refs?include_prs=1")
        .match_header("authorization", "Bearer hf-secret")
        .with_body(refs_body())
        .expect_at_least(1)
        .create_async()
        .await;
    let _rev = hub
        .mock("GET", format!("/api/models/o/r/revision/{SHA}").as_str())
        .with_body(revision_body())
        .create_async()
        .await;
    let (c, _) = client(&hub, None);

    let v1 = c.resolve_ref("o/r", "v1").await.unwrap();
    assert_eq!((v1.kind, v1.sha.as_str()), (RefKind::Tag, SHA));
    let main = c.resolve_ref("o/r", "refs/heads/main").await.unwrap();
    assert_eq!((main.kind, main.sha.as_str()), (RefKind::Branch, SHA));
    let pr = c.resolve_ref("o/r", "refs/pr/1").await.unwrap();
    assert_eq!((pr.kind, pr.sha.as_str()), (RefKind::Branch, SHA_B));
    let parquet = c.resolve_ref("o/r", "refs/convert/parquet").await.unwrap();
    assert_eq!(
        (parquet.kind, parquet.sha.as_str()),
        (RefKind::Branch, SHA_B)
    );
    assert!(matches!(
        c.resolve_ref("o/r", "nope").await,
        Err(CoreError::NotFound(_))
    ));

    let commit = c.commit("o/r", SHA).await.unwrap();
    assert_eq!(
        commit.committed_at.map(|t| t.to_rfc3339()),
        Some("2024-02-19T10:57:45+00:00".to_owned())
    );

    // `list_versions`: branches and tags as commits, once each; PRs are not versions.
    assert_eq!(
        c.list_versions("o/r").await.unwrap(),
        vec![SHA.to_owned(), SHA_B.to_owned()]
    );
    // The forge and huggingface faces are both the client.
    assert!(c.forge().is_some() && c.huggingface().is_some());
}

#[tokio::test]
async fn a_revision_with_a_slash_is_one_encoded_segment_and_datasets_have_their_prefix() {
    let mut hub = mockito::Server::new_async().await;
    let pr = hub
        .mock("GET", "/api/datasets/o/d/revision/refs%2Fpr%2F1")
        .with_body(revision_body())
        .create_async()
        .await;
    let (c, _) = client(&hub, None);
    let rev = c.revision("datasets/o/d", "refs/pr/1").await.unwrap();
    assert_eq!(rev.sha, SHA);
    // The document is relayed whole, fields the instance does not read included.
    assert_eq!(rev.document["cardData"]["license"], "mit");
    pr.assert_async().await;

    // Not a repository name: refused before any request.
    for bad in ["a/b/c", "datasets/", "/x", "o//r", "spaces/o/r"] {
        assert!(
            matches!(
                c.revision(bad, "main").await,
                Err(HfError::Core(CoreError::InvalidInput(_)))
            ),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn a_legacy_name_is_canonicalised_by_the_hubs_redirect() {
    let mut hub = mockito::Server::new_async().await;
    let _legacy = hub
        .mock("GET", "/api/models/gpt2")
        .with_status(307)
        .with_header("location", "/api/models/openai-community/gpt2")
        .create_async()
        .await;
    let _canon = hub
        .mock("GET", "/api/models/openai-community/gpt2")
        .with_body("{}")
        .create_async()
        .await;
    let _ds = hub
        .mock("GET", "/api/datasets/squad")
        .with_status(307)
        .with_header("location", "/api/datasets/rajpurkar/squad")
        .create_async()
        .await;
    let _ds_canon = hub
        .mock("GET", "/api/datasets/rajpurkar/squad")
        .with_body("{}")
        .create_async()
        .await;
    let (c, _) = client(&hub, None);
    assert_eq!(
        c.canonical_name("gpt2").await.unwrap(),
        "openai-community/gpt2"
    );
    assert_eq!(
        c.canonical_name("datasets/squad").await.unwrap(),
        "datasets/rajpurkar/squad"
    );
    // A name with an organisation is already canonical: no request.
    assert_eq!(c.canonical_name("o/r").await.unwrap(), "o/r");
}

#[tokio::test]
async fn a_tree_page_returns_its_cursor_never_the_absolute_link() {
    let mut hub = mockito::Server::new_async().await;
    let body = serde_json::json!([
        {"type": "directory", "oid": BLOB, "size": 0, "path": "sub"},
        {"type": "file", "oid": BLOB, "size": 6, "path": "config.json"},
        {"type": "file", "oid": BLOB, "size": 135, "path": "model.safetensors",
         "lfs": {"oid": LFS_OID, "size": 548105171, "pointerSize": 135},
         "xetHash": "abc"}
    ]);
    let _page = hub
        .mock("GET", format!("/api/models/o/r/tree/{SHA}").as_str())
        .match_query(Matcher::AllOf(vec![
            Matcher::UrlEncoded("recursive".into(), "true".into()),
            Matcher::UrlEncoded("cursor".into(), "a b".into()),
            Matcher::UrlEncoded("limit".into(), "2".into()),
        ]))
        .with_header(
            "link",
            &format!(
                "<https://huggingface.co/api/models/o/r/tree/{SHA}?recursive=true&cursor=ZXlK%3D>; rel=\"next\""
            ),
        )
        .with_body(body.to_string())
        .create_async()
        .await;
    let (c, _) = client(&hub, None);
    let page = c
        .tree_page(
            "o/r",
            SHA,
            &HfTreeQuery {
                recursive: true,
                cursor: Some("a b".into()),
                limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("ZXlK="));
    assert_eq!(page.document.as_array().map(Vec::len), Some(3));
    // Directories are not rows; an LFS file's size is the LFS size.
    assert_eq!(page.entries.len(), 2);
    assert_eq!(page.entries[1].size, 548105171);
    assert_eq!(page.entries[1].xet_hash.as_deref(), Some("abc"));
}

#[tokio::test]
async fn a_git_file_is_checksummed_gitsha1_and_an_lfs_file_bare_sha256() {
    let mut hub = mockito::Server::new_async().await;
    let info = |path: &str, lfs: bool| {
        let mut e = serde_json::json!({"type": "file", "oid": BLOB, "size": 6, "path": path});
        if lfs {
            e["lfs"] = serde_json::json!({"oid": LFS_OID, "size": 10});
        }
        serde_json::json!([e]).to_string()
    };
    let _git = hub
        .mock("POST", format!("/api/models/o/r/paths-info/{SHA}").as_str())
        .match_body(Matcher::UrlEncoded("paths".into(), "config.json".into()))
        .match_header("authorization", "Bearer hf-secret")
        .with_body(info("config.json", false))
        .create_async()
        .await;
    let _lfs = hub
        .mock("POST", format!("/api/models/o/r/paths-info/{SHA}").as_str())
        .match_body(Matcher::UrlEncoded("paths".into(), "model.bin".into()))
        .with_body(info("model.bin", true))
        .create_async()
        .await;
    let _rev = hub
        .mock("GET", format!("/api/models/o/r/revision/{SHA}").as_str())
        .with_body(revision_body())
        .expect(2)
        .create_async()
        .await;
    let (c, _) = client(&hub, None);

    let git = c
        .resolve_metadata(&file("o/r", "config.json"))
        .await
        .unwrap();
    let sum = git.checksum.expect("checksum");
    assert!(sum.starts_with("gitsha1-"), "{sum}");
    assert_ne!(sum, BLOB, "a git blob id is never bare hex");
    assert!(git.published_at.is_some());
    assert_eq!(git.extra["size"], 6);
    // The model card's licence rides on every file's metadata, for license_gate.
    assert_eq!(git.extra["license"], "mit");
    // The bytes the blob id names verify through `integrity`.
    assert_eq!(
        batlehub_core::services::integrity::verify(&sum, b"hello\n"),
        batlehub_core::services::integrity::IntegrityOutcome::Verified {
            algo: batlehub_core::services::integrity::ChecksumAlgo::GitSha1
        }
    );

    let lfs = c.resolve_metadata(&file("o/r", "model.bin")).await.unwrap();
    assert_eq!(lfs.checksum.as_deref(), Some(LFS_OID));
    assert_eq!(lfs.extra["size"], 10);
}

#[tokio::test]
async fn the_cdn_hop_carries_no_credential_and_no_store_is_never_reported() {
    let mut hub = mockito::Server::new_async().await;
    let mut cdn = mockito::Server::new_async().await;
    let (c, _) = client(&hub, Some(&cdn));
    let cdn_base = format!("http://cdn.test:{}", cdn.socket_address().port());
    // A small file: a relative `307` on the Hub, followed with the credential.
    let _small = hub
        .mock("GET", format!("/o/r/resolve/{SHA}/config.json").as_str())
        .match_header("authorization", "Bearer hf-secret")
        .with_status(307)
        .with_header(
            "location",
            &format!("/api/resolve-cache/models/o/r/{SHA}/config.json"),
        )
        .create_async()
        .await;
    let _cache = hub
        .mock(
            "GET",
            format!("/api/resolve-cache/models/o/r/{SHA}/config.json").as_str(),
        )
        .match_header("authorization", "Bearer hf-secret")
        .with_body("hello\n")
        .create_async()
        .await;
    // An LFS file: a `302` to the CDN, which must not see the token.
    let _lfs = hub
        .mock(
            "GET",
            format!("/o/r/resolve/{SHA}/sub/model.safetensors").as_str(),
        )
        .match_header("authorization", "Bearer hf-secret")
        .match_header("accept-encoding", "identity")
        .with_status(302)
        .with_header(
            "location",
            &format!("{cdn_base}/xet-bridge/x?Expires=1&Signature=s"),
        )
        .create_async()
        .await;
    let bytes = cdn
        .mock("GET", "/xet-bridge/x?Expires=1&Signature=s")
        .match_header("authorization", Matcher::Missing)
        .with_header("cache-control", "no-store")
        .with_body("weights")
        .create_async()
        .await;

    let small = c.fetch_artifact(&file("o/r", "config.json")).await.unwrap();
    assert!(small.cache_control.is_none());
    let body: Vec<_> = small.stream.try_collect().await.unwrap();
    assert_eq!(body.concat(), b"hello\n");

    let big = c
        .fetch_artifact(&file("o/r", "sub/model.safetensors"))
        .await
        .unwrap();
    assert!(big.cache_control.is_none(), "no-store is never reported");
    let body: Vec<_> = big.stream.try_collect().await.unwrap();
    assert_eq!(body.concat(), b"weights");
    bytes.assert_async().await;
}

#[tokio::test]
async fn a_cdn_hop_to_a_privately_resolving_host_is_refused() {
    let mut hub = mockito::Server::new_async().await;
    let mut inside = mockito::Server::new_async().await;
    let target = inside.mock("GET", "/x").expect(0).create_async().await;
    let _hop = hub
        .mock("GET", format!("/o/r/resolve/{SHA}/model.bin").as_str())
        .with_status(302)
        .with_header(
            "location",
            &format!("http://localhost:{}/x", inside.socket_address().port()),
        )
        .create_async()
        .await;
    let (c, _) = client(&hub, None);
    assert!(c.fetch_artifact(&file("o/r", "model.bin")).await.is_err());
    target.assert_async().await;
}

#[tokio::test]
async fn upstreams_codes_are_kept_and_a_gated_repository_is_told_apart() {
    let mut hub = mockito::Server::new_async().await;
    let _missing = hub
        .mock("GET", "/api/models/o/missing/revision/main")
        .with_status(404)
        .with_header("x-error-code", "RepoNotFound")
        .with_header("x-error-message", "Repository not found")
        .create_async()
        .await;
    let _rev = hub
        .mock("GET", "/api/models/o/r/revision/nope")
        .with_status(404)
        .with_header("x-error-code", "RevisionNotFound")
        .create_async()
        .await;
    let _gated = hub
        .mock("GET", format!("/o/gated/resolve/{SHA}/model.bin").as_str())
        .with_status(401)
        .with_header("x-error-code", "GatedRepo")
        .create_async()
        .await;
    let (c, _) = client(&hub, None);

    let Err(HfError::Upstream(r)) = c.revision("o/missing", "main").await else {
        panic!("expected upstream's refusal");
    };
    assert_eq!(
        (
            r.status,
            r.error_code.as_deref(),
            r.error_message.as_deref()
        ),
        (404, Some("RepoNotFound"), Some("Repository not found"))
    );
    let Err(HfError::Upstream(r)) = c.revision("o/r", "nope").await else {
        panic!("expected upstream's refusal");
    };
    assert_eq!(r.error_code.as_deref(), Some("RevisionNotFound"));
    assert!(r.is_not_found());

    // Through `RegistryClient`: not found stays `NotFound`; gated is not one.
    match c.fetch_artifact(&file("o/gated", "model.bin")).await {
        Err(CoreError::AccessDenied(d)) => {
            assert!(d.message.contains("GatedRepo"), "{}", d.message)
        }
        Err(e) => panic!("gated read as {e:?}"),
        Ok(_) => panic!("gated served"),
    }
    assert!(matches!(
        c.resolve_metadata(&PackageId::new("hf", "o/missing", "main"))
            .await,
        Err(CoreError::NotFound(_))
    ));
}

/// Probed 2026-12-14: a gated repository answers `refs` `401 GatedRepo` to a
/// token without its terms, and `revision` `200`. The ref still resolves, so
/// the instance's `gated` policy answers instead of a `502`.
#[tokio::test]
async fn a_gated_repository_resolves_its_ref_through_revision() {
    let mut hub = mockito::Server::new_async().await;
    let _refs = hub
        .mock("GET", "/api/models/o/r/refs?include_prs=1")
        .with_status(401)
        .with_header("x-error-code", "GatedRepo")
        .with_header("x-error-message", "Access to model o/r is restricted.")
        .create_async()
        .await;
    let _rev = hub
        .mock("GET", "/api/models/o/r/revision/main")
        .with_body(revision_body())
        .create_async()
        .await;
    let (c, _) = client(&hub, None);
    let main = c.resolve_ref("o/r", "main").await.unwrap();
    assert_eq!((main.kind, main.sha.as_str()), (RefKind::Branch, SHA));
}

#[test]
fn the_card_licence_is_a_string_or_a_list_kept_whole() {
    use super::client::card_license;
    let rev = |card: serde_json::Value| serde_json::json!({ "cardData": card });
    assert_eq!(
        card_license(&rev(serde_json::json!({"license": "apache-2.0"}))).as_deref(),
        Some("apache-2.0")
    );
    assert_eq!(
        card_license(&rev(serde_json::json!({"license": ["mit", "other"]}))).as_deref(),
        Some("mit OR other")
    );
    assert_eq!(
        card_license(&rev(serde_json::json!({"license": " "}))),
        None
    );
    assert_eq!(card_license(&rev(serde_json::json!({}))), None);
    assert_eq!(card_license(&serde_json::json!({})), None);
}

// ── Resume (RFC 0058 §5.3 L2) ────────────────────────────────────────────────

/// One scripted answer of [`scripted_hub`]: raw bytes written on one
/// connection, which is then closed (a reset mid-body when the bytes are
/// shorter than their `Content-Length`) or held open silent (a stall).
struct Reply(&'static str, bool);

/// A Hub that answers each connection with the next [`Reply`] and records
/// each request head, lowercased. mockito cannot cut a body mid-way.
async fn scripted_hub(
    replies: Vec<Reply>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        let mut replies = replies.into_iter();
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                head.extend_from_slice(&buf[..n]);
            }
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&head).to_ascii_lowercase());
            let Some(Reply(raw, stall)) = replies.next() else {
                continue; // dropped: a connection reset
            };
            sock.write_all(raw.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            if stall {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    drop(sock);
                });
            }
        }
    });
    (base, seen)
}

fn plain_client(base: &str) -> HuggingfaceRegistryClient {
    HuggingfaceRegistryClient::from_parts(
        base,
        "hf",
        crate::registry::http_client::new_http_client(Some(10), &UpstreamHttpOptions::default())
            .unwrap(),
        None,
        super::super::http_client::no_redirect_client_pair(&UpstreamHttpOptions::default())
            .unwrap(),
        super::xet::Xet::new(&UpstreamHttpOptions::default()).unwrap(),
    )
}

/// The first leg: a 10-byte file whose connection drops after 5.
const CUT_AT_5: Reply = Reply(
    "HTTP/1.1 200 OK\r\netag: \"abc\"\r\ncontent-length: 10\r\nconnection: close\r\n\r\nhello",
    false,
);

const TAIL_206: Reply = Reply(
    "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 5-9/10\r\ncontent-length: 5\r\nconnection: close\r\n\r\nworld",
    false,
);

async fn collect(c: &HuggingfaceRegistryClient, offset: u64) -> Result<Vec<u8>, CoreError> {
    let f = c
        .fetch_artifact_from(&file("o/r", "model.safetensors"), offset)
        .await?;
    assert!(f.cache_control.is_none());
    let chunks: Vec<_> = f.stream.try_collect().await?;
    Ok(chunks.concat())
}

#[tokio::test]
async fn a_cut_body_is_resumed_from_its_offset_under_the_first_etag() {
    let (base, seen) = scripted_hub(vec![CUT_AT_5, TAIL_206]).await;
    let body = collect(&plain_client(&base), 0).await.unwrap();
    assert_eq!(body, b"helloworld", "every byte once");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(!seen[0].contains("range:"), "{}", seen[0]);
    assert!(
        seen[1].starts_with(&format!("get /o/r/resolve/{SHA}/model.safetensors ")),
        "the resume re-resolves: {}",
        seen[1]
    );
    assert!(seen[1].contains("\r\nrange: bytes=5-\r\n"), "{}", seen[1]);
    assert!(seen[1].contains("\r\nif-range: \"abc\"\r\n"), "{}", seen[1]);
}

#[tokio::test]
async fn a_resume_answered_200_fails_the_transfer() {
    let whole = Reply(
        "HTTP/1.1 200 OK\r\netag: \"def\"\r\ncontent-length: 10\r\nconnection: close\r\n\r\nHELLOWORLD",
        false,
    );
    let (base, _) = scripted_hub(vec![CUT_AT_5, whole]).await;
    let err = collect(&plain_client(&base), 0).await.unwrap_err();
    assert!(err.to_string().contains("another object"), "{err}");
}

#[tokio::test]
async fn three_resumes_without_progress_exhaust_the_transfer() {
    let busy = || {
        Reply(
            "HTTP/1.1 503 Service Unavailable\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            false,
        )
    };
    let (base, seen) = scripted_hub(vec![CUT_AT_5, busy(), busy(), busy(), TAIL_206]).await;
    let err = collect(&plain_client(&base), 0).await.unwrap_err();
    assert!(
        err.to_string().contains("3 resumes without progress"),
        "{err}"
    );
    assert_eq!(seen.lock().unwrap().len(), 4, "one leg and three resumes");
}

#[tokio::test]
async fn an_idle_leg_is_cut_and_resumed() {
    let stalled = Reply(
        "HTTP/1.1 200 OK\r\netag: \"abc\"\r\ncontent-length: 10\r\n\r\nhello",
        true,
    );
    let (base, _) = scripted_hub(vec![stalled, TAIL_206]).await;
    let c = plain_client(&base).with_idle(std::time::Duration::from_millis(200));
    assert_eq!(collect(&c, 0).await.unwrap(), b"helloworld");
}

#[tokio::test]
async fn a_ranged_fetch_asks_for_the_tail_without_a_validator() {
    let (base, seen) = scripted_hub(vec![TAIL_206]).await;
    assert_eq!(collect(&plain_client(&base), 5).await.unwrap(), b"world");
    let seen = seen.lock().unwrap();
    assert!(seen[0].contains("\r\nrange: bytes=5-\r\n"), "{}", seen[0]);
    assert!(!seen[0].contains("if-range"), "{}", seen[0]);
}

#[tokio::test]
async fn a_leg_cut_before_its_first_byte_resumes_with_a_range_from_zero() {
    let empty = Reply(
        "HTTP/1.1 200 OK\r\netag: \"abc\"\r\ncontent-length: 10\r\nconnection: close\r\n\r\n",
        false,
    );
    let whole = Reply(
        "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-9/10\r\ncontent-length: 10\r\nconnection: close\r\n\r\nhelloworld",
        false,
    );
    let (base, seen) = scripted_hub(vec![empty, whole]).await;
    assert_eq!(
        collect(&plain_client(&base), 0).await.unwrap(),
        b"helloworld"
    );
    let seen = seen.lock().unwrap();
    assert!(seen[1].contains("\r\nrange: bytes=0-\r\n"), "{}", seen[1]);
    assert!(seen[1].contains("\r\nif-range: \"abc\"\r\n"), "{}", seen[1]);
}
