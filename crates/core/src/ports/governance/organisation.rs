use async_trait::async_trait;

use crate::{
    entities::{OrgMember, OrgNamespace, OrgRole, OrgRow, Organisation},
    error::CoreError,
};

/// Everything the organisation tables hold, read in one pass for the grants snapshot.
#[derive(Debug, Clone, Default)]
pub struct OrgDump {
    pub orgs: Vec<Organisation>,
    pub members: Vec<(String, OrgMember)>,
    pub namespaces: Vec<OrgNamespace>,
}

/// Store for organisations, their members and the namespaces they own (RFC 0015-bis).
///
/// The store enforces only what must be atomic: slug uniqueness and
/// tombstones, and that no two organisations' prefixes overlap on one
/// registry. Role and §4.3 rules belong to `OrgService`.
#[async_trait]
pub trait OrganisationPort: Send + Sync {
    /// Insert the organisation and its first owner (if any) together.
    /// `Conflict` when the slug is taken or was ever used.
    async fn create_org(
        &self,
        org: Organisation,
        owner: Option<OrgMember>,
    ) -> Result<(), CoreError>;
    async fn get_org(&self, slug: &str) -> Result<Option<Organisation>, CoreError>;
    async fn list_orgs(&self) -> Result<Vec<Organisation>, CoreError>;
    /// `slugs` with their owner count and namespaces, ordered by slug, in one read.
    async fn org_rows(&self, slugs: &[String]) -> Result<Vec<OrgRow>, CoreError>;
    /// Replace name, description and default visibility.
    async fn update_org(&self, org: &Organisation) -> Result<(), CoreError>;
    /// Rename a migrated, ownerless organisation (once). The old slug is tombstoned.
    async fn rename_org(&self, old: &str, new: &str) -> Result<(), CoreError>;
    /// Delete the organisation and its members, tombstoning the slug.
    /// `Conflict` while a namespace is attached.
    async fn delete_org(&self, slug: &str) -> Result<(), CoreError>;
    async fn count_created_by(&self, user: &str) -> Result<u64, CoreError>;

    async fn members(&self, slug: &str) -> Result<Vec<OrgMember>, CoreError>;
    /// Insert or replace one member's role.
    async fn set_member(&self, slug: &str, member: OrgMember) -> Result<(), CoreError>;
    async fn remove_member(&self, slug: &str, subject: &str) -> Result<bool, CoreError>;
    /// Set `subject`'s role (`Some`) or remove its row (`None`), unless that
    /// takes the organisation's last owner away: `Conflict` then, decided
    /// atomically with the change, so two owners removing each other at once
    /// cannot leave none. `Ok(false)`: no such row to remove.
    async fn change_member_keeping_owner(
        &self,
        slug: &str,
        subject: &str,
        role: Option<OrgRole>,
    ) -> Result<bool, CoreError>;
    /// The organisations whose member list contains any of `subjects`, with the
    /// strongest matching row for each.
    async fn orgs_for_subjects(
        &self,
        subjects: &[String],
    ) -> Result<Vec<(String, OrgMember)>, CoreError>;

    async fn namespaces(&self, slug: &str) -> Result<Vec<OrgNamespace>, CoreError>;
    async fn all_namespaces(&self, registry: &str) -> Result<Vec<OrgNamespace>, CoreError>;
    /// Longest-prefix namespace covering `package` in `registry`.
    async fn find_namespace(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Option<OrgNamespace>, CoreError>;
    /// Attach after an atomic overlap check. `Conflict` carries the owning
    /// organisation's slug in its message, as `overlaps:<slug>`.
    async fn attach_namespace(&self, ns: OrgNamespace) -> Result<(), CoreError>;
    async fn detach_namespace(&self, registry: &str, prefix: &str) -> Result<bool, CoreError>;

    async fn dump(&self) -> Result<OrgDump, CoreError>;

    /// GDPR: replace `user_principal` with `pseudonym` in member rows and in
    /// `created_by`. Returns the number of rows touched.
    async fn erase_user(&self, user_principal: &str, pseudonym: &str) -> Result<u64, CoreError>;
}
