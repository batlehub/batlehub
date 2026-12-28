use std::collections::HashMap;

use crate::db::DbResultExt;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};

use crate::migrations::embedded_migrator;
use uuid::Uuid;

use batlehub_core::{
    entities::{
        AccessAction, AccessEvent, AccessResult, EventFilter, ExploreEntry, ExploreFilter,
        ExploreSortBy, ExploreViewer, PackageFilter, PackageId, PackageSource, PackageStatus,
        PackageSummary, RegistryStat, Role, ACCESS_COUNT_CAP,
    },
    error::CoreError,
    ports::{PackageRepository, RecentErrorRecord},
};

pub mod access_batch;
pub mod audit_trail;
pub mod crud;
pub mod explore;
pub mod health;

/// The SQL spelling of `ReadableScope::contains` (TD-0007 M1), for the row
/// whose registry and name are the columns `registry` and `name`: `param` binds
/// [`prepare_readable_param`], a `jsonb` array of scopes, or `NULL` for none. A
/// registry no scope names is unrestricted; in one that does, a row passes when
/// its name is a granted package, else when the last rule matching it says so,
/// else the scope's default. `starts_with`, not `LIKE`, so a `%` or `_` in a
/// namespace prefix is literal, as in `namespace_matches`.
pub(crate) fn readable_predicate(param: &str, registry: &str, name: &str) -> String {
    format!(
        r#"AND ({param}::jsonb IS NULL OR NOT EXISTS (
                SELECT 1 FROM jsonb_array_elements({param}::jsonb) AS rs(s)
                WHERE rs.s->>'registry' = {registry}
                  AND NOT (
                    {name} IN (SELECT jsonb_array_elements_text(rs.s->'packages'))
                    OR COALESCE((
                        SELECT (rr.r->>'readable')::boolean
                        FROM jsonb_array_elements(rs.s->'rules') WITH ORDINALITY AS rr(r, i)
                        WHERE {name} = rr.r->>'prefix'
                           OR starts_with({name}, (rr.r->>'prefix') || (rr.r->>'separator'))
                        ORDER BY rr.i DESC
                        LIMIT 1
                    ), (rs.s->>'default')::boolean)
                  )
              ))"#
    )
}

/// `readable` as the `jsonb` [`readable_predicate`] reads, `None` when empty.
pub(crate) fn prepare_readable_param(
    readable: &[batlehub_core::entities::ReadableScope],
) -> Option<serde_json::Value> {
    (!readable.is_empty()).then(|| serde_json::to_value(readable).unwrap_or_default())
}

pub(super) fn prepare_registries_param(registries: &[String]) -> Option<Vec<String>> {
    if registries.is_empty() {
        None
    } else {
        Some(registries.to_vec())
    }
}

pub(super) fn map_package_status(r: &PgRow) -> PackageStatus {
    let status: String = r.get("status");
    if status == "blocked" {
        PackageStatus::Blocked {
            reason: r
                .get::<Option<String>, _>("block_reason")
                .unwrap_or_default(),
            blocked_by: r.get::<Option<String>, _>("blocked_by").unwrap_or_default(),
            blocked_at: r
                .get::<Option<DateTime<Utc>>, _>("blocked_at")
                .unwrap_or_else(Utc::now),
        }
    } else {
        PackageStatus::Available
    }
}

pub(super) fn map_package_summary(r: PgRow) -> PackageSummary {
    PackageSummary {
        id: r.get("id"),
        package_id: PackageId {
            registry: r.get("registry"),
            name: r.get("package_name"),
            version: r.get("package_version"),
            artifact: r.get("package_artifact"),
            role: Default::default(),
        },
        status: map_package_status(&r),
        last_accessed: r.get("last_accessed"),
        last_accessed_by: r.get("last_accessed_by"),
        access_count: (r.get::<i64, _>("access_count") as u64).min(ACCESS_COUNT_CAP),
        access_count_capped: r.get::<i64, _>("access_count") as u64 > ACCESS_COUNT_CAP,
    }
}

