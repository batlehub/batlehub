use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use batlehub_core::{
    entities::{member_subject_key, OrgMember, OrgNamespace, OrgRole, OrgRow, Organisation},
    error::CoreError,
    ports::{OrgDump, OrganisationPort},
};

#[derive(Default)]
struct State {
    orgs: BTreeMap<String, Organisation>,
    members: BTreeMap<String, Vec<OrgMember>>,
    namespaces: Vec<OrgNamespace>,
    /// Slugs that were ever used: never reissued (§4.2). The value is a deleted
    /// organisation's creator, which the per-creator cap still counts.
    tombstones: BTreeMap<String, Option<String>>,
}

/// In-memory [`OrganisationPort`]. One mutex, so an attach's overlap check and
/// its insert are atomic, as the Postgres store's advisory lock makes them.
pub struct InMemoryOrganisationStore {
    state: Mutex<State>,
    /// Tests: how many more `find_namespace` calls answer before it fails, as a
    /// database that is down does. `usize::MAX` (the default) never fails.
    find_ok_left: std::sync::atomic::AtomicUsize,
}

impl Default for InMemoryOrganisationStore {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            find_ok_left: usize::MAX.into(),
        }
    }
}

impl InMemoryOrganisationStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Make `find_namespace` fail (`true`) or answer again (`false`).
    pub fn set_find_namespace_down(&self, down: bool) {
        self.set_find_namespace_down_after(if down { 0 } else { usize::MAX });
    }

    /// Let `n` more `find_namespace` calls answer, then fail every one.
    pub fn set_find_namespace_down_after(&self, n: usize) {
        self.find_ok_left
            .store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// Tests: a namespace as migration 076 copies a claim, without the overlap
    /// check an attach makes, so two organisations can nest (§14).
    pub async fn insert_migrated_namespace(&self, ns: OrgNamespace) {
        self.state.lock().await.namespaces.push(ns);
    }
}

#[async_trait]
impl OrganisationPort for InMemoryOrganisationStore {
    async fn create_org(
        &self,
        org: Organisation,
        owner: Option<OrgMember>,
    ) -> Result<(), CoreError> {
        let mut s = self.state.lock().await;
        if s.orgs.contains_key(&org.slug) || s.tombstones.contains_key(&org.slug) {
            return Err(CoreError::Conflict("slug taken".into()));
        }
        s.members
            .insert(org.slug.clone(), owner.into_iter().collect());
        s.orgs.insert(org.slug.clone(), org);
        Ok(())
    }

    async fn get_org(&self, slug: &str) -> Result<Option<Organisation>, CoreError> {
        Ok(self.state.lock().await.orgs.get(slug).cloned())
    }

    async fn list_orgs(&self) -> Result<Vec<Organisation>, CoreError> {
        Ok(self.state.lock().await.orgs.values().cloned().collect())
    }

    async fn org_rows(&self, slugs: &[String]) -> Result<Vec<OrgRow>, CoreError> {
        let s = self.state.lock().await;
        // `orgs` is a BTreeMap: slug order, as the Postgres store sorts.
        Ok(s.orgs
            .values()
            .filter(|o| slugs.contains(&o.slug))
            .map(|o| {
                let mut namespaces: Vec<_> = s
                    .namespaces
                    .iter()
                    .filter(|n| n.slug == o.slug)
                    .cloned()
                    .collect();
                namespaces.sort_by(|a, b| (&a.registry, &a.prefix).cmp(&(&b.registry, &b.prefix)));
                OrgRow {
                    owners: s
                        .members
                        .get(&o.slug)
                        .map_or(0, |m| m.iter().filter(|m| m.role == OrgRole::Owner).count()),
                    namespaces,
                    org: o.clone(),
                }
            })
            .collect())
    }

    async fn update_org(&self, org: &Organisation) -> Result<(), CoreError> {
        let mut s = self.state.lock().await;
        match s.orgs.get_mut(&org.slug) {
            Some(o) => {
                o.name = org.name.clone();
                o.description = org.description.clone();
                o.default_visibility = org.default_visibility;
                Ok(())
            }
            None => Err(CoreError::NotFound("organisation not found".into())),
        }
    }

