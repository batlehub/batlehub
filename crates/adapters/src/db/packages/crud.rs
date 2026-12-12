use super::{
    action_to_str, map_package_summary, prepare_registries_param, role_to_str, AccessAction,
    AccessEvent, AccessResult, CoreError, DateTime, DbResultExt, PackageFilter, PackageId,
    PackageStatus, PackageSummary, PgPool, Row, Utc, Uuid,
};

pub(super) async fn record_access_impl(
    pool: &PgPool,
    event: &AccessEvent,
) -> Result<(), CoreError> {
    let (outcome, deny_reason): (&str, Option<String>) = match &event.result {
        AccessResult::Allowed => ("allowed", None),
        AccessResult::Denied { reason } => ("denied", Some(reason.clone())),
        AccessResult::ProxyError { reason } => ("error", Some(reason.clone())),
    };

    // Account-wide/network-wide actions (e.g. block_user, block_ip) carry no
    // package coordinate; the columns are nullable to allow this (migration
    // 030_access_events_nullable_target.sql).
    let registry = event.package_id.as_ref().map(|p| p.registry.as_str());
    let package_name = event.package_id.as_ref().map(|p| p.name.as_str());
    let package_version = event.package_id.as_ref().map(|p| p.version.as_str());
    let package_artifact = event
        .package_id
        .as_ref()
        .and_then(|p| p.artifact.as_deref());

    // Ensure the package appears in list_packages by creating an 'available' status
    // row on first access. DO NOTHING preserves any existing blocked status.
    // Restricted to the actions that always carry a real, version-specific
    // package coordinate — ownership/visibility/account-wide actions must not
    // spuriously create (or reuse an empty-version) package_statuses row.
    let creates_status_row = event.package_id.is_some()
        && matches!(event.result, AccessResult::Allowed)
        && matches!(
            event.action,
            AccessAction::Download
                | AccessAction::ViewMetadata
                | AccessAction::Block
                | AccessAction::Unblock
        );

    // One statement, not two: this runs on every read, and the status insert
    // is a no-op after a coordinate's first one. A data-modifying `WITH` runs
    // exactly once whether or not the outer statement reads it.
    let query = sqlx::query(
        r#"
        WITH event AS (
            INSERT INTO access_events
                (id, user_id, user_role, registry, package_name, package_version,
                 package_artifact, action, outcome, deny_reason, created_at,
                 ip_address, user_agent, throttled_count, detail, reason_code)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $16, $17, $18)
        )
        INSERT INTO package_statuses
            (id, registry, package_name, package_version, package_artifact,
             status, updated_at)
        SELECT $14, $4, $5, $6, $7, 'available', NOW()
        WHERE $15
        ON CONFLICT (registry, package_name, package_version, COALESCE(package_artifact, ''))
        DO NOTHING
        "#,
    )
    .bind(event.id)
    .bind(&event.user_id)
    .bind(role_to_str(&event.user_role))
    .bind(registry)
    .bind(package_name)
    .bind(package_version)
    .bind(package_artifact)
    .bind(action_to_str(&event.action))
    .bind(outcome)
    .bind(deny_reason)
    .bind(event.timestamp)
    .bind(&event.ip_address)
    .bind(&event.user_agent)
    .bind(Uuid::new_v4())
    .bind(creates_status_row)
    .bind(event.throttled_count.map(|n| n as i32))
    .bind(&event.detail)
    .bind(&event.reason_code)
    .execute(pool);
    crate::db::timed_query("record_access", query)
        .await
        .db_err()?;

    Ok(())
}

/// Both reads of the trait default in one: the coordinate's own row sorts
/// before the bare version's (`IS NULL` is false first), so a block on the
/// artifact is the reason reported when both exist, as it was before.
pub(super) async fn covering_block_impl(
    pool: &PgPool,
    pkg: &PackageId,
) -> Result<Option<String>, CoreError> {
    let row = sqlx::query(
        r#"
        SELECT block_reason
        FROM package_statuses
        WHERE registry = $1 AND package_name = $2 AND package_version = $3
          AND (package_artifact IS NOT DISTINCT FROM $4 OR package_artifact IS NULL)
          AND status = 'blocked'
        ORDER BY package_artifact IS NULL
        LIMIT 1
        "#,
    )
    .bind(&pkg.registry)
    .bind(&pkg.name)
    .bind(&pkg.version)
    .bind(&pkg.artifact)
    .fetch_optional(pool)
    .await
    .db_err()?;

    Ok(row.map(|r| {
        r.get::<Option<String>, _>("block_reason")
            .unwrap_or_default()
    }))
}