/// [`local_visibility_predicate_at`] at the listing queries' default positions `$4`–`$6`.
pub(super) fn local_visibility_predicate() -> String {
    local_visibility_predicate_at("$4", "$5", "$6")
}

/// SQL predicate restricting `local_packages lp` to rows the viewer may see.
///
/// The listing-side counterpart of `LocalRegistryService::check_visibility`, and
/// it has to agree with it: a listing *more* permissive leaks the names and
/// version counts of packages the same caller would get a `403` for on download.
///
/// | `visibility` | Rust (`check_visibility`)          | here                       |
/// |--------------|------------------------------------|----------------------------|
/// | `public`     | always allowed                     | `true`                     |
/// | `internal`   | `has_role_at_least(User)`          | viewer is authenticated    |
/// | `team`       | `check_team_visibility`            | longest-prefix org namespace, a member |
/// | `private`    | grants on the package node         | never (admins only)        |
///
/// Admins bypass everything, as they do in `check_visibility`.
///
/// The `team` branch reproduces `find_namespace`'s matcher character for
/// character — `N = prefix` or `SUBSTRING(N, 1, LENGTH(prefix)+1) = prefix ||
/// '/'`, ordered by `LENGTH(prefix) DESC LIMIT 1`:
///
/// - `SUBSTRING(...)` rather than `LIKE prefix || '/%'`: a prefix containing `%`
///   or `_` would otherwise act as a wildcard here while staying literal in Rust.
/// - Longest prefix **wins outright**: if the most specific claim belongs to a
///   group the viewer is not in, access is denied even when a shorter claim
///   would have matched.
/// - A `team` package with no claim at all is denied, as in
///   `check_team_visibility`: the subquery yields no row.
///
/// `private` is the one place this predicate is *narrower* than the download
/// path, which also admits a read grant written on the package: hiding a
/// package from someone entitled to it is the safe direction, disclosure is
/// not. See RFC 0015 §6.3.
///
/// `admin` is a bool placeholder, `authed` a bool, `groups` the viewer's
/// `member_subject_candidates` (`text[]`), compared to each member subject in
/// `member_subject_key` form; positions vary because the aggregate queries
/// bind fewer parameters than the listing ones.
pub(crate) fn local_visibility_predicate_at(admin: &str, authed: &str, groups: &str) -> String {
    let om_subject = crate::db::governance::organisation::member_subject_key_sql("om.subject");
    format!(
        r#"
            AND (
                {admin}::boolean
                -- RFC 0015 §4.5: `private` is deliberately absent from this
                -- list. Only grants written on the package admit a caller, and
                -- this predicate does not read grants. See the doc comment.
                OR lp.visibility = 'public'
                OR (lp.visibility = 'internal' AND {authed}::boolean)
                OR (
                    lp.visibility = 'team'
                    AND EXISTS (
                        SELECT 1 FROM (
                            SELECT tn.org_slug
                            FROM org_namespaces tn
                            WHERE tn.registry = lp.registry
                              AND (lp.name = tn.prefix
                                   OR (LENGTH(lp.name) > LENGTH(tn.prefix)
                                       AND SUBSTRING(lp.name, 1, LENGTH(tn.prefix) + 1)
                                           = tn.prefix || tn.separator))
                            ORDER BY LENGTH(tn.prefix) DESC
                            LIMIT 1
                        ) claim
                        WHERE EXISTS (
                            SELECT 1 FROM org_members om
                            WHERE om.org_slug = claim.org_slug
                              AND {om_subject} = ANY({groups}::text[])
                        )
                    )
                )
            )"#
    )
}

