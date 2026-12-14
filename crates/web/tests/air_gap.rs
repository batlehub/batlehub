//! RFC 0008 phase 1 on the wire: an instance that will not dial out says
//! what it lacks.
//!
//! The three things this file pins, all stated in §4.4:
//!
//! * **a miss is a `503`, not a `404`.** `404` asserts the artifact does not
//!   exist, which is false — it exists, it is simply not here — and on a
//!   hybrid registry `404` is the signal that means *ask upstream*.
//! * **a miss is recorded once per `(registry, key)`**, with a counter. mise
//!   retries; the record must not grow with the retries.
//! * **a coordinate a rule refused is not a gap in the mirror.** A blocked
//!   package must never be proposed for the next bundle.

use crate::common;
#[allow(unused_imports)]
use common::*;

use std::sync::Arc;
use std::time::Duration;

use actix_web::test::{call_service, TestRequest};
use batlehub_adapters::in_memory::InMemoryMissRecorder;
use batlehub_adapters::registry::offline::OfflineRegistryClient;
use batlehub_config::schema::RegistryMode;
use batlehub_core::{
    entities::{AirGapPolicy, MissFilter, MissKind, PackageId, PackageStatus},
    ports::{MissRecorder, RegistryClient, VerdictRepository},
    rules::BlockListRule,
    services::RegistryPolicy,
};

const REG: &str = "npm-mirror";

struct Lab {
    misses: Arc<InMemoryMissRecorder>,
    repo: Arc<dyn batlehub_core::ports::PackageRepository>,
}

/// The app: one npm registry whose client refuses every call, the miss
/// recorder behind it, and the block list in the chain so a refusal can be
/// told apart from a gap.
async fn lab(record: bool) -> (impl TestService, Lab) {
    let parts = local_registry_app_parts(REG, "npm", RegistryMode::Proxy, None);
    let misses = InMemoryMissRecorder::new();
    let repo = Arc::clone(&parts.proxy_svc.repo);
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        let real = Arc::clone(hot.registries.get(REG).expect("the fixture built one"));
        hot.registries.insert(
            REG.to_owned(),
            Arc::new(OfflineRegistryClient::new(real, REG)) as Arc<dyn RegistryClient>,
        );
        hot.air_gap = AirGapPolicy {
            enabled: true,
            record_misses: record,
            miss_retention_days: 90,
            bundle_trusted_keys: vec!["a".repeat(64)],
            synthesise_listings: false,
        };
        hot.miss_recorder = Some(Arc::clone(&misses) as Arc<dyn MissRecorder>);
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: Some(Duration::ZERO),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![Box::new(BlockListRule::new(Arc::clone(&repo)))],
            }),
        );
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    (app, Lab { misses, repo })
}

async fn get<S: TestService>(app: &S, uri: &str) -> actix_web::dev::ServiceResponse {
    call_service(app, admin_get(uri)).await
}

async fn body_of(resp: actix_web::dev::ServiceResponse) -> serde_json::Value {
    actix_web::test::read_body_json(resp).await
}

fn tarball(version: &str) -> String {
    format!("/proxy/{REG}/lodash/{version}/tarball")
}

#[actix_web::test]
async fn a_miss_is_a_503_that_names_the_coordinate_and_what_to_do() {
    let (app, _) = lab(true).await;
    let resp = get(&app, &tarball("1.1.0")).await;
    assert_eq!(
        resp.status(),
        503,
        "404 would assert the artifact does not exist, and is what a hybrid fall-through acts on"
    );
    let body = body_of(resp).await;
    assert_eq!(body["code"], "content_unavailable");
    assert_eq!(body["registry"], REG);
    assert!(
        body["coordinate"].as_str().unwrap().contains("lodash"),
        "{body}"
    );
    assert!(body["bundle_hint"].as_str().unwrap().contains("air-gap"));
}

#[actix_web::test]
async fn a_listing_is_refused_the_same_way() {
    let (app, lab) = lab(true).await;
    let resp = get(&app, &format!("/proxy/{REG}/lodash")).await;
    assert_eq!(resp.status(), 503);
    let recorded = lab.misses.list(&MissFilter::default()).await.unwrap();
    assert!(
        recorded.iter().any(|m| m.kind == MissKind::Document),
        "a listing the bundle lacks is recorded as a document: {recorded:?}"
    );
}

