//! RFC 0036 §6.3–6.4 against a real PostgreSQL: the seal chain, a row edited
//! with SQL behind its back, and every lifecycle change — pseudonymisation,
//! retention, a purge, an erasure — leaving the chain verifiable.
//!
//! The chain is one per database, so the test makes a database of its own
//! rather than sharing one a previous run sealed.
//!
//! Requires a running PostgreSQL instance. Set `DATABASE_URL` to opt in:
//!
//!   DATABASE_URL=postgresql://batlehub:changeme@localhost/batlehub \
//!     cargo test -p batlehub-adapters --test it pg_audit_lifecycle::

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};

use batlehub_adapters::db::packages::PoolOptions;
use batlehub_adapters::db::{PgAdvisoryLeader, PgPackageRepository};
use batlehub_core::entities::{
    AccessAction, AccessEvent, AccessResult, CallerNet, Identity, PackageId, Role, SealKind,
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

fn row(action: AccessAction, user: &str, secs: i64) -> AccessEvent {
    let mut e = AccessEvent::about_identity(
        action,
        Some(user.into()),
        Role::User,
        AccessResult::Allowed,
        CallerNet {
            ip: Some("203.0.113.77".into()),
            user_agent: Some("npm/10.9.0".into()),
        },
        None,
    );
    if action == AccessAction::Download {
        e.package_id = Some(PackageId::new("npm", "left-pad", "1.3.0"));
    }
    e.timestamp = at(secs);
    e
}

/// Each service gets its own lock key: an advisory lock is per session, so
/// two services sharing one in one process would each refuse the other.
fn service(repo: &Arc<PgPackageRepository>, policy: AuditPolicy, key: i64) -> AuditTrailService {
    AuditTrailService::new(
        repo.clone(),
        repo.clone(),
        Arc::new(PgAdvisoryLeader::new(repo.pool(), key)),
        policy,
    )
}

fn sealing() -> AuditPolicy {
    AuditPolicy {
        sealing: Some((
            Duration::from_secs(STEP as u64),
            VsxSigningKey::from_seed_hex(SEED, None).unwrap(),
        )),
        erasure_key: Some("an-erasure-key-that-is-long-enough-0123".into()),
        ..AuditPolicy::default()
    }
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
async fn the_chain_survives_the_lifecycle_and_catches_an_sql_edit() {
    let Some((url, name)) = common::fresh_database("audit").await else {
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

    for (action, user, secs) in [
        (AccessAction::Download, "alice", 2 * STEP + 5),
        (AccessAction::SignIn, "alice", 2 * STEP + 6),
        (AccessAction::Download, "bob", 3 * STEP + 5),
        (AccessAction::Download, "alice", 4 * STEP + 5),
    ] {
        repo.record_access(row(action, user, secs)).await.unwrap();
    }
    // Grants an admin wrote about alice, and about someone whose id starts
    // with hers: erasure must rename the first by its `detail` and leave the
    // second (RFC 0036 §13). In alice's window, which nothing below edits.
    for (subject, secs) in [("alice", 2 * STEP + 7), ("alice2", 2 * STEP + 8)] {
        let mut e = row(AccessAction::GrantWrite, "admin", secs);
        e.detail = Some(format!("subject=user:{subject} actions=read"));
        repo.record_access(e).await.unwrap();
    }

    // Seal: the first tick seals the newest closed window, the next ones the rest.
    let svc = service(&repo, sealing(), 0x0036_5ea1);
    assert_eq!(svc.seal_tick(at(4 * STEP)).await.unwrap().len(), 1);
    assert_eq!(svc.seal_tick(at(6 * STEP)).await.unwrap().len(), 2);
    let report = svc.verify(None, None, None).await.unwrap();
    assert!(report.ok, "{:?}", report.failures);
    assert_eq!(report.windows_checked, 3);

    // The lifecycle, sealed windows and all: pseudonymise, then erase, then purge.
    let lifecycle = service(
        &repo,
        AuditPolicy {
            pseudonymise_after: Some(chrono::Duration::seconds(1)),
            ..sealing()
        },
        0x0036_5ea2,
    );
    assert!(
        lifecycle
            .lifecycle_tick(at(6 * STEP))
            .await
            .unwrap()
            .pseudonymised
            >= 3
    );
    let erased = svc
        .erase("alice", false, &admin(), CallerNet::unknown())
        .await
        .unwrap();
    assert!(erased.audit_rows >= 3);
    let grant_details: Vec<String> = sqlx::query_scalar(
        "SELECT detail FROM access_events WHERE action = 'grant_write' ORDER BY created_at",
    )
    .fetch_all(&repo.pool())
    .await
    .unwrap();
    assert_eq!(
        grant_details,
        [
            format!("subject=user:{} actions=read", erased.pseudonym),
            "subject=user:alice2 actions=read".to_owned(),
        ]
    );
    svc.purge_access_before(at(3 * STEP), &admin(), CallerNet::unknown())
        .await
        .unwrap();
    let kinds: Vec<SealKind> = repo
        .seal_records()
        .await
        .unwrap()
        .iter()
        .map(|r| r.kind)
        .collect();
    assert!(
        kinds.contains(&SealKind::Amend) && kinds.contains(&SealKind::Expire),
        "{kinds:?}"
    );
    let report = svc.verify(None, None, None).await.unwrap();
    assert!(
        report.ok,
        "the lifecycle broke the chain: {:?}",
        report.failures
    );
    let head = report.head.unwrap();

    // The edit an attacker with SQL access makes.
    sqlx::query(
        "UPDATE access_events SET user_id = 'mallory' WHERE created_at >= $1 AND created_at < $2",
    )
    .bind(at(3 * STEP))
    .bind(at(4 * STEP))
    .execute(&repo.pool())
    .await
    .unwrap();
    let report = svc.verify(None, None, Some(&head)).await.unwrap();
    assert!(!report.ok);
    assert_eq!(report.failures[0].window_start, Some(at(3 * STEP)));

    // Undo the edit — the window held bob's download — so what fails next is
    // the truncation alone.
    sqlx::query("UPDATE access_events SET user_id = 'bob' WHERE user_id = 'mallory'")
        .execute(&repo.pool())
        .await
        .unwrap();
    assert!(
        svc.verify(None, None, Some(&head)).await.unwrap().ok,
        "the edit is undone"
    );

    // `reason_code` is sealed too: rewriting why a download was refused is
    // the same tampering as rewriting who asked (RFC 0040 decision 39).
    let forge =
        "UPDATE access_events SET reason_code = $3 WHERE created_at >= $1 AND created_at < $2";
    sqlx::query(forge)
        .bind(at(3 * STEP))
        .bind(at(4 * STEP))
        .bind("BLOCK_LIST")
        .execute(&repo.pool())
        .await
        .unwrap();
    assert!(!svc.verify(None, None, Some(&head)).await.unwrap().ok);
    sqlx::query(forge)
        .bind(at(3 * STEP))
        .bind(at(4 * STEP))
        .bind(None::<String>)
        .execute(&repo.pool())
        .await
        .unwrap();
    assert!(svc.verify(None, None, Some(&head)).await.unwrap().ok);

    // A truncated tail. Deleting a lifecycle record is caught without help —
    // its window's rows then match no record — so the case §5.3 is about is a
    // tail of plain seals: two more (empty) windows, and the newest dropped.
    assert_eq!(svc.seal_tick(at(8 * STEP)).await.unwrap().len(), 2);
    let head = svc.verify(None, None, None).await.unwrap().head.unwrap();
    sqlx::query("DELETE FROM audit_seals WHERE seq = (SELECT MAX(seq) FROM audit_seals)")
        .execute(&repo.pool())
        .await
        .unwrap();
    assert!(
        svc.verify(None, None, None).await.unwrap().ok,
        "a shorter chain is valid alone"
    );
    let report = svc.verify(None, None, Some(&head)).await.unwrap();
    assert!(!report.ok);
    assert!(
        report
            .failures
            .iter()
            .any(|f| f.reason.contains("truncated")),
        "{:?}",
        report.failures
    );

    drop(repo);
    common::drop_database(&name).await;
}

/// Review finding 9 (RFC 0015-bis §9): erasing `jdoe`, whom one organisation
/// lists under two providers, used to rename both rows to one pseudonym and
/// fail on the members' primary key, rolling the token revocation back with
/// it, on every retry. Now the two collapse into one row with the stronger
/// role; `user:oidc:corp:jdoe`, someone else whose id ends the same, is left
/// alone; the org member audit rows, the creator and a deleted organisation's
/// tombstone are renamed too, and the token is revoked.
#[tokio::test]
async fn erasure_collapses_an_id_listed_under_two_providers() {
    use batlehub_core::ports::{NewUserToken, TokenOwner, UserTokenRepository};

    let Some((url, name)) = common::fresh_database("erase").await else {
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
    let pool = repo.pool();
    for sql in [
        "INSERT INTO organisations (slug, name, created_by) VALUES
             ('acme', 'Acme', 'oidc:jdoe'), ('beta', 'Beta', 'oidc:corp:jdoe')",
        "INSERT INTO org_members (org_slug, subject, role) VALUES
             ('acme', 'user:oidc:jdoe', 'member'),
             ('acme', 'user:ldap:jdoe', 'owner'),
             ('acme', 'user:oidc:corp:jdoe', 'member'),
             ('beta', 'user:ldap:jdoe', 'maintainer'),
             ('beta', 'user:oidc:jdoe2', 'owner')",
        "INSERT INTO org_slug_tombstones (slug, created_by) VALUES ('gone', 'ldap:jdoe')",
    ] {
        sqlx::query(sql).execute(&pool).await.expect(sql);
    }
    let owner = TokenOwner::new("oidc", "jdoe");
    repo.create_token(NewUserToken {
        id: uuid::Uuid::new_v4(),
        owner: &owner,
        name: "ci",
        token_hash: "hash-jdoe-ci",
        role: Role::User,
        expires_at: Utc::now() + chrono::Duration::days(30),
        groups: &[],
    })
    .await
    .expect("mint");
    for (action, detail) in [
        (
            AccessAction::OrgMemberSet,
            "subject=user:oidc:jdoe org=acme before=none after=member",
        ),
        (
            AccessAction::OrgMemberRemoved,
            "subject=user:ldap:jdoe org=acme before=member",
        ),
        (
            AccessAction::OrgMemberSet,
            "subject=user:oidc:corp:jdoe org=acme before=none after=member",
        ),
    ] {
        let mut e = row(action, "admin", 2 * STEP + 7);
        e.detail = Some(detail.to_owned());
        repo.record_access(e).await.unwrap();
    }
    repo.flush_access_events().await;

    let svc = service(
        &repo,
        AuditPolicy {
            erasure_key: sealing().erasure_key,
            ..AuditPolicy::default()
        },
        0x0015_e4a5,
    );
    let erased = svc
        .erase("jdoe", false, &admin(), CallerNet::unknown())
        .await
        .expect("the erasure completes");
    let p = &erased.pseudonym;
    assert_eq!(erased.tokens, 1);

    let members: Vec<(String, String, String)> =
        sqlx::query_as("SELECT org_slug, subject, role FROM org_members ORDER BY 1, 2")
            .fetch_all(&pool)
            .await
            .unwrap();
    let want = |o: &str, s: &str, r: &str| (o.to_owned(), s.to_owned(), r.to_owned());
    let mut expected = vec![
        want("acme", &format!("user:{p}"), "owner"),
        want("acme", "user:oidc:corp:jdoe", "member"),
        want("beta", &format!("user:{p}"), "maintainer"),
        want("beta", "user:oidc:jdoe2", "owner"),
    ];
    expected.sort();
    assert_eq!(members, expected);

    let creators: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT created_by FROM organisations UNION ALL
         SELECT created_by FROM org_slug_tombstones ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut want_creators = vec![
        Some(p.clone()),
        Some(p.clone()),
        Some("oidc:corp:jdoe".into()),
    ];
    want_creators.sort();
    assert_eq!(creators, want_creators);

    let (token_user, revoked): (String, bool) =
        sqlx::query_as("SELECT user_id, revoked_at IS NOT NULL FROM user_tokens")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((token_user.as_str(), revoked), (p.as_str(), true));

    let mut details: Vec<String> = sqlx::query_scalar(
        "SELECT detail FROM access_events WHERE action IN ('org_member_set', 'org_member_removed')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    details.sort();
    let mut want_details = vec![
        format!("subject=user:{p} org=acme before=none after=member"),
        format!("subject=user:{p} org=acme before=member"),
        "subject=user:oidc:corp:jdoe org=acme before=none after=member".to_owned(),
    ];
    want_details.sort();
    assert_eq!(details, want_details);

    drop(svc);
    drop(repo);
    common::drop_database(&name).await;
}
