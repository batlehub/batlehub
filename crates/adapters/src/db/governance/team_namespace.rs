use crate::db::DbResultExt;
use std::str::FromStr;

use async_trait::async_trait;
use sqlx::{PgPool, Row};

use batlehub_core::{
    entities::{
        ExploreViewer, NamespacePackage, OrgNamespace, OrgPackage, ReadableScope, TeamNamespace,
        Visibility,
    },
    error::CoreError,
    ports::TeamNamespacePort,
};

pub struct PgTeamNamespaceStore {
    pool: PgPool,
    read_caches: std::sync::Arc<crate::db::read_cache::ReadCaches>,
}

/// RFC 0015-bis phase 1: claims on Galaxy registries made while Galaxy fell to
/// the `/` default keep matching only the exact name. The registry kind is
/// config, not a column, so no migration can tell a Galaxy row from another:
/// the server repairs them at startup, by registry name, after the migrations.
///
/// Both tables, because migration 076 copies `team_namespaces.separator` into
/// `org_namespaces` before this ever runs, and `org_namespaces` is the one the
/// write gate reads. Idempotent: a second run matches no `/` row on a Galaxy
/// registry, and every attach there writes `.` (`namespace_separator`).
pub async fn fix_dotted_separators(pool: &PgPool, registries: &[String]) -> Result<u64, CoreError> {
    if registries.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await.db_err()?;
    let mut fixed = 0;
    for sql in [
        "UPDATE team_namespaces SET separator = '.' WHERE registry = ANY($1) AND separator = '/'",
        "UPDATE org_namespaces SET separator = '.' WHERE registry = ANY($1) AND separator = '/'",
    ] {
        fixed += sqlx::query(sql)
            .bind(registries)
            .execute(&mut *tx)
            .await
            .db_err()?
            .rows_affected();
    }
    tx.commit().await.db_err()?;
    Ok(fixed)
}

/// The claim's separator column, as a `char`.
///
/// The column is `TEXT` with a `length = 1` check, so this cannot silently
/// truncate a real value — but a row written before migration 045, or by hand,
/// falls back to `/`, which is what every claim matched on before the column
/// existed.
fn separator_of(r: &sqlx::postgres::PgRow) -> char {
    r.try_get::<String, _>("separator")
        .ok()
        .and_then(|s| s.chars().next())
        .unwrap_or('/')
}

/// `local_packages lp` rows `org_namespaces ons` owns: `find_namespace`'s
/// matcher (§5.3), SUBSTRING so a `%` or `_` in a prefix stays literal, and not
/// under a longer prefix another organisation owns (migration 076 copies nested
/// claims as nested organisations; the longest prefix owns, as there).
/// `OrgNamespace::owns` is the Rust twin.
const UNDER_ORG_NAMESPACE: &str = "lp.registry = ons.registry \
     AND (lp.name = ons.prefix \
          OR (LENGTH(lp.name) > LENGTH(ons.prefix) \
              AND SUBSTRING(lp.name, 1, LENGTH(ons.prefix) + 1) = ons.prefix || ons.separator)) \
     AND NOT EXISTS (SELECT 1 FROM org_namespaces deeper \
          WHERE deeper.registry = lp.registry AND deeper.org_slug <> ons.org_slug \
            AND LENGTH(deeper.prefix) > LENGTH(ons.prefix) \
            AND (lp.name = deeper.prefix \
                 OR (LENGTH(lp.name) > LENGTH(deeper.prefix) \
                     AND SUBSTRING(lp.name, 1, LENGTH(deeper.prefix) + 1) \
                         = deeper.prefix || deeper.separator)))";

