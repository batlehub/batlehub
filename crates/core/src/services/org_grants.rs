//! RFC 0015-bis §5.2: organisation role grants, resolved per request from a snapshot.
//!
//! The membership store is the only copy. Role grants are not rows in
//! `grants`: they are nodes inserted at resolve time, built here from a full
//! read of the organisation tables. A rebuild is idempotent and never merges,
//! so two concurrent writers (or a write and a reload) end with the same,
//! current snapshot.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::entities::{GrantMap, Node, OrgMember, OrgNamespace, RegistryGrants, Tier};
use crate::ports::governance::OrgDump;

/// One attached namespace and what its organisation's roles grant on it.
#[derive(Debug, Clone)]
pub struct OrgNode {
    pub ns: OrgNamespace,
    pub node: Node,
}

/// The immutable view the resolver reads.
#[derive(Debug, Default)]
pub struct OrgSnapshot {
    by_registry: HashMap<String, Vec<OrgNode>>,
    /// Every attached namespace, members or not: for display only, never a gate.
    namespaces: HashMap<String, Vec<OrgNamespace>>,
    /// Every member row by slug, verbs pending or not: the `team` audience.
    members: HashMap<String, Vec<OrgMember>>,
}

impl OrgSnapshot {
    pub fn build(dump: &OrgDump) -> Self {
        let mut roles: HashMap<&str, GrantMap> = HashMap::new();
        let mut members: HashMap<String, Vec<OrgMember>> = HashMap::new();
        for (slug, member) in &dump.members {
            members
                .entry(slug.clone())
                .or_default()
                .push(member.clone());
            // A migrated row grants nothing until confirmed: no entry at all, so
            // an org whose only members are pending inherits, as a claim did.
            if member.verbs_pending {
                continue;
            }
            let Some(matcher) = member.matcher() else {
                continue;
            };
            let map = roles.remove(slug.as_str()).unwrap_or_default();
            roles.insert(
                slug.as_str(),
                map.grant(matcher, member.role.verbs().iter().copied()),
            );
        }
        let mut by_registry: HashMap<String, Vec<OrgNode>> = HashMap::new();
        let mut namespaces: HashMap<String, Vec<OrgNamespace>> = HashMap::new();
        for ns in &dump.namespaces {
            namespaces
                .entry(ns.registry.clone())
                .or_default()
                .push(ns.clone());
            // An organisation with no members grants nothing: `None` inherits,
            // whereas an empty `Some` would be read as a seal.
            let Some(map) = roles
                .get(ns.slug.as_str())
                .cloned()
                .map(GrantMap::as_org_members)
            else {
                continue;
            };
            let node = Node::new(Tier::Namespace, format!("org:{}", ns.slug), Some(map));
            by_registry
                .entry(ns.registry.clone())
                .or_default()
                .push(OrgNode {
                    ns: ns.clone(),
                    node,
                });
        }
        OrgSnapshot {
            by_registry,
            namespaces,
            members,
        }
    }

    /// The attached namespace covering `package`, longest prefix first, as
    /// `find_namespace` answers it. As fresh as the last rebuild on this replica,
    /// so a write gate must ask the store instead.
    pub fn find_namespace(&self, registry: &str, package: &str) -> Option<&OrgNamespace> {
        self.namespaces
            .get(registry)?
            .iter()
            .filter(|ns| ns.covers(package))
            .max_by_key(|ns| ns.prefix.len())
    }

    /// Every attached namespace of `registry`, members or not.
    pub fn namespaces(&self, registry: &str) -> &[OrgNamespace] {
        self.namespaces.get(registry).map_or(&[], Vec::as_slice)
    }

    pub fn for_registry(&self, registry: &str) -> &[OrgNode] {
        self.by_registry.get(registry).map_or(&[], Vec::as_slice)
    }

    /// The organisations with a namespace in `registry` that count `subject` as
    /// a member, sorted: the `team` audience a whole-registry document is cut for.
    /// Any role, verbs pending or not, as `check_team_visibility_orgs` decides it.
    pub fn member_of(&self, registry: &str, subject: &crate::entities::Subject) -> Vec<String> {
        let mut slugs: Vec<String> = self
            .namespaces
            .get(registry)
            .into_iter()
            .flatten()
            .filter(|ns| {
                self.members
                    .get(&ns.slug)
                    .is_some_and(|rows| rows.iter().any(|m| m.matches(subject.identity())))
            })
            .map(|ns| ns.slug.clone())
            .collect();
        slugs.sort();
        slugs.dedup();
        slugs
    }

    /// Every registry with an attached namespace.
    pub fn registries(&self) -> impl Iterator<Item = &String> {
        self.namespaces.keys()
    }

    pub fn is_empty(&self) -> bool {
        self.by_registry.is_empty()
    }
}

/// The swappable snapshot. One `Arc<OrgGrants>` lives on `HotConfig` and is
/// carried across reloads, so a reload can never overwrite a newer membership.
#[derive(Debug, Default)]
pub struct OrgGrants {
    current: RwLock<Arc<OrgSnapshot>>,
}

impl OrgGrants {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn snapshot(&self) -> Arc<OrgSnapshot> {
        match self.current.read() {
            Ok(g) => Arc::clone(&g),
            Err(p) => Arc::clone(&p.into_inner()),
        }
    }

    pub fn replace(&self, snapshot: OrgSnapshot) {
        let new = Arc::new(snapshot);
        match self.current.write() {
            Ok(mut g) => *g = new,
            Err(p) => *p.into_inner() = new,
        }
    }
}