#[actix_web::test]
async fn retries_bump_one_row_rather_than_writing_many() {
    let (app, lab) = lab(true).await;
    for _ in 0..3 {
        assert_eq!(get(&app, &tarball("1.1.0")).await.status(), 503);
    }
    let rows = lab
        .misses
        .list(&MissFilter {
            kind: Some(MissKind::Artifact),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "mise retries; the log must not grow with it");
    assert_eq!(rows[0].count, 3);
    assert_eq!(rows[0].registry, REG);
    assert!(rows[0].last_seen >= rows[0].first_seen);
}

#[actix_web::test]
async fn recording_can_be_turned_off_without_changing_the_refusal() {
    let (app, lab) = lab(false).await;
    assert_eq!(get(&app, &tarball("1.1.0")).await.status(), 503);
    assert!(lab
        .misses
        .list(&MissFilter::default())
        .await
        .unwrap()
        .is_empty());
}

/// RFC 0008 §5.3 and decision 7: the record is written after the rule chain,
/// so a coordinate an administrator blocked is never proposed for the next
/// bundle. A blocked package is not a gap in the mirror.
#[actix_web::test]
async fn a_blocked_coordinate_is_refused_and_not_recorded_as_missing() {
    let (app, lab) = lab(true).await;
    lab.repo
        .set_status(
            &PackageId::new(REG, "lodash", "1.1.0"),
            PackageStatus::Blocked {
                reason: "known bad".into(),
                blocked_by: "admin".into(),
                blocked_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
    let resp = get(&app, &tarball("1.1.0")).await;
    assert_eq!(resp.status(), 403, "a block is a refusal, not a gap");
    let rows = lab
        .misses
        .list(&MissFilter {
            kind: Some(MissKind::Artifact),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        rows.is_empty(),
        "a blocked coordinate must not reach the next bundle's list: {rows:?}"
    );
}

#[actix_web::test]
async fn the_record_is_readable_and_purgeable_by_an_administrator() {
    let (app, _) = lab(true).await;
    get(&app, &tarball("1.1.0")).await;
    get(&app, &tarball("1.0.0")).await;

    let v = get_json(&app, "/api/v1/admin/air-gap/missing").await;
    assert_eq!(v["total"], 2, "{v}");
    assert_eq!(v["air_gapped"], true);
    assert_eq!(v["items"][0]["registry"], REG);

    let v = get_json(&app, "/api/v1/admin/air-gap/missing?kind=document").await;
    assert_eq!(v["total"], 0, "the filter narrows by kind: {v}");
    let resp = get(&app, "/api/v1/admin/air-gap/missing?kind=nope").await;
    assert_eq!(resp.status(), 400);

    // A purge with an explicit cutoff in the future forgets everything.
    let resp = call_service(
        &app,
        TestRequest::delete()
            .uri("/api/v1/admin/air-gap/missing?before=2099-01-01T00:00:00Z")
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = body_of(resp).await;
    assert_eq!(body["deleted"], 2);
    let v = get_json(&app, "/api/v1/admin/air-gap/missing").await;
    assert_eq!(v["total"], 0);
}

#[actix_web::test]
async fn the_record_needs_a_system_verb() {
    let (app, _) = lab(true).await;
    let resp = call_service(
        &app,
        TestRequest::get()
            .uri("/api/v1/admin/air-gap/missing")
            .insert_header(("Authorization", bearer(USER_TOKEN)))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 403);
}

/// RFC 0008 §4.5's warning, on the wire: a hybrid registry keeps working —
/// publishing to a disconnected instance is legitimate — but its fall-through
/// to upstream can never happen. What it must not do is turn the refusal into
/// a `404`, which is the signal that means *ask upstream* and which RFC 0006
/// spent a document separating from a refusal.
#[actix_web::test]
async fn a_hybrid_registry_does_not_fall_through_to_an_upstream_it_cannot_reach() {
    let parts = local_registry_app_parts(REG, "npm", RegistryMode::Hybrid, None);
    let misses = InMemoryMissRecorder::new();
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        let real = Arc::clone(hot.registries.get(REG).expect("the fixture built one"));
        hot.registries.insert(
            REG.to_owned(),
            Arc::new(OfflineRegistryClient::new(real, REG)) as Arc<dyn RegistryClient>,
        );
        hot.air_gap = AirGapPolicy {
            enabled: true,
            record_misses: true,
            miss_retention_days: 90,
            bundle_trusted_keys: vec!["a".repeat(64)],
            synthesise_listings: false,
        };
        hot.miss_recorder = Some(Arc::clone(&misses) as Arc<dyn MissRecorder>);
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;

    let resp = get(&app, &tarball("1.1.0")).await;
    assert_eq!(
        resp.status(),
        503,
        "the fall-through has nowhere to go, and a 404 would say the version does not exist"
    );
    assert!(!misses
        .list(&MissFilter::default())
        .await
        .unwrap()
        .is_empty());
}

/// An air-gapped registry with nothing cached answers `503` to *everything*.
/// An operator reading an empty miss log should not have to work out whether
/// that means "complete" or "empty".
#[actix_web::test]
async fn a_registry_with_nothing_in_it_is_named_rather_than_left_to_be_deduced() {
    let (app, _) = lab(true).await;
    let v = get_json(&app, "/api/v1/admin/air-gap/missing").await;
    assert_eq!(v["empty_registries"][0], REG, "{v}");
    assert_eq!(v["total"], 0, "nothing has been asked for yet: {v}");
}

/// The catch-all rewrite rule's target: it records the host and fetches
/// nothing, which is what makes "a host nobody predicted" diagnosable
/// instead of a connect timeout on a disconnected workstation.
#[actix_web::test]
async fn an_unmirrored_host_is_a_501_that_names_it_and_fetches_nothing() {
    let (app, lab) = lab(true).await;
    let resp = get(
        &app,
        "/_air-gap/unmirrored/binaries.sonarsource.com/Distribution/sonar-scanner.zip",
    )
    .await;
    assert_eq!(resp.status(), 501);
    let body = body_of(resp).await;
    assert_eq!(body["host"], "binaries.sonarsource.com");
    assert_eq!(body["code"], "unmirrored_host");

    let rows = lab
        .misses
        .list(&MissFilter {
            kind: Some(MissKind::UnmirroredHost),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].storage_key, "binaries.sonarsource.com");
    assert!(rows[0]
        .coordinate
        .as_deref()
        .unwrap()
        .contains("sonar-scanner.zip"));
}

// ── the key a bundle has to name ─────────────────────────────────────────────

/// `X-BatleHub-Storage-Key` is what a bundle export writes into the manifest,
/// so it has to be the key the proxy really used — not a plausible one.
///
/// This is the drift guard for the whole mechanism. A storage key is a
/// function of the *route*: npm's tarball is `…/{name}/{version}/tarball`,
/// which is not the file name the download URL ends in, and a manifest built
/// from the URL imports cleanly and serves nothing. Asserting the header
/// against the store means the export can never be wrong about a route this
/// test covers, and a new route that reports the wrong key fails here rather
/// than on a disconnected estate.
#[actix_web::test]
async fn the_reported_storage_key_is_where_the_bytes_actually_landed() {
    let parts = local_registry_app_parts(REG, "npm", RegistryMode::Proxy, None);
    let storage = Arc::clone(&parts.proxy_svc.storage);
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;

    let resp = call_service(&app, admin_get(&tarball("1.1.0"))).await;
    assert_eq!(resp.status(), 200, "the connected instance serves it");
    let key = resp
        .headers()
        .get("X-BatleHub-Storage-Key")
        .expect("every artifact response says where it is kept")
        .to_str()
        .unwrap()
        .to_owned();
    // Drain the body: the cache write happens as the stream is consumed.
    let _ = actix_web::test::read_body(resp).await;

    assert_eq!(key, format!("artifact:{REG}/lodash/1.1.0/tarball"));
    assert!(
        storage.exists(&key).await.unwrap(),
        "the header named a key the store does not hold: {key}"
    );
}

/// The coordinate rides beside the key, because the key cannot be read back
/// into one: a name may contain slashes (`cli/cli`, `@scope/pkg`), so
/// `gh/cli/cli/v2.60.0/filename/gh.tar.gz` splits four plausible ways. An
/// import that guesses wrong files the *verdict* against a package nobody
/// asks about, which looks exactly like the verdict having been lost.
#[actix_web::test]
async fn the_response_names_the_coordinate_it_filed_the_bytes_under() {
    let parts = local_registry_app_parts(REG, "npm", RegistryMode::Proxy, None);
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;

    let resp = call_service(&app, admin_get(&tarball("1.1.0"))).await;
    assert_eq!(resp.status(), 200);
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
    };
    assert_eq!(header("X-BatleHub-Package").as_deref(), Some("lodash"));
    assert_eq!(header("X-BatleHub-Version").as_deref(), Some("1.1.0"));
}

/// RFC 0008 §4.3: `import` verifies `manifest.sig` against
/// `air_gap.bundle_trusted_keys` **before reading a single blob**, then
/// writes each blob and its metadata row. This walks a bundle through that
/// door — signed, unsigned, tampered, and carried twice.
mod bundle {
    use super::*;
    use batlehub_core::services::bundle::{
        write_bundle, BundleEntry, BundleManifest, BUNDLE_VERSION,
    };
    use ed25519_dalek::{Signer, SigningKey};

    fn key() -> (SigningKey, String) {
        let signing = SigningKey::from_bytes(&[9u8; 32]);
        let public = hex::encode(signing.verifying_key().to_bytes());
        (signing, public)
    }

    fn manifest(entries: Vec<BundleEntry>) -> BundleManifest {
        BundleManifest {
            bundle_version: BUNDLE_VERSION,
            bundle_id: "bundle-1".into(),
            created_at: chrono::Utc::now(),
            source_plan: Some("mise-plan.json".into()),
            entries,
        }
    }

    fn entry(key: &str, bytes: &[u8]) -> BundleEntry {
        BundleEntry {
            kind: Default::default(),
            registry: REG.into(),
            key: key.into(),
            digest: batlehub_core::services::integrity::sha256_hex(bytes),
            size: bytes.len() as u64,
            package_name: Some("lodash".into()),
            version: Some("1.1.0".into()),
            verdict: Some("allowed".into()),
            reason_codes: vec![],
            verified_at: Some(chrono::Utc::now()),
            git_ref: None,
            facts: None,
        }
    }

    /// A bundle, signed by `signer`, carrying `bytes` under one key.
    fn build(signer: &SigningKey, entries: Vec<BundleEntry>, blobs: Vec<Vec<u8>>) -> Vec<u8> {
        let m = manifest(entries);
        let bytes = m.to_signed_bytes().unwrap();
        let sig = signer.sign(&bytes).to_bytes();
        let mut out = Vec::new();
        write_bundle(&mut out, &m, &sig, |digest| {
            blobs
                .iter()
                .find(|b| batlehub_core::services::integrity::sha256_hex(b) == digest)
                .cloned()
        })
        .unwrap();
        out
    }

    async fn post<S: TestService>(app: &S, body: Vec<u8>) -> actix_web::dev::ServiceResponse {
        call_service(
            app,
            TestRequest::post()
                .uri("/api/v1/admin/bundle/import")
                .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
                .insert_header(("Content-Type", "application/octet-stream"))
                .set_payload(body)
                .to_request(),
        )
        .await
    }

    /// The app's trusted key is the one the test signs with — and, like every
    /// other lab in this file, its registry client refuses to dial. Without
    /// that the fixture registry answers every coordinate, and "the import
    /// worked" and "the fixture served it anyway" are indistinguishable.
    async fn signed_lab(public: &str) -> impl TestService {
        signed_lab_with(public, None).await
    }

    async fn signed_lab_with(
        public: &str,
        verdicts: Option<Arc<dyn VerdictRepository>>,
    ) -> impl TestService {
        let parts = local_registry_app_parts(REG, "npm", RegistryMode::Proxy, None);
        {
            let mut hot = parts.proxy_svc.hot.write().await;
            let real = Arc::clone(hot.registries.get(REG).expect("the fixture built one"));
            hot.registries.insert(
                REG.to_owned(),
                Arc::new(OfflineRegistryClient::new(real, REG)) as Arc<dyn RegistryClient>,
            );
            hot.air_gap = AirGapPolicy {
                enabled: true,
                record_misses: true,
                miss_retention_days: 90,
                bundle_trusted_keys: vec![public.to_owned()],
                synthesise_listings: false,
            };
            hot.verdicts = verdicts;
        }
        build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await
    }

    #[actix_web::test]
    async fn a_signed_bundle_is_imported_and_carrying_it_twice_writes_once() {
        let (signing, public) = key();
        let app = signed_lab(&public).await;
        let bytes = b"the artifact".to_vec();
        let body = build(
            &signing,
            vec![entry("npm-mirror/lodash/1.1.0/lodash.tgz", &bytes)],
            vec![bytes.clone()],
        );

        let resp = post(&app, body.clone()).await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert_eq!(v["imported"], 1, "{v}");
        assert_eq!(v["rejected"], 0);
        assert_eq!(v["signer_key"], public);
        assert_eq!(v["already_imported"], false);

        // The same bundle again: an import is idempotent by id.
        let resp = post(&app, body).await;
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert_eq!(v["already_imported"], true);
        assert_eq!(v["imported"], 0);

        // And the history says so.
        let v = get_json(&app, "/api/v1/admin/bundle").await;
        assert_eq!(v["items"][0]["bundle_id"], "bundle-1");
        assert_eq!(v["items"][0]["blobs"], 1);
    }

    /// [`signed_lab_with`] for another registry kind, with listings
    /// synthesised — the disconnected instance of RFC 0008-bis.
    async fn signed_lab_of(public: &str, registry_type: &str) -> impl TestService {
        let parts = local_registry_app_parts_with_artifact_meta(
            REG,
            registry_type,
            RegistryMode::Proxy,
            None,
            None,
            InMemoryArtifactMetaRepository::arc(),
        );
        {
            let mut hot = parts.proxy_svc.hot.write().await;
            let real = Arc::clone(hot.registries.get(REG).expect("the fixture built one"));
            hot.registries.insert(
                REG.to_owned(),
                Arc::new(OfflineRegistryClient::new(real, REG)) as Arc<dyn RegistryClient>,
            );
            hot.air_gap = AirGapPolicy {
                enabled: true,
                record_misses: true,
                miss_retention_days: 90,
                bundle_trusted_keys: vec![public.to_owned()],
                synthesise_listings: true,
            };
            hot.policies.insert(
                REG.to_owned(),
                Arc::new(RegistryPolicy {
                    metadata_ttl: None,
                    firewall_only: false,
                    serve_stale_metadata: false,
                    artifact_ttl: None,
                    rules: vec![],
                }),
            );
        }
        build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await
    }

    /// RFC 0058 §6.7, §14 q9: a `huggingface` registry is not carried by a
    /// bundle yet, and an entry naming one is refused **by name** — not
    /// written as bytes the disconnected side would hold and never serve.
    #[actix_web::test]
    async fn a_huggingface_registry_is_refused_by_name_in_a_bundle() {
        let (signing, public) = key();
        let app = signed_lab_of(&public, "huggingface").await;
        let bytes = b"{\"model_type\":\"bert\"}".to_vec();
        let mut hf = entry(
            &format!("{REG}/acme/tiny/0123456789abcdef0123456789abcdef01234567/config.json"),
            &bytes,
        );
        hf.package_name = Some("acme/tiny".into());
        hf.version = Some("0123456789abcdef0123456789abcdef01234567".into());
        let resp = post(&app, build(&signing, vec![hf], vec![bytes])).await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert_eq!(v["imported"], 0, "{v}");
        assert_eq!(v["rejected"], 1, "{v}");
        let why = v["rejections"][0].as_str().unwrap_or_default();
        assert!(
            why.contains(&format!("registry '{REG}' is a huggingface registry")),
            "{why}"
        );
    }

    /// RFC 0008-bis §13.7: a provider crosses the gap as three artifacts —
    /// the archive, its checksum list and the list's signature — plus the
    /// facts the export read off the connected side's download document.
    /// The disconnected instance then composes the listing and the download
    /// document Terraform installs through, with the publisher's keys and
    /// the archive's file name from the list, and signs nothing itself.
    #[actix_web::test]
    async fn an_imported_provider_gets_its_listing_and_a_download_document_it_can_verify() {
        let (signing, public) = key();
        let app = signed_lab_of(&public, "terraform").await;
        let archive = b"PK the provider".to_vec();
        let digest = batlehub_core::services::integrity::sha256_hex(&archive);
        let list = format!(
            "{digest}  terraform-provider-null_3.2.2_linux_amd64.zip\n{}  terraform-provider-null_3.2.2_darwin_arm64.zip\n",
            "0".repeat(64)
        )
        .into_bytes();
        let sig = b"-----BEGIN PGP SIGNATURE-----".to_vec();
        let provider = |key: &str, bytes: &[u8]| BundleEntry {
            kind: Default::default(),
            package_name: Some("providers/hashicorp/null".into()),
            version: Some("3.2.2".into()),
            ..entry(key, bytes)
        };
        let mut with_facts = provider(
            &format!("{REG}/providers/hashicorp/null/3.2.2/linux/amd64"),
            &archive,
        );
        with_facts.facts = Some(serde_json::json!({ "terraform": {
            "protocols": ["5.0"],
            "signing_keys": { "gpg_public_keys": [{ "key_id": "34365D9472D7468F", "ascii_armor": "-----BEGIN PGP PUBLIC KEY BLOCK-----" }] },
        } }));
        let body = build(
            &signing,
            vec![
                with_facts,
                provider(
                    &format!("{REG}/providers/hashicorp/null/3.2.2/shasums"),
                    &list,
                ),
                provider(
                    &format!("{REG}/providers/hashicorp/null/3.2.2/shasums.sig"),
                    &sig,
                ),
            ],
            vec![archive.clone(), list.clone(), sig.clone()],
        );
        let resp = post(&app, body).await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert_eq!(v["imported"], 3, "{v}");
        assert_eq!(v["rejected"], 0, "{v}");

        // The listing: one version, its platform, its protocols.
        let resp = get(
            &app,
            &format!("/proxy/{REG}/v1/providers/hashicorp/null/versions"),
        )
        .await;
        assert_eq!(resp.status(), 200);
        assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
        let listing = body_of(resp).await;
        assert_eq!(listing["versions"][0]["version"], "3.2.2");
        assert_eq!(
            listing["versions"][0]["protocols"],
            serde_json::json!(["5.0"])
        );
        assert_eq!(listing["versions"][0]["platforms"][0]["os"], "linux");

        // The download document: the archive's digest and its name in the
        // list, the three URLs on this host, the publisher's keys.
        let resp = get(
            &app,
            &format!("/proxy/{REG}/v1/providers/hashicorp/null/3.2.2/download/linux/amd64"),
        )
        .await;
        assert_eq!(resp.status(), 200);
        assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
        let doc = body_of(resp).await;
        assert_eq!(doc["shasum"], digest);
        assert_eq!(
            doc["filename"],
            "terraform-provider-null_3.2.2_linux_amd64.zip"
        );
        assert_eq!(doc["os"], "linux");
        assert_eq!(doc["arch"], "amd64");
        assert_eq!(doc["protocols"], serde_json::json!(["5.0"]));
        assert_eq!(
            doc["signing_keys"]["gpg_public_keys"][0]["key_id"],
            "34365D9472D7468F"
        );
        for (field, tail) in [
            ("download_url", "/3.2.2/artifact/linux/amd64"),
            ("shasums_url", "/3.2.2/shasums"),
            ("shasums_signature_url", "/3.2.2/shasums.sig"),
        ] {
            let url = doc[field].as_str().unwrap_or_default();
            assert!(
                url.contains(&format!("/proxy/{REG}/v1/providers/hashicorp/null{tail}")),
                "{field} = {url}"
            );
        }

        // And the three the document names are served, bytes intact.
        for (tail, bytes) in [
            ("artifact/linux/amd64", &archive),
            ("shasums", &list),
            ("shasums.sig", &sig),
        ] {
            let resp = get(
                &app,
                &format!("/proxy/{REG}/v1/providers/hashicorp/null/3.2.2/{tail}"),
            )
            .await;
            assert_eq!(resp.status(), 200, "{tail}");
            let served = actix_web::test::read_body(resp).await;
            assert_eq!(&served[..], &bytes[..], "{tail}");
        }

        // A platform the bundle did not carry is the `503` of RFC 0008.
        let resp = get(
            &app,
            &format!("/proxy/{REG}/v1/providers/hashicorp/null/3.2.2/download/darwin/arm64"),
        )
        .await;
        assert_eq!(resp.status(), 503);
    }

    /// A provider archive without its checksum list and signature is
    /// listed by nothing: Terraform would fetch the document, then the
    /// list, and refuse — so the document is not composed.
    #[actix_web::test]
    async fn a_provider_archive_alone_gets_no_download_document() {
        let (signing, public) = key();
        let app = signed_lab_of(&public, "terraform").await;
        let archive = b"PK the provider".to_vec();
        let mut alone = entry(
            &format!("{REG}/providers/hashicorp/null/3.2.2/linux/amd64"),
            &archive,
        );
        alone.package_name = Some("providers/hashicorp/null".into());
        alone.version = Some("3.2.2".into());
        let resp = post(&app, build(&signing, vec![alone], vec![archive])).await;
        assert_eq!(resp.status(), 200);

        let resp = get(
            &app,
            &format!("/proxy/{REG}/v1/providers/hashicorp/null/versions"),
        )
        .await;
        assert_eq!(resp.status(), 200, "the version is held, so it is listed");
        let resp = get(
            &app,
            &format!("/proxy/{REG}/v1/providers/hashicorp/null/3.2.2/download/linux/amd64"),
        )
        .await;
        assert_eq!(resp.status(), 503);
    }

    #[actix_web::test]
    async fn a_bundle_signed_by_an_untrusted_key_is_refused_before_any_blob() {
        let (signing, _) = key();
        // The instance trusts a different key.
        let app = signed_lab(&"b".repeat(64)).await;
        let bytes = b"payload".to_vec();
        let body = build(
            &signing,
            vec![entry("npm-mirror/lodash/1.1.0/lodash.tgz", &bytes)],
            vec![bytes],
        );
        let resp = post(&app, body).await;
        assert_eq!(resp.status(), 403);
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert!(v["message"].as_str().unwrap().contains("signature"), "{v}");
        // Nothing was recorded, because nothing was read.
        let v = get_json(&app, "/api/v1/admin/bundle").await;
        assert_eq!(v["items"].as_array().unwrap().len(), 0);
    }

    #[actix_web::test]
    async fn a_tampered_manifest_no_longer_verifies() {
        let (signing, public) = key();
        let app = signed_lab(&public).await;
        let bytes = b"payload".to_vec();
        let mut body = build(
            &signing,
            vec![entry("npm-mirror/lodash/1.1.0/lodash.tgz", &bytes)],
            vec![bytes],
        );
        // Flip a byte inside the manifest's JSON. The tar's own checksum is
        // not a signature, so the container still parses — which is exactly
        // the case the signature exists for.
        let needle = b"bundle-1";
        let at = body
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("the id is in the manifest");
        body[at] = b'X';
        let resp = post(&app, body).await;
        assert_eq!(resp.status(), 403);
    }

    /// A bundle names storage keys, and a bundle that could name *any* key
    /// would be a way to plant content anywhere. The manifest's own
    /// validation refuses it before the importer sees it.
    #[actix_web::test]
    async fn a_key_that_escapes_the_store_is_refused() {
        let (signing, public) = key();
        let app = signed_lab(&public).await;
        let bytes = b"payload".to_vec();
        let body = build(
            &signing,
            vec![entry("../../etc/cron.d/root", &bytes)],
            vec![bytes],
        );
        let resp = post(&app, body).await;
        assert_eq!(resp.status(), 400);
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert!(
            v["message"].as_str().unwrap().contains("storage key"),
            "{v}"
        );
    }

    /// RFC 0029 §6.11 through the real door: a chart archive and its `.prov`
    /// carried with no facts, so the index entry can only come from the
    /// archive's own `Chart.yaml`, read at import. Without it the entry has
    /// no `apiVersion`, and `helm` drops it from the index as invalid.
    #[actix_web::test]
    async fn an_imported_chart_gets_an_index_entry_from_its_own_chart_yaml() {
        let (signing, public) = key();
        let app = signed_lab_of(&public, "helm").await;
        let chart = {
            let yaml = "apiVersion: v2\nname: demo\nversion: 1.2.0\nappVersion: \"2.0\"\n\
                        description: a carried chart\ntype: application\n";
            let mut tar = tar::Builder::new(Vec::new());
            for (path, body) in [("demo/Chart.yaml", yaml), ("demo/values.yaml", "a: 1\n")] {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, path, body.as_bytes()).unwrap();
            }
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            std::io::Write::write_all(&mut gz, &tar.into_inner().unwrap()).unwrap();
            gz.finish().unwrap()
        };
        let prov = b"-----BEGIN PGP SIGNED MESSAGE-----\n".to_vec();
        let file = |key: &str, bytes: &[u8]| BundleEntry {
            kind: Default::default(),
            package_name: Some("demo".into()),
            version: Some("1.2.0".into()),
            ..entry(key, bytes)
        };
        let body = build(
            &signing,
            vec![
                file(&format!("{REG}/demo/1.2.0/chart"), &chart),
                file(&format!("{REG}/demo/1.2.0/prov"), &prov),
            ],
            vec![chart.clone(), prov.clone()],
        );
        let resp = post(&app, body).await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert_eq!(v["imported"], 2, "{v}");

        let resp = get(&app, &format!("/proxy/{REG}/helm/index.yaml")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
        let text = String::from_utf8(actix_web::test::read_body(resp).await.to_vec()).unwrap();
        let index = batlehub_core::services::protocols::helm::parse_index(&text).unwrap();
        let entries = index["entries"]["demo"].as_array().expect("demo is listed");
        assert_eq!(
            entries.len(),
            1,
            "the .prov is a file of 1.2.0, not a version: {text}"
        );
        let e = &entries[0];
        assert_eq!(
            e["apiVersion"], "v2",
            "helm skips an entry without it: {text}"
        );
        assert_eq!(e["appVersion"], "2.0");
        assert_eq!(e["description"], "a carried chart");
        assert_eq!(e["type"], "application");
        assert_eq!(
            e["digest"],
            batlehub_core::services::integrity::sha256_hex(&chart)
        );

        for (file, bytes) in [("demo-1.2.0.tgz", &chart), ("demo-1.2.0.tgz.prov", &prov)] {
            let resp = get(&app, &format!("/proxy/{REG}/helm/charts/{file}")).await;
            assert_eq!(resp.status(), 200, "{file}");
            assert_eq!(
                &actix_web::test::read_body(resp).await[..],
                &bytes[..],
                "{file}"
            );
        }
    }

    /// An entry naming a registry this instance does not have is rejected
    /// per entry, and the rest of the bundle still lands.
    #[actix_web::test]
    async fn an_entry_for_an_unknown_registry_is_rejected_without_failing_the_import() {
        let (signing, public) = key();
        let app = signed_lab(&public).await;
        let good = b"good".to_vec();
        let orphan = b"orphan".to_vec();
        let mut stray = entry("elsewhere/pkg/1.0/x.tgz", &orphan);
        stray.registry = "no-such-registry".into();
        let body = build(
            &signing,
            vec![entry("npm-mirror/lodash/1.1.0/lodash.tgz", &good), stray],
            vec![good, orphan],
        );
        let resp = post(&app, body).await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert_eq!(v["imported"], 1);
        assert_eq!(v["rejected"], 1);
        assert!(
            v["rejections"][0]
                .as_str()
                .unwrap()
                .contains("no registry named"),
            "{v}"
        );
    }

    #[actix_web::test]
    async fn an_entry_whose_blob_is_missing_is_rejected_rather_than_written_empty() {
        let (signing, public) = key();
        let app = signed_lab(&public).await;
        let bytes = b"never carried".to_vec();
        // The manifest names it; no blob is written for it.
        let body = build(
            &signing,
            vec![entry("npm-mirror/lodash/1.1.0/lodash.tgz", &bytes)],
            vec![],
        );
        let resp = post(&app, body).await;
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert_eq!(v["imported"], 0);
        assert_eq!(v["rejected"], 1);
        assert!(
            v["rejections"][0].as_str().unwrap().contains("no blob"),
            "{v}"
        );
    }

    /// The round trip the whole design is for: bytes go in through the
    /// import door and come back out of the read path.
    ///
    /// It is the only test that can catch a wrong key, and a wrong key is
    /// easy to write: a storage key is a function of the **route**, not of
    /// the URL a client started from. npm's tarball lives under
    /// `…/{name}/{version}/tarball`, and a bundle naming
    /// `…/{name}/{version}/lodash.tgz` — the file name, which is what a
    /// download URL ends in — imports cleanly, reports one blob written, and
    /// serves `503` forever.
    #[actix_web::test]
    async fn an_imported_artifact_is_served_from_the_key_the_read_path_reads() {
        let (signing, public) = key();
        let app = signed_lab(&public).await;
        let bytes = b"the tarball, carried across".to_vec();
        let body = build(
            &signing,
            vec![entry("npm-mirror/lodash/1.1.0/tarball", &bytes)],
            vec![bytes.clone()],
        );
        assert_eq!(post(&app, body).await.status(), 200);

        let resp = call_service(&app, admin_get(&tarball("1.1.0"))).await;
        assert_eq!(
            resp.status(),
            200,
            "an instance that will not dial serves what the bundle gave it"
        );
        assert_eq!(
            actix_web::test::read_body(resp).await.as_ref(),
            bytes.as_slice()
        );

        // And a coordinate the bundle did not carry is still a miss.
        let resp = call_service(&app, admin_get(&tarball("9.9.9"))).await;
        assert_eq!(resp.status(), 503);

        // The registry is no longer reported as holding nothing — the pair of
        // `a_registry_with_nothing_in_it_is_named_rather_than_left_to_be_deduced`,
        // and the reason that report has to be recomputed rather than taken
        // once at boot.
        let v = get_json(&app, "/api/v1/admin/air-gap/missing").await;
        assert!(
            v["empty_registries"]
                .as_array()
                .map(|a| a.is_empty())
                .unwrap_or(true),
            "an imported registry is not empty: {v}"
        );
    }

    /// RFC 0008 §13 decision 4: without the verdict the bundle carries, an
    /// imported artifact is `SCAN_PENDING` on a registry with `[security]` —
    /// fail-closed, so the instance refuses everything it just imported.
    #[actix_web::test]
    async fn the_verdict_travels_with_the_bytes() {
        let (signing, public) = key();
        let verdicts = batlehub_adapters::in_memory::InMemoryVerdictRepository::new();
        let app = signed_lab_with(
            &public,
            Some(Arc::clone(&verdicts) as Arc<dyn VerdictRepository>),
        )
        .await;

        let bytes = b"judged on the connected side".to_vec();
        let mut e = entry("npm-mirror/lodash/1.1.0/tarball", &bytes);
        e.package_name = Some("lodash".into());
        e.verdict = Some("allowed".into());
        e.reason_codes = vec![];
        let body = build(&signing, vec![e], vec![bytes]);
        assert_eq!(post(&app, body).await.status(), 200);

        let stored = verdicts
            .get(&PackageId::new(REG, "lodash", "1.1.0"))
            .await
            .unwrap()
            .expect("the verdict crossed with the bytes");
        assert_eq!(stored.state.as_str(), "allowed");
        assert!(
            stored.policy_ref.starts_with("bundle:"),
            "it says where the judgement came from, and never claims to be a local check: {}",
            stored.policy_ref
        );
    }

    /// A bundle is signed by whoever holds the key, and a signer who could
    /// write `denied` into this instance's verdict table could refuse any
    /// package on it. Only a *served* judgement crosses.
    #[actix_web::test]
    async fn a_bundle_cannot_plant_a_refusal() {
        let (signing, public) = key();
        let verdicts = batlehub_adapters::in_memory::InMemoryVerdictRepository::new();
        let app = signed_lab_with(
            &public,
            Some(Arc::clone(&verdicts) as Arc<dyn VerdictRepository>),
        )
        .await;

        let bytes = b"payload".to_vec();
        let mut e = entry("npm-mirror/lodash/1.1.0/tarball", &bytes);
        e.package_name = Some("lodash".into());
        e.verdict = Some("denied".into());
        let body = build(&signing, vec![e], vec![bytes]);
        assert_eq!(post(&app, body).await.status(), 200);
        assert!(
            verdicts
                .get(&PackageId::new(REG, "lodash", "1.1.0"))
                .await
                .unwrap()
                .is_none(),
            "a bundle may carry evidence that something was allowed, never an order to refuse"
        );
    }

    /// RFC 0008 §13.3. A forge resolves a ref *before* it fetches anything,
    /// and a disconnected instance has no forge to ask — so without the
    /// `ref → commit` row the bundle carries, a forge registry answers `503`
    /// to every coordinate in the bundle it just accepted.
    #[actix_web::test]
    async fn a_ref_resolution_crosses_the_gap_with_the_bytes() {
        let (signing, public) = key();
        let parts = local_registry_app_parts(REG, "npm", RegistryMode::Proxy, None);
        let refs = batlehub_adapters::in_memory::InMemoryRefResolutionRepository::new();
        {
            let mut hot = parts.proxy_svc.hot.write().await;
            hot.air_gap = AirGapPolicy {
                enabled: true,
                record_misses: true,
                miss_retention_days: 90,
                bundle_trusted_keys: vec![public.clone()],
                synthesise_listings: false,
            };
            hot.ref_resolutions =
                Some(Arc::clone(&refs) as Arc<dyn batlehub_core::ports::RefResolutionRepository>);
        }
        let app =
            build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;

        let bytes = b"the tag's bytes".to_vec();
        let mut e = entry("npm-mirror/cli/cli/v2.60.0/filename/gh.tar.gz", &bytes);
        e.git_ref = Some(batlehub_core::services::bundle::BundleRef {
            owner_repo: "cli/cli".into(),
            git_ref: "v2.60.0".into(),
            kind: "tag".into(),
            sha: "a".repeat(40),
        });
        let body = build(&signing, vec![e], vec![bytes]);
        assert_eq!(post(&app, body).await.status(), 200);

        let stored = batlehub_core::ports::RefResolutionRepository::get(
            refs.as_ref(),
            REG,
            "cli/cli",
            "v2.60.0",
        )
        .await
        .unwrap()
        .expect("the resolution crossed with the bytes");
        assert_eq!(stored.sha, "a".repeat(40));
        assert_eq!(stored.kind.as_str(), "tag");
    }

    #[actix_web::test]
    async fn importing_needs_a_system_verb() {
        let (signing, public) = key();
        let app = signed_lab(&public).await;
        let bytes = b"payload".to_vec();
        let body = build(
            &signing,
            vec![entry("npm-mirror/lodash/1.1.0/lodash.tgz", &bytes)],
            vec![bytes],
        );
        let resp = call_service(
            &app,
            TestRequest::post()
                .uri("/api/v1/admin/bundle/import")
                .insert_header(("Authorization", bearer(USER_TOKEN)))
                .set_payload(body)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), 403);
    }
}

// ── RFC 0008-bis: listings synthesised from the held set ─────────────────────
//
// The disconnected instance holds versions a bundle brought and no document
// for any package. Phase 0 measured what npm, pip and mise do with the `503`
// that follows (retry it; never ask for the artifact they could have had).
// These are the answer: a listing composed from the held set, in the
// registry's own shape, through the same filters a fetched one goes through,
// and marked as what it is.

use batlehub_adapters::in_memory::InMemoryArtifactMetaRepository;
use batlehub_core::entities::PackageMetadata;
use batlehub_core::ports::{ArtifactCacheMeta, ArtifactMetaRecord, CacheEntry};

/// A disconnected app of one registry holding what `held` names, each
/// `(package, version, artifact suffix)` as a bundle import leaves it: the
/// bytes, the artifact-meta row and the `meta:` entry with the digest. The
/// suffix is the one the route files the bytes under — npm's `tarball`, a
/// PyPI filename, a forge `filename/<asset>` — because a key is a function
/// of the route (RFC 0008 §14.1) and the join reads it back off the key.
async fn holding_lab(
    registry_type: &str,
    synthesise: bool,
    held: &[(&str, &str, Option<&str>)],
) -> (impl TestService, Lab) {
    let with_extra: Vec<(&str, &str, Option<&str>, serde_json::Value)> = held
        .iter()
        .map(|(n, v, a)| (*n, *v, *a, serde_json::Value::Null))
        .collect();
    holding_lab_extra(registry_type, synthesise, &with_extra).await
}

/// [`holding_lab`] with the `meta:` entry's `extra` per row — what the
/// import files there from the bytes (a crate's index facts, §13.4).
async fn holding_lab_extra(
    registry_type: &str,
    synthesise: bool,
    held: &[(&str, &str, Option<&str>, serde_json::Value)],
) -> (impl TestService, Lab) {
    let meta = InMemoryArtifactMetaRepository::arc();
    let parts = local_registry_app_parts_with_artifact_meta(
        REG,
        registry_type,
        RegistryMode::Proxy,
        None,
        None,
        meta.clone(),
    );
    let misses = InMemoryMissRecorder::new();
    let repo = Arc::clone(&parts.proxy_svc.repo);
    for (i, (name, version, artifact, extra)) in held.iter().enumerate() {
        let key = match artifact {
            Some(a) => format!("{REG}/{name}/{version}/{a}"),
            None => format!("{REG}/{name}/{version}"),
        };
        let digest = format!("{:02x}", i).repeat(32);
        // The bytes too, so a listed version is served by the next request —
        // the invariant the whole design rests on.
        parts
            .proxy_svc
            .storage
            .store(
                &format!("artifact:{key}"),
                bytes::Bytes::from_static(b"held bytes"),
                Default::default(),
            )
            .await
            .unwrap();
        meta.record_artifact(ArtifactMetaRecord {
            key: &format!("artifact:{key}"),
            registry: REG,
            package_name: name,
            version,
            size: Some(1000 + i as u64),
            checksum: Some(&digest),
        })
        .await
        .unwrap();
        parts
            .proxy_svc
            .cache
            .set(
                &format!("meta:{key}"),
                CacheEntry {
                    metadata: PackageMetadata {
                        id: PackageId::new(REG, *name, *version),
                        published_at: None,
                        download_url: None,
                        checksum: Some(digest),
                        is_signed: None,
                        extra: extra.clone(),
                        cache_control: None,
                    },
                    cached_at: chrono::Utc::now(),
                    expires_at: None,
                },
                None,
            )
            .await
            .unwrap();
    }
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        let real = Arc::clone(hot.registries.get(REG).expect("the fixture built one"));
        hot.registries.insert(
            REG.to_owned(),
            Arc::new(OfflineRegistryClient::new(real, REG)) as Arc<dyn RegistryClient>,
        );
        hot.air_gap = AirGapPolicy {
            enabled: true,
            record_misses: true,
            miss_retention_days: 90,
            bundle_trusted_keys: vec!["a".repeat(64)],
            synthesise_listings: synthesise,
        };
        hot.miss_recorder = Some(Arc::clone(&misses) as Arc<dyn MissRecorder>);
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                // The imported entries never expire on a disconnected instance (RFC
                // 0008 §14.2); a zero TTL here would send every resolve to the
                // offline client and refuse the very bytes the listing named.
                metadata_ttl: None,
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![Box::new(BlockListRule::new(Arc::clone(&repo)))],
            }),
        );
    }
    // The cargo index route refuses a registry with no sparse index to
    // proxy before it reaches the document path; the disconnected instance
    // has one configured and never dials it.
    let indexes = if registry_type == "cargo" {
        batlehub_web::CargoIndexMap::new(std::collections::HashMap::from([(
            REG.to_owned(),
            batlehub_web::CargoIndexProxy {
                http: reqwest::Client::new(),
                index_url: "http://index.invalid".to_owned(),
            },
        )]))
    } else {
        batlehub_web::CargoIndexMap::default()
    };
    let app = build_local_registry_app(parts, indexes, None).await;
    (app, Lab { misses, repo })
}

