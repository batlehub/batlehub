//! RFC 0015-bis: an organisation owns namespaces, has members with roles, and a page.
//!
//! The role table is code, not data: an organisation can only ever grant one
//! of three fixed verb sets (§5.1, invariant 1), so no API writes a verb list.

use chrono::{DateTime, Utc};

use super::{Action, Identity, SubjectMatcher, Visibility};

pub const SLUG_MAX: usize = 39;
pub const NAME_MAX: usize = 100;
pub const DESCRIPTION_MAX: usize = 1000;
/// §7.5 bounds on the state one organisation (or one creator) can hold.
pub const MEMBERS_MAX: usize = 500;
pub const NAMESPACES_MAX: usize = 100;
pub const ORGS_PER_CREATOR_MAX: usize = 20;

/// The three roles of §4.2, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OrgRole {
    Member,
    Maintainer,
    Owner,
}

const MEMBER_VERBS: &[Action] = &[
    Action::ReleasesRead,
    Action::ReleasesList,
    Action::CatalogueBrowse,
    Action::SourceRead,
];
const MAINTAINER_VERBS: &[Action] = &[
    Action::ReleasesRead,
    Action::ReleasesList,
    Action::CatalogueBrowse,
    Action::SourceRead,
    Action::ReleasesPublish,
    Action::ReleasesYank,
    Action::OwnersRead,
];
const OWNER_VERBS: &[Action] = &[
    Action::ReleasesRead,
    Action::ReleasesList,
    Action::CatalogueBrowse,
    Action::SourceRead,
    Action::ReleasesPublish,
    Action::ReleasesYank,
    Action::OwnersRead,
    Action::ReleasesDelete,
    Action::OwnersWrite,
];

impl OrgRole {
    /// The verbs this role holds at every namespace its organisation owns.
    ///
    /// `releases:overwrite`, `gates:exempt`, `packages:block` and every
    /// control-surface verb are in no role: they stay a TOML grant.
    pub const fn verbs(self) -> &'static [Action] {
        match self {
            OrgRole::Member => MEMBER_VERBS,
            OrgRole::Maintainer => MAINTAINER_VERBS,
            OrgRole::Owner => OWNER_VERBS,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            OrgRole::Member => "member",
            OrgRole::Maintainer => "maintainer",
            OrgRole::Owner => "owner",
        }
    }

    /// A role that may mutate under the organisation's namespaces.
    pub const fn is_writing(self) -> bool {
        matches!(self, OrgRole::Maintainer | OrgRole::Owner)
    }
}

impl std::fmt::Display for OrgRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for OrgRole {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "member" => Ok(OrgRole::Member),
            "maintainer" => Ok(OrgRole::Maintainer),
            "owner" => Ok(OrgRole::Owner),
            other => Err(format!(
                "unknown role '{other}', expected owner, maintainer or member"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Organisation {
    pub slug: String,
    pub name: String,
    pub description: String,
    /// `None` leaves the namespace default to the operator's TOML (or `public`).
    pub default_visibility: Option<Visibility>,
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Set by migration 076 for a claim-born organisation: it may be renamed once.
    pub migrated: bool,
}

/// One package under an organisation's namespaces: its newest visible version.
#[derive(Debug, Clone, PartialEq)]
pub struct OrgPackage {
    pub registry: String,
    pub name: String,
    pub latest: String,
    pub visibility: Visibility,
    pub updated: DateTime<Utc>,
}

/// An organisation with what a listing shows of it, read in one query.
#[derive(Debug, Clone, PartialEq)]
pub struct OrgRow {
    pub org: Organisation,
    pub owners: usize,
    pub namespaces: Vec<OrgNamespace>,
}

/// One membership row: a user or an IdP group, and a role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgMember {
    /// `user:<provider>:<id>` or `group:<provider>:<name>`, as stored.
    pub subject: String,
    pub role: OrgRole,
    /// Moved from a claim by migration 076 and not yet confirmed: the role
    /// counts for the write gate and for membership, but grants none of its
    /// verbs, since a claim granted none (§15 decision 15). An owner or an
    /// admin setting the role, even to the same one, clears it.
    pub verbs_pending: bool,
}

impl OrgMember {
    pub fn matcher(&self) -> Option<SubjectMatcher> {
        SubjectMatcher::parse(&self.subject).ok()
    }

    /// Whether `identity` is this member: its user principal, or one of its groups.
    pub fn matches(&self, identity: &Identity) -> bool {
        is_org_member(&self.subject, identity)
    }

    pub fn is_group(&self) -> bool {
        self.subject.starts_with("group:")
    }
}

/// A `(registry, prefix)` namespace an organisation owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgNamespace {
    pub slug: String,
    pub registry: String,
    pub prefix: String,
    /// Stored per row (§5.3), as migration 045 put it on the claim.
    pub separator: char,
}

impl OrgNamespace {
    /// `N == P` or `N` starts with `P` + the row's separator: the one matcher.
    pub fn covers(&self, package: &str) -> bool {
        package == self.prefix
            || package
                .strip_prefix(&self.prefix)
                .is_some_and(|rest| rest.starts_with(self.separator))
    }