/// [`covering_block_impl`] for many coordinates in one statement, into the
/// read cache (`POST …/packages/access/batch`). Best effort: on an error, or
/// with the cache not live, each coordinate is read on its own as before.
pub(super) async fn prefetch_covering_blocks(
    pool: &PgPool,
    caches: &crate::db::read_cache::ReadCaches,
    pkgs: &[PackageId],
) {
    let c = &caches.blocks;
    let keys: Vec<crate::db::read_cache::BlockKey> = pkgs
        .iter()
        .map(|p| {
            (
                p.registry.clone(),
                p.name.clone(),
                p.version.clone(),
                p.artifact.clone(),
            )
        })
        .collect();
    let missing = c.missing(&keys);
    if missing.is_empty() {
        return;
    }
    let ticket = c.ticket();
    let mut cols: BlockColumns<'_> = Default::default();
    for (r, n, v, a) in &missing {
        cols[0].push(Some(r));
        cols[1].push(Some(n));
        cols[2].push(Some(v));
        cols[3].push(a.as_deref());
    }
    let Ok(reasons) = covering_blocks_of(pool, &cols).await else {
        return;
    };
    for (key, reason) in missing.iter().zip(reasons) {
        c.put(ticket, (*key).clone(), reason);
    }
}

/// [`covering_block_impl`] for many coordinates in one statement, in order.
pub(super) async fn covering_blocks_impl(
    pool: &PgPool,
    pkgs: &[PackageId],
) -> Result<Vec<Option<String>>, CoreError> {
    if pkgs.is_empty() {
        return Ok(Vec::new());
    }
    let mut cols: BlockColumns<'_> = Default::default();
    for p in pkgs {
        cols[0].push(Some(&p.registry));
        cols[1].push(Some(&p.name));
        cols[2].push(Some(&p.version));
        cols[3].push(p.artifact.as_deref());
    }
    covering_blocks_of(pool, &cols).await
}

/// Registry, name, version and artifact, one entry per coordinate.
type BlockColumns<'a> = [Vec<Option<&'a str>>; 4];

async fn covering_blocks_of(
    pool: &PgPool,
    cols: &BlockColumns<'_>,
) -> Result<Vec<Option<String>>, CoreError> {
    let rows = sqlx::query(
        r#"
        SELECT q.i, b.block_reason, b.found
        FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[]) WITH ORDINALITY
             AS q(registry, name, version, artifact, i)
        LEFT JOIN LATERAL (
            SELECT block_reason, TRUE AS found
            FROM package_statuses ps
            WHERE ps.registry = q.registry AND ps.package_name = q.name
              AND ps.package_version = q.version
              AND (ps.package_artifact IS NOT DISTINCT FROM q.artifact OR ps.package_artifact IS NULL)
              AND ps.status = 'blocked'
            ORDER BY ps.package_artifact IS NULL
            LIMIT 1
        ) b ON TRUE
        "#,
    )
    .bind(&cols[0])
    .bind(&cols[1])
    .bind(&cols[2])
    .bind(&cols[3])
    .fetch_all(pool)
    .await
    .db_err()?;
    let mut out = vec![None; cols[0].len()];
    for r in rows {
        let slot = usize::try_from(r.get::<i64, _>("i"))
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| out.get_mut(i));
        if let Some(slot) = slot {
            *slot = r.get::<Option<bool>, _>("found").map(|_| {
                r.get::<Option<String>, _>("block_reason")
                    .unwrap_or_default()
            });
        }
    }
    Ok(out)
}

