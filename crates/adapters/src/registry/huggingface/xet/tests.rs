use futures::TryStreamExt;
use mockito::Matcher;

use super::check_target;
use crate::registry::http_client::UpstreamHttpOptions;
use crate::registry::huggingface::HuggingfaceRegistryClient;
use batlehub_core::ports::{HfError, HuggingfaceUpstream, XetHttpRange, MAX_XORB_BYTES};

const SHA: &str = "71034c5d8bde858ff824298bdedc65515b97d2b9";
const FILE: &str = "f8accece953fd366d4ce30597b97acc1ccedc3c785187a5ef6ecb4a8e1755122";
const REPO: &str = "hf-internal-testing/tiny-random-gpt2";
const DOC: &str = include_str!(
    "../../../../../core/src/services/protocols/huggingface/testdata/tiny-random-gpt2.model.safetensors.reconstruction.json"
);

/// A Hub on `127.0.0.1`: the on-prem case, so `casUrl` and xorb URLs on the
/// same mock are allowed (the public case is [`check_target`]'s test).
fn client(server: &mockito::Server) -> HuggingfaceRegistryClient {
    HuggingfaceRegistryClient::new(
        server.url(),
        "hf",
        &UpstreamHttpOptions {
            bearer_token: Some("hf-secret".to_owned()),
            ..Default::default()
        },
    )
    .unwrap()
}

async fn token(server: &mut mockito::Server, ttl: i64, hits: usize) -> mockito::Mock {
    let body = serde_json::json!({
        "casUrl": format!("{}/cas", server.url()),
        "accessToken": "cas-1",
        "exp": chrono::Utc::now().timestamp() + ttl,
    });
    server
        .mock(
            "GET",
            format!("/api/models/{REPO}/xet-read-token/{SHA}").as_str(),
        )
        .match_header("authorization", "Bearer hf-secret")
        .with_body(body.to_string())
        .expect(hits)
        .create_async()
        .await
}

fn reconstruction_path() -> String {
    format!("/cas/v2/reconstructions/{FILE}")
}

fn block(start: u64, end: u64) -> Option<XetHttpRange> {
    Some(XetHttpRange { start, end })
}

#[tokio::test]
async fn the_cas_gets_its_token_and_the_token_is_reused() {
    let mut server = mockito::Server::new_async().await;
    let tok = token(&mut server, 900, 1).await;
    let rec = server
        .mock("GET", reconstruction_path().as_str())
        .match_header("authorization", "Bearer cas-1")
        .match_header("range", Matcher::Regex("^bytes=[0-9]+-[0-9]+$".into()))
        .with_body(DOC)
        .expect(2)
        .create_async()
        .await;
    let c = client(&server);
    for b in [block(0, 99), block(100, 199)] {
        let doc = c
            .xet_reconstruction(REPO, SHA, FILE, b)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(doc.terms[0].unpacked_length, 453_864);
    }
    tok.assert_async().await;
    rec.assert_async().await;
}

#[tokio::test]
async fn a_refused_token_is_asked_again_once_then_the_refusal_is_relayed() {
    let mut server = mockito::Server::new_async().await;
    let tok = token(&mut server, 900, 2).await;
    let ok = server
        .mock("GET", reconstruction_path().as_str())
        .match_header("range", "bytes=0-99")
        .with_body(DOC)
        .create_async()
        .await;
    let refused = server
        .mock("GET", reconstruction_path().as_str())
        .match_header("range", "bytes=100-199")
        .with_status(403)
        .expect(2)
        .create_async()
        .await;
    let c = client(&server);
    c.xet_reconstruction(REPO, SHA, FILE, block(0, 99))
        .await
        .unwrap();
    let e = c
        .xet_reconstruction(REPO, SHA, FILE, block(100, 199))
        .await
        .unwrap_err();
    assert!(matches!(e, HfError::Upstream(r) if r.status == 403));
    tok.assert_async().await;
    ok.assert_async().await;
    refused.assert_async().await;
}

#[tokio::test]
async fn a_token_near_its_expiry_is_not_used() {
    let mut server = mockito::Server::new_async().await;
    let tok = token(&mut server, 30, 2).await;
    server
        .mock("GET", reconstruction_path().as_str())
        .with_body(DOC)
        .create_async()
        .await;
    let c = client(&server);
    for _ in 0..2 {
        c.xet_reconstruction(REPO, SHA, FILE, None).await.unwrap();
    }
    tok.assert_async().await;
}