    /// Whether the two prefixes overlap on segment boundaries (§4.2 rule 4).
    pub fn overlaps(&self, other_prefix: &str) -> bool {
        self.covers(other_prefix)
            || OrgNamespace {
                prefix: other_prefix.to_owned(),
                ..self.clone()
            }
            .covers(&self.prefix)
    }

    /// Whether `package` belongs to this namespace's organisation: covered here
    /// and by no longer prefix another organisation owns among `all` (the
    /// registry's namespaces). Only migration nests two (§14); the longest
    /// prefix owns, as `find_namespace` answers.
    pub fn owns(&self, package: &str, all: &[OrgNamespace]) -> bool {
        self.covers(package)
            && !all.iter().any(|n| {
                n.slug != self.slug
                    && n.registry == self.registry
                    && n.prefix.len() > self.prefix.len()
                    && n.covers(package)
            })
    }
}

/// The strongest role `identity` holds in `members`, the union of every way it is one.
pub fn roles_of(members: &[OrgMember], identity: &Identity) -> Option<OrgRole> {
    members
        .iter()
        .filter(|m| m.matches(identity))
        .map(|m| m.role)
        .max()
}

/// `[a-z0-9][a-z0-9-]{0,38}`.
pub fn validate_slug(slug: &str) -> Result<(), String> {
    let ok = !slug.is_empty()
        && slug.len() <= SLUG_MAX
        && slug
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_lowercase() || b.is_ascii_digit() || (i > 0 && b == b'-'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "slug '{slug}' must match [a-z0-9][a-z0-9-]{{0,{}}}",
            SLUG_MAX - 1
        ))
    }
}

/// The slug a claim group gets, as migration 076 derives it: lower-case, every
/// `[^a-z0-9]` run becomes one `-`, trimmed, cut to 39, `org--<n>` when empty.
///
/// A derived base never contains `--`, so the fallback and [`slug_with_suffix`]
/// (both `…--<n>`) can collide neither with a base nor, `n` being unique, with
/// each other.
pub fn slugify(raw: &str, n: usize) -> String {
    let mut out = String::new();
    for c in raw.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed: String = out.trim_matches('-').chars().take(SLUG_MAX).collect();
    let trimmed = trimmed.trim_end_matches('-').to_owned();
    if trimmed.is_empty() {
        format!("org--{n}")
    } else {
        trimmed
    }
}

/// `base` made unique with `n`: `<base cut to fit>--<n>`, as migration 076 does.
pub fn slug_with_suffix(base: &str, n: usize) -> String {
    let tail = format!("--{n}");
    let keep = SLUG_MAX.saturating_sub(tail.len());
    let cut: String = base.chars().take(keep).collect();
    format!("{}{tail}", cut.trim_end_matches('-'))
}