/// Every blocked version of one package.
///
/// Deliberately not routed through `list_packages_impl`: that query LATERAL-joins
/// `access_events` twice to compute audit counts nobody needs here, and this runs
/// on every version-listing request. One indexed predicate, one column.
///
/// Rows are matched on `(registry, package_name)` regardless of
/// `package_artifact`, so blocking a single artifact of a multi-file version
/// (a Maven classifier, say) hides that version from the listing entirely. That
/// is the safe direction: a version whose bytes are partly blocked should not be
/// advertised as installable.
pub(super) async fn blocked_versions_impl(
    pool: &PgPool,
    registry: &str,
    name: &str,
) -> Result<Vec<String>, CoreError> {
    let rows = sqlx::query(
        r#"
        SELECT DISTINCT package_version
        FROM package_statuses
        WHERE registry = $1 AND package_name = $2 AND status = 'blocked'
        "#,
    )
    .bind(registry)
    .bind(name)
    .fetch_all(pool)
    .await
    .db_err()?;

    Ok(rows.into_iter().map(|r| r.get("package_version")).collect())
}

/// Every blocked `(name, version)` in one registry — [`blocked_versions_impl`]
/// for the whole registry, with the same artifact rule.
///
/// The trait's default answers through `list_packages`, whose correlated
/// `access_events` counts run once per blocked row; a whole-registry document
/// (a helm `index.yaml`) asks this on every request, and the audit table only
/// grows. The cap is the default's.
pub(super) async fn blocked_in_registry_impl(
    pool: &PgPool,
    registry: &str,
) -> Result<Vec<(String, String)>, CoreError> {
    let rows = sqlx::query(
        r#"
        SELECT DISTINCT package_name, package_version
        FROM package_statuses
        WHERE registry = $1 AND status = 'blocked'
        LIMIT $2
        "#,
    )
    .bind(registry)
    .bind(batlehub_core::ports::MAX_BLOCKED_VERSIONS_PER_REGISTRY as i64)
    .fetch_all(pool)
    .await
    .db_err()?;

    Ok(rows
        .into_iter()
        .map(|r| (r.get("package_name"), r.get("package_version")))
        .collect())
}