/// RFC 0015-bis §4.2/§7.5: the organisations the viewer may see. `$1` admin,
/// `$2` authenticated, `$3` member subjects, `$4` readable scopes, `$5` one
/// slug or `NULL`. The package arm is the explore listing's gate, the same
/// functions, so an organisation is visible exactly when explore would list
/// one of its packages to this viewer (and `private` never opens it).
fn visible_orgs_from() -> String {
    let member = crate::db::governance::organisation::member_subject_key_sql("om.subject");
    let visibility = crate::db::packages::local_visibility_predicate_at("$1", "$2", "$3");
    let readable = crate::db::packages::readable_predicate("$4", "lp.registry", "lp.name");
    format!(
        "FROM organisations o \
         WHERE ($5::text IS NULL OR o.slug = $5) \
           AND ($1::boolean \
                OR EXISTS (SELECT 1 FROM org_members om \
                           WHERE om.org_slug = o.slug AND {member} = ANY($3::text[])) \
                OR EXISTS (SELECT 1 FROM org_namespaces ons \
                           JOIN local_packages lp ON {UNDER_ORG_NAMESPACE} \
                           WHERE ons.org_slug = o.slug AND lp.status = 'published' \
                           {visibility} {readable}))"
    )
}

/// One row per package under `$1`'s namespaces, its newest visible version,
/// through the same gate (`$3`–`$5` viewer, `$6` readable); `$2` a registry or `NULL`.
fn org_packages_cte() -> String {
    let visibility = crate::db::packages::local_visibility_predicate_at("$3", "$4", "$5");
    let readable = crate::db::packages::readable_predicate("$6", "lp.registry", "lp.name");
    format!(
        "WITH pkgs AS ( \
           SELECT DISTINCT ON (lp.registry, lp.name) \
                  lp.registry, lp.name, lp.version, lp.visibility, lp.published_at \
           FROM org_namespaces ons JOIN local_packages lp ON {UNDER_ORG_NAMESPACE} \
           WHERE ons.org_slug = $1 AND lp.status = 'published' \
             AND ($2::text IS NULL OR lp.registry = $2) \
             {visibility} {readable} \
           ORDER BY lp.registry, lp.name, lp.published_at DESC)"
    )
}

impl PgTeamNamespaceStore {
    async fn get_visibility_uncached(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Visibility, CoreError> {
        let row = sqlx::query(
            "SELECT visibility FROM local_packages \
             WHERE registry = $1 AND name = $2 AND status = 'published' \
             LIMIT 1",
        )
        .bind(registry)
        .bind(package)
        .fetch_optional(&self.pool)
        .await
        .db_err()?;

        match row {
            None => Ok(Visibility::Public),
            Some(r) => {
                let s: String = r.get("visibility");
                Visibility::from_str(&s)
                    .map_err(|e| CoreError::Database(format!("invalid visibility in db: {e}")))
            }
        }
    }

    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            read_caches: Default::default(),
        }
    }

    /// Read through `caches` — the set the server's invalidation listener
    /// keeps fresh — instead of a private set no listener runs for, which
    /// sends every read to the database.
    pub fn with_read_caches(
        mut self,
        caches: std::sync::Arc<crate::db::read_cache::ReadCaches>,
    ) -> Self {
        self.read_caches = caches;
        self
    }
}