/// The same gate as [`local_visibility_predicate`], for a row that reaches the
/// catalogue through `package_statuses` rather than through `local_packages`.
///
/// `record_access` writes a `package_statuses` row on **any allowed** download
/// or metadata read, including on the local path. So the first time an
/// authorised team member pulls a `team`-visibility package, that package
/// acquires a row in a table with no visibility column — and the `proxied` CTE,
/// which had no gate at all, then listed it to anyone who could browse the
/// registry (survey finding 12). The `newest_version` join already carried this
/// reasoning and its own copy of the predicate; the row that reached `agg` in
/// the first place did not.
///
/// Two subqueries rather than one `NOT EXISTS … NOT (…)`, so the rule reads the
/// way it is meant: **a package with no local row is proxied-only and stays
/// public** — its name came from upstream and was never a secret — and a package
/// with local rows is listed only if at least one of them is visible to this
/// viewer, which is the same test `local_pkgs` applies row by row.
///
/// Correlates on `ps`, so the CTE it is spliced into must alias
/// `package_statuses` as `ps`.
pub(super) fn proxied_visibility_predicate(visibility: &str) -> String {
    visible_package_predicate("ps.registry", "ps.package_name", visibility)
}

/// [`proxied_visibility_predicate`], for any table that names a `(registry,
/// package)` pair.
///
/// The rule is the same wherever it is applied and is stated once here: **a row
/// whose package has no local entry is proxied-only and stays visible** — its
/// name came from upstream and was never a secret — and a row whose package has
/// local entries is visible only if at least one of them is visible to this
/// viewer.
///
/// Generalised for the aggregates (RFC 0015 §4.4): `access_events` and
/// `artifact_cache_meta` each carry a `(registry, package_name)` pair and each
/// feeds a dashboard tile, so both need this rule and neither is
/// `package_statuses`. Writing it out per table would be three copies of a
/// disclosure boundary; §4.4's own warning is that a tile *reads* as presentation
/// and is a query.
///
/// Correlates on whatever `registry_col` and `name_col` name, so the caller's
/// query must alias the table it passes.
pub(super) fn visible_package_predicate(
    registry_col: &str,
    name_col: &str,
    visibility: &str,
) -> String {
    format!(
        r#"
            AND (
                NOT EXISTS (
                    SELECT 1 FROM local_packages lp
                    WHERE lp.registry = {registry_col}
                      AND lp.name = {name_col}
                      AND lp.status = 'published'
                )
                OR EXISTS (
                    SELECT 1 FROM local_packages lp
                    WHERE lp.registry = {registry_col}
                      AND lp.name = {name_col}
                      AND lp.status = 'published'
                      {visibility}
                )
            )"#
    )
}

pub(super) fn sort_order_for(sort_by: &ExploreSortBy) -> &'static str {
    match sort_by {
        ExploreSortBy::Name => "package_name ASC",
        ExploreSortBy::Downloads => "total_downloads DESC NULLS LAST",
        ExploreSortBy::Recent => "last_accessed DESC NULLS LAST",
        // The proof's catalog ordering: what this instance most recently
        // fetched from upstream, which is a different question from `Recent`
        // (what a client most recently downloaded from us).
        ExploreSortBy::Fetched => "last_fetched_at DESC NULLS LAST",
    }
}

pub(super) fn determine_package_source(has_proxied: bool, has_local: bool) -> PackageSource {
    match (has_proxied, has_local) {
        (true, true) => PackageSource::Both,
        (false, true) => PackageSource::Local,
        _ => PackageSource::Proxied,
    }
}