/// The newest `blocked_at` among one package's block rows (RFC 0031 §4.4).
///
/// A single indexed aggregate rather than the default's listing query, for the
/// same reason [`blocked_versions_impl`] overrides its own default.
pub(super) async fn blocked_changed_at_impl(
    pool: &PgPool,
    registry: &str,
    name: &str,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, CoreError> {
    let row = sqlx::query(
        r#"
        SELECT MAX(blocked_at) AS newest
        FROM package_statuses
        WHERE registry = $1 AND package_name = $2 AND status = 'blocked'
        "#,
    )
    .bind(registry)
    .bind(name)
    .fetch_one(pool)
    .await
    .db_err()?;

    Ok(row.try_get("newest").ok().flatten())
}

pub(super) async fn get_status_impl(
    pool: &PgPool,
    pkg: &PackageId,
) -> Result<PackageStatus, CoreError> {
    let row = sqlx::query(
        r#"
        SELECT status, block_reason, blocked_by, blocked_at
        FROM package_statuses
        WHERE registry = $1 AND package_name = $2 AND package_version = $3
          AND (package_artifact IS NOT DISTINCT FROM $4)
        "#,
    )
    .bind(&pkg.registry)
    .bind(&pkg.name)
    .bind(&pkg.version)
    .bind(&pkg.artifact)
    .fetch_optional(pool)
    .await
    .db_err()?;

    match row {
        None => Ok(PackageStatus::Available),
        Some(r) => {
            let status: String = r.get("status");
            if status == "blocked" {
                Ok(PackageStatus::Blocked {
                    reason: r
                        .get::<Option<String>, _>("block_reason")
                        .unwrap_or_default(),
                    blocked_by: r.get::<Option<String>, _>("blocked_by").unwrap_or_default(),
                    blocked_at: r
                        .get::<Option<DateTime<Utc>>, _>("blocked_at")
                        .unwrap_or_else(Utc::now),
                })
            } else {
                Ok(PackageStatus::Available)
            }
        }
    }
}

pub(super) async fn set_status_impl(
    pool: &PgPool,
    pkg: &PackageId,
    status: PackageStatus,
) -> Result<(), CoreError> {
    let (status_str, reason, blocked_by, blocked_at): (
        &str,
        Option<String>,
        Option<String>,
        Option<DateTime<Utc>>,
    ) = match &status {
        PackageStatus::Available => ("available", None, None, None),
        PackageStatus::Blocked {
            reason,
            blocked_by,
            blocked_at,
        } => (
            "blocked",
            Some(reason.clone()),
            Some(blocked_by.clone()),
            Some(*blocked_at),
        ),
    };

    sqlx::query(
        r#"
        INSERT INTO package_statuses
            (id, registry, package_name, package_version, package_artifact,
             status, block_reason, blocked_by, blocked_at, updated_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW())
        ON CONFLICT (registry, package_name, package_version, COALESCE(package_artifact, ''))
        DO UPDATE SET
            status = EXCLUDED.status,
            block_reason = EXCLUDED.block_reason,
            blocked_by = EXCLUDED.blocked_by,
            blocked_at = EXCLUDED.blocked_at,
            updated_at = NOW()
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(&pkg.registry)
    .bind(&pkg.name)
    .bind(&pkg.version)
    .bind(&pkg.artifact)
    .bind(status_str)
    .bind(reason)
    .bind(blocked_by)
    .bind(blocked_at)
    .execute(pool)
    .await
    .db_err()?;

    Ok(())
}

pub(super) async fn delete_package_impl(pool: &PgPool, pkg: &PackageId) -> Result<bool, CoreError> {
    let result = sqlx::query(
        "DELETE FROM package_statuses \
         WHERE registry = $1 AND package_name = $2 AND package_version = $3 \
         AND (package_artifact IS NOT DISTINCT FROM $4)",
    )
    .bind(&pkg.registry)
    .bind(&pkg.name)
    .bind(&pkg.version)
    .bind(&pkg.artifact)
    .execute(pool)
    .await
    .db_err()?;
    Ok(result.rows_affected() > 0)
}

pub(super) async fn list_packages_impl(
    pool: &PgPool,
    filter: PackageFilter,
) -> Result<Vec<PackageSummary>, CoreError> {
    // `ps` is filtered, ordered, and paginated in the `page` CTE *before* the
    // LATERAL joins run, so the correlated access_events subqueries only ever
    // execute against the `limit` rows actually returned — not every row
    // matching the WHERE clause. Safe because ORDER BY only references `page`
    // (i.e. `ps`) columns, never the joined access_events aggregates.
    let visibility = viewer_predicate("$8", "$9", "$10");
    let readable = super::readable_predicate("$11", "ps.registry", "ps.package_name");
    let count_limit = batlehub_core::entities::ACCESS_COUNT_CAP + 1;
    let sql = format!(
        r#"
        WITH page AS (
            SELECT
                ps.id,
                ps.registry,
                ps.package_name,
                ps.package_version,
                ps.package_artifact,
                ps.status,
                ps.block_reason,
                ps.blocked_by,
                ps.blocked_at
            FROM package_statuses ps
            WHERE ($1::text IS NULL OR ps.registry = $1)
              AND ($2::text IS NULL OR ps.package_name ILIKE '%' || $2 || '%')
              AND ($3::boolean = false OR ps.status = 'blocked')
              AND ($6::text IS NULL OR ps.package_name = $6)
              AND ($7::text[] IS NULL OR ps.registry = ANY($7::text[]))
              {visibility}
              {readable}
            ORDER BY ps.registry, ps.package_name, ps.package_version
            LIMIT $4 OFFSET $5
        )
        SELECT
            page.id,
            page.registry,
            page.package_name,
            page.package_version,
            page.package_artifact,
            page.status,
            page.block_reason,
            page.blocked_by,
            page.blocked_at,
            COALESCE(ae_counts.access_count, 0) AS access_count,
            ae_last.last_accessed,
            ae_user.last_accessed_by
        FROM page
        -- Counted up to one past the cap (ACCESS_COUNT_CAP), so a row costs at
        -- most that many index entries however often the version was pulled.
        LEFT JOIN LATERAL (
            SELECT COUNT(*) AS access_count FROM (
                SELECT 1
                FROM access_events ae
                WHERE ae.registry       = page.registry
                  AND ae.package_name   = page.package_name
                  AND ae.package_version = page.package_version
                LIMIT {count_limit}
            ) capped
        ) ae_counts ON true
        -- The first entry of idx_access_events_pkg (… created_at DESC).
        LEFT JOIN LATERAL (
            SELECT ae.created_at AS last_accessed
            FROM access_events ae
            WHERE ae.registry       = page.registry
              AND ae.package_name   = page.package_name
              AND ae.package_version = page.package_version
            ORDER BY ae.created_at DESC
            LIMIT 1
        ) ae_last ON true
        LEFT JOIN LATERAL (
            SELECT ae2.user_id AS last_accessed_by
            FROM access_events ae2
            WHERE ae2.registry       = page.registry
              AND ae2.package_name   = page.package_name
              AND ae2.package_version = page.package_version
              AND ae2.outcome = 'allowed'
            ORDER BY ae2.created_at DESC
            LIMIT 1
        ) ae_user ON true
        ORDER BY page.registry, page.package_name, page.package_version
        "#
    );
    let (admin, authed, groups) = viewer_params(filter.viewer.as_ref());
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&filter.registry)
        .bind(&filter.name_contains)
        .bind(filter.blocked_only)
        .bind(filter.limit as i64)
        .bind(filter.offset as i64)
        .bind(&filter.name_exact)
        .bind(prepare_registries_param(&filter.registries))
        .bind(admin)
        .bind(authed)
        .bind(&groups)
        .bind(super::prepare_readable_param(&filter.readable))
        .fetch_all(pool)
        .await
        .db_err()?;

    Ok(rows.into_iter().map(map_package_summary).collect())
}

pub(super) async fn count_packages_impl(
    pool: &PgPool,
    filter: PackageFilter,
) -> Result<u64, CoreError> {
    let visibility = viewer_predicate("$6", "$7", "$8");
    let readable = super::readable_predicate("$9", "ps.registry", "ps.package_name");
    let sql = format!(
        r#"
        SELECT COUNT(*) AS total
        FROM package_statuses ps
        WHERE ($1::text IS NULL OR ps.registry = $1)
          AND ($2::text IS NULL OR ps.package_name ILIKE '%' || $2 || '%')
          AND ($3::boolean = false OR ps.status = 'blocked')
          AND ($4::text IS NULL OR ps.package_name = $4)
          AND ($5::text[] IS NULL OR ps.registry = ANY($5::text[]))
          {visibility}
          {readable}
        "#
    );
    let (admin, authed, groups) = viewer_params(filter.viewer.as_ref());
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&filter.registry)
        .bind(&filter.name_contains)
        .bind(filter.blocked_only)
        .bind(&filter.name_exact)
        .bind(if filter.registries.is_empty() {
            None
        } else {
            Some(filter.registries)
        })
        .bind(admin)
        .bind(authed)
        .bind(&groups)
        .bind(super::prepare_readable_param(&filter.readable))
        .fetch_one(pool)
        .await
        .db_err()?;

    let count: i64 = row.try_get("total").unwrap_or(0);
    Ok(count as u64)
}

/// The package-visibility gate for a `package_statuses` listing, at the given
/// placeholders. Spliced SQL is static: only placeholder names go in.
fn viewer_predicate(admin: &str, authed: &str, groups: &str) -> String {
    super::proxied_visibility_predicate(&super::local_visibility_predicate_at(
        admin, authed, groups,
    ))
}

/// Bind values for [`viewer_predicate`]. No viewer is no gate, which the
/// predicate spells as an admin.
fn viewer_params(
    viewer: Option<&batlehub_core::entities::ExploreViewer>,
) -> (bool, bool, Vec<String>) {
    match viewer {
        None => (true, true, vec![]),
        Some(v) => (v.is_admin, v.is_authenticated, v.member_subjects()),
    }
}