/// The member subject a claim's group id is stored as: `group:<provider>:<name>`,
/// or `group::<name>` for a group string that carries no provider.
pub fn group_member_subject(group: &str) -> String {
    match group.split_once(':') {
        Some((p, n)) => format!("group:{p}:{n}"),
        None => format!("group::{group}"),
    }
}

pub fn validate_text(name: &str, description: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.chars().count() > NAME_MAX {
        return Err(format!("name must be 1 to {NAME_MAX} characters"));
    }
    if description.chars().count() > DESCRIPTION_MAX {
        return Err(format!("description is over {DESCRIPTION_MAX} characters"));
    }
    Ok(())
}

/// A member subject: `user:` or `group:` only. `*`, `role:` and `token:` name no person.
pub fn parse_member_subject(s: &str) -> Result<SubjectMatcher, String> {
    match SubjectMatcher::parse(s) {
        Ok(m @ SubjectMatcher::User(_)) => {
            // `user:<provider>:<id>`: a bare id matches nobody (grant.rs).
            let SubjectMatcher::User(p) = &m else {
                unreachable!()
            };
            if p.split_once(':')
                .is_none_or(|(a, b)| a.is_empty() || b.is_empty())
            {
                return Err(format!("user subject '{s}' must be 'user:<provider>:<id>'"));
            }
            Ok(m)
        }
        Ok(m @ SubjectMatcher::Group { .. }) => Ok(m),
        Ok(_) => Err(format!(
            "'{s}' cannot be a member: members are users and groups, not '*', 'role:' or 'token:'"
        )),
        Err(e) => Err(e.to_string()),
    }
}

/// The form a stored member subject is compared in: a `group:` subject without
/// its spaces, a `user:` subject as stored.
///
/// RFC 0015-bis §6.3: the claim check this replaces compared group ids with
/// spaces stripped on both sides, and migration 076 carried the stripped
/// spelling over, so an IdP sending `Platform Team` must still match
/// `PlatformTeam`. Org membership only: RFC 0015 grants stay exact. The SQL
/// twin is `member_subject_key_sql` in the adapters' `db/governance`.
pub fn member_subject_key(subject: &str) -> String {
    if subject.starts_with("group:") {
        subject.replace(' ', "")
    } else {
        subject.to_owned()
    }
}

/// A group's name as [`member_subject_key`] compares it, without its provider:
/// `group:oidc:Acme Dev` and the IdP string `oidc:Acme Dev` are both `AcmeDev`.
/// A coarse key for a bounded lookup; the exact match is
/// [`member_subject_candidates`]. The SQL twin is in `db/auth/user_tokens.rs`.
pub fn group_name_key(group: &str) -> String {
    let g = group.strip_prefix("group:").unwrap_or(group);
    g.split_once(':').map_or(g, |(_, n)| n).replace(' ', "")
}

/// Whether `identity` is the stored member `subject`: [`member_subject_key`]
/// of it is one of the identity's [`member_subject_candidates`].
pub fn is_org_member(subject: &str, identity: &Identity) -> bool {
    member_subject_candidates(identity.user_principal().as_deref(), &identity.groups)
        .contains(&member_subject_key(subject))
}