    async fn rename_org(&self, old: &str, new: &str) -> Result<(), CoreError> {
        let mut s = self.state.lock().await;
        if s.orgs.contains_key(new) || s.tombstones.contains_key(new) {
            return Err(CoreError::Conflict("slug taken".into()));
        }
        let Some(mut org) = s.orgs.remove(old) else {
            return Err(CoreError::NotFound("organisation not found".into()));
        };
        org.slug = new.to_owned();
        org.migrated = false;
        s.orgs.insert(new.to_owned(), org);
        if let Some(m) = s.members.remove(old) {
            s.members.insert(new.to_owned(), m);
        }
        for ns in s.namespaces.iter_mut().filter(|n| n.slug == old) {
            ns.slug = new.to_owned();
        }
        s.tombstones.insert(old.to_owned(), None);
        Ok(())
    }

    async fn delete_org(&self, slug: &str) -> Result<(), CoreError> {
        let mut s = self.state.lock().await;
        if s.namespaces.iter().any(|n| n.slug == slug) {
            return Err(CoreError::Conflict("namespaces are attached".into()));
        }
        let creator = s.orgs.remove(slug).and_then(|o| o.created_by);
        s.members.remove(slug);
        s.tombstones.entry(slug.to_owned()).or_insert(creator);
        Ok(())
    }

    async fn count_created_by(&self, user: &str) -> Result<u64, CoreError> {
        let s = self.state.lock().await;
        // Deleted organisations still count: a tombstoned slug is a created one.
        let live = s
            .orgs
            .values()
            .filter(|o| o.created_by.as_deref() == Some(user))
            .count();
        let deleted = s
            .tombstones
            .values()
            .filter(|c| c.as_deref() == Some(user))
            .count();
        Ok((live + deleted) as u64)
    }

    async fn members(&self, slug: &str) -> Result<Vec<OrgMember>, CoreError> {
        Ok(self
            .state
            .lock()
            .await
            .members
            .get(slug)
            .cloned()
            .unwrap_or_default())
    }

    async fn set_member(&self, slug: &str, member: OrgMember) -> Result<(), CoreError> {
        let mut s = self.state.lock().await;
        if !s.orgs.contains_key(slug) {
            return Err(CoreError::NotFound("organisation not found".into()));
        }
        let rows = s.members.entry(slug.to_owned()).or_default();
        match rows.iter_mut().find(|m| m.subject == member.subject) {
            Some(m) => {
                m.role = member.role;
                m.verbs_pending = member.verbs_pending;
            }
            None => rows.push(member),
        }
        Ok(())
    }

    async fn remove_member(&self, slug: &str, subject: &str) -> Result<bool, CoreError> {
        let mut s = self.state.lock().await;
        let rows = s.members.entry(slug.to_owned()).or_default();
        let before = rows.len();
        rows.retain(|m| m.subject != subject);
        Ok(rows.len() != before)
    }

    async fn change_member_keeping_owner(
        &self,
        slug: &str,
        subject: &str,
        role: Option<OrgRole>,
    ) -> Result<bool, CoreError> {
        // One lock over the count and the write, as the Postgres store's row lock.
        let mut s = self.state.lock().await;
        if !s.orgs.contains_key(slug) {
            return Err(CoreError::NotFound("organisation not found".into()));
        }
        let rows = s.members.entry(slug.to_owned()).or_default();
        let Some(at) = rows.iter().position(|m| m.subject == subject) else {
            return match role {
                Some(role) => {
                    rows.push(OrgMember {
                        subject: subject.to_owned(),
                        role,
                        verbs_pending: false,
                    });
                    Ok(true)
                }
                None => Ok(false),
            };
        };
        let owners = rows.iter().filter(|m| m.role == OrgRole::Owner).count();
        if rows[at].role == OrgRole::Owner && role != Some(OrgRole::Owner) && owners == 1 {
            return Err(CoreError::Conflict("the last owner".into()));
        }
        match role {
            Some(role) => {
                rows[at].role = role;
                rows[at].verbs_pending = false;
            }
            None => {
                rows.remove(at);
            }
        }
        Ok(true)
    }