pub(super) fn map_explore_entry(r: PgRow) -> ExploreEntry {
    let has_proxied: bool = r.get("has_proxied");
    let has_local: bool = r.get("has_local");
    let source = determine_package_source(has_proxied, has_local);
    let downloads: i64 = r.get("total_downloads");
    // Postgres has no unsigned integers, so every count arrives as i64. A
    // negative one is impossible for COUNT/SUM, but `as u64` on a negative
    // would wrap to something enormous rather than fail, so the sizes clamp.
    let cached_bytes: Option<i64> = r.get("cached_bytes");
    ExploreEntry {
        registry: r.get("registry"),
        name: r.get("package_name"),
        version_count: r.get::<i64, _>("version_count") as u64,
        total_downloads: downloads as u64,
        last_accessed: r.get("last_accessed"),
        source,
        has_blocked: r.get("has_blocked"),
        has_yanked: r.get("has_yanked"),
        newest_blocked: r.get("newest_blocked"),
        newest_yanked: r.get("newest_yanked"),
        cached_versions: r.get::<i64, _>("cached_versions").max(0) as u64,
        cached_bytes: cached_bytes.map(|b| b.max(0) as u64),
        last_fetched_at: r.get("last_fetched_at"),
        newest_version: r.get("newest_version"),
        newest_published_at: r.get("newest_published_at"),
    }
}

// ── Helper conversions ────────────────────────────────────────────────────────

pub(super) fn role_to_str(role: &Role) -> &'static str {
    match role {
        Role::Anonymous => "anonymous",
        Role::User => "user",
        Role::Admin => "admin",
    }
}

pub(super) fn str_to_role(s: &str) -> Result<Role, CoreError> {
    s.parse()
        .map_err(|e| CoreError::Database(format!("invalid role in db: {e}")))
}

/// The `access_events.action` column value for an action.
///
/// The table itself lives on [`AccessAction`] in `core`, because the audit-log
/// `?action=` filter has to parse the same vocabulary this writes and a second
/// copy here is how the two spellings would drift apart.
pub(super) fn action_to_str(action: &AccessAction) -> &'static str {
    action.as_str()
}

/// The action of a stored row, and its text when this version does not know it.
///
/// An unknown action is a row a newer version wrote; failing on it would fail
/// the audit-log list, the export, the sealing window, retention and erasure
/// for its whole range after a rollback, so it is kept as
/// [`AccessAction::Other`] with its text (RFC 0057 §6.3).
pub(super) fn str_to_action(s: &str) -> (AccessAction, Option<String>) {
    match AccessAction::from_wire(s) {
        Some(action) => (action, None),
        None => {
            metrics::counter!("batlehub_audit_unknown_action_rows_total").increment(1);
            (AccessAction::Other, Some(s.to_owned()))
        }
    }
}

pub struct PgPackageRepository {
    pub(super) pool: PgPool,
    /// Set by [`Self::start_access_batching`]; until then every access event
    /// is its own statement, which is what the integration tests read back.
    access_batch: std::sync::OnceLock<access_batch::AccessBatcher>,
    /// This database's read caches, which every store built from [`Self::pool`]
    /// should share ([`Self::read_caches`]) so one invalidation listener serves
    /// them all.
    pub(super) read_caches: std::sync::Arc<crate::db::read_cache::ReadCaches>,
}

/// Connection pool sizing, taken from `DatabaseConfig` (`crates/config/src/schema/server.rs`).
pub struct PoolOptions {
    pub max_connections: u32,
    pub min_connections: u32,
    pub acquire_timeout_secs: u64,
}

impl PgPackageRepository {
    pub async fn new(database_url: &str, pool_options: PoolOptions) -> Result<Self, CoreError> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(pool_options.max_connections)
            .min_connections(pool_options.min_connections)
            .acquire_timeout(std::time::Duration::from_secs(
                pool_options.acquire_timeout_secs,
            ))
            .connect(database_url)
            .await
            .db_err()?;
        Ok(Self {
            pool,
            access_batch: std::sync::OnceLock::new(),
            read_caches: Default::default(),
        })
    }

    /// Write access events in batches from now on (TD-0004 §2). The server
    /// calls [`Self::flush_access_events`] once it stops taking requests.
    pub fn start_access_batching(&self) {
        self.access_batch
            .get_or_init(|| access_batch::AccessBatcher::spawn(self.pool.clone()));
    }

    /// Return once every access event queued so far is written.
    pub async fn flush_access_events(&self) {
        if let Some(b) = self.access_batch.get() {
            b.flush().await;
        }
    }

    pub async fn run_migrations(&self) -> Result<(), CoreError> {
        // RFC 0015-bis §13: a binary one migration behind the database starts,
        // which is what makes rolling back a release possible.
        let mut migrator = embedded_migrator();
        migrator.set_ignore_missing(true);
        migrator
            .run(&self.pool)
            .await
            .map_err(|e| CoreError::Database(format!("migration failed: {e}")))?;
        Ok(())
    }

    pub fn pool(&self) -> PgPool {
        self.pool.clone()
    }

    /// The read caches of this database, for the other stores built from
    /// [`Self::pool`] and for `spawn_invalidation_listener`.
    pub fn read_caches(&self) -> std::sync::Arc<crate::db::read_cache::ReadCaches> {
        std::sync::Arc::clone(&self.read_caches)
    }
}

