//! RFC 0057 phase 0 against a real PostgreSQL: a row whose action this
//! version does not know — what a newer version wrote, read after a rollback —
//! is kept by every reader of `access_events` instead of failing its range.
//! It is listed as `other` with its stored text, sealed and verified with the
//! digest the newer version computes, kept by an access-class purge, and
//! pseudonymised by an erasure.
//!
//!   DATABASE_URL=postgresql://batlehub:changeme@localhost/batlehub \
//!     cargo test -p batlehub-adapters --test it pg_audit_unknown_action::

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};

use batlehub_adapters::db::packages::PoolOptions;
use batlehub_adapters::db::{PgAdvisoryLeader, PgPackageRepository};
use batlehub_core::entities::audit_seal::canonical_row;
use batlehub_core::entities::{
    AccessAction, AccessEvent, AccessResult, CallerNet, EventFilter, Identity, PackageId, Role,
};
use batlehub_core::ports::{AuditTrailStore, PackageRepository};
use batlehub_core::services::audit_trail::{AuditPolicy, AuditTrailService};
use batlehub_core::services::signature::VsxSigningKey;

const SEED: &str = "9d61b19deffeba00aa3f3b6e3b0fe6a3f3a76b08e2c0a3f3b6e3b0fe6a3f3a76";
const STEP: i64 = 300;

fn at(secs: i64) -> DateTime<Utc> {
    let t0 = 1_790_000_100 - 1_790_000_100 % STEP;
    Utc.timestamp_opt(t0 + secs, 0).unwrap()
}

fn admin() -> Identity {
    Identity {
        user_id: Some("admin".into()),
        role: Role::Admin,
        auth_provider: None,
        groups: vec![],
    }
}

#[tokio::test]
async fn an_unknown_action_is_listed_sealed_kept_and_erased() {
    let Some((url, name)) = common::fresh_database("unknown_action").await else {
        return;
    };
    let repo = Arc::new(
        PgPackageRepository::new(
            &url,
            PoolOptions {
                max_connections: 4,
                min_connections: 0,
                acquire_timeout_secs: 5,
            },
        )
        .await
        .expect("connect to the test database"),
    );
    repo.run_migrations().await.expect("run migrations");

    // Two rows a newer version wrote: `publish` (RFC 0057 phase 1) and a
    // multi-word action, whose serde spelling drops the `_`. Written as a
    // known action, then renamed with SQL, which is what the newer binary's
    // insert leaves in the column.
    for (raw, secs) in [("publish", 2 * STEP + 5), ("fake_action", 2 * STEP + 6)] {
        let mut e = AccessEvent::about_identity(
            AccessAction::Download,
            Some("carol".into()),
            Role::User,
            AccessResult::Allowed,
            CallerNet {
                ip: Some("203.0.113.9".into()),
                user_agent: Some("npm/11.6.2".into()),
            },
            Some("checksum=sha512-abc size=4182 via=npm".into()),
        );
        e.package_id = Some(PackageId::new("npm-local", "left-pad", "1.3.0"));
        e.timestamp = at(secs);
        let id = e.id;
        repo.record_access(e).await.unwrap();
        sqlx::query("UPDATE access_events SET action = $1 WHERE id = $2")
            .bind(raw)
            .bind(id)
            .execute(&repo.pool())
            .await
            .unwrap();
    }

    // The list (and the export, which reads through it) keeps both rows.
    let listed = repo.list_events(EventFilter::new()).await.unwrap();
    let mut raws: Vec<&str> = listed
        .iter()
        .filter(|e| e.action == AccessAction::Other)
        .filter_map(|e| e.action_raw.as_deref())
        .collect();
    raws.sort_unstable();
    assert_eq!(raws, ["fake_action", "publish"]);
    let publish = listed
        .iter()
        .find(|e| e.action_raw.as_deref() == Some("publish"))
        .unwrap();
    let json = serde_json::to_value(publish).unwrap();
    assert_eq!(json["action"], "other");
    assert_eq!(json["action_raw"], "publish");
    // What the newer version hashes for the same row.
    let canonical = canonical_row(publish);
    assert!(canonical.contains(r#""action":"publish""#), "{canonical}");
    assert!(!canonical.contains("action_raw"), "{canonical}");
    let fake = listed
        .iter()
        .find(|e| e.action_raw.as_deref() == Some("fake_action"))
        .unwrap();
    assert!(canonical_row(fake).contains(r#""action":"fakeaction""#));

    let svc = AuditTrailService::new(
        repo.clone(),
        repo.clone(),
        Arc::new(PgAdvisoryLeader::new(repo.pool(), 0x0057_0000)),
        AuditPolicy {
            sealing: Some((
                Duration::from_secs(STEP as u64),
                VsxSigningKey::from_seed_hex(SEED, None).unwrap(),
            )),
            erasure_key: Some("an-erasure-key-that-is-long-enough-0123".into()),
            ..AuditPolicy::default()
        },
    );
    assert_eq!(svc.seal_tick(at(4 * STEP)).await.unwrap().len(), 1);
    let report = svc.verify(None, None, None).await.unwrap();
    assert!(report.ok, "{:?}", report.failures);

    // Security class: an access-class purge past both rows leaves them.
    svc.purge_access_before(at(10 * STEP), &admin(), CallerNet::unknown())
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM access_events WHERE action IN ('publish', 'fake_action')",
    )
    .fetch_one(&repo.pool())
    .await
    .unwrap();
    assert_eq!(left, 2);

    // Erasure reaches them, and the chain still verifies.
    let erased = svc
        .erase("carol", false, &admin(), CallerNet::unknown())
        .await
        .unwrap();
    assert!(erased.audit_rows >= 2, "{erased:?}");
    let carol: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM access_events WHERE user_id = 'carol'")
            .fetch_one(&repo.pool())
            .await
            .unwrap();
    assert_eq!(carol, 0);
    let report = svc.verify(None, None, None).await.unwrap();
    assert!(report.ok, "{:?}", report.failures);
    assert!(!repo.seal_records().await.unwrap().is_empty());

    drop(repo);
    common::drop_database(&name).await;
}
