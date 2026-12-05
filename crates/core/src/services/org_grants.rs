//! RFC 0015-bis §5.2: organisation role grants, resolved per request from a snapshot.
//!
//! The membership store is the only copy. Role grants are not rows in
//! `grants`: they are nodes inserted at resolve time, built here from a full
//! read of the organisation tables. A rebuild is idempotent and never merges,
//! so two concurrent writers (or a write and a reload) end with the same,
//! current snapshot.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::entities::{GrantMap, Node, OrgNamespace, RegistryGrants, Tier};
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
}

impl OrgSnapshot {
    pub fn build(dump: &OrgDump) -> Self {
        let mut roles: HashMap<&str, GrantMap> = HashMap::new();
        for (slug, member) in &dump.members {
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
        for ns in &dump.namespaces {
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
        OrgSnapshot { by_registry }
    }

    pub fn for_registry(&self, registry: &str) -> &[OrgNode] {
        self.by_registry.get(registry).map_or(&[], Vec::as_slice)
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
/// only (attach refuses overlap, so only migration can nest two).
pub fn org_node_for<'a>(
    snapshot: &'a OrgSnapshot,
    registry: &str,
    grants: &RegistryGrants,
    package: &str,
) -> Option<&'a OrgNode> {
    let hit = snapshot
        .for_registry(registry)
        .iter()
        .filter(|n| n.ns.covers(package))
        .max_by_key(|n| n.ns.prefix.len())?;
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