/// How long a request waits for queued access events to be written.
const REQUEST_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

#[async_trait]
impl PackageRepository for PgPackageRepository {
    async fn record_access(&self, event: AccessEvent) -> Result<(), CoreError> {
        // A full queue gives the event back to be written inline.
        let event = match self.access_batch.get() {
            Some(b) => match b.send(event) {
                Ok(()) => return Ok(()),
                Err(event) => *event,
            },
            None => event,
        };
        let result = crud::record_access_impl(&self.pool, &event).await;
        batlehub_core::services::audit_stream::emit(&event, result.is_ok());
        result
    }

    /// The request-path flush (first cache write, pullers) is bounded: a sick
    /// database must not hold a download behind the writer's retries (review
    /// of #311). The shutdown flush, the inherent method, still waits.
    async fn flush_access_events(&self) {
        if tokio::time::timeout(
            REQUEST_FLUSH_TIMEOUT,
            PgPackageRepository::flush_access_events(self),
        )
        .await
        .is_err()
        {
            tracing::warn!(
                timeout_ms = REQUEST_FLUSH_TIMEOUT.as_millis() as u64,
                "access events not flushed in time; answering without them"
            );
        }
    }

    async fn get_status(&self, pkg: &PackageId) -> Result<PackageStatus, CoreError> {
        crud::get_status_impl(&self.pool, pkg).await
    }

    async fn covering_block(&self, pkg: &PackageId) -> Result<Option<String>, CoreError> {
        let key = (
            pkg.registry.clone(),
            pkg.name.clone(),
            pkg.version.clone(),
            pkg.artifact.clone(),
        );
        self.read_caches
            .blocks
            .get_or_try(key, crud::covering_block_impl(&self.pool, pkg))
            .await
    }

    async fn covering_blocks(&self, pkgs: &[PackageId]) -> Result<Vec<Option<String>>, CoreError> {
        crud::covering_blocks_impl(&self.pool, pkgs).await
    }

    async fn prefetch_covering_blocks(&self, pkgs: &[PackageId]) {
        crud::prefetch_covering_blocks(&self.pool, &self.read_caches, pkgs).await
    }

    async fn blocked_versions(&self, registry: &str, name: &str) -> Result<Vec<String>, CoreError> {
        // Every listing asks, and almost always gets nothing back: the
        // 2026-11-28 soak ran this 24K times in 11 minutes, mostly empty.
        self.read_caches
            .blocked_versions
            .get_or_try(
                (registry.to_owned(), name.to_owned()),
                crud::blocked_versions_impl(&self.pool, registry, name),
            )
            .await
    }

    async fn blocked_in_registry(
        &self,
        registry: &str,
    ) -> Result<Vec<(String, String)>, CoreError> {
        crud::blocked_in_registry_impl(&self.pool, registry).await
    }

