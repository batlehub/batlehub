use std::str::FromStr;

use async_trait::async_trait;
use sqlx::{PgPool, Row};

use batlehub_core::{
    entities::{OrgMember, OrgNamespace, OrgRole, OrgRow, Organisation, Visibility},
    error::CoreError,
    ports::{OrgDump, OrganisationPort},
};

use crate::db::DbResultExt;

/// Postgres [`OrganisationPort`] (RFC 0015-bis, migration 076).
pub struct PgOrganisationStore {
    pool: PgPool,
}

impl PgOrganisationStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// `col` in `member_subject_key` form: a `group:` subject without its spaces.
/// The SQL twin of `batlehub_core::entities::member_subject_key` (RFC 0015-bis
/// §6.3); `pg_explore_visibility` tests the two against each other.
pub(crate) fn member_subject_key_sql(col: &str) -> String {
    format!("(CASE WHEN {col} LIKE 'group:%' THEN REPLACE({col}, ' ', '') ELSE {col} END)")
}

fn org_of(r: &sqlx::postgres::PgRow) -> Result<Organisation, CoreError> {
    let vis: Option<String> = r.get("default_visibility");
    Ok(Organisation {
        slug: r.get("slug"),
        name: r.get("name"),
        description: r.get("description"),
        default_visibility: vis
            .map(|v| Visibility::from_str(&v))
            .transpose()
            .map_err(|e| CoreError::Database(format!("stored visibility: {e}")))?,
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        migrated: r.get("migrated"),
    })
}

fn member_of(r: &sqlx::postgres::PgRow) -> Result<OrgMember, CoreError> {
    let role: String = r.get("role");
    Ok(OrgMember {
        subject: r.get("subject"),
        role: OrgRole::from_str(&role).map_err(CoreError::Database)?,
        verbs_pending: r.get("verbs_pending"),
    })
}

fn ns_of(r: &sqlx::postgres::PgRow) -> OrgNamespace {
    let sep: String = r.get("separator");
    OrgNamespace {
        slug: r.get("org_slug"),
        registry: r.get("registry"),
        prefix: r.get("prefix"),
        separator: sep.chars().next().unwrap_or('/'),
    }
}

#[async_trait]
impl OrganisationPort for PgOrganisationStore {
    async fn create_org(
        &self,
        org: Organisation,
        owner: Option<OrgMember>,
    ) -> Result<(), CoreError> {
        let mut tx = self.pool.begin().await.db_err()?;
        let used: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM org_slug_tombstones WHERE slug = $1")
                .bind(&org.slug)
                .fetch_optional(&mut *tx)
                .await
                .db_err()?;
        if used.is_some() {
            return Err(CoreError::Conflict("slug was used before".into()));
        }
        sqlx::query(
            "INSERT INTO organisations (slug, name, description, default_visibility, created_by) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&org.slug)
        .bind(&org.name)
        .bind(&org.description)
        .bind(org.default_visibility.map(|v| v.to_string()))
        .bind(&org.created_by)
        .execute(&mut *tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                CoreError::Conflict("slug taken".into())
            }
            _ => CoreError::Database(e.to_string()),
        })?;
        if let Some(m) = owner {
            sqlx::query(
                "INSERT INTO org_members (org_slug, subject, role, verbs_pending) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(&org.slug)
            .bind(&m.subject)
            .bind(m.role.as_str())
            .bind(m.verbs_pending)
            .execute(&mut *tx)
            .await
            .db_err()?;
        }
        tx.commit().await.db_err()?;
        Ok(())
    }

    async fn get_org(&self, slug: &str) -> Result<Option<Organisation>, CoreError> {
        sqlx::query(
            "SELECT slug, name, description, default_visibility, created_by, created_at, migrated \
             FROM organisations WHERE slug = $1",
        )
        .bind(slug)
        .fetch_optional(&self.pool)
        .await
        .db_err()?
        .as_ref()
        .map(org_of)
        .transpose()
    }

    async fn list_orgs(&self) -> Result<Vec<Organisation>, CoreError> {
        sqlx::query(
            "SELECT slug, name, description, default_visibility, created_by, created_at, migrated \
             FROM organisations ORDER BY slug",
        )
        .fetch_all(&self.pool)
        .await
        .db_err()?
        .iter()
        .map(org_of)
        .collect()
    }

