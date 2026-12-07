use crate::db::DbResultExt;
use async_trait::async_trait;
use sqlx::{PgPool, Row};

use batlehub_core::{
    entities::Identity,
    error::CoreError,
    ports::{OwnerEntry, OwnershipPort},
};

pub struct PgOwnershipStore {
    pool: PgPool,
}

impl PgOwnershipStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl OwnershipPort for PgOwnershipStore {
    async fn initialize_owner(
        &self,
        registry: &str,
        package: &str,
        user_id: &str,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO package_owners \
                (registry, package_name, principal_type, principal_id, role) \
             VALUES ($1, $2, 'user', $3, 'admin') \
             ON CONFLICT (registry, package_name, principal_type, principal_id) DO NOTHING",
        )
        .bind(registry)
        .bind(package)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }

    async fn claim_if_unowned(
        &self,
        registry: &str,
        package: &str,
        user_id: &str,
    ) -> Result<bool, CoreError> {
        // `NOT EXISTS` alone does not serialise two claimants under READ
        // COMMITTED (each sees the other's row as absent and the rows differ by
        // principal, so no conflict fires). A transaction-scoped advisory lock
        // on the package does.
        let mut tx = self.pool.begin().await.db_err()?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1 || '/' || $2, 0))")
            .bind(registry)
            .bind(package)
            .execute(&mut *tx)
            .await
            .db_err()?;
        let inserted = sqlx::query(
            "INSERT INTO package_owners \
                (registry, package_name, principal_type, principal_id, role) \
             SELECT $1, $2, 'user', $3, 'admin' \
             WHERE NOT EXISTS ( \
                 SELECT 1 FROM package_owners WHERE registry = $1 AND package_name = $2)",
        )
        .bind(registry)
        .bind(package)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .db_err()?
        .rows_affected()
            == 1;
        tx.commit().await.db_err()?;
        Ok(inserted)
    }

    async fn can_publish(
        &self,
        registry: &str,
        package: &str,
        identity: &Identity,
    ) -> Result<bool, CoreError> {
        // One statement for the three questions: no owners yet (then any
        // authenticated user may publish), the caller owns it, or one of the
        // caller's groups does. A `NULL` user id and an empty group list each
        // match nothing, as the separate checks skipped them.
        let groups: Vec<&str> = identity.groups.iter().map(String::as_str).collect();
        sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT 1 FROM package_owners \
                                WHERE registry = $1 AND package_name = $2) \
                 OR EXISTS(SELECT 1 FROM package_owners \
                            WHERE registry = $1 AND package_name = $2 \
                              AND principal_type = 'user' AND principal_id = $3) \
                 OR EXISTS(SELECT 1 FROM package_owners \
                            WHERE registry = $1 AND package_name = $2 \
                              AND principal_type = 'group' AND principal_id = ANY($4))",
        )
        .bind(registry)
        .bind(package)
        .bind(identity.user_principal())
        .bind(&groups)
        .fetch_one(&self.pool)
        .await
        .db_err()
    }

    async fn not_owned_by(
        &self,
        registry: &str,
        packages: &[String],
        identity: &Identity,
    ) -> Result<Vec<String>, CoreError> {
        // Explicit rows only: a package with no owner is *not* owned here,
        // unlike `can_publish`.
        let groups: Vec<&str> = identity.groups.iter().map(String::as_str).collect();
        let owned: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT package_name FROM package_owners \
              WHERE registry = $1 AND package_name = ANY($2) \
                AND ((principal_type = 'user' AND principal_id = $3) \
                  OR (principal_type = 'group' AND principal_id = ANY($4)))",
        )
        .bind(registry)
        .bind(packages)
        .bind(identity.user_principal())
        .bind(&groups)
        .fetch_all(&self.pool)
        .await
        .db_err()?;
        Ok(packages
            .iter()
            .filter(|p| !owned.contains(p))
            .cloned()
            .collect())
    }

    async fn add_owner(
        &self,
        registry: &str,
        package: &str,
        entry: OwnerEntry,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO package_owners \
                (registry, package_name, principal_type, principal_id, role, granted_by) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(registry)
        .bind(package)
        .bind(&entry.principal_type)
        .bind(&entry.principal_id)
        .bind(&entry.role)
        .bind(&entry.granted_by)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            if let sqlx::Error::Database(ref db) = e {
                if db.constraint() == Some("uq_package_owner") {
                    return CoreError::Conflict(format!(
                        "{} '{}' is already an owner of '{}/{}'",
                        entry.principal_type, entry.principal_id, registry, package
                    ));
                }
            }
            CoreError::Database(e.to_string())
        })?;
        Ok(())
    }

    async fn remove_owner(
        &self,
        registry: &str,
        package: &str,
        principal_type: &str,
        principal_id: &str,
    ) -> Result<(), CoreError> {
        sqlx::query(
            "DELETE FROM package_owners \
             WHERE registry = $1 AND package_name = $2 \
               AND principal_type = $3 AND principal_id = $4",
        )
        .bind(registry)
        .bind(package)
        .bind(principal_type)
        .bind(principal_id)
        .execute(&self.pool)
        .await
        .db_err()?;
        Ok(())
    }

    async fn list_owners(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Vec<OwnerEntry>, CoreError> {
        let rows = sqlx::query(
            "SELECT principal_type, principal_id, role, granted_by \
             FROM package_owners \
             WHERE registry = $1 AND package_name = $2 \
             ORDER BY granted_at ASC",
        )
        .bind(registry)
        .bind(package)
        .fetch_all(&self.pool)
        .await
        .db_err()?;

        Ok(rows
            .into_iter()
            .map(|r| OwnerEntry {
                principal_type: r.get("principal_type"),
                principal_id: r.get("principal_id"),
                role: r.get("role"),
                granted_by: r.get("granted_by"),
            })
            .collect())
    }

    /// One statement rather than the port's read-then-delete-each default: the
    /// caller is releasing a name, and a loop that fails partway leaves some of
    /// the previous owner's authority standing over a package someone else may
    /// already have taken.
    async fn remove_all_owners(&self, registry: &str, package: &str) -> Result<(), CoreError> {
        sqlx::query("DELETE FROM package_owners WHERE registry = $1 AND package_name = $2")
            .bind(registry)
            .bind(package)
            .execute(&self.pool)
            .await
            .db_err()?;
        Ok(())
    }

    async fn list_owned_by(&self, identity: &Identity) -> Result<Vec<(String, String)>, CoreError> {
        // An anonymous caller with no groups owns nothing, and the query below
        // would otherwise compare `principal_id` against NULL for every row.
        if identity.user_principal().is_none() && identity.groups.is_empty() {
            return Ok(vec![]);
        }

        let rows = sqlx::query(
            "SELECT DISTINCT registry, package_name \
             FROM package_owners \
             WHERE (principal_type = 'user'  AND principal_id = $1) \
                OR (principal_type = 'group' AND principal_id = ANY($2::text[])) \
             ORDER BY registry, package_name",
        )
        .bind(identity.user_principal())
        .bind(&identity.groups)
        .fetch_all(&self.pool)
        .await
        .db_err()?;

        Ok(rows
            .into_iter()
            .map(|r| (r.get("registry"), r.get("package_name")))
            .collect())
    }

    /// One statement over the namespaces passed in, with `find_namespace`'s
    /// matcher (`UNDER_ORG_NAMESPACE` in `team_namespace.rs`): the longest
    /// prefix among them owns a package.
    async fn owned_under(
        &self,
        namespaces: &[batlehub_core::entities::OrgNamespace],
    ) -> Result<Option<Vec<(String, u64)>>, CoreError> {
        if namespaces.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let col = |f: fn(&batlehub_core::entities::OrgNamespace) -> String| -> Vec<String> {
            namespaces.iter().map(f).collect()
        };
        let rows = sqlx::query(
            "WITH ons AS ( \
                 SELECT * FROM unnest($1::text[], $2::text[], $3::text[], $4::text[]) \
                      AS t(org_slug, registry, prefix, separator)) \
             SELECT ons.org_slug, COUNT(DISTINCT (po.registry, po.package_name)) AS n \
             FROM ons \
             JOIN package_owners po ON po.registry = ons.registry \
              AND (po.package_name = ons.prefix \
                   OR (LENGTH(po.package_name) > LENGTH(ons.prefix) \
                       AND SUBSTRING(po.package_name, 1, LENGTH(ons.prefix) + 1) \
                           = ons.prefix || ons.separator)) \
             WHERE NOT EXISTS ( \
                 SELECT 1 FROM ons deeper \
                 WHERE deeper.registry = ons.registry \
                   AND LENGTH(deeper.prefix) > LENGTH(ons.prefix) \
                   AND (po.package_name = deeper.prefix \
                        OR (LENGTH(po.package_name) > LENGTH(deeper.prefix) \
                            AND SUBSTRING(po.package_name, 1, LENGTH(deeper.prefix) + 1) \
                                = deeper.prefix || deeper.separator))) \
             GROUP BY ons.org_slug",
        )
        .bind(col(|n| n.slug.clone()))
        .bind(col(|n| n.registry.clone()))
        .bind(col(|n| n.prefix.clone()))
        .bind(col(|n| n.separator.to_string()))
        .fetch_all(&self.pool)
        .await
        .db_err()?;
        Ok(Some(
            rows.iter()
                .map(|r| (r.get("org_slug"), r.get::<i64, _>("n") as u64))
                .collect(),
        ))
    }
}