    async fn blocked_changed_at(
        &self,
        registry: &str,
        name: &str,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, CoreError> {
        crud::blocked_changed_at_impl(&self.pool, registry, name).await
    }

    async fn set_status(&self, pkg: &PackageId, status: PackageStatus) -> Result<(), CoreError> {
        let r = crud::set_status_impl(&self.pool, pkg, status).await;
        // This replica's next read must not wait for its own notification.
        self.read_caches.blocks.clear();
        self.read_caches.blocked_versions.clear();
        r
    }

    async fn delete_package(&self, pkg: &PackageId) -> Result<bool, CoreError> {
        let r = crud::delete_package_impl(&self.pool, pkg).await;
        self.read_caches.blocks.clear();
        self.read_caches.blocked_versions.clear();
        r
    }

    async fn list_packages(&self, filter: PackageFilter) -> Result<Vec<PackageSummary>, CoreError> {
        crud::list_packages_impl(&self.pool, filter).await
    }

    async fn version_summaries(
        &self,
        registry: &str,
        name: &str,
        max_versions: u64,
    ) -> Result<Vec<PackageSummary>, CoreError> {
        crud::version_summaries_impl(&self.pool, registry, name, max_versions).await
    }

    async fn count_packages(&self, filter: PackageFilter) -> Result<u64, CoreError> {
        crud::count_packages_impl(&self.pool, filter).await
    }

    async fn list_events(&self, filter: EventFilter) -> Result<Vec<AccessEvent>, CoreError> {
        explore::list_events_impl(&self.pool, filter).await
    }

    async fn count_events(&self, filter: EventFilter) -> Result<u64, CoreError> {
        explore::count_events_impl(&self.pool, filter).await
    }

    async fn list_own_downloads(
        &self,
        user_id: &str,
        since: DateTime<Utc>,
        limit: u64,
        denied: bool,
    ) -> Result<Vec<AccessEvent>, CoreError> {
        explore::list_own_downloads_impl(&self.pool, user_id, since, limit, denied).await
    }

    async fn purge_events_before(&self, before: DateTime<Utc>) -> Result<u64, CoreError> {
        explore::purge_events_before_impl(&self.pool, before).await
    }

    async fn last_downloads(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Vec<(String, DateTime<Utc>)>, CoreError> {
        explore::last_downloads_impl(&self.pool, registry, package).await
    }

    async fn distinct_event_subjects(
        &self,
        contains: Option<&str>,
        limit: u64,
    ) -> Result<Vec<String>, CoreError> {
        explore::distinct_event_subjects_impl(&self.pool, contains, limit).await
    }

    async fn event_subject_seen(&self, user_id: &str) -> Result<bool, CoreError> {
        explore::event_subject_seen_impl(&self.pool, user_id).await
    }

    async fn explore_packages(
        &self,
        filter: ExploreFilter,
    ) -> Result<Vec<ExploreEntry>, CoreError> {
        explore::explore_packages_impl(&self.pool, filter).await
    }

    async fn count_explore_packages(&self, filter: ExploreFilter) -> Result<u64, CoreError> {
        explore::count_explore_packages_impl(&self.pool, filter).await
    }

    async fn registry_explore_stats(
        &self,
        accessible_registries: &[String],
        viewer: &ExploreViewer,
    ) -> Result<Vec<RegistryStat>, CoreError> {
        explore::registry_explore_stats_impl(&self.pool, accessible_registries, viewer).await
    }

    async fn registry_package_counts(
        &self,
        registries: &[String],
    ) -> Result<HashMap<String, i64>, CoreError> {
        health::registry_package_counts_impl(&self.pool, registries).await
    }

    async fn registry_event_stats(
        &self,
        registries: &[String],
    ) -> Result<HashMap<String, (Option<DateTime<Utc>>, i64, i64)>, CoreError> {
        health::registry_event_stats_impl(&self.pool, registries).await
    }

    async fn recent_registry_errors(
        &self,
        registry: &str,
        limit: i64,
    ) -> Result<Vec<RecentErrorRecord>, CoreError> {
        health::recent_registry_errors_impl(&self.pool, registry, limit).await
    }
}