    async fn orgs_for_subjects(
        &self,
        subjects: &[String],
    ) -> Result<Vec<(String, OrgMember)>, CoreError> {
        let s = self.state.lock().await;
        Ok(s.members
            .iter()
            .flat_map(|(slug, rows)| {
                rows.iter()
                    .filter(|m| subjects.contains(&member_subject_key(&m.subject)))
                    .map(|m| (slug.clone(), m.clone()))
            })
            .collect())
    }

    async fn namespaces(&self, slug: &str) -> Result<Vec<OrgNamespace>, CoreError> {
        let s = self.state.lock().await;
        let mut v: Vec<_> = s
            .namespaces
            .iter()
            .filter(|n| n.slug == slug)
            .cloned()
            .collect();
        v.sort_by(|a, b| (&a.registry, &a.prefix).cmp(&(&b.registry, &b.prefix)));
        Ok(v)
    }

    async fn all_namespaces(&self, registry: &str) -> Result<Vec<OrgNamespace>, CoreError> {
        let s = self.state.lock().await;
        Ok(s.namespaces
            .iter()
            .filter(|n| n.registry == registry)
            .cloned()
            .collect())
    }

    async fn find_namespace(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Option<OrgNamespace>, CoreError> {
        let left = self.find_ok_left.try_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |n| (n != 0 && n != usize::MAX).then(|| n - 1),
        );
        if left == Err(0) {
            return Err(CoreError::Database("organisation store down".into()));
        }
        let s = self.state.lock().await;
        Ok(s.namespaces
            .iter()
            .filter(|n| n.registry == registry && n.covers(package))
            .max_by_key(|n| n.prefix.len())
            .cloned())
    }

    async fn attach_namespace(&self, ns: OrgNamespace) -> Result<(), CoreError> {
        let mut s = self.state.lock().await;
        if !s.orgs.contains_key(&ns.slug) {
            return Err(CoreError::NotFound("organisation not found".into()));
        }
        if let Some(other) = s
            .namespaces
            .iter()
            .find(|n| n.registry == ns.registry && ns.overlaps(&n.prefix))
        {
            return Err(CoreError::Conflict(format!("overlaps:{}", other.slug)));
        }
        s.namespaces.push(ns);
        Ok(())
    }

    async fn detach_namespace(&self, registry: &str, prefix: &str) -> Result<bool, CoreError> {
        let mut s = self.state.lock().await;
        let before = s.namespaces.len();
        s.namespaces
            .retain(|n| !(n.registry == registry && n.prefix == prefix));
        Ok(s.namespaces.len() != before)
    }

    async fn dump(&self) -> Result<OrgDump, CoreError> {
        let s = self.state.lock().await;
        Ok(OrgDump {
            orgs: s.orgs.values().cloned().collect(),
            members: s
                .members
                .iter()
                .flat_map(|(slug, rows)| rows.iter().map(|m| (slug.clone(), m.clone())))
                .collect(),
            namespaces: s.namespaces.clone(),
        })
    }

    async fn erase_user(&self, user_principal: &str, pseudonym: &str) -> Result<u64, CoreError> {
        let mut s = self.state.lock().await;
        let subject = format!("user:{user_principal}");
        let mut n = 0;
        for rows in s.members.values_mut() {
            for m in rows.iter_mut().filter(|m| m.subject == subject) {
                m.subject = format!("user:{pseudonym}");
                n += 1;
            }
        }
        for o in s.orgs.values_mut() {
            if o.created_by.as_deref() == Some(user_principal) {
                o.created_by = Some(pseudonym.to_owned());
                n += 1;
            }
        }
        Ok(n)
    }
}