/// The index at which an organisation's node at `org_prefix` sits among a list
/// of TOML namespace prefixes: before the first one at least as deep, so a seal
/// written at the same prefix or deeper cuts the role grants, as a seal cuts
/// every node above it.
pub fn org_slot<'a>(toml_prefixes: impl Iterator<Item = &'a str>, org_prefix: &str) -> usize {
    let mut n = 0;
    for p in toml_prefixes {
        if p.len() >= org_prefix.len() {
            return n;
        }
        n += 1;
    }
    n
}

/// The organisation nodes that apply to `package`, with the TOML hierarchy's
/// own `org_grants = false` switch honoured: the longest-prefix organisation
/// only (attach refuses overlap, so only migration can nest two). That
/// organisation is chosen among every attached namespace, so a nested one with
/// no role node yet (members pending) does not hand its packages to the outer one.
pub fn org_node_for<'a>(
    snapshot: &'a OrgSnapshot,
    registry: &str,
    grants: &RegistryGrants,
    package: &str,
) -> Option<&'a OrgNode> {
    let owner = snapshot.find_namespace(registry, package)?;
    let hit = snapshot
        .for_registry(registry)
        .iter()
        .find(|n| n.ns == *owner)?;
    let off = grants
        .namespaces
        .iter()
        .any(|(prefix, node)| node.org_grants_off && *prefix == hit.ns.prefix);
    if off {
        None
    } else {
        Some(hit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::{Action, Identity, OrgMember, OrgRole, Role, Subject};

    #[test]
    fn find_namespace_takes_the_longest_prefix_and_keeps_memberless_orgs() {
        let ns = |slug: &str, prefix: &str| OrgNamespace {
            slug: slug.into(),
            registry: "npm".into(),
            prefix: prefix.into(),
            separator: '/',
        };
        let dump = OrgDump {
            orgs: vec![],
            members: vec![],
            namespaces: vec![ns("acme", "@acme"), ns("ui", "@acme/ui")],
        };
        let snap = OrgSnapshot::build(&dump);
        let slug = |pkg: &str| snap.find_namespace("npm", pkg).map(|n| n.slug.as_str());
        assert_eq!(slug("@acme/ui/button"), Some("ui"));
        assert_eq!(slug("@acme/core"), Some("acme"));
        assert_eq!(slug("@acmex/core"), None);
        assert_eq!(
            snap.find_namespace("pypi", "@acme/core").map(|n| &n.slug),
            None
        );
        assert!(snap.is_empty(), "no member, no role grant");
    }

    /// Review finding 6: a row migration 076 moved from a claim grants none of
    /// its role's verbs (a claim granted none), and an org whose only members
    /// are such rows inherits rather than seals; it is still a member for the
    /// `team` audience. Confirmed, the same row grants the role.
    #[test]
    fn a_pending_member_grants_no_verb_but_stays_a_member() {
        let row = |pending: bool| OrgDump {
            orgs: vec![],
            members: vec![(
                "acme".into(),
                OrgMember {
                    subject: "group::acme-devs".into(),
                    role: OrgRole::Maintainer,
                    verbs_pending: pending,
                },
            )],
            namespaces: vec![OrgNamespace {
                slug: "acme".into(),
                registry: "npm".into(),
                prefix: "@acme".into(),
                separator: '/',
            }],
        };
        let dev = Subject::Identity(Identity {
            user_id: Some("d".into()),
            role: Role::User,
            auth_provider: Some("oidc".into()),
            groups: vec!["acme-devs".into()],
        });

        let pending = OrgSnapshot::build(&row(true));
        assert!(
            pending.for_registry("npm").is_empty(),
            "no role node at all"
        );
        assert_eq!(pending.member_of("npm", &dev), vec!["acme".to_owned()]);

        let confirmed = OrgSnapshot::build(&row(false));
        let [org] = confirmed.for_registry("npm") else {
            panic!("one org node");
        };
        let held = crate::entities::resolve(std::slice::from_ref(&org.node), &dev);
        assert!(held.holds(Action::ReleasesPublish) && held.holds(Action::ReleasesYank));
        assert_eq!(confirmed.member_of("npm", &dev), vec!["acme".to_owned()]);
    }

    /// RFC 0015-bis §6.3: a role grant reaches the group member it was built
    /// from with the same space rule as `OrgMember::matches`; a plain RFC 0015
    /// grant for the same group stays exact.
    #[test]
    fn role_grants_ignore_group_spaces_plain_grants_do_not() {
        let dump = OrgDump {
            orgs: vec![],
            members: vec![(
                "platform".into(),
                OrgMember {
                    subject: "group::PlatformTeam".into(),
                    role: OrgRole::Member,
                    verbs_pending: false,
                },
            )],
            namespaces: vec![OrgNamespace {
                slug: "platform".into(),
                registry: "npm".into(),
                prefix: "@platform".into(),
                separator: '/',
            }],
        };
        let snap = OrgSnapshot::build(&dump);
        let [org] = snap.for_registry("npm") else {
            panic!("one org node");
        };
        let caller = Subject::Identity(Identity {
            user_id: Some("x".into()),
            role: Role::User,
            auth_provider: Some("oidc".into()),
            groups: vec!["Platform Team".into()],
        });
        assert!(
            crate::entities::resolve(std::slice::from_ref(&org.node), &caller)
                .holds(Action::ReleasesRead)
        );

        let plain = Node::new(
            Tier::Namespace,
            "plain",
            Some(GrantMap::new().grant(
                crate::entities::SubjectMatcher::parse("group::PlatformTeam").expect("parses"),
                [Action::ReleasesRead],
            )),
        );
        assert!(!crate::entities::resolve(&[plain], &caller).holds(Action::ReleasesRead));
    }
}