fn header<'a>(resp: &'a actix_web::dev::ServiceResponse, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

async fn document_misses(lab: &Lab) -> Vec<String> {
    lab.misses
        .list(&MissFilter {
            kind: Some(MissKind::Document),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.storage_key)
        .collect()
}

#[actix_web::test]
async fn a_held_npm_package_gets_a_packument_composed_from_its_held_versions() {
    let (app, lab) = holding_lab(
        "npm",
        true,
        &[
            ("lodash", "1.0.0", Some("tarball")),
            ("lodash", "1.2.0", Some("tarball")),
        ],
    )
    .await;
    let resp = get(&app, &format!("/proxy/{REG}/lodash")).await;
    assert_eq!(resp.status(), 200, "a held package's listing is answered");
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    assert_eq!(header(&resp, "X-BatleHub-Listing-Held"), Some("2"));
    let body = body_of(resp).await;
    assert_eq!(body["name"], "lodash");
    assert_eq!(
        body["dist-tags"]["latest"], "1.2.0",
        "the pointer is the highest held"
    );
    let versions = body["versions"].as_object().unwrap();
    assert_eq!(versions.len(), 2, "{body}");
    let tarball_url = versions["1.2.0"]["dist"]["tarball"].as_str().unwrap();
    assert!(
        tarball_url.ends_with(&format!("/proxy/{REG}/lodash/1.2.0/tarball")),
        "the tarball URL points at this proxy: {tarball_url}"
    );
    assert!(versions["1.2.0"]["dist"]["integrity"]
        .as_str()
        .unwrap()
        .starts_with("sha256-"));
    assert!(
        document_misses(&lab).await.is_empty(),
        "an answered listing is not a miss"
    );
    // Every version the listing named is served by the next request (§5.1).
    let resp = get(&app, &tarball("1.2.0")).await;
    let status = resp.status();
    let body = actix_web::test::read_body(resp).await;
    assert_eq!(
        status,
        200,
        "a listed version is a served version: {}",
        String::from_utf8_lossy(&body)
    );
}

#[actix_web::test]
async fn a_synthesised_listing_goes_through_the_block_list_like_a_fetched_one() {
    let (app, lab) = holding_lab(
        "npm",
        true,
        &[
            ("lodash", "1.0.0", Some("tarball")),
            ("lodash", "1.2.0", Some("tarball")),
        ],
    )
    .await;
    lab.repo
        .set_status(
            &PackageId::new(REG, "lodash", "1.2.0"),
            PackageStatus::Blocked {
                reason: "known bad".into(),
                blocked_by: "admin".into(),
                blocked_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
    let resp = get(&app, &format!("/proxy/{REG}/lodash")).await;
    assert_eq!(resp.status(), 200);
    let body = body_of(resp).await;
    let versions = body["versions"].as_object().unwrap();
    assert!(
        !versions.contains_key("1.2.0"),
        "a blocked held version is not listed: {body}"
    );
    assert_eq!(
        body["dist-tags"]["latest"], "1.0.0",
        "and the pointer moves with it"
    );
}

#[actix_web::test]
async fn an_unheld_package_is_still_the_503_and_the_recorded_miss() {
    let (app, lab) = holding_lab("npm", true, &[("lodash", "1.0.0", Some("tarball"))]).await;
    let resp = get(&app, &format!("/proxy/{REG}/left-pad")).await;
    assert_eq!(resp.status(), 503, "nothing held, nothing composed");
    assert!(header(&resp, "X-BatleHub-Listing").is_none());
    let misses = document_misses(&lab).await;
    assert!(
        misses.iter().any(|k| k.contains("left-pad")),
        "the miss is recorded for the next bundle: {misses:?}"
    );
}

#[actix_web::test]
async fn synthesis_turned_off_is_rfc_0008s_refusal() {
    let (app, lab) = holding_lab("npm", false, &[("lodash", "1.0.0", Some("tarball"))]).await;
    let resp = get(&app, &format!("/proxy/{REG}/lodash")).await;
    assert_eq!(resp.status(), 503);
    assert!(!document_misses(&lab).await.is_empty());
    // The artifact itself is unaffected either way: held is held.
    let resp = get(&app, &tarball("1.0.0")).await;
    assert_eq!(
        resp.status(),
        200,
        "the held tarball is served whatever the listing does"
    );
}

#[actix_web::test]
async fn a_held_pypi_package_gets_the_json_simple_page_and_the_html_one() {
    let (app, _lab) = holding_lab(
        "pypi",
        true,
        &[
            ("six", "1.17.0", Some("six-1.17.0-py2.py3-none-any.whl")),
            ("six", "1.17.0", Some("six-1.17.0.tar.gz")),
        ],
    )
    .await;
    let req = TestRequest::get()
        .uri(&format!("/proxy/{REG}/simple/six/"))
        .insert_header(("Authorization", "Bearer admin-token"))
        .insert_header((
            "Accept",
            "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.1",
        ))
        .to_request();
    let resp = call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    assert!(header(&resp, "content-type")
        .unwrap()
        .starts_with("application/vnd.pypi.simple.v1+json"));
    let body = body_of(resp).await;
    let files = body["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{body}");
    let wheel = files
        .iter()
        .find(|f| f["filename"] == "six-1.17.0-py2.py3-none-any.whl")
        .unwrap();
    let url = wheel["url"].as_str().unwrap();
    assert!(
        url.contains(&format!(
            "/proxy/{REG}/packages/six-1.17.0-py2.py3-none-any.whl#sha256="
        )),
        "{url}"
    );
    assert_eq!(wheel["hashes"]["sha256"], "00".repeat(32));

    // The PEP 503 HTML page too (phase 3), for a pip that does not negotiate.
    let resp = get(&app, &format!("/proxy/{REG}/simple/six/")).await;
    assert_eq!(resp.status(), 200);
    assert!(header(&resp, "content-type")
        .unwrap()
        .starts_with("text/html"));
}

#[actix_web::test]
async fn a_forge_answers_the_release_listing_and_the_release_by_tag_from_held_assets() {
    let (app, lab) = holding_lab(
        "github",
        true,
        &[
            (
                "cli/cli",
                "v2.60.0",
                Some("filename/gh_2.60.0_linux_amd64.tar.gz"),
            ),
            (
                "cli/cli",
                "v2.60.0",
                Some("filename/gh_2.60.0_macOS_arm64.zip"),
            ),
            (
                "cli/cli",
                "v2.59.0",
                Some("filename/gh_2.59.0_linux_amd64.tar.gz"),
            ),
        ],
    )
    .await;

    // The listing: one release per held tag, newest first.
    let resp = get(&app, &format!("/proxy/{REG}/cli/cli/releases")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = body_of(resp).await;
    let releases = body.as_array().unwrap();
    assert_eq!(releases.len(), 2, "{body}");
    assert_eq!(releases[0]["tag_name"], "v2.60.0");
    assert_eq!(releases[0]["assets"].as_array().unwrap().len(), 2);

    // The release by tag — what a pinned `mise install` asks for first —
    // with every download link pointing home.
    let resp = get(&app, &format!("/proxy/{REG}/cli/cli/releases/tags/v2.60.0")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    assert_eq!(header(&resp, "X-BatleHub-Listing-Held"), Some("2"));
    let body = body_of(resp).await;
    assert_eq!(body["tag_name"], "v2.60.0");
    let url = body["assets"][0]["browser_download_url"].as_str().unwrap();
    assert!(
        url.contains(&format!(
            "/proxy/{REG}/cli/cli/releases/download/v2.60.0/gh_2.60.0_"
        )),
        "{url}"
    );
    assert_eq!(
        body["assets"][0]["url"], body["assets"][0]["browser_download_url"],
        "the API link mise reads points at the same held download, not at an asset id the instance cannot answer"
    );

    // A tag nothing is held for is the 503 of before, and a recorded miss —
    // filed as a *document* under the package, naming the tag it asked for
    // and the tags that were held (RFC 0008-bis §4.4).
    let resp = get(&app, &format!("/proxy/{REG}/cli/cli/releases/tags/v9.9.9")).await;
    assert_eq!(resp.status(), 503);
    let rows = lab.misses.list(&MissFilter::default()).await.unwrap();
    let row = rows
        .iter()
        .find(|m| m.storage_key == "cli/cli (release)")
        .unwrap_or_else(|| panic!("no document miss for the release by tag: {rows:?}"));
    assert_eq!(row.kind, MissKind::Document);
    assert_eq!(row.requested_version.as_deref(), Some("v9.9.9"));
    assert_eq!(row.held_versions, vec!["v2.60.0", "v2.59.0"]);
    assert!(
        !rows.iter().any(|m| m.kind == MissKind::Artifact),
        "the release by tag is not an artifact miss: {rows:?}"
    );

    // A blocked tag is a refusal, not a listing.
    lab.repo
        .set_status(
            &PackageId::new(REG, "cli/cli", "v2.59.0"),
            PackageStatus::Blocked {
                reason: "pulled".into(),
                blocked_by: "admin".into(),
                blocked_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
    let resp = get(&app, &format!("/proxy/{REG}/cli/cli/releases/tags/v2.59.0")).await;
    assert_eq!(
        resp.status(),
        403,
        "a block on the tag refuses its composed release"
    );
    let resp = get(&app, &format!("/proxy/{REG}/cli/cli/releases")).await;
    let body = body_of(resp).await;
    assert_eq!(
        body.as_array().unwrap().len(),
        1,
        "and drops it from the listing: {body}"
    );
}

#[actix_web::test]
async fn an_artifact_miss_under_synthesis_names_the_version_and_what_was_held() {
    let (app, lab) = holding_lab(
        "npm",
        true,
        &[
            ("lodash", "1.0.0", Some("tarball")),
            ("lodash", "1.2.0", Some("tarball")),
        ],
    )
    .await;
    // A client with a lock naming a version this instance does not hold.
    let resp = get(&app, &tarball("1.1.0")).await;
    assert_eq!(resp.status(), 503);
    let rows = lab
        .misses
        .list(&MissFilter {
            kind: Some(MissKind::Artifact),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].requested_version.as_deref(), Some("1.1.0"));
    assert_eq!(
        rows[0].held_versions,
        vec!["1.2.0", "1.0.0"],
        "what the synthesised packument had named, newest first"
    );
    // The admin listing carries both, so the CLI and the console can print
    // them without a second call.
    let resp = get(&app, "/api/v1/admin/air-gap/missing?kind=artifact").await;
    assert_eq!(resp.status(), 200);
    let body = body_of(resp).await;
    assert_eq!(body["items"][0]["requested_version"], "1.1.0");
    assert_eq!(
        body["items"][0]["held_versions"],
        serde_json::json!(["1.2.0", "1.0.0"])
    );
}

#[actix_web::test]
async fn without_synthesis_a_miss_names_its_version_but_no_held_set() {
    let (app, lab) = holding_lab("npm", false, &[("lodash", "1.0.0", Some("tarball"))]).await;
    let resp = get(&app, &tarball("1.1.0")).await;
    assert_eq!(resp.status(), 503);
    let rows = lab.misses.list(&MissFilter::default()).await.unwrap();
    let row = rows.iter().find(|m| m.kind == MissKind::Artifact).unwrap();
    assert_eq!(row.requested_version.as_deref(), Some("1.1.0"));
    assert!(
        row.held_versions.is_empty(),
        "the client saw no listing to compare with: {row:?}"
    );
}

// ── RFC 0008-bis phase 3: the remaining renderers, one route each ─────────────

#[actix_web::test]
async fn a_held_crate_gets_a_sparse_index_line_from_the_facts_the_import_filed() {
    let facts = serde_json::json!({ "cargo": { "deps": [], "features": {}, "links": null } });
    let (app, _lab) = holding_lab_extra(
        "cargo",
        true,
        &[("unicode-xid", "0.2.5", Some("dl"), facts)],
    )
    .await;
    let resp = get(&app, &format!("/proxy/{REG}/registry/un/ic/unicode-xid")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = actix_web::test::read_body(resp).await;
    let line: serde_json::Value = serde_json::from_slice(body.trim_ascii_end()).unwrap();
    assert_eq!(line["name"], "unicode-xid");
    assert_eq!(line["vers"], "0.2.5");
    assert_eq!(line["yanked"], false);
    assert_eq!(line["cksum"], "00".repeat(32));
}

#[actix_web::test]
async fn a_held_crate_without_facts_is_not_listed() {
    let (app, lab) = holding_lab("cargo", true, &[("unicode-xid", "0.2.5", Some("dl"))]).await;
    let resp = get(&app, &format!("/proxy/{REG}/registry/un/ic/unicode-xid")).await;
    assert_eq!(
        resp.status(),
        503,
        "a line without its deps would be a lie cargo builds against"
    );
    assert!(!document_misses(&lab).await.is_empty());
}

#[actix_web::test]
async fn a_held_go_module_gets_its_list_latest_and_info() {
    let module = "github.com/google/uuid";
    let (app, lab) = holding_lab(
        "goproxy",
        true,
        &[
            (module, "v1.5.0", Some("zip")),
            (module, "v1.5.0", Some("mod")),
            (module, "v1.6.0", Some("zip")),
        ],
    )
    .await;
    let resp = get(&app, &format!("/proxy/{REG}/{module}/@v/list")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = actix_web::test::read_body(resp).await;
    assert_eq!(std::str::from_utf8(&body).unwrap(), "v1.5.0\nv1.6.0\n");

    let resp = get(&app, &format!("/proxy/{REG}/{module}/@latest")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(body_of(resp).await["Version"], "v1.6.0");

    let resp = get(&app, &format!("/proxy/{REG}/{module}/@v/v1.5.0.info")).await;
    assert_eq!(resp.status(), 200, "the .info is composed for a held zip");
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    assert_eq!(body_of(resp).await["Version"], "v1.5.0");

    let resp = get(&app, &format!("/proxy/{REG}/{module}/@v/v1.4.0.info")).await;
    assert_eq!(resp.status(), 503);
    let rows = lab.misses.list(&MissFilter::default()).await.unwrap();
    let row = rows
        .iter()
        .find(|m| m.storage_key == format!("{module} (info)"))
        .unwrap_or_else(|| {
            panic!("the unheld .info is a document miss naming its version: {rows:?}")
        });
    assert_eq!(row.kind, MissKind::Document);
    assert_eq!(row.requested_version.as_deref(), Some("v1.4.0"));
    assert_eq!(row.held_versions, vec!["v1.6.0", "v1.5.0"]);
}

#[actix_web::test]
async fn a_held_maven_artifact_gets_its_metadata_xml() {
    let (app, _lab) = holding_lab(
        "maven",
        true,
        &[
            (
                "org.apache.commons:commons-lang3",
                "3.12.0",
                Some("commons-lang3-3.12.0.jar"),
            ),
            (
                "org.apache.commons:commons-lang3",
                "3.12.0",
                Some("commons-lang3-3.12.0.pom"),
            ),
        ],
    )
    .await;
    let resp = get(
        &app,
        &format!("/proxy/{REG}/maven2/org/apache/commons/commons-lang3/maven-metadata.xml"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = actix_web::test::read_body(resp).await;
    let xml = std::str::from_utf8(&body).unwrap();
    assert!(xml.contains("<release>3.12.0</release>"), "{xml}");
    assert!(xml.contains("<version>3.12.0</version>"), "{xml}");

    // Maven asks for a checksum beside the document; a composed document
    // answers its own (RFC 0008-bis §13.5).
    let resp = get(
        &app,
        &format!("/proxy/{REG}/maven2/org/apache/commons/commons-lang3/maven-metadata.xml.sha1"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let sha1 = actix_web::test::read_body(resp).await;
    let expected = {
        use sha1::Digest as _;
        hex::encode(sha1::Sha1::digest(xml.as_bytes()))
    };
    assert_eq!(std::str::from_utf8(&sha1).unwrap(), expected);
    let resp = get(
        &app,
        &format!("/proxy/{REG}/maven2/org/apache/commons/commons-lang3/maven-metadata.xml.md5"),
    )
    .await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn a_held_nuget_package_gets_its_flat_index() {
    let (app, _lab) = holding_lab(
        "nuget",
        true,
        &[(
            "newtonsoft.json",
            "13.0.3",
            Some("newtonsoft.json.13.0.3.nupkg"),
        )],
    )
    .await;
    let resp = get(
        &app,
        &format!("/proxy/{REG}/nuget/v3/flat/newtonsoft.json/index.json"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    assert_eq!(
        body_of(resp).await["versions"],
        serde_json::json!(["13.0.3"])
    );
}

#[actix_web::test]
async fn a_held_gitlab_release_link_gets_the_listing_and_the_release_by_tag() {
    let (app, _lab) = holding_lab(
        "gitlab",
        true,
        &[("group/tool", "v2.0.0", Some("link/tool-linux-amd64"))],
    )
    .await;
    let resp = get(&app, &format!("/proxy/{REG}/group/tool/-/releases")).await;
    assert_eq!(resp.status(), 200);
    let body = body_of(resp).await;
    assert_eq!(body[0]["tag_name"], "v2.0.0");
    let url = body[0]["assets"]["links"][0]["url"].as_str().unwrap();
    assert!(
        url.ends_with("/group/tool/-/releases/v2.0.0/downloads/tool-linux-amd64"),
        "{url}"
    );
    let resp = get(&app, &format!("/proxy/{REG}/group/tool/-/releases/v2.0.0")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    assert_eq!(body_of(resp).await["tag_name"], "v2.0.0");
}

// ── RFC 0008-bis §13.6: the renderers that open the artifact at import ───────

#[actix_web::test]
async fn a_held_gem_gets_its_compact_index_from_the_gemspec_facts() {
    let facts = serde_json::json!({ "rubygems": { "platform": "ruby", "dependencies": [] } });
    let (app, lab) =
        holding_lab_extra("rubygems", true, &[("rake", "13.2.1", Some("gem"), facts)]).await;
    let resp = get(&app, &format!("/proxy/{REG}/info/rake")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let info = actix_web::test::read_body(resp).await;
    let info = std::str::from_utf8(&info).unwrap().to_owned();
    assert!(info.starts_with("---\n13.2.1 |checksum:"), "{info}");

    let resp = get(&app, &format!("/proxy/{REG}/versions")).await;
    assert_eq!(
        resp.status(),
        200,
        "the registry-wide document is composed from every held gem"
    );
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let versions = actix_web::test::read_body(resp).await;
    let versions = std::str::from_utf8(&versions).unwrap();
    let md5 = {
        use md5::Digest as _;
        hex::encode(md5::Md5::digest(info.as_bytes()))
    };
    assert!(
        versions.contains(&format!("rake 13.2.1 {md5}")),
        "{versions}"
    );

    let resp = get(&app, &format!("/proxy/{REG}/api/v1/versions/rake.json")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(body_of(resp).await[0]["number"], "13.2.1");

    // A gem imported without its gemspec facts is not listed: nothing composed.
    let (app2, _) = holding_lab("rubygems", true, &[("rake", "13.2.1", Some("gem"))]).await;
    let resp = get(&app2, &format!("/proxy/{REG}/info/rake")).await;
    assert_eq!(resp.status(), 503);
    let _ = lab;
}

#[actix_web::test]
async fn a_held_conda_package_gets_its_subdirs_repodata_and_an_empty_one_elsewhere() {
    let facts = serde_json::json!({ "conda": { "name": "_libgcc_mutex", "version": "0.1", "build": "conda_forge", "build_number": 0, "depends": [], "subdir": "linux-64" } });
    let (app, _lab) = holding_lab_extra(
        "conda",
        true,
        &[(
            "_libgcc_mutex",
            "0.1",
            Some("linux-64/_libgcc_mutex-0.1-conda_forge.tar.bz2"),
            facts,
        )],
    )
    .await;
    let resp = get(&app, &format!("/proxy/{REG}/linux-64/repodata.json")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = body_of(resp).await;
    assert_eq!(
        body["packages"]["_libgcc_mutex-0.1-conda_forge.tar.bz2"]["build"],
        "conda_forge"
    );
    let resp = get(&app, &format!("/proxy/{REG}/noarch/repodata.json")).await;
    assert_eq!(
        resp.status(),
        200,
        "a client reads every subdir; an empty one is a true answer"
    );
    let body = body_of(resp).await;
    assert!(body["packages"].as_object().unwrap().is_empty(), "{body}");
}

#[actix_web::test]
async fn a_held_nuget_package_gets_its_registration_page_from_the_nuspec_facts() {
    let facts = serde_json::json!({ "nuget": { "id": "Newtonsoft.Json", "version": "13.0.3", "description": "Json.NET", "authors": "James", "tags": null } });
    let (app, _lab) = holding_lab_extra(
        "nuget",
        true,
        &[(
            "newtonsoft.json",
            "13.0.3",
            Some("newtonsoft.json.13.0.3.nupkg"),
            facts,
        )],
    )
    .await;
    let resp = get(
        &app,
        &format!("/proxy/{REG}/nuget/v3/registration5/newtonsoft.json/index.json"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = body_of(resp).await;
    assert_eq!(
        body["items"][0]["items"][0]["catalogEntry"]["version"],
        "13.0.3"
    );
    assert_eq!(
        body["items"][0]["items"][0]["catalogEntry"]["id"],
        "Newtonsoft.Json"
    );
}

#[actix_web::test]
async fn a_held_composer_dist_gets_its_p2_document_from_composer_json() {
    let facts =
        serde_json::json!({ "composer": { "name": "vendor/pkg", "require": { "php": ">=8.1" } } });
    let (app, _lab) = holding_lab_extra(
        "composer",
        true,
        &[("vendor/pkg", "1.2.0", Some("dist"), facts)],
    )
    .await;
    let resp = get(&app, &format!("/proxy/{REG}/p2/vendor/pkg.json")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = body_of(resp).await;
    let entry = &body["packages"]["vendor/pkg"][0];
    assert_eq!(entry["version"], "1.2.0");
    assert!(
        entry["dist"]["url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/proxy/{REG}/dist/vendor/pkg/1.2.0")),
        "{entry}"
    );
    let resp = get(&app, &format!("/proxy/{REG}/p2/vendor/pkg~dev.json")).await;
    assert_eq!(
        resp.status(),
        200,
        "Composer asks for ~dev whether or not anything dev is held"
    );
}

// ── RFC 0026 §6.10: the apk index an air-gapped estate composes ──────────────
//
// `apk` is the one OS kind that can answer here, and the reason is decision 8
// of RFC 0026: its listing is a document *this instance signs*. `deb`, `rpm`
// and `pacman` are stuck — their indexes are signed by keys the estate does
// not hold — but an `APKINDEX.tar.gz` composed over the held set and signed
// with the registry's own key is the §4.4 generator run over inventory.
//
// The listing is also not a document route: apk resolves through an artifact
// path, so this never reaches `synthesised_listing` and the handler has to ask
// (`ProxyService::synthesises_listings`). That is the whole reason this case
// is here rather than beside the npm one.
mod apk_air_gap {
    use super::*;

    const SIGNING_KEY: &str =
        include_str!("../../adapters/src/repo/testdata/apk_signing_2048.pkcs8.pem");
    const KEY_NAME: &str = "estate@example.com-5f3a1c2e.rsa.pub";
    const DIR: &str = "v3.22/main/x86_64";

    /// A disconnected `apk` registry holding the packages `held` names, each as
    /// a bundle import leaves it: the bytes under the artifact key the route
    /// files them at, the artifact-meta row, and the `meta:` entry.
    async fn apk_lab(
        held: &[(&str, &str)],
        signed: bool,
    ) -> (
        impl TestService,
        Arc<dyn batlehub_core::ports::PackageRepository>,
    ) {
        let meta = InMemoryArtifactMetaRepository::arc();
        let parts = local_registry_app_parts_with_artifact_meta(
            REG,
            "apk",
            RegistryMode::Proxy,
            None,
            None,
            meta.clone(),
        );
        let repo = Arc::clone(&parts.proxy_svc.repo);

        for (i, (name, version)) in held.iter().enumerate() {
            let path = format!("{DIR}/{name}-{version}.apk");
            let key = format!("artifact:{REG}/{name}/{version}/{path}");
            // Real bytes: the composed index's `C:` is a digest of the package
            // this instance holds, so a placeholder would compose nothing.
            let bytes = make_apk_v2(
                &apk_pkginfo(name, version, "x86_64"),
                &format!("usr/share/{name}/hello.txt"),
                b"held\n",
            );
            parts
                .proxy_svc
                .storage
                .store(&key, bytes::Bytes::from(bytes), Default::default())
                .await
                .unwrap();
            meta.record_artifact(ArtifactMetaRecord {
                key: &key,
                registry: REG,
                package_name: name,
                version,
                size: Some(1000 + i as u64),
                checksum: None,
            })
            .await
            .unwrap();
            parts
                .proxy_svc
                .cache
                .set(
                    &format!("meta:{REG}/{name}/{version}/{path}"),
                    CacheEntry {
                        metadata: PackageMetadata {
                            id: PackageId::new(REG, *name, *version),
                            published_at: None,
                            download_url: None,
                            checksum: None,
                            is_signed: None,
                            extra: serde_json::Value::Null,
                            cache_control: None,
                        },
                        cached_at: chrono::Utc::now(),
                        expires_at: None,
                    },
                    None,
                )
                .await
                .unwrap();
        }

        {
            let mut hot = parts.proxy_svc.hot.write().await;
            let real = Arc::clone(hot.registries.get(REG).expect("the fixture built one"));
            hot.registries.insert(
                REG.to_owned(),
                Arc::new(OfflineRegistryClient::new(real, REG)) as Arc<dyn RegistryClient>,
            );
            hot.air_gap = AirGapPolicy {
                enabled: true,
                record_misses: true,
                miss_retention_days: 90,
                bundle_trusted_keys: vec!["a".repeat(64)],
                synthesise_listings: true,
            };
            hot.policies.insert(
                REG.to_owned(),
                Arc::new(RegistryPolicy {
                    metadata_ttl: None,
                    firewall_only: false,
                    serve_stale_metadata: false,
                    artifact_ttl: None,
                    rules: vec![Box::new(BlockListRule::new(Arc::clone(&repo)))],
                }),
            );
        }

        let LocalRegistryAppParts {
            proxy_svc,
            admin_svc,
            token_repo,
            access_config,
            registry_map,
            local_svc,
            mode_map,
        } = parts;
        let mut signers = std::collections::HashMap::new();
        if signed {
            signers.insert(
                REG.to_owned(),
                Arc::new(
                    batlehub_adapters::repo::ApkSigner::from_pem(SIGNING_KEY, KEY_NAME).unwrap(),
                ),
            );
        }
        let app = finish_test_app_with_extra(
            proxy_svc,
            admin_svc,
            token_repo,
            access_config,
            registry_map,
            local_svc,
            mode_map,
            batlehub_web::CargoIndexMap::default(),
            ConfigureAppDefaults::default(),
            batlehub_web::ApkSignerMap::from(signers),
            test_auth_providers(),
        )
        .await;
        (app, repo)
    }

    async fn index_of(app: &impl TestService) -> actix_web::dev::ServiceResponse {
        get(app, &format!("/proxy/{REG}/apk/{DIR}/APKINDEX.tar.gz")).await
    }

    /// The composed index lists exactly what the bundle carried — and every
    /// line of it is served by the next request, which is the property a
    /// snapshot taken on the connected side cannot have (RFC 0008-bis §5.2).
    #[actix_web::test]
    async fn a_held_apk_repository_gets_an_index_composed_over_what_it_holds() {
        let (app, _repo) = apk_lab(&[("busybox", "1.37.0-r20"), ("musl", "1.2.5-r9")], true).await;

        let resp = index_of(&app).await;
        assert_eq!(resp.status(), 200, "the estate can answer this listing");
        assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
        assert_eq!(header(&resp, "X-BatleHub-Listing-Held"), Some("2"));

        let body = actix_web::test::read_body(resp).await.to_vec();
        let text = apk_index_text(&body);
        assert!(text.contains("P:busybox\n"), "{text}");
        assert!(text.contains("P:musl\n"), "{text}");
        assert!(
            !text.contains("P:coreutils\n"),
            "a name the bundle does not carry is absent from the listing, not a 404 later"
        );

        // Signed with the estate's key, so an apk holding it installs from here.
        let first = apk_first_member_entries(&body);
        assert_eq!(first, vec![format!(".SIGN.RSA256.{KEY_NAME}")]);

        // And every version it named is served.
        let resp = get(
            &app,
            &format!("/proxy/{REG}/apk/{DIR}/busybox-1.37.0-r20.apk"),
        )
        .await;
        assert_eq!(resp.status(), 200, "the listing named what the store holds");
    }

    /// A blocked coordinate is absent from the composed listing, not refused
    /// after the client has selected it: this index is ours to filter.
    #[actix_web::test]
    async fn a_blocked_package_never_reaches_the_composed_index() {
        let (app, repo) = apk_lab(&[("busybox", "1.37.0-r20"), ("musl", "1.2.5-r9")], true).await;
        repo.set_status(
            &PackageId::new(REG, "busybox", "1.37.0-r20"),
            PackageStatus::Blocked {
                reason: "known bad".into(),
                blocked_by: "admin".into(),
                blocked_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();

        let resp = index_of(&app).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(header(&resp, "X-BatleHub-Listing-Held"), Some("1"));
        let text = apk_index_text(&actix_web::test::read_body(resp).await);
        assert!(!text.contains("P:busybox\n"), "{text}");
        assert!(text.contains("P:musl\n"), "{text}");
    }

    /// Nothing held, nothing composed — the `503` of RFC 0008 stands, because
    /// an empty index would tell the client the repository is empty when the
    /// truth is that this instance has not been given it.
    #[actix_web::test]
    async fn nothing_held_is_still_the_refusal() {
        let (app, _repo) = apk_lab(&[], true).await;
        assert_eq!(index_of(&app).await.status(), 503);
    }

    /// No key, no composition. An index no apk can verify is not a friendlier
    /// answer than the `503` — it is the same refusal, arriving later and
    /// spelled as an untrusted repository.
    #[actix_web::test]
    async fn a_registry_with_no_signing_key_composes_nothing() {
        let (app, _repo) = apk_lab(&[("busybox", "1.37.0-r20")], false).await;
        assert_eq!(index_of(&app).await.status(), 503);
    }

    /// The tar entry names of the file's first gzip member.
    fn apk_first_member_entries(file: &[u8]) -> Vec<String> {
        use std::io::Read;
        let mut cursor = std::io::Cursor::new(file);
        let mut plain = Vec::new();
        {
            let mut dec = flate2::bufread::GzDecoder::new(&mut cursor);
            dec.read_to_end(&mut plain).unwrap();
        }
        tar::Archive::new(std::io::Cursor::new(plain))
            .entries()
            .unwrap()
            .flatten()
            .filter_map(|e| e.path().ok().map(|p| p.to_string_lossy().into_owned()))
            .collect()
    }
}

/// `forgejo` shares `github`'s renderer — one arm, `Github | Forgejo` — and the
/// `/releases` route is not typed to either. Driving the *other* kind through
/// it is what says the shared arm is reached from both, rather than assumed to
/// be: a renderer matched on one variant and a route registered for one kind
/// would pass every github test and serve a forgejo estate nothing.
#[actix_web::test]
async fn a_held_forgejo_release_is_composed_the_way_a_github_one_is() {
    let (app, _lab) = holding_lab(
        "forgejo",
        true,
        &[
            (
                "org/tool",
                "v1.2.0",
                Some("filename/tool_1.2.0_linux_amd64.tar.gz"),
            ),
            (
                "org/tool",
                "v1.1.0",
                Some("filename/tool_1.1.0_linux_amd64.tar.gz"),
            ),
        ],
    )
    .await;

    let resp = get(&app, &format!("/proxy/{REG}/org/tool/releases")).await;
    assert_eq!(
        resp.status(),
        200,
        "a forgejo estate gets its release listing"
    );
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = body_of(resp).await;
    let releases = body.as_array().unwrap();
    assert_eq!(releases.len(), 2, "one release per held tag: {body}");
    assert_eq!(releases[0]["tag_name"], "v1.2.0", "newest first");

    // And the asset link points home, not at the forge this instance cannot
    // reach — the property that makes the listing usable rather than merely
    // well-formed.
    let resp = get(&app, &format!("/proxy/{REG}/org/tool/releases/tags/v1.2.0")).await;
    assert_eq!(resp.status(), 200);
    let body = body_of(resp).await;
    let url = body["assets"][0]["browser_download_url"].as_str().unwrap();
    assert!(
        url.contains(&format!("/proxy/{REG}/org/tool/releases/download/v1.2.0/")),
        "{url}"
    );
}

/// `nodedist` resolves through a **table**, not a package document: `index.tab`
/// is every release nvm, fnm and mise choose from, and an air-gapped one has to
/// be the releases this instance holds. The `.json` twin is the same rows in the
/// shape fnm and mise read, and both are asserted because a kind that answered
/// one and not the other would work for exactly one of the three clients.
#[actix_web::test]
async fn a_held_node_release_gets_both_the_index_tab_and_the_index_json() {
    let (app, _lab) = holding_lab(
        "nodedist",
        true,
        &[
            ("node", "v22.11.0", Some("node-v22.11.0-linux-x64.tar.xz")),
            ("node", "v20.18.0", Some("node-v20.18.0-linux-x64.tar.xz")),
        ],
    )
    .await;

    let resp = get(&app, &format!("/proxy/{REG}/nodedist/index.tab")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let tab = String::from_utf8(actix_web::test::read_body(resp).await.to_vec()).unwrap();
    assert!(
        tab.starts_with("version\tdate\tfiles\t"),
        "nvm parses by column, so the header is load-bearing: {tab}"
    );
    assert!(tab.contains("v22.11.0\t"), "{tab}");
    assert!(tab.contains("v20.18.0\t"), "{tab}");
    assert!(
        !tab.contains("v18."),
        "only what is held may be listed: {tab}"
    );

    let resp = get(&app, &format!("/proxy/{REG}/nodedist/index.json")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = body_of(resp).await;
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{body}");
    assert_eq!(rows[0]["version"], "v22.11.0");
}

/// `godist` (RFC 0048 §6.5): mise reads no listing from this kind, so what an
/// air-gapped instance owes it is the held archive *and* its `.sha256` by path
/// — mise fetches both — answered rather than timed out. The release document
/// is composed from the held archives, each `sha256` the held bytes' digest,
/// with no row for a release whose archive is not held.
#[actix_web::test]
async fn a_held_go_release_serves_its_archive_its_sha256_and_a_composed_document() {
    let (app, _lab) = holding_lab(
        "godist",
        true,
        &[
            ("go", "1.25.4", Some("go1.25.4.linux-amd64.tar.gz")),
            ("go", "1.25.4", Some("go1.25.4.linux-amd64.tar.gz.sha256")),
        ],
    )
    .await;

    for file in [
        "go1.25.4.linux-amd64.tar.gz",
        "go1.25.4.linux-amd64.tar.gz.sha256",
    ] {
        let resp = get(&app, &format!("/proxy/{REG}/godist/{file}")).await;
        assert_eq!(resp.status(), 200, "{file}");
    }
    let resp = get(
        &app,
        &format!("/proxy/{REG}/godist/go1.24.0.linux-amd64.tar.gz"),
    )
    .await;
    assert_eq!(resp.status(), 503, "a release not held is a gap, answered");

    let resp = get(&app, &format!("/proxy/{REG}/godist/index.json")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = body_of(resp).await;
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["version"], "go1.25.4");
    assert_eq!(rows[0]["files"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(
        rows[0]["files"][0]["filename"],
        "go1.25.4.linux-amd64.tar.gz"
    );

    // The git ref list (RFC 0048 §15 Q13) is that same composed document.
    let resp = get(&app, &format!("/proxy/{REG}/godist/info/refs")).await;
    assert_eq!(resp.status(), 200);
    let refs = actix_web::test::read_body(resp).await;
    let refs = std::str::from_utf8(&refs).unwrap();
    assert_eq!(refs.lines().count(), 1, "{refs}");
    assert!(refs.ends_with("\trefs/tags/go1.25.4\n"), "{refs}");
}

/// `mise-java` (RFC 0048 §6.5, phase 3): a lock-driven install asks for the
/// archive by its vendor URL, which the disconnected instance answers from the
/// held archive with that key — no document, no upstream. The document is
/// composed from the held archives' rows (carried as facts in the bundle), for
/// the platform asked only, so `mise ls-remote java` lists what the bundle
/// carries and a Linux JDK is never offered to a Mac.
#[actix_web::test]
async fn a_held_jdk_is_served_by_url_and_listed_for_its_platform_only() {
    const LINUX: &str =
        "github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.5+11/linux.tar.gz";
    const MAC: &str = "cdn.azul.com/zulu/bin/zulu21-macosx_aarch64.tar.gz";
    let facts = |url: &str, vendor: &str, version: &str, platform: &str| {
        serde_json::json!({"mise-java": {
            "platforms": [platform],
            "row": {"vendor": vendor, "version": version, "image_type": "jdk",
                    "jvm_impl": "hotspot", "url": format!("https://{url}"),
                    "checksum": "sha256:ab", "created_at": "2025-01-01T00:00:00"},
        }})
    };
    let (app, _lab) = holding_lab_extra(
        "mise-java",
        true,
        &[
            (
                "java",
                "temurin-21.0.5+11.0.LTS",
                Some(LINUX),
                facts(LINUX, "temurin", "21.0.5+11.0.LTS", "ga/linux/x86_64"),
            ),
            (
                "java",
                "zulu-21.38.21",
                Some(MAC),
                facts(MAC, "zulu", "21.38.21", "ga/macosx/aarch64"),
            ),
        ],
    )
    .await;

    // The lock's URL, `+` escaped as the vendor spells it.
    let resp = get(
        &app,
        &format!("/proxy/{REG}/mise-java/dl/{}", LINUX.replace('+', "%2B")),
    )
    .await;
    assert_eq!(resp.status(), 200, "the held archive is served by its URL");
    let resp = get(
        &app,
        &format!("/proxy/{REG}/mise-java/dl/cdn.azul.com/zulu/bin/not-held.tar.gz"),
    )
    .await;
    assert_eq!(resp.status(), 503, "an archive not held is a gap, answered");

    let resp = get(
        &app,
        &format!("/proxy/{REG}/mise-java/jvm/ga/linux/x86_64.json"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = body_of(resp).await;
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["url"], format!("https://{LINUX}"));
    assert_eq!(rows[0]["vendor"], "temurin");

    let resp = get(
        &app,
        &format!("/proxy/{REG}/mise-java/jvm/ga/windows/x86_64.json"),
    )
    .await;
    assert_eq!(
        resp.status(),
        503,
        "nothing held for Windows: nothing to list"
    );
}

/// SDKMAN's listing coordinate carries the **platform** — `java/linuxx64` — and
/// the held set is filtered by it. That is the detail worth a case: a composed
/// list that ignored the platform would offer a linux JDK to a mac, and the
/// client would install it.
#[actix_web::test]
async fn a_held_sdkman_candidate_lists_only_the_platform_asked_for() {
    let (app, _lab) = holding_lab(
        "sdkman",
        true,
        &[
            ("java", "21.0.5-tem", Some("linuxx64")),
            ("java", "17.0.13-tem", Some("linuxx64")),
            ("java", "21.0.5-zulu", Some("darwinarm64")),
        ],
    )
    .await;

    let resp = get(
        &app,
        &format!("/proxy/{REG}/sdkman/candidates/java/linuxx64/versions/all"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let all = String::from_utf8(actix_web::test::read_body(resp).await.to_vec()).unwrap();
    assert!(all.contains("21.0.5-tem"), "{all}");
    assert!(all.contains("17.0.13-tem"), "{all}");
    assert!(
        !all.contains("zulu"),
        "the darwin build is held and must not be offered to linux: {all}"
    );

    // `/candidates/default/{candidate}` carries **no platform**, so the held set
    // is filtered against `UNIVERSAL` — and an estate holding only
    // platform-specific builds gets no default. That is current behaviour and
    // worth pinning rather than blessing: `sdk install java` with no version
    // asks this endpoint, so a JDK estate that mirrored only `linuxx64` can
    // install by version and not by default.
    let resp = get(
        &app,
        &format!("/proxy/{REG}/sdkman/candidates/default/java"),
    )
    .await;
    assert_eq!(
        resp.status(),
        503,
        "no universal build is held, so there is no default to compose"
    );

    // Hold a universal one and the same endpoint answers.
    let (app, _lab) = holding_lab(
        "sdkman",
        true,
        &[
            ("java", "21.0.5-tem", Some("linuxx64")),
            ("java", "17.0.13-tem", Some("universal")),
        ],
    )
    .await;
    let resp = get(
        &app,
        &format!("/proxy/{REG}/sdkman/candidates/default/java"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let default = String::from_utf8(actix_web::test::read_body(resp).await.to_vec()).unwrap();
    assert_eq!(default.trim(), "17.0.13-tem", "the newest universal build");
}

/// `rustup` resolves through `manifests.txt` and the channel files, and those
/// are **document** routes — so unlike `deb`/`rpm`/`pacman` the request reaches
/// the synthesis hook and is refused there, because no renderer answers for the
/// kind. Same answer, different door, and worth its own case for exactly that
/// reason: a `Gap` row here would otherwise look like the path family's when it
/// is reached by another path entirely.
///
/// The half that works is the same: a dated dist file the bundle carried is
/// served from the store, keyed on the coordinate `coordinate_of` reads out of
/// the file name.
#[actix_web::test]
async fn a_rustup_channel_is_refused_while_its_held_dist_files_are_served() {
    const FILE: &str = "rust-1.82.0-x86_64-unknown-linux-gnu.tar.xz";
    let (app, lab) = holding_lab("rustup", true, &[("rust", "1.82.0", Some(FILE))]).await;

    for doc in ["manifests.txt", "dist/channel-rust-stable-date.txt"] {
        let resp = get(&app, &format!("/proxy/{REG}/rustup/{doc}")).await;
        assert_eq!(resp.status(), 503, "{doc} was answered");
        assert_eq!(
            header(&resp, "X-BatleHub-Listing"),
            None,
            "{doc}: no renderer answers for rustup, so nothing may claim to have been composed"
        );
    }

    // Held, and served: the bundle carried this file and the client asked for it
    // by the path it was given.
    let resp = get(&app, &format!("/proxy/{REG}/rustup/dist/2024-10-17/{FILE}")).await;
    assert_eq!(resp.status(), 200, "the store holds it");

    // And the refusal above was filed, so the next bundle can carry the channel.
    let recorded = lab
        .misses
        .list(&MissFilter {
            registry: Some(REG.to_owned()),
            ..Default::default()
        })
        .await
        .unwrap();
    let channel = recorded
        .iter()
        .find(|m| {
            m.coordinate
                .as_deref()
                .is_some_and(|c| c.ends_with("/manifests"))
        })
        .unwrap_or_else(|| panic!("the channel miss is recorded: {recorded:?}"));
    assert_eq!(channel.kind, MissKind::Document);
    assert_eq!(
        channel.held_versions,
        vec!["1.82.0".to_owned()],
        "the record names what this instance *does* hold, so the next bundle \
         carries the channel rather than the toolchain again"
    );
}

// ── RFC 0008-bis §4: the path family, which does not answer ──────────────────
//
// `apk` above composes its listing; `deb`, `rpm` and `pacman` do not, and the
// reason is worth stating precisely because the obvious one is wrong.
//
// It is **not** that the index cannot be signed here. This server already
// generates and signs all three in `local` mode — `regenerate_deb`,
// `regenerate_rpm` and `regenerate_pacman` write them and sign with the
// registry's Ed25519 OpenPGP key — exactly as it does for `apk`. The two real
// differences are:
//
//   the shape    an `apk` index is **one** document. An `rpm` index is six —
//                `repomd.xml` plus primary/filelists/other and the detached
//                signature and key — and `repomd.xml` carries the checksums of
//                the other three, so composing one means composing a *set*
//                with internal integrity references. `deb` is the same shape:
//                `Packages` and `Packages.gz` per component and architecture,
//                then `Release`, `InRelease` and `Release.gpg` over them.
//   the client   an air-gapped client reads a repository it was configured
//                against. For `apk` that is a key the operator installs from
//                the key route (RFC 0026 §4.1); for these three the estate
//                would have to hand out its OpenPGP key the same way, and
//                nothing does that today.
//
// So the refusal below is *current behaviour*, not an impossibility — and what
// these tests pin is that it is an **honest** refusal: a `503` that names the
// path, recorded once for the next bundle, with nothing invented and nothing
// claiming to have been. The half that works is asserted beside it, because
// that is what makes the refusal survivable: every file the bundle carried is
// still served by path.
mod path_family_air_gap {
    use super::*;

    /// One member of the family: the route segment (which is also the registry
    /// type), the document a client resolves *through*, a second file of the
    /// same index, and a package file a bundle would have carried.
    struct PathKind {
        kind: &'static str,
        listing: &'static str,
        second: &'static str,
        held: &'static str,
    }

    const FAMILY: &[PathKind] = &[
        PathKind {
            kind: "deb",
            listing: "dists/stable/InRelease",
            second: "dists/stable/main/binary-amd64/Packages.gz",
            held: "pool/main/f/foo/foo_1.0_amd64.deb",
        },
        PathKind {
            kind: "rpm",
            listing: "repodata/repomd.xml",
            second: "repodata/primary.xml.gz",
            held: "Packages/f/foo-1.0-1.x86_64.rpm",
        },
        // `generic` has no index at all — no listing to refuse, only paths. It
        // belongs here because the *answer* is the same and the shape of the
        // refusal has to be too: a `503` naming the path, and every held file
        // still served. Its "listing" below is simply another unheld path.
        PathKind {
            kind: "generic",
            listing: "charts/index.yaml",
            second: "charts/index.yaml.asc",
            held: "charts/app-1.2.3.tgz",
        },
        PathKind {
            kind: "pacman",
            // pacman names the database after the repository, which is the
            // registry here.
            listing: "npm-mirror.db",
            second: "npm-mirror.files",
            held: "foo-1.0-1-x86_64.pkg.tar.zst",
        },
    ];

    /// A disconnected registry of `kind` holding `held`, with listing synthesis
    /// **on** — so a refusal below is the feature declining, not the feature
    /// being off.
    async fn family_lab(kind: &str, held: &[&str]) -> (impl TestService, Lab) {
        let parts = local_registry_app_parts(REG, kind, RegistryMode::Proxy, None);
        let misses = InMemoryMissRecorder::new();
        let repo = Arc::clone(&parts.proxy_svc.repo);

        // What a bundle import leaves behind: the bytes, and the `meta:` entry
        // the resolve reads before any artifact is served. Without the entry the
        // read refuses at the resolve and never reaches the store — a fixture
        // bug that looks exactly like the product one this file is about.
        for path in held {
            let key = format!("{REG}/repo/_/{path}");
            parts
                .proxy_svc
                .storage
                .store(
                    &format!("artifact:{key}"),
                    bytes::Bytes::from_static(b"held package bytes"),
                    Default::default(),
                )
                .await
                .unwrap();
            parts
                .proxy_svc
                .cache
                .set(
                    &format!("meta:{key}"),
                    CacheEntry {
                        metadata: PackageMetadata {
                            id: PackageId::new(REG, "repo", "_").with_artifact(*path),
                            published_at: None,
                            download_url: None,
                            checksum: None,
                            is_signed: None,
                            extra: serde_json::Value::Null,
                            cache_control: None,
                        },
                        cached_at: chrono::Utc::now(),
                        expires_at: None,
                    },
                    None,
                )
                .await
                .unwrap();
        }

        {
            let mut hot = parts.proxy_svc.hot.write().await;
            let real = Arc::clone(hot.registries.get(REG).expect("the fixture built one"));
            hot.registries.insert(
                REG.to_owned(),
                Arc::new(OfflineRegistryClient::new(real, REG)) as Arc<dyn RegistryClient>,
            );
            hot.air_gap = AirGapPolicy {
                enabled: true,
                record_misses: true,
                miss_retention_days: 90,
                bundle_trusted_keys: vec!["a".repeat(64)],
                synthesise_listings: true,
            };
            hot.miss_recorder = Some(Arc::clone(&misses) as Arc<dyn MissRecorder>);
            hot.policies.insert(
                REG.to_owned(),
                Arc::new(RegistryPolicy {
                    metadata_ttl: None,
                    firewall_only: false,
                    serve_stale_metadata: false,
                    artifact_ttl: None,
                    rules: vec![Box::new(BlockListRule::new(Arc::clone(&repo)))],
                }),
            );
        }

        let app =
            build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
        (app, Lab { misses, repo })
    }

    fn uri(kind: &str, path: &str) -> String {
        format!("/proxy/{REG}/{kind}/{path}")
    }

    /// Refused, and refused *as a listing*: no composed document, no header
    /// claiming one, and the `503` that says "the next bundle needs this"
    /// rather than the `404` that would say it does not exist.
    #[actix_web::test]
    async fn a_signed_index_is_refused_even_with_synthesis_on() {
        for k in FAMILY {
            let (app, _lab) = family_lab(k.kind, &[k.held]).await;

            let resp = get(&app, &uri(k.kind, k.listing)).await;
            assert_eq!(resp.status(), 503, "{}: {} was answered", k.kind, k.listing);
            assert_eq!(
                header(&resp, "X-BatleHub-Listing"),
                None,
                "{}: nothing was composed, so nothing may claim to have been",
                k.kind
            );
            let body = body_of(resp).await;
            assert_eq!(body["code"], "content_unavailable", "{}", k.kind);
            assert_eq!(body["registry"], REG, "{}", k.kind);
            assert!(
                body["coordinate"].as_str().unwrap().contains(k.listing),
                "{}: the refusal names the path a bundle has to carry: {body}",
                k.kind
            );
        }
    }

    /// Holding the packages changes nothing, and this is the assertion that
    /// separates these three from `apk`: there, the held set *is* the listing;
    /// here the index is a set of documents with checksums of each other, and
    /// none of it is composed today.
    #[actix_web::test]
    async fn holding_the_packages_does_not_make_a_listing() {
        for k in FAMILY {
            let held = [
                k.held,
                "pool/other/b/bar/bar_2.0_amd64.deb",
                "other/baz.pkg",
            ];
            let (app, _lab) = family_lab(k.kind, &held).await;

            assert_eq!(
                get(&app, &uri(k.kind, k.listing)).await.status(),
                503,
                "{}: three held files are still not an index",
                k.kind
            );
            assert_eq!(
                get(&app, &uri(k.kind, k.second)).await.status(),
                503,
                "{}: nor is any other document of the same index",
                k.kind
            );
        }
    }

    /// The half that works, and the reason the refusal is not a dead end: a
    /// client pointed at a path the bundle carried gets the file, with no
    /// network and no listing.
    #[actix_web::test]
    async fn a_held_file_is_still_served_by_path() {
        for k in FAMILY {
            let (app, _lab) = family_lab(k.kind, &[k.held]).await;

            let resp = get(&app, &uri(k.kind, k.held)).await;
            assert_eq!(
                resp.status(),
                200,
                "{}: the store holds it; the network is not needed",
                k.kind
            );
            assert_eq!(
                actix_web::test::read_body(resp).await,
                bytes::Bytes::from_static(b"held package bytes"),
                "{}",
                k.kind
            );
        }
    }

    /// One row per coordinate, however many times the client retries — `apt`,
    /// `dnf` and `pacman` all retry, and a record that grew with the retries
    /// would drown the list the next bundle is built from.
    #[actix_web::test]
    async fn the_refused_listing_is_recorded_once_for_the_next_bundle() {
        for k in FAMILY {
            let (app, lab) = family_lab(k.kind, &[k.held]).await;

            for _ in 0..3 {
                assert_eq!(get(&app, &uri(k.kind, k.listing)).await.status(), 503);
            }

            let recorded = lab
                .misses
                .list(&MissFilter {
                    registry: Some(REG.to_owned()),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(
                recorded.len(),
                1,
                "{}: three retries, one row: {recorded:?}",
                k.kind
            );
            assert!(
                recorded[0].storage_key.contains(k.listing),
                "{}: the row names the path to carry: {recorded:?}",
                k.kind
            );
            assert_eq!(
                recorded[0].count, 3,
                "{}: the retries are counted, not filed",
                k.kind
            );
        }
    }
}

// ── Nix binary cache (RFC 0028 §6.11, RFC 0008-bis) ─────────────────────────

/// The four fields of a narinfo that the NAR's own bytes do not carry, as they
/// arrive in `BundleEntry::facts` and land in the `meta:` entry's `extra`.
///
/// `References` is the one that makes the case: a closure is not derivable from
/// a compressed stream by any means, so an instance that composed a narinfo
/// without it would hand the client a document describing a path with no
/// dependencies — which installs, and then fails at run time in a way nothing
/// here would catch. The `Sig:` is the publisher's, relayed and never re-made.
fn nix_facts() -> serde_json::Value {
    serde_json::json!({
        "store_path": "/nix/store/0001npbf2n4z3pjy6vm2mw8ywkqixxs6-hslua-aeson-2.3.2-doc",
        "store_hash": "0001npbf2n4z3pjy6vm2mw8ywkqixxs6",
        "nar_hash": "sha256:075lhsj33mkk02xn3lf59xn9glvh02wkw9xislbcj1jgjlpcn79x",
        "nar_size": "226848",
        "compression": "zstd",
        "references": ["ghpayap4j5fqg9ryyzrfdj9ygdi01iw9-aeson-2.2.4.1-doc"],
        "deriver": "y1h1bh5gl539r42jydbnbmp3vyh11sva-hslua-aeson-2.3.2.drv",
        "signatures": ["cache.nixos.org-1:21qiHy652KfJ7Rsnc+dy5KndgujuIQEU/oudrFh7sWkkLlT9r8F3AxKA//dMvr9xWBA3tITPZA6ZFC7KxxRJBA=="],
    })
}

const NIX_HASH: &str = "0001npbf2n4z3pjy6vm2mw8ywkqixxs6";
const NIX_NAR_FILE: &str = "075lhsj33mkk02xn3lf59xn9glvh02wkw9xislbcj1jgjlpcn79x.nar.zst";

async fn nix_lab() -> (impl TestService, Lab) {
    holding_lab_extra(
        "nix",
        true,
        &[(
            "hslua-aeson",
            "2.3.2-doc",
            Some(&format!("{NIX_HASH}/{NIX_NAR_FILE}")),
            nix_facts(),
        )],
    )
    .await
}

/// A held store path is substitutable across the gap, with the **publisher's**
/// signature intact.
///
/// The claim RFC 0008-bis §11 q6 settles and this proves: the disconnected
/// instance serves the `Sig:` exactly as the connected one did, so a client on
/// the far side verifies with the same `trusted-public-keys` entry it uses
/// connected — and this estate signs nothing. `URL:` is the one line that is
/// this instance's own, which is free because it is not in the fingerprint.
#[actix_web::test]
async fn a_held_store_path_composes_a_narinfo_with_its_publishers_signature() {
    let (app, _lab) = nix_lab().await;

    let resp = get(&app, &format!("/proxy/{REG}/nix/{NIX_HASH}.narinfo")).await;
    assert_eq!(resp.status(), 200);
    let body = String::from_utf8(actix_web::test::read_body(resp).await.to_vec()).unwrap();

    let info =
        batlehub_core::services::protocols::nix::NarInfo::parse(&body).expect("composes a narinfo");
    info.require_fields()
        .expect("every field Nix itself requires is present");

    assert_eq!(
        info.get("StorePath"),
        Some("/nix/store/0001npbf2n4z3pjy6vm2mw8ywkqixxs6-hslua-aeson-2.3.2-doc")
    );
    // This instance's layout, not the connected side's.
    assert_eq!(
        info.get("URL"),
        Some(format!("nar/{NIX_HASH}/{NIX_NAR_FILE}").as_str())
    );
    // The closure, which nothing in the bytes could have told us.
    assert_eq!(
        info.get("References"),
        Some("ghpayap4j5fqg9ryyzrfdj9ygdi01iw9-aeson-2.2.4.1-doc"),
        "a narinfo without its closure describes a path with no dependencies"
    );
    // The publisher's signature, relayed. Not re-made: this instance holds no
    // key that could have produced it.
    assert_eq!(
        info.get("Sig"),
        Some("cache.nixos.org-1:21qiHy652KfJ7Rsnc+dy5KndgujuIQEU/oudrFh7sWkkLlT9r8F3AxKA//dMvr9xWBA3tITPZA6ZFC7KxxRJBA=="),
    );
    // `FileHash` is the one field composed rather than relayed — it describes
    // the bytes *this* instance holds — and it is in the spelling a narinfo
    // uses: `sha256:{nix32}`, not hex and not SRI.
    let file_hash = info.get("FileHash").expect("the held bytes are digested");
    let digest = file_hash
        .strip_prefix("sha256:")
        .expect("narinfo spelling, not SRI");
    assert_eq!(
        batlehub_core::services::protocols::nix::nix32_decode(digest, 32).map(|d| d.len()),
        Some(32),
        "FileHash must be Nix base32, which is not RFC 4648: {file_hash}"
    );

    // …and the bytes are there, which is the invariant the whole design rests
    // on: a path the narinfo describes is served by the next request.
    let resp = get(
        &app,
        &format!("/proxy/{REG}/nix/nar/{NIX_HASH}/{NIX_NAR_FILE}"),
    )
    .await;
    assert_eq!(resp.status(), 200);
}

/// `nix-cache-info` is composed, because there is no upstream to relay one
/// from — the one case §4.4 says composes rather than relays.
///
/// `StoreDir` is not a knob: a client whose own store dir differs refuses the
/// whole cache with *"binary cache '…' is for Nix stores with prefix '…'"*.
#[actix_web::test]
async fn cache_info_is_composed_when_there_is_no_upstream_to_relay_one_from() {
    let (app, _lab) = nix_lab().await;
    let resp = get(&app, &format!("/proxy/{REG}/nix/nix-cache-info")).await;
    assert_eq!(resp.status(), 200);
    let body = String::from_utf8(actix_web::test::read_body(resp).await.to_vec()).unwrap();
    assert!(body.contains("StoreDir: /nix/store"), "{body}");
    assert!(body.contains("WantMassQuery: 1"), "{body}");
}

/// A store path the bundle does not carry is refused the way every other
/// air-gapped coordinate is: a `503`, because it exists — it is simply not
/// here — and a `404` is what a hybrid fall-through acts on.
///
/// **Worth a second look before this ships wider.** To Nix a `404` means "not
/// in this cache" and it moves to the next substituter or builds; a `503` is a
/// transport error it reports rather than routes around. On a disconnected
/// machine building from source is usually the *right* next step, so the
/// estate-wide convention and this protocol's own recoverable answer point
/// different ways here. Recorded rather than decided: the convention is RFC
/// 0008 §4.4's and changing it for one kind is an RFC question, not a test's.
#[actix_web::test]
async fn a_store_path_the_bundle_does_not_carry_is_refused_not_invented() {
    let (app, _lab) = nix_lab().await;
    let absent = "zzzznpbf2n4z3pjy6vm2mw8ywkqixxs6";
    let resp = get(&app, &format!("/proxy/{REG}/nix/{absent}.narinfo")).await;
    assert_eq!(
        resp.status(),
        503,
        "held elsewhere, not absent — and never a composed narinfo for bytes this instance does not have"
    );
}

/// Ansible Galaxy across the gap (RFC 0031 §6.11, RFC 0008-bis).
///
/// A collection install reads three documents before it reads a byte: the
/// versions list it resolves against, the collection document whose
/// `updated_at` decides whether that list is re-read, and the version document
/// carrying `download_url` and `artifact.sha256`. An air-gapped instance that
/// composed only the first would leave the client resolving a version it then
/// could not describe — the *listing* failure RFC 0008-bis names, which is a
/// different failure from a missing artifact.
#[actix_web::test]
async fn a_held_collection_gets_all_three_documents_it_installs_through() {
    let (app, _lab) = holding_lab(
        "galaxy",
        true,
        &[
            ("acme.util", "1.0.0", Some("tarball")),
            ("acme.util", "1.1.0", Some("tarball")),
        ],
    )
    .await;

    let base = format!("/proxy/{REG}/galaxy/api/v3/collections/acme/util");

    // The resolver's candidate list: one page, and only what is held.
    let resp = get(&app, &format!("{base}/versions/")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let body = body_of(resp).await;
    // Order is the held set's, newest first; the resolver sorts for itself, so
    // what matters is *which* versions are offered.
    let mut served: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["version"].as_str().unwrap())
        .collect();
    served.sort_unstable();
    assert_eq!(served, ["1.0.0", "1.1.0"]);
    assert_eq!(body["meta"]["count"], 2);
    assert!(
        body["links"]["next"].is_null(),
        "the one-page invariant is the client's urljoin, not the source of the document"
    );

    // The collection document, so `get_collection_versions` has an
    // `updated_at` to compare against.
    let resp = get(&app, &format!("{base}/")).await;
    assert_eq!(resp.status(), 200);
    let body = body_of(resp).await;
    assert_eq!(body["highest_version"]["version"], "1.1.0");
    assert!(body["updated_at"].is_string());

    // The version document, with the digest the client checks the bytes
    // against and a download_url on this instance.
    let resp = get(&app, &format!("{base}/versions/1.1.0/")).await;
    assert_eq!(resp.status(), 200);
    let body = body_of(resp).await;
    assert_eq!(
        body["artifact"]["filename"], "acme-util-1.1.0.tar.gz",
        "`_download_file` names the file it writes from the last path segment"
    );
    assert!(body["artifact"]["sha256"].is_string());
    let url = body["download_url"].as_str().unwrap();
    assert!(
        url.ends_with("/api/v3/artifacts/collections/acme-util-1.1.0.tar.gz"),
        "{url}"
    );

    // …and the bytes are there, which is the invariant the whole design rests
    // on: a listed version is served by the next request.
    let resp = get(
        &app,
        &format!("/proxy/{REG}/galaxy/api/v3/artifacts/collections/acme-util-1.1.0.tar.gz"),
    )
    .await;
    assert_eq!(resp.status(), 200);
}

/// A version the bundle does not carry is absent from the listing, and the
/// document that describes it is a `503` rather than a `404`: it exists, it is
/// simply not here, and a hybrid registry's `404` means *ask upstream* — the
/// one thing an air-gapped instance must never do.
#[actix_web::test]
async fn a_collection_version_the_bundle_does_not_carry_is_not_listed() {
    let (app, _lab) = holding_lab("galaxy", true, &[("acme.util", "1.0.0", Some("tarball"))]).await;
    let base = format!("/proxy/{REG}/galaxy/api/v3/collections/acme/util");

    let body = body_of(get(&app, &format!("{base}/versions/")).await).await;
    let served: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["version"].as_str().unwrap())
        .collect();
    assert_eq!(served, ["1.0.0"]);

    let resp = get(&app, &format!("{base}/versions/9.9.9/")).await;
    assert_eq!(resp.status(), 503, "held elsewhere, not absent");
}

// ── devfile (RFC 0035 §6.8) ─────────────────────────────────────────────────

/// A disconnected devfile registry holding `nodejs@2.2.1` and `@2.2.0` — each
/// as its manifest and its devfile, with the facts a bundle import reads off
/// those bytes (`devfile::import_facts`) — and `go@2.6.0` as its devfile only.
async fn devfile_lab() -> (impl TestService, Lab) {
    use batlehub_core::services::protocols::devfile::import_facts;
    let manifest = |devfile: &str| {
        serde_json::json!({
            "schemaVersion": 2,
            "layers": [{
                "mediaType": "application/vnd.devfileio.devfile.layer.v1",
                "digest": format!("sha256:{}", devfile.repeat(64)),
                "size": 10,
                "annotations": {"org.opencontainers.image.title": "devfile.yaml"}
            }]
        })
        .to_string()
    };
    let devfile = |name: &str, version: &str| {
        format!(
            "schemaVersion: 2.2.2\nmetadata:\n  name: {name}\n  displayName: {name} runtime\n  \
             tags:\n    - Node.js\n  version: {version}\nstarterProjects:\n  - name: {name}-starter\n"
        )
    };
    let m221 = import_facts(Some("manifest"), manifest("a").as_bytes());
    let m220 = import_facts(Some("manifest"), manifest("b").as_bytes());
    holding_lab_extra(
        "devfile",
        true,
        &[
            ("nodejs", "2.2.1", Some("manifest"), m221),
            (
                "nodejs",
                "2.2.1",
                Some("layer/devfile.yaml"),
                import_facts(
                    Some("layer/devfile.yaml"),
                    devfile("nodejs", "2.2.1").as_bytes(),
                ),
            ),
            ("nodejs", "2.2.0", Some("manifest"), m220),
            (
                "nodejs",
                "2.2.0",
                Some("layer/devfile.yaml"),
                import_facts(
                    Some("layer/devfile.yaml"),
                    devfile("nodejs", "2.2.0").as_bytes(),
                ),
            ),
            (
                "go",
                "2.6.0",
                Some("layer/devfile.yaml"),
                import_facts(
                    Some("layer/devfile.yaml"),
                    devfile("go", "2.6.0").as_bytes(),
                ),
            ),
        ],
    )
    .await
}

fn stack<'a>(index: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    index.as_array()?.iter().find(|e| e["name"] == name)
}

#[actix_web::test]
async fn a_held_devfile_stack_gets_both_indexes_composed_from_what_is_held() {
    let (app, _lab) = devfile_lab().await;

    let resp = get(&app, &format!("/proxy/{REG}/v2index")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let v2 = body_of(resp).await;
    let node = stack(&v2, "nodejs").expect("nodejs is held");
    let versions: Vec<&str> = node["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["version"].as_str().unwrap())
        .collect();
    assert_eq!(versions, ["2.2.1", "2.2.0"]);
    assert_eq!(node["versions"][0]["default"], true);
    assert_eq!(
        node["versions"][0]["links"]["self"],
        "devfile-catalog/nodejs:2.2.1"
    );
    assert_eq!(
        node["versions"][0]["starterProjects"],
        serde_json::json!(["nodejs-starter"])
    );
    // The four fields Che's `isDevfileMetaData` requires, or it drops the tile.
    assert_eq!(node["displayName"], "nodejs runtime");
    assert_eq!(node["icon"], "");
    assert_eq!(node["tags"], serde_json::json!(["Node.js"]));
    assert!(
        stack(&v2, "go").is_some(),
        "a version held as its devfile alone is listed"
    );

    let legacy = body_of(get(&app, &format!("/proxy/{REG}/index/all")).await).await;
    let node = stack(&legacy, "nodejs").unwrap();
    assert_eq!(node["version"], "2.2.1");
    assert_eq!(node["links"]["self"], "devfile-catalog/nodejs:2.2.1");

    let samples = body_of(get(&app, &format!("/proxy/{REG}/index/sample")).await).await;
    assert_eq!(
        samples,
        serde_json::json!([]),
        "a sample's source is a git remote the air gap lacks"
    );
}

#[actix_web::test]
async fn a_held_devfile_is_served_through_the_composed_index_by_tag_and_by_digest() {
    let (app, _lab) = devfile_lab().await;
    let resp = get(&app, &format!("/proxy/{REG}/devfiles/nodejs")).await;
    assert_eq!(
        resp.status(),
        200,
        "the default of the composed index is held"
    );
    let resp = get(
        &app,
        &format!("/proxy/{REG}/v2/devfile-catalog/nodejs/manifests/2.2.0"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(header(&resp, "Docker-Content-Digest").is_some());
    let resp = get(
        &app,
        &format!(
            "/proxy/{REG}/v2/devfile-catalog/nodejs/blobs/sha256:{}",
            "a".repeat(64)
        ),
    )
    .await;
    assert_eq!(
        resp.status(),
        200,
        "the digest the held manifest's facts name"
    );
}

#[actix_web::test]
async fn a_blocked_held_devfile_version_leaves_the_composed_index() {
    let (app, lab) = devfile_lab().await;
    lab.repo
        .set_status(
            &PackageId::new(REG, "nodejs", "2.2.1"),
            PackageStatus::Blocked {
                reason: "known bad".into(),
                blocked_by: "admin".into(),
                blocked_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
    let v2 = body_of(get(&app, &format!("/proxy/{REG}/v2index")).await).await;
    let node = stack(&v2, "nodejs").unwrap();
    assert_eq!(node["versions"].as_array().unwrap().len(), 1, "{v2}");
    assert_eq!(node["versions"][0]["version"], "2.2.0");
    assert_eq!(
        node["versions"][0]["default"], true,
        "the default moves with it"
    );
}

// ── helm (RFC 0029 §6.11) ───────────────────────────────────────────────────

/// A disconnected helm registry holding `demo@1.1.0` and `@1.0.0` — each as its
/// archive with the index entry its `meta:` entry carries — and `demo@1.0.0`'s
/// `.prov`, which is a file of the version rather than another one.
async fn helm_lab() -> (impl TestService, Lab) {
    let facts = |v: &str| {
        serde_json::json!({"helm": {
            "apiVersion": "v2", "name": "demo", "version": v, "appVersion": "2.0",
            "description": "a held chart", "created": "2026-09-01T00:00:00Z"
        }})
    };
    holding_lab_extra(
        "helm",
        true,
        &[
            ("demo", "1.1.0", Some("chart"), facts("1.1.0")),
            ("demo", "1.0.0", Some("chart"), facts("1.0.0")),
            ("demo", "1.0.0", Some("prov"), serde_json::Value::Null),
        ],
    )
    .await
}

#[actix_web::test]
async fn a_held_chart_gets_its_index_composed_from_what_is_held() {
    let (app, _lab) = helm_lab().await;
    let resp = get(&app, &format!("/proxy/{REG}/helm/index.yaml")).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(header(&resp, "X-BatleHub-Listing"), Some("synthesised"));
    let text = String::from_utf8(actix_web::test::read_body(resp).await.to_vec()).unwrap();
    let index = batlehub_core::services::protocols::helm::parse_index(&text).unwrap();
    assert_eq!(
        batlehub_core::services::protocols::helm::versions_of(&index, "demo"),
        ["1.1.0", "1.0.0"],
        "one entry per held archive, the .prov is not a version"
    );
    let entry = &index["entries"]["demo"][0];
    assert_eq!(entry["description"], "a held chart");
    assert_eq!(entry["digest"].as_str().map(str::len), Some(64));
    assert_eq!(
        entry["urls"][0],
        format!("http://localhost:8080/proxy/{REG}/helm/charts/demo-1.1.0.tgz")
    );

    for file in ["demo-1.1.0.tgz", "demo-1.0.0.tgz", "demo-1.0.0.tgz.prov"] {
        let resp = get(&app, &format!("/proxy/{REG}/helm/charts/{file}")).await;
        assert_eq!(resp.status(), 200, "{file} is held and named by the index");
    }
}

/// `why` reads the metadata a bundle seeded under the key the install reads
/// (`…/tarball`): a held version is pullable, as `npm install` finds it. It
/// used to ask for the bare coordinate, miss, reach the offline client, and
/// answer "the upstream could not be read" for a package that installs.
#[actix_web::test]
async fn why_finds_a_held_version_under_the_downloads_key() {
    let (app, _lab) = holding_lab("npm", false, &[("lodash", "1.1.0", Some("tarball"))]).await;
    assert_eq!(get(&app, &tarball("1.1.0")).await.status(), 200);
    let resp = get(
        &app,
        &format!("/api/v1/packages/access?registry={REG}&name=lodash&version=1.1.0"),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body = body_of(resp).await;
    assert_eq!(body["headline"], "pullable", "{body}");
}

/// mise's versions host (RFC 0043 §5.3): an air-gapped listing is a `404` —
/// mise's cue to list from the tool's own registry, which composes from what it
/// holds — and is **not** a recorded miss, because no bundle could carry it.
/// Synthesis on, so the `404` is this kind's decision and not synthesis being
/// off.
#[actix_web::test]
async fn a_mise_versions_listing_is_a_404_and_not_a_recorded_miss() {
    let (app, lab) = holding_lab("mise-versions", true, &[]).await;
    for path in ["data/jq.toml", "tools/jq.toml"] {
        let resp = get(&app, &format!("/proxy/{REG}/mise-versions/{path}")).await;
        assert_eq!(resp.status(), 404, "{path}");
    }
    assert!(
        document_misses(&lab).await.is_empty(),
        "a listing no bundle can carry must not fill the record the next export reads"
    );
}

// ── RFC 0051: the package allowlist on an air-gapped instance ─────────────────

#[actix_web::test]
async fn an_out_of_range_version_is_refused_and_not_recorded_as_missing() {
    use batlehub_core::entities::RegistryKind;
    use batlehub_core::rules::{
        Allowlist, AllowlistEntrySpec, PackageAllowlistRule, PackageAllowlistVersionRule,
    };
    let parts = local_registry_app_parts(REG, "npm", RegistryMode::Proxy, None);
    let misses = InMemoryMissRecorder::new();
    let repo = Arc::clone(&parts.proxy_svc.repo);
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        let real = Arc::clone(hot.registries.get(REG).expect("the fixture built one"));
        hot.registries.insert(
            REG.to_owned(),
            Arc::new(OfflineRegistryClient::new(real, REG)) as Arc<dyn RegistryClient>,
        );
        hot.air_gap = AirGapPolicy {
            enabled: true,
            record_misses: true,
            miss_retention_days: 90,
            bundle_trusted_keys: vec!["a".repeat(64)],
            synthesise_listings: false,
        };
        hot.miss_recorder = Some(Arc::clone(&misses) as Arc<dyn MissRecorder>);
        let list = Arc::new(Allowlist::new(
            RegistryKind::Npm,
            &[AllowlistEntrySpec {
                name: "lodash".to_owned(),
                versions: Some(vec![">=4.17.21, <5".to_owned()]),
            }],
            vec![],
        ));
        hot.policies.insert(
            REG.to_owned(),
            Arc::new(RegistryPolicy {
                metadata_ttl: Some(Duration::ZERO),
                firewall_only: false,
                serve_stale_metadata: false,
                artifact_ttl: None,
                rules: vec![
                    Box::new(PackageAllowlistRule::new(Arc::clone(&list))),
                    Box::new(PackageAllowlistVersionRule::new(list)),
                    Box::new(BlockListRule::new(Arc::clone(&repo))),
                ],
            }),
        );
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;

    // Listed name, out of range: the offline client refuses the resolve, and
    // the version is judged anyway — a refusal, not a gap.
    let resp = get(&app, &tarball("1.1.0")).await;
    assert_eq!(
        resp.status(),
        403,
        "an out-of-range version is a refusal, not a 503"
    );
    let body = String::from_utf8_lossy(&actix_web::test::read_body(resp).await).into_owned();
    assert!(
        body.contains("version '1.1.0' of 'lodash' is not allowed"),
        "{body}"
    );

    // Unlisted name: refused before the offline client is asked.
    let resp = get(&app, &format!("/proxy/{REG}/left-pad/1.3.0/tarball")).await;
    assert_eq!(resp.status(), 403);

    let rows = misses
        .list(&MissFilter {
            kind: Some(MissKind::Artifact),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        rows.is_empty(),
        "a refused coordinate must not reach the next bundle's list: {rows:?}"
    );

    // In range, the miss is a real gap and is recorded as one.
    let resp = get(&app, &tarball("4.17.21")).await;
    assert_eq!(resp.status(), 503);
}

const PACKS: &str = "packs";

#[actix_web::test]
async fn a_caffeine_registry_publishes_and_serves_with_no_upstream() {
    let parts = local_registry_app_parts(PACKS, "caffeine", RegistryMode::Local, None);
    let misses = InMemoryMissRecorder::new();
    {
        let mut hot = parts.proxy_svc.hot.write().await;
        let real = Arc::clone(hot.registries.get(PACKS).expect("the fixture built one"));
        hot.registries.insert(
            PACKS.to_owned(),
            Arc::new(OfflineRegistryClient::new(real, PACKS)) as Arc<dyn RegistryClient>,
        );
        hot.air_gap = AirGapPolicy {
            enabled: true,
            record_misses: true,
            miss_retention_days: 90,
            bundle_trusted_keys: vec!["a".repeat(64)],
            synthesise_listings: false,
        };
        hot.miss_recorder = Some(Arc::clone(&misses) as Arc<dyn MissRecorder>);
    }
    let app = build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await;
    let base = format!("/proxy/{PACKS}/caffeine");
    let pack = caffeine_pack("notify", "2.1.0", "");
    let resp = call_service(
        &app,
        TestRequest::put()
            .uri(&format!("{base}/notify/2.1.0/notify-2.1.0.tar.zst"))
            .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
            .set_payload(pack.clone())
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 201);
    assert_eq!(
        get_json(&app, &format!("{base}/-/packs/notify")).await["latest"],
        "2.1.0"
    );
    assert_eq!(
        get_json(&app, &format!("{base}/-/packs/notify/2.1.0")).await["version"],
        "2.1.0"
    );
    assert_eq!(
        get_bytes(&app, &format!("{base}/notify/2.1.0/notify-2.1.0.tar.zst")).await,
        pack
    );
    assert_eq!(
        get(&app, &format!("{base}/-/packs/absent")).await.status(),
        404,
        "nothing to fetch: absent, not the air gap's 503"
    );
    assert!(misses
        .list(&MissFilter::default())
        .await
        .unwrap()
        .is_empty());
}

mod git_mirror {
    use super::*;
    use std::collections::{BTreeMap, HashMap};
    use std::io::Read;

    use actix_web::test::read_body;
    use batlehub_adapters::in_memory::InMemoryGitMirror;
    use batlehub_core::entities::{GitOid, GitRef, GitRepo, GitSnapshot, RegistryKind, Role};
    use batlehub_core::services::bundle::{
        write_bundle, BundleEntryKind, BundleManifest, BUNDLE_VERSION, BUNDLE_VERSION_GIT,
    };
    use batlehub_core::services::git::GitFacet;
    use ed25519_dalek::{Signer, SigningKey};

    const MAIN: &str = "1111111111111111111111111111111111111111";

    fn signer() -> (SigningKey, String) {
        let signing = SigningKey::from_bytes(&[5u8; 32]);
        let public = hex::encode(signing.verifying_key().to_bytes());
        (signing, public)
    }

    fn everyone() -> RbacFixture {
        RbacFixture {
            roles: HashMap::from([
                (Role::Anonymous, vec!["source:read".to_owned()]),
                (Role::User, vec!["source:read".to_owned()]),
                (Role::Admin, vec!["*".to_owned()]),
            ]),
            groups: HashMap::new(),
        }
    }

    async fn lab(
        mirror: Arc<InMemoryGitMirror>,
        air_gapped: bool,
        public: &str,
    ) -> impl TestService {
        let parts = local_registry_app_parts("gh", "github", RegistryMode::Proxy, None);
        {
            let mut hot = parts.proxy_svc.hot.write().await;
            hot.grants.insert(
                "gh".to_owned(),
                Arc::new(fixture_grants(
                    "gh",
                    "github",
                    &RegistryMode::Proxy,
                    &everyone(),
                )),
            );
            hot.git.insert(
                "gh".to_owned(),
                Arc::new(GitFacet {
                    kind: RegistryKind::Github,
                    mirror,
                    repos: vec!["rbenv/*".into()],
                    refs: vec!["refs/heads/*".into(), "refs/tags/*".into()],
                    max_repo_bytes: 1 << 20,
                    remote: "https://github.com".into(),
                }),
            );
            hot.air_gap = AirGapPolicy {
                enabled: air_gapped,
                record_misses: false,
                miss_retention_days: 90,
                bundle_trusted_keys: vec![public.to_owned()],
                synthesise_listings: false,
            };
        }
        build_local_registry_app(parts, batlehub_web::CargoIndexMap::default(), None).await
    }

    fn held(path: &str) -> GitSnapshot {
        GitSnapshot {
            repo: GitRepo::parse(RegistryKind::Github, "gh", path).unwrap(),
            generation: 41,
            previous: None,
            fetched_at: chrono::Utc::now() - chrono::Duration::days(30),
            head: Some("refs/heads/main".into()),
            refs: vec![GitRef {
                name: "refs/heads/main".into(),
                target: GitOid::parse(MAIN).unwrap(),
                peeled: None,
                date: None,
            }],
            packs: Vec::new(),
        }
    }

    fn unpack(tar_bytes: &[u8]) -> (BundleManifest, BTreeMap<String, Vec<u8>>, Vec<String>) {
        let mut archive = tar::Archive::new(tar_bytes);
        let mut names = Vec::new();
        let mut blobs = BTreeMap::new();
        let mut manifest = None;
        for member in archive.entries().unwrap() {
            let mut member = member.unwrap();
            let name = member.path().unwrap().to_string_lossy().into_owned();
            let mut bytes = Vec::new();
            member.read_to_end(&mut bytes).unwrap();
            if name == "manifest.json" {
                manifest = Some(serde_json::from_slice(&bytes).unwrap());
            } else if let Some(d) = name.strip_prefix("blobs/") {
                assert_eq!(batlehub_core::services::integrity::sha256_hex(&bytes), d);
                blobs.insert(d.to_owned(), bytes);
            }
            names.push(name);
        }
        (manifest.expect("a manifest"), blobs, names)
    }

    fn sign(
        signing: &SigningKey,
        m: &BundleManifest,
        blobs: &BTreeMap<String, Vec<u8>>,
    ) -> Vec<u8> {
        let sig = signing.sign(&m.to_signed_bytes().unwrap()).to_bytes();
        let mut out = Vec::new();
        write_bundle(&mut out, m, &sig, |d| blobs.get(d).cloned()).unwrap();
        out
    }

    async fn import<S: TestService>(app: &S, body: Vec<u8>) -> actix_web::dev::ServiceResponse {
        call_service(
            app,
            TestRequest::post()
                .uri("/api/v1/admin/bundle/import")
                .insert_header(("Authorization", bearer(ADMIN_TOKEN)))
                .insert_header(("Content-Type", "application/octet-stream"))
                .set_payload(body)
                .to_request(),
        )
        .await
    }

    async fn exported(
        signing: &SigningKey,
        public: &str,
    ) -> (BundleManifest, BTreeMap<String, Vec<u8>>) {
        let connected_mirror = Arc::new(InMemoryGitMirror::new());
        connected_mirror.put(held("rbenv/ruby-build"));
        let connected = lab(Arc::clone(&connected_mirror), false, public).await;
        let resp = call_service(
            &connected,
            admin_get("/api/v1/admin/registries/gh/git/export"),
        )
        .await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/x-tar"
        );
        let (manifest, blobs, names) = unpack(&read_body(resp).await);
        assert_eq!(
            names.last().map(String::as_str),
            Some("manifest.json"),
            "manifest last"
        );
        assert_eq!(manifest.bundle_version, BUNDLE_VERSION_GIT);
        assert!(!manifest.entries.is_empty());
        for e in &manifest.entries {
            assert_eq!(e.kind, BundleEntryKind::GitMirror);
            assert_eq!(e.package_name.as_deref(), Some("rbenv/ruby-build"));
            assert!(e.key.starts_with("git/gh/rbenv/ruby-build/-/"), "{}", e.key);
        }
        let _ = signing;
        (manifest, blobs)
    }

    #[actix_web::test]
    async fn a_mirror_crosses_the_gap_and_is_served_frozen_on_the_other_side() {
        let (signing, public) = signer();
        let (manifest, blobs) = exported(&signing, &public).await;

        let mirror = Arc::new(InMemoryGitMirror::new());
        let disconnected = lab(Arc::clone(&mirror), true, &public).await;
        let resp = import(&disconnected, sign(&signing, &manifest, &blobs)).await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert_eq!(v["rejected"], 0, "{v}");
        assert_eq!(v["imported"], manifest.entries.len(), "{v}");

        let resp = call_service(
            &disconnected,
            TestRequest::get()
                .uri("/proxy/gh/rbenv/ruby-build/info/refs?service=git-upload-pack")
                .insert_header(("Git-Protocol", "version=2"))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let body = String::from_utf8_lossy(&read_body(resp).await).into_owned();
        assert!(body.contains(&format!("{MAIN} refs/heads/main")), "{body}");
        assert_eq!(
            mirror.refresh_calls(),
            0,
            "an air-gapped instance never fetches"
        );
    }

    #[actix_web::test]
    async fn a_git_bundle_declaring_the_wrong_version_is_refused_whole() {
        let (signing, public) = signer();
        let (manifest, blobs) = exported(&signing, &public).await;
        let mirror = Arc::new(InMemoryGitMirror::new());
        let disconnected = lab(Arc::clone(&mirror), true, &public).await;
        for version in [BUNDLE_VERSION, BUNDLE_VERSION_GIT + 1] {
            let m = BundleManifest {
                bundle_version: version,
                bundle_id: format!("v{version}"),
                ..manifest.clone()
            };
            let resp = import(&disconnected, sign(&signing, &m, &blobs)).await;
            assert_eq!(resp.status(), 400, "version {version}");
        }
        assert_eq!(
            batlehub_core::ports::GitMirror::snapshot(
                mirror.as_ref(),
                &GitRepo::parse(RegistryKind::Github, "gh", "rbenv/ruby-build").unwrap()
            )
            .await
            .unwrap(),
            None,
            "nothing half-imported"
        );
    }

    #[actix_web::test]
    async fn a_repository_the_disconnected_side_does_not_list_is_rejected() {
        let (signing, public) = signer();
        let (mut manifest, blobs) = exported(&signing, &public).await;
        for e in &mut manifest.entries {
            e.package_name = Some("pyenv/pyenv".into());
        }
        let disconnected = lab(Arc::new(InMemoryGitMirror::new()), true, &public).await;
        let resp = import(&disconnected, sign(&signing, &manifest, &blobs)).await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = actix_web::test::read_body_json(resp).await;
        assert_eq!(v["imported"], 0, "{v}");
        assert!(
            v["rejections"][0]
                .as_str()
                .is_some_and(|r| r.contains("not listed")),
            "{v}"
        );
    }

    #[actix_web::test]
    async fn the_export_needs_a_system_verb_and_a_git_facet() {
        let (_, public) = signer();
        let app = lab(Arc::new(InMemoryGitMirror::new()), false, &public).await;
        let resp = call_service(
            &app,
            TestRequest::get()
                .uri("/api/v1/admin/registries/gh/git/export")
                .insert_header(("Authorization", bearer(USER_TOKEN)))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), 403);
        let resp = call_service(&app, admin_get("/api/v1/admin/registries/nope/git/export")).await;
        assert_eq!(resp.status(), 404);
    }
}