/// The member subjects `identity` can be stored as, in [`member_subject_key`]
/// form, for SQL `= ANY(...)` lookups.
///
/// Mirrors `group_matches`: a group with a provider is stored named or `*`;
/// a bare group is `group::<name>`.
pub fn member_subject_candidates(user: Option<&str>, groups: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(groups.len() * 2 + 1);
    if let Some(u) = user {
        out.push(format!("user:{u}"));
    }
    for g in groups {
        let g = &g.replace(' ', "");
        match g.split_once(':') {
            Some((p, n)) => {
                out.push(format!("group:{p}:{n}"));
                if !p.is_empty() {
                    out.push(format!("group:*:{n}"));
                }
            }
            None => out.push(format!("group::{g}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_table_has_no_control_verb() {
        for role in [OrgRole::Member, OrgRole::Maintainer, OrgRole::Owner] {
            for forbidden in [
                Action::ReleasesOverwrite,
                Action::GatesExempt,
                Action::PackagesBlock,
                Action::GrantsWrite,
                Action::ConfigWrite,
                Action::SystemWrite,
                Action::AuditRead,
                Action::NamespacesClaim,
                Action::OrgsCreate,
            ] {
                assert!(
                    !role.verbs().contains(&forbidden),
                    "{role} holds {forbidden}"
                );
            }
        }
    }

    #[test]
    fn role_verbs_match_the_rfc_table() {
        assert_eq!(OrgRole::Member.verbs().len(), 4);
        assert!(!OrgRole::Member.verbs().contains(&Action::ReleasesPublish));
        assert!(OrgRole::Maintainer.verbs().contains(&Action::ReleasesYank));
        assert!(!OrgRole::Maintainer
            .verbs()
            .contains(&Action::ReleasesDelete));
        assert!(OrgRole::Owner.verbs().contains(&Action::ReleasesDelete));
        assert!(OrgRole::Owner.verbs().contains(&Action::OwnersWrite));
        for (lo, hi) in [
            (OrgRole::Member, OrgRole::Maintainer),
            (OrgRole::Maintainer, OrgRole::Owner),
        ] {
            assert!(lo.verbs().iter().all(|v| hi.verbs().contains(v)));
        }
    }

    #[test]
    fn slug_rules() {
        assert!(validate_slug("acme").is_ok());
        assert!(validate_slug("a-b-9").is_ok());
        for bad in ["", "-a", "A", "a_b", "a b", &"a".repeat(40)] {
            assert!(validate_slug(bad).is_err(), "{bad}");
        }
        assert_eq!(slugify("Platform Team", 1), "platform-team");
        assert_eq!(slugify("oidc1:acme-dev", 1), "oidc1-acme-dev");
        assert_eq!(slugify("CN=Ops,DC=x", 1), "cn-ops-dc-x");
        assert_eq!(slugify("équipe", 3), "quipe");
        assert_eq!(slugify("日本", 7), "org--7");
        assert_eq!(slugify("a--b", 1), "a-b", "a base never holds `--`");
        assert!(slugify(&"x".repeat(60), 1).len() <= SLUG_MAX);
    }

    /// Finding 3: `<base>--<n>` can equal neither a derived base (which never
    /// holds `--`) nor another suffixed slug (`n` is unique per group), so a group
    /// literally named `acme-2` cannot collide with the second `acme`.
    #[test]
    fn suffixed_slugs_never_collide_with_a_base() {
        let groups = ["acme", "ACME", "acme-2", "acme--2", "", "日本", "org 1"];
        let mut taken = std::collections::BTreeSet::new();
        let mut bases = std::collections::BTreeSet::new();
        for (i, g) in groups.iter().enumerate() {
            let n = i + 1;
            let base = slugify(g, n);
            let slug = if bases.insert(base.clone()) {
                base
            } else {
                slug_with_suffix(&base, n)
            };
            assert!(validate_slug(&slug).is_ok(), "{slug}");
            assert!(taken.insert(slug.clone()), "{g:?} collides as {slug}");
        }
        assert_eq!(slug_with_suffix(&"x".repeat(39), 123).len(), SLUG_MAX);
        assert!(slug_with_suffix(&format!("{}-y", "x".repeat(35)), 12).ends_with("x--12"));
    }

    /// T10: a provider-scoped group member matches that provider only; `group:*:`
    /// (what migration writes for a bare claim) matches any provider.
    #[test]
    fn member_subject_provider_scoped() {
        let member = |s: &str| OrgMember {
            subject: s.into(),
            role: OrgRole::Maintainer,
            verbs_pending: false,
        };
        let with_groups = |g: &str| Identity {
            user_id: Some("x".into()),
            role: super::super::Role::User,
            auth_provider: Some("oidc".into()),
            groups: vec![g.into()],
        };
        let scoped = [member("group:oidc1:eng")];
        assert_eq!(
            roles_of(&scoped, &with_groups("oidc1:eng")),
            Some(OrgRole::Maintainer)
        );
        assert_eq!(roles_of(&scoped, &with_groups("oidc2:eng")), None);
        assert_eq!(roles_of(&scoped, &with_groups("eng")), None);
        let any = [member("group:*:eng")];
        assert!(roles_of(&any, &with_groups("oidc2:eng")).is_some());
    }

    /// A member several ways holds the strongest of its roles.
    #[test]
    fn roles_union_takes_the_strongest() {
        let members = [
            OrgMember {
                subject: "user:oidc:alice".into(),
                role: OrgRole::Member,
                verbs_pending: false,
            },
            OrgMember {
                subject: "group:oidc:eng".into(),
                role: OrgRole::Owner,
                verbs_pending: false,
            },
        ];
        let alice = Identity {
            user_id: Some("alice".into()),
            role: super::super::Role::User,
            auth_provider: Some("oidc".into()),
            groups: vec!["oidc:eng".into()],
        };
        assert_eq!(roles_of(&members, &alice), Some(OrgRole::Owner));
        assert_eq!(roles_of(&members, &Identity::anonymous()), None);
    }

    #[test]
    fn member_subjects_are_people_and_groups() {
        assert!(parse_member_subject("user:oidc:alice").is_ok());
        assert!(parse_member_subject("group:oidc1:acme-dev").is_ok());
        for bad in ["*", "role:admin", "token:bot", "user:alice", "alice"] {
            assert!(parse_member_subject(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn namespace_overlap_is_symmetric_on_segments() {
        let ns = OrgNamespace {
            slug: "a".into(),
            registry: "npm".into(),
            prefix: "@acme".into(),
            separator: '/',
        };
        assert!(ns.overlaps("@acme/tools"));
        assert!(ns.overlaps("@acme"));
        assert!(!ns.overlaps("@acmex"));
        let deep = OrgNamespace {
            prefix: "@acme/tools".into(),
            ..ns
        };
        assert!(deep.overlaps("@acme"));
        assert!(!deep.overlaps("@acme/other"));
    }

    #[test]
    fn candidates_cover_provider_forms() {
        let c = member_subject_candidates(Some("oidc:alice"), &["oidc1:eng".into(), "bare".into()]);
        assert!(c.contains(&"user:oidc:alice".to_owned()));
        assert!(c.contains(&"group:oidc1:eng".to_owned()));
        assert!(c.contains(&"group:*:eng".to_owned()));
        assert!(c.contains(&"group::bare".to_owned()));
    }

    /// RFC 0015-bis §6.3: a group member ignores spaces on both sides, as the
    /// claim check did; a user member stays exact.
    #[test]
    fn group_members_ignore_spaces_users_do_not() {
        let with_groups = |g: &str| Identity {
            groups: vec![g.into()],
            ..Identity::anonymous()
        };
        let member = |s: &str| OrgMember {
            subject: s.into(),
            role: OrgRole::Member,
            verbs_pending: false,
        };
        for (stored, sent) in [
            ("group::PlatformTeam", "Platform Team"),
            ("group::Platform Team", "PlatformTeam"),
            ("group::Platform Team", "Platform  Team"),
            ("group:oidc:Platform Team", "oidc:PlatformTeam"),
            ("group:*:PlatformTeam", "oidc:Platform Team"),
        ] {
            assert!(
                member(stored).matches(&with_groups(sent)),
                "{stored} / {sent}"
            );
        }
        assert!(!member("group::PlatformTeam").matches(&with_groups("Platform Teams")));
        let user = |id: &str| Identity {
            user_id: Some(id.into()),
            role: super::super::Role::User,
            auth_provider: Some("oidc".into()),
            groups: vec![],
        };
        assert!(member("user:oidc:Alice Smith").matches(&user("Alice Smith")));
        assert!(!member("user:oidc:Alice Smith").matches(&user("AliceSmith")));
    }
}