    async fn org_rows(&self, slugs: &[String]) -> Result<Vec<OrgRow>, CoreError> {
        if slugs.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT o.slug, o.name, o.description, o.default_visibility, o.created_by, \
                    o.created_at, o.migrated, \
                    (SELECT COUNT(*) FROM org_members m \
                      WHERE m.org_slug = o.slug AND m.role = 'owner') AS owners, \
                    COALESCE((SELECT json_agg(json_build_object( \
                                'registry', n.registry, 'prefix', n.prefix, \
                                'separator', n.separator) ORDER BY n.registry, n.prefix) \
                              FROM org_namespaces n WHERE n.org_slug = o.slug), \
                             '[]'::json) AS ns \
             FROM organisations o WHERE o.slug = ANY($1) ORDER BY o.slug",
        )
        .bind(slugs)
        .fetch_all(&self.pool)
        .await
        .db_err()?;
        rows.iter()
            .map(|r| {
                let org = org_of(r)?;
                let ns: serde_json::Value = r.get("ns");
                let namespaces = ns
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|n| OrgNamespace {
                        slug: org.slug.clone(),
                        registry: n["registry"].as_str().unwrap_or_default().to_owned(),
                        prefix: n["prefix"].as_str().unwrap_or_default().to_owned(),
                        separator: n["separator"]
                            .as_str()
                            .and_then(|s| s.chars().next())
                            .unwrap_or('/'),
                    })
                    .collect();
                Ok(OrgRow {
                    owners: r.get::<i64, _>("owners") as usize,
                    namespaces,
                    org,
                })
            })
            .collect()
    }

    async fn update_org(&self, org: &Organisation) -> Result<(), CoreError> {
        let n = sqlx::query(
            "UPDATE organisations SET name = $2, description = $3, default_visibility = $4 \
             WHERE slug = $1",
        )
        .bind(&org.slug)
        .bind(&org.name)
        .bind(&org.description)
        .bind(org.default_visibility.map(|v| v.to_string()))
        .execute(&self.pool)
        .await
        .db_err()?
        .rows_affected();
        if n == 0 {
            return Err(CoreError::NotFound("organisation not found".into()));
        }
        Ok(())
    }

    async fn rename_org(&self, old: &str, new: &str) -> Result<(), CoreError> {
        let mut tx = self.pool.begin().await.db_err()?;
        let used: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM org_slug_tombstones WHERE slug = $1 \
             UNION ALL SELECT 1 FROM organisations WHERE slug = $1",
        )
        .bind(new)
        .fetch_optional(&mut *tx)
        .await
        .db_err()?;
        if used.is_some() {
            return Err(CoreError::Conflict("slug taken".into()));
        }
        sqlx::query("INSERT INTO org_slug_tombstones (slug) VALUES ($1)")
            .bind(old)
            .execute(&mut *tx)
            .await
            .db_err()?;
        let n = sqlx::query("UPDATE organisations SET slug = $2, migrated = FALSE WHERE slug = $1")
            .bind(old)
            .bind(new)
            .execute(&mut *tx)
            .await
            .db_err()?
            .rows_affected();
        if n == 0 {
            return Err(CoreError::NotFound("organisation not found".into()));
        }
        tx.commit().await.db_err()?;
        Ok(())
    }

    async fn delete_org(&self, slug: &str) -> Result<(), CoreError> {
        let mut tx = self.pool.begin().await.db_err()?;
        let held: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM org_namespaces WHERE org_slug = $1 LIMIT 1")
                .bind(slug)
                .fetch_optional(&mut *tx)
                .await
                .db_err()?;
        if held.is_some() {
            return Err(CoreError::Conflict("namespaces are attached".into()));
        }
        sqlx::query(
            "INSERT INTO org_slug_tombstones (slug, created_by) \
             VALUES ($1, (SELECT created_by FROM organisations WHERE slug = $1)) \
             ON CONFLICT (slug) DO NOTHING",
        )
        .bind(slug)
        .execute(&mut *tx)
        .await
        .db_err()?;
        sqlx::query("DELETE FROM organisations WHERE slug = $1")
            .bind(slug)
            .execute(&mut *tx)
            .await
            .db_err()?;
        tx.commit().await.db_err()?;
        Ok(())
    }

    async fn count_created_by(&self, user: &str) -> Result<u64, CoreError> {
        // A deleted organisation still counts: its tombstone keeps the creator.
        let n: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM organisations WHERE created_by = $1) \
                  + (SELECT count(*) FROM org_slug_tombstones WHERE created_by = $1)",
        )
        .bind(user)
        .fetch_one(&self.pool)
        .await
        .db_err()?;
        Ok(n as u64)
    }

    async fn members(&self, slug: &str) -> Result<Vec<OrgMember>, CoreError> {
        sqlx::query(
            "SELECT subject, role, verbs_pending FROM org_members WHERE org_slug = $1 \
             ORDER BY added_at, subject",
        )
        .bind(slug)
        .fetch_all(&self.pool)
        .await
        .db_err()?
        .iter()
        .map(member_of)
        .collect()
    }

    async fn set_member(&self, slug: &str, member: OrgMember) -> Result<(), CoreError> {
        sqlx::query(
            "INSERT INTO org_members (org_slug, subject, role, verbs_pending) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (org_slug, subject) \
             DO UPDATE SET role = EXCLUDED.role, verbs_pending = EXCLUDED.verbs_pending",
        )
        .bind(slug)
        .bind(&member.subject)
        .bind(member.role.as_str())
        .bind(member.verbs_pending)
        .execute(&self.pool)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                CoreError::NotFound("organisation not found".into())
            }
            _ => CoreError::Database(e.to_string()),
        })?;
        Ok(())
    }

    async fn remove_member(&self, slug: &str, subject: &str) -> Result<bool, CoreError> {
        let n = sqlx::query("DELETE FROM org_members WHERE org_slug = $1 AND subject = $2")
            .bind(slug)
            .bind(subject)
            .execute(&self.pool)
            .await
            .db_err()?
            .rows_affected();
        Ok(n > 0)
    }

    async fn change_member_keeping_owner(
        &self,
        slug: &str,
        subject: &str,
        role: Option<OrgRole>,
    ) -> Result<bool, CoreError> {
        let mut tx = self.pool.begin().await.db_err()?;
        // The organisation's row lock serialises every guarded change to its
        // members, so the owner count read below is the one the write lands on.
        // NO KEY UPDATE: an unguarded member insert's foreign-key check is not
        // held up.
        let found: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM organisations WHERE slug = $1 FOR NO KEY UPDATE")
                .bind(slug)
                .fetch_optional(&mut *tx)
                .await
                .db_err()?;
        if found.is_none() {
            return Err(CoreError::NotFound("organisation not found".into()));
        }
        let (current, other_owners): (Option<String>, i64) = sqlx::query_as(
            "SELECT (SELECT role FROM org_members WHERE org_slug = $1 AND subject = $2), \
                    (SELECT count(*) FROM org_members \
                      WHERE org_slug = $1 AND role = 'owner' AND subject <> $2)",
        )
        .bind(slug)
        .bind(subject)
        .fetch_one(&mut *tx)
        .await
        .db_err()?;
        if current.as_deref() == Some(OrgRole::Owner.as_str())
            && role != Some(OrgRole::Owner)
            && other_owners == 0
        {
            return Err(CoreError::Conflict("the last owner".into()));
        }
        let n = match role {
            Some(role) => sqlx::query(
                "INSERT INTO org_members (org_slug, subject, role) VALUES ($1, $2, $3) \
                 ON CONFLICT (org_slug, subject) \
                 DO UPDATE SET role = EXCLUDED.role, verbs_pending = FALSE",
            )
            .bind(slug)
            .bind(subject)
            .bind(role.as_str()),
            None => sqlx::query("DELETE FROM org_members WHERE org_slug = $1 AND subject = $2")
                .bind(slug)
                .bind(subject),
        }
        .execute(&mut *tx)
        .await
        .db_err()?
        .rows_affected();
        tx.commit().await.db_err()?;
        Ok(n > 0)
    }

    async fn orgs_for_subjects(
        &self,
        subjects: &[String],
    ) -> Result<Vec<(String, OrgMember)>, CoreError> {
        if subjects.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT org_slug, subject, role, verbs_pending FROM org_members WHERE {} = ANY($1)",
            member_subject_key_sql("subject")
        );
        // Safe: built from a constant column name only.
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(subjects)
            .fetch_all(&self.pool)
            .await
            .db_err()?
            .iter()
            .map(|r| Ok((r.get("org_slug"), member_of(r)?)))
            .collect()
    }

    async fn namespaces(&self, slug: &str) -> Result<Vec<OrgNamespace>, CoreError> {
        Ok(sqlx::query(
            "SELECT org_slug, registry, prefix, separator FROM org_namespaces \
             WHERE org_slug = $1 ORDER BY registry, prefix",
        )
        .bind(slug)
        .fetch_all(&self.pool)
        .await
        .db_err()?
        .iter()
        .map(ns_of)
        .collect())
    }

    async fn all_namespaces(&self, registry: &str) -> Result<Vec<OrgNamespace>, CoreError> {
        Ok(sqlx::query(
            "SELECT org_slug, registry, prefix, separator FROM org_namespaces \
             WHERE registry = $1 ORDER BY prefix",
        )
        .bind(registry)
        .fetch_all(&self.pool)
        .await
        .db_err()?
        .iter()
        .map(ns_of)
        .collect())
    }

    async fn find_namespace(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Option<OrgNamespace>, CoreError> {
        // The one SQL predicate (§5.3): `N = P`, or `N` starts with `P` + the row's
        // own separator, compared with SUBSTRING so a `%` or `_` stays literal.
        Ok(sqlx::query(
            "SELECT org_slug, registry, prefix, separator FROM org_namespaces \
             WHERE registry = $1 \
               AND ($2 = prefix \
                    OR (LENGTH($2) > LENGTH(prefix) \
                        AND SUBSTRING($2, 1, LENGTH(prefix) + 1) = prefix || separator)) \
             ORDER BY LENGTH(prefix) DESC LIMIT 1",
        )
        .bind(registry)
        .bind(package)
        .fetch_optional(&self.pool)
        .await
        .db_err()?
        .as_ref()
        .map(ns_of))
    }

    async fn attach_namespace(&self, ns: OrgNamespace) -> Result<(), CoreError> {
        let mut tx = self.pool.begin().await.db_err()?;
        // One attach per registry at a time, so two concurrent attaches cannot
        // both pass the overlap check.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('org_ns:' || $1))")
            .bind(&ns.registry)
            .execute(&mut *tx)
            .await
            .db_err()?;
        let sep = ns.separator.to_string();
        let overlap: Option<String> = sqlx::query_scalar(
            "SELECT org_slug FROM org_namespaces WHERE registry = $1 AND ( \
                $2 = prefix \
                OR (LENGTH($2) > LENGTH(prefix) \
                    AND SUBSTRING($2, 1, LENGTH(prefix) + 1) = prefix || separator) \
                OR (LENGTH(prefix) > LENGTH($2) \
                    AND SUBSTRING(prefix, 1, LENGTH($2) + 1) = $2 || $3)) \
             LIMIT 1",
        )
        .bind(&ns.registry)
        .bind(&ns.prefix)
        .bind(&sep)
        .fetch_optional(&mut *tx)
        .await
        .db_err()?;
        if let Some(other) = overlap {
            return Err(CoreError::Conflict(format!("overlaps:{other}")));
        }
        sqlx::query(
            "INSERT INTO org_namespaces (org_slug, registry, prefix, separator) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&ns.slug)
        .bind(&ns.registry)
        .bind(&ns.prefix)
        .bind(&sep)
        .execute(&mut *tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                CoreError::NotFound("organisation not found".into())
            }
            _ => CoreError::Database(e.to_string()),
        })?;
        tx.commit().await.db_err()?;
        Ok(())
    }

    async fn detach_namespace(&self, registry: &str, prefix: &str) -> Result<bool, CoreError> {
        let n = sqlx::query("DELETE FROM org_namespaces WHERE registry = $1 AND prefix = $2")
            .bind(registry)
            .bind(prefix)
            .execute(&self.pool)
            .await
            .db_err()?
            .rows_affected();
        Ok(n > 0)
    }

    async fn dump(&self) -> Result<OrgDump, CoreError> {
        let orgs = self.list_orgs().await?;
        let members = sqlx::query("SELECT org_slug, subject, role, verbs_pending FROM org_members")
            .fetch_all(&self.pool)
            .await
            .db_err()?
            .iter()
            .map(|r| Ok((r.get::<String, _>("org_slug"), member_of(r)?)))
            .collect::<Result<Vec<_>, CoreError>>()?;
        let namespaces =
            sqlx::query("SELECT org_slug, registry, prefix, separator FROM org_namespaces")
                .fetch_all(&self.pool)
                .await
                .db_err()?
                .iter()
                .map(ns_of)
                .collect();
        Ok(OrgDump {
            orgs,
            members,
            namespaces,
        })
    }

    async fn erase_user(&self, user_principal: &str, pseudonym: &str) -> Result<u64, CoreError> {
        let a = sqlx::query(
            "UPDATE org_members SET subject = 'user:' || $2 WHERE subject = 'user:' || $1",
        )
        .bind(user_principal)
        .bind(pseudonym)
        .execute(&self.pool)
        .await
        .db_err()?
        .rows_affected();
        let b = sqlx::query("UPDATE organisations SET created_by = $2 WHERE created_by = $1")
            .bind(user_principal)
            .bind(pseudonym)
            .execute(&self.pool)
            .await
            .db_err()?
            .rows_affected();
        Ok(a + b)
    }
}