#[tokio::test]
async fn past_the_end_is_none_and_a_hostile_document_an_error() {
    let mut server = mockito::Server::new_async().await;
    token(&mut server, 900, 1).await;
    server
        .mock("GET", reconstruction_path().as_str())
        .match_header("range", "bytes=900000-900001")
        .with_status(416)
        .create_async()
        .await;
    let hostile = DOC.replace(
        "b8cfb9c1f6d87757ddb987f60b3f039fa0462d47dedb9a789cf89491a155a55f\",\n   \"unpacked",
        "../../x\",\n   \"unpacked",
    );
    assert_ne!(hostile, DOC);
    server
        .mock("GET", reconstruction_path().as_str())
        .match_header("range", "bytes=0-1")
        .with_body(hostile)
        .create_async()
        .await;
    let c = client(&server);
    assert!(c
        .xet_reconstruction(REPO, SHA, FILE, block(900_000, 900_001))
        .await
        .unwrap()
        .is_none());
    let e = c
        .xet_reconstruction(REPO, SHA, FILE, block(0, 1))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("64 hex"), "{e}");
}

#[tokio::test]
async fn a_bad_file_hash_or_commit_asks_nothing() {
    let server = mockito::Server::new_async().await;
    let c = client(&server);
    for (commit, hash) in [(SHA, "../etc/passwd"), ("main", FILE), (SHA, &FILE[..63])] {
        assert!(c
            .xet_reconstruction(REPO, commit, hash, None)
            .await
            .is_err());
    }
}

#[tokio::test]
async fn a_xorb_range_is_fetched_exactly_with_no_credential() {
    let mut server = mockito::Server::new_async().await;
    let m = server
        .mock("GET", "/xorb/x")
        .match_query(Matcher::UrlEncoded("sig".into(), "s".into()))
        .match_header("range", "bytes=10-19")
        .match_header("authorization", Matcher::Missing)
        .with_status(206)
        .with_header("content-range", "bytes 10-19/100")
        .with_body("0123456789")
        .create_async()
        .await;
    let c = client(&server);
    let url = format!("{}/xorb/x?sig=s", server.url());
    let body: Vec<_> = c
        .xet_xorb_range(&url, XetHttpRange { start: 10, end: 19 })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(body.concat(), b"0123456789");
    m.assert_async().await;
}

#[tokio::test]
async fn a_xorb_answer_that_is_not_the_signed_range_is_refused() {
    let mut server = mockito::Server::new_async().await;
    let c = client(&server);
    let range = XetHttpRange { start: 10, end: 19 };
    let cases: [(&str, usize, Option<&str>, &str); 4] = [
        ("/a", 200, None, "0123456789"),
        ("/b", 206, Some("bytes 0-9/100"), "0123456789"),
        ("/c", 206, Some("bytes 10-19/100"), "01234567890"),
        ("/d", 403, None, "Request has expired"),
    ];
    for (path, status, content_range, body) in cases {
        let mut m = server.mock("GET", path).with_status(status).with_body(body);
        if let Some(cr) = content_range {
            m = m.with_header("content-range", cr);
        }
        m.create_async().await;
        let r = c
            .xet_xorb_range(&format!("{}{path}", server.url()), range)
            .await;
        assert!(r.is_err(), "{path} was accepted");
    }
    let e = c
        .xet_xorb_range(&format!("{}/d", server.url()), range)
        .await
        .err()
        .unwrap();
    assert!(matches!(e, HfError::Upstream(r) if r.status == 403));
    let huge = XetHttpRange {
        start: 0,
        end: MAX_XORB_BYTES,
    };
    let e = c
        .xet_xorb_range(&format!("{}/never", server.url()), huge)
        .await
        .err()
        .unwrap();
    assert!(e.to_string().contains("above"), "{e}");
}

#[tokio::test]
async fn a_target_from_a_public_hub_must_be_public_and_plain() {
    for url in [
        "http://127.0.0.1/cas",
        "https://169.254.169.254/x",
        "https://[::1]/x",
        "ftp://cas.example/",
        "https://user:pw@cas.example/",
    ] {
        let url = reqwest::Url::parse(url).unwrap();
        assert!(check_target(&url, false).await.is_err(), "{url}");
    }
    let onprem = reqwest::Url::parse("http://10.0.0.5/cas").unwrap();
    check_target(&onprem, true).await.unwrap();
}

#[tokio::test]
async fn a_hub_lookup_that_failed_is_not_remembered() {
    let unresolvable =
        HuggingfaceRegistryClient::new("http://nothing.invalid", "hf", &Default::default())
            .unwrap();
    assert!(!unresolvable.hub_is_private().await);
    assert!(unresolvable.xet.hub_is_private.get().is_none());

    let server = mockito::Server::new_async().await;
    let on_prem = client(&server);
    assert!(on_prem.hub_is_private().await);
    assert_eq!(on_prem.xet.hub_is_private.get(), Some(&true));
}