#[async_trait]
impl TeamNamespacePort for PgTeamNamespaceStore {
    async fn find_namespace(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Option<TeamNamespace>, CoreError> {
        // Longest-prefix match: a claim with prefix P covers package N when
        // N == P **or** N starts with P + the claim's own separator (§4.1).
        //
        // `tn.separator`, not `'/'`: the character is the ecosystem's, and every
        // matcher here used to assume npm's. `TeamNamespace::covers` is the same
        // rule in Rust and `LOCAL_VISIBILITY_PREDICATE` is the third copy;
        // `pg_team_namespace_separator.rs` runs all three over one table of cases
        // because §6.3 requires them to agree character for character.
        let row = sqlx::query(
            "SELECT prefix, group_id, claimed_by, separator FROM team_namespaces \
             WHERE registry = $1 \
               AND ($2 = prefix \
                    OR (LENGTH($2) > LENGTH(prefix) \
                        AND SUBSTRING($2, 1, LENGTH(prefix) + 1) = prefix || separator)) \
             ORDER BY LENGTH(prefix) DESC \
             LIMIT 1",
        )
        .bind(registry)
        .bind(package)
        .fetch_optional(&self.pool)
        .await
        .db_err()?;

        Ok(row.map(|r| TeamNamespace {
            registry: registry.to_owned(),
            prefix: r.get("prefix"),
            group_id: r.get("group_id"),
            claimed_by: r.get("claimed_by"),
            separator: separator_of(&r),
        }))
    }

    async fn list_namespaces(&self, registry: &str) -> Result<Vec<TeamNamespace>, CoreError> {
        let rows = sqlx::query(
            "SELECT prefix, group_id, claimed_by FROM team_namespaces \
             WHERE registry = $1 \
             ORDER BY prefix ASC",
        )
        .bind(registry)
        .fetch_all(&self.pool)
        .await
        .db_err()?;

        Ok(rows
            .into_iter()
            .map(|r| TeamNamespace {
                registry: registry.to_owned(),
                prefix: r.get("prefix"),
                group_id: r.get("group_id"),
                claimed_by: r.get("claimed_by"),
                separator: separator_of(&r),
            })
            .collect())
    }

    async fn claim_namespace(&self, ns: TeamNamespace) -> Result<(), CoreError> {
        sqlx::query(
            // The separator is written with the claim (§4.1). Leaving it to the
            // column default made every new claim match on `/` whatever its
            // ecosystem — the bug this column exists to fix, surviving into the
            // write path — and `pg_namespace_separator.rs` caught it on the
            // round-trip assertion rather than on a match, which is the sharper
            // place for it: the matcher agreed with a stored value that was
            // simply the wrong one.
            "INSERT INTO team_namespaces (registry, prefix, group_id, claimed_by, separator) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&ns.registry)
        .bind(&ns.prefix)
        .bind(&ns.group_id)
        .bind(&ns.claimed_by)
        .bind(ns.separator.to_string())
        .execute(&self.pool)
        .await
        .map_err(|e| {
            if let sqlx::Error::Database(ref db) = e {
                if db.constraint() == Some("uq_team_namespace") {
                    return CoreError::Conflict(format!(
                        "namespace '{}' in registry '{}' is already claimed",
                        ns.prefix, ns.registry
                    ));
                }
            }
            CoreError::Database(e.to_string())
        })?;
        Ok(())
    }

    async fn release_namespace(&self, registry: &str, prefix: &str) -> Result<(), CoreError> {
        sqlx::query("DELETE FROM team_namespaces WHERE registry = $1 AND prefix = $2")
            .bind(registry)
            .bind(prefix)
            .execute(&self.pool)
            .await
            .db_err()?;
        Ok(())
    }

    async fn set_visibility(
        &self,
        registry: &str,
        package: &str,
        vis: Visibility,
    ) -> Result<(), CoreError> {
        let _clear = self.read_caches.visibility.clear_after();
        let result = sqlx::query(
            "UPDATE local_packages SET visibility = $3 \
             WHERE registry = $1 AND name = $2",
        )
        .bind(registry)
        .bind(package)
        .bind(vis.to_string())
        .execute(&self.pool)
        .await
        .db_err()?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!(
                "package '{}' not found in registry '{}'",
                package, registry
            )));
        }
        Ok(())
    }

    async fn get_visibility(&self, registry: &str, package: &str) -> Result<Visibility, CoreError> {
        self.read_caches
            .visibility
            .get_or_try(
                (registry.to_owned(), package.to_owned()),
                self.get_visibility_uncached(registry, package),
            )
            .await
    }

    async fn prefetch_visibility(&self, packages: &[(String, String)]) {
        let c = &self.read_caches.visibility;
        let missing = c.missing(packages);
        if missing.is_empty() {
            return;
        }
        let ticket = c.ticket();
        let (regs, names): (Vec<&str>, Vec<&str>) = missing
            .iter()
            .map(|(r, n)| (r.as_str(), n.as_str()))
            .unzip();
        let rows = sqlx::query(
            "SELECT DISTINCT ON (registry, name) registry, name, visibility FROM local_packages \
             WHERE (registry, name) IN (SELECT * FROM UNNEST($1::text[], $2::text[])) \
               AND status = 'published'",
        )
        .bind(&regs)
        .bind(&names)
        .fetch_all(&self.pool)
        .await;
        let Ok(rows) = rows else { return };
        let mut found: std::collections::HashMap<(String, String), Visibility> =
            std::collections::HashMap::new();
        for r in rows {
            let Ok(v) = Visibility::from_str(&r.get::<String, _>("visibility")) else {
                // Unparseable: leave it to the single read, which reports it.
                return;
            };
            found.insert((r.get("registry"), r.get("name")), v);
        }
        for k in missing {
            // No published row is `Public`, as `get_visibility` answers.
            let v = found.get(k).copied().unwrap_or(Visibility::Public);
            c.put(ticket, k.clone(), v);
        }
    }

    async fn list_namespaces_for_groups(
        &self,
        groups: &[String],
    ) -> Result<Vec<TeamNamespace>, CoreError> {
        if groups.is_empty() {
            return Ok(vec![]);
        }
        let rows = sqlx::query(
            "SELECT registry, prefix, group_id, claimed_by FROM team_namespaces \
             WHERE group_id = ANY($1) \
             ORDER BY registry, prefix ASC",
        )
        .bind(groups)
        .fetch_all(&self.pool)
        .await
        .db_err()?;

        Ok(rows
            .into_iter()
            .map(|r| TeamNamespace {
                registry: r.get("registry"),
                prefix: r.get("prefix"),
                group_id: r.get("group_id"),
                claimed_by: r.get("claimed_by"),
                separator: separator_of(&r),
            })
            .collect())
    }

    async fn list_packages_in_namespace(
        &self,
        registry: &str,
        prefix: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<NamespacePackage>, CoreError> {
        let rows = sqlx::query(
            "SELECT name, version, visibility, published_by, published_at, yanked \
             FROM local_packages \
             WHERE registry = $1 \
               AND status = 'published' \
               AND (name = $2 \
                    OR (LENGTH(name) > LENGTH($2) \
                        AND SUBSTRING(name, 1, LENGTH($2) + 1)  = $2 || COALESCE((SELECT separator FROM org_namespaces WHERE registry = $1 AND prefix = $2), \
                                               (SELECT separator FROM team_namespaces WHERE registry = $1 AND prefix = $2), '/'))) \
             ORDER BY name, version \
             LIMIT $3 OFFSET $4",
        )
        .bind(registry)
        .bind(prefix)
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await
        .db_err()?;

        rows.into_iter()
            .map(|r| {
                let vis_str: String = r.get("visibility");
                let vis = Visibility::from_str(&vis_str)
                    .map_err(|e| CoreError::Database(format!("invalid visibility in db: {e}")))?;
                Ok(NamespacePackage {
                    name: r.get("name"),
                    version: r.get("version"),
                    visibility: vis,
                    published_by: r.get("published_by"),
                    published_at: r.get("published_at"),
                    yanked: r.get("yanked"),
                })
            })
            .collect()
    }

    async fn count_packages_in_namespace(
        &self,
        registry: &str,
        prefix: &str,
    ) -> Result<u64, CoreError> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS total \
             FROM local_packages \
             WHERE registry = $1 \
               AND status = 'published' \
               AND (name = $2 \
                    OR (LENGTH(name) > LENGTH($2) \
                        AND SUBSTRING(name, 1, LENGTH($2) + 1)  = $2 || COALESCE((SELECT separator FROM org_namespaces WHERE registry = $1 AND prefix = $2), \
                                               (SELECT separator FROM team_namespaces WHERE registry = $1 AND prefix = $2), '/')))",
        )
        .bind(registry)
        .bind(prefix)
        .fetch_one(&self.pool)
        .await
        .db_err()?;

        let count: i64 = row.try_get("total").unwrap_or(0);
        Ok(count as u64)
    }

    async fn visible_orgs(
        &self,
        viewer: &ExploreViewer,
        readable: &[ReadableScope],
        only: Option<&str>,
        limit: u64,
        offset: u64,
    ) -> Result<(Vec<String>, u64), CoreError> {
        let from = visible_orgs_from();
        let subjects = viewer.member_subjects();
        let readable = crate::db::packages::prepare_readable_param(readable);
        let page_sql = format!("SELECT o.slug {from} ORDER BY o.slug LIMIT $6 OFFSET $7");
        // Safe: built from constant fragments only; every value is bound.
        let slugs: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(page_sql))
            .bind(viewer.is_admin)
            .bind(viewer.is_authenticated)
            .bind(&subjects)
            .bind(&readable)
            .bind(only)
            .bind(limit as i64)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await
            .db_err()?;
        let count_sql = format!("SELECT COUNT(*) {from}");
        let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
            .bind(viewer.is_admin)
            .bind(viewer.is_authenticated)
            .bind(&subjects)
            .bind(&readable)
            .bind(only)
            .fetch_one(&self.pool)
            .await
            .db_err()?;
        Ok((slugs, total as u64))
    }

    async fn org_packages(
        &self,
        slug: &str,
        registry: Option<&str>,
        viewer: &ExploreViewer,
        readable: &[ReadableScope],
        limit: u64,
        offset: u64,
    ) -> Result<(Vec<OrgPackage>, u64), CoreError> {
        let cte = org_packages_cte();
        let subjects = viewer.member_subjects();
        let readable = crate::db::packages::prepare_readable_param(readable);
        let count_sql = format!("{cte} SELECT COUNT(*) FROM pkgs");
        // Safe: built from constant fragments only; every value is bound.
        let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
            .bind(slug)
            .bind(registry)
            .bind(viewer.is_admin)
            .bind(viewer.is_authenticated)
            .bind(&subjects)
            .bind(&readable)
            .fetch_one(&self.pool)
            .await
            .db_err()?;
        if limit == 0 {
            return Ok((Vec::new(), total as u64));
        }
        let page_sql = format!(
            "{cte} SELECT registry, name, version, visibility, published_at FROM pkgs \
             ORDER BY registry, name LIMIT $7 OFFSET $8"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(page_sql))
            .bind(slug)
            .bind(registry)
            .bind(viewer.is_admin)
            .bind(viewer.is_authenticated)
            .bind(&subjects)
            .bind(&readable)
            .bind(limit as i64)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await
            .db_err()?;
        let items = rows
            .into_iter()
            .map(|r| {
                let vis: String = r.get("visibility");
                Ok(OrgPackage {
                    registry: r.get("registry"),
                    name: r.get("name"),
                    latest: r.get("version"),
                    visibility: Visibility::from_str(&vis).map_err(|e| {
                        CoreError::Database(format!("invalid visibility in db: {e}"))
                    })?,
                    updated: r.get("published_at"),
                })
            })
            .collect::<Result<Vec<_>, CoreError>>()?;
        Ok((items, total as u64))
    }

    async fn org_package_counts(&self, slugs: &[String]) -> Result<Vec<(String, u64)>, CoreError> {
        if slugs.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT ons.org_slug, COUNT(DISTINCT (lp.registry, lp.name)) AS n \
             FROM org_namespaces ons JOIN local_packages lp ON {UNDER_ORG_NAMESPACE} \
             WHERE ons.org_slug = ANY($1) AND lp.status = 'published' \
             GROUP BY ons.org_slug"
        );
        // Safe: built from constant fragments only; every value is bound.
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(slugs)
            .fetch_all(&self.pool)
            .await
            .db_err()?;
        Ok(rows
            .iter()
            .map(|r| (r.get("org_slug"), r.get::<i64, _>("n") as u64))
            .collect())
    }

    async fn namespace_packages(&self, ns: &OrgNamespace) -> Result<Vec<OrgPackage>, CoreError> {
        // `ns` as a one-row `ons`, so an attach checks a namespace it has not
        // written yet with the matcher every listing uses.
        let sql = format!(
            "SELECT DISTINCT ON (lp.name) lp.name, lp.version, lp.visibility, lp.published_at \
             FROM (SELECT $1::text AS org_slug, $2::text AS registry, \
                          $3::text AS prefix, $4::text AS separator) ons \
             JOIN local_packages lp ON {UNDER_ORG_NAMESPACE} \
             WHERE lp.status = 'published' \
             ORDER BY lp.name, lp.published_at DESC"
        );
        // Safe: built from constant fragments only; every value is bound.
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&ns.slug)
            .bind(&ns.registry)
            .bind(&ns.prefix)
            .bind(ns.separator.to_string())
            .fetch_all(&self.pool)
            .await
            .db_err()?;
        rows.into_iter()
            .map(|r| {
                let vis: String = r.get("visibility");
                Ok(OrgPackage {
                    registry: ns.registry.clone(),
                    name: r.get("name"),
                    latest: r.get("version"),
                    visibility: Visibility::from_str(&vis).map_err(|e| {
                        CoreError::Database(format!("invalid visibility in db: {e}"))
                    })?,
                    updated: r.get("published_at"),
                })
            })
            .collect()
    }
}
