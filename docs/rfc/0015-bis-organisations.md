---
reference: true
---

# RFC 0015-bis — Organisations: a namespace with owners, members and a page

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Implemented                                                   |
| Short       | Organisations                                                 |
| Settles     | What owns a namespace: one organisation across registries, its members and roles, who creates it, and the page it is managed from |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-12-04                                                    |
| Supersedes  | —                                                             |
| Complements | RFC 0015 — keeps its hierarchy, verbs and union, and gives the namespace node an owner: an organisation whose members become namespace-tier grants read from the database, under the floor the config file keeps |
| Touches     | `crates/core` (organisation entity, role → verb table, org write gate, resolver input), `crates/adapters` (migration, organisation store, GDPR erasure, `team_namespaces` retired), `crates/web` (`/api/v1/orgs`, ownership and visibility gates), `server` (wiring, snapshot of org grants), `cli` (`org`), `ui` (`/orgs/:slug`, `/me/orgs`), docs |
| Risk        | high — §7 (a new self-service authorization surface that delegates membership, and therefore publish rights, to non-admins) |

---

## 1. Summary

A namespace today is two unrelated things that share a prefix-matching rule.
The config file's `[[registries.namespaces]]` block carries grants and policy
and has no owner [R1]. The database's `team_namespaces` row ties a prefix to
one identity-provider group and carries nothing else [R2]. Neither has
members, roles or a page, and every change to either goes through an
administrator.

This RFC adds the thing a team actually thinks in: an **organisation**, the way
a forge has one. An organisation has a slug, a page at `/orgs/<slug>`, a list of
members — users or IdP groups — each with a role (`owner`, `maintainer`,
`member`), and the namespaces it owns, one prefix per registry it publishes to:
`@acme` on npm, `fr.acme` on Maven, `acme` on OpenVSX. Its owners add a
colleague and set the default visibility themselves, and attach a prefix
wherever the operator lets them (admin-only by default, §4.1). The operator's
config file stays the floor: seals, gate rules, versioning, quotas and the
widest visibility a namespace may have are still a reviewed TOML diff, and an
organisation can only narrow inside them.

The RFC 0015 model is not replaced. A role is a fixed set of verbs, and a
membership row is resolved as a namespace-tier grant on every namespace the
organisation owns — unioned with the TOML grants as RFC 0015 §4.3 unions
everything else [R1] — while writes under an attached namespace stay
exclusive to the organisation, as the claim makes them today.

### Before / after

```text
# today — three stores, an admin at every step
[[registries.namespaces]]                    # TOML, per registry, no owner
match = "@acme"
visibility = "team"
[registries.namespaces.grants]
"group:oidc1:acme-dev" = ["releases:*"]

$ batlehub-cli namespace claim npm-local @acme acme-dev     # admin, per registry
$ batlehub-cli owner add npm-local/@acme/ui alice           # admin, per package
# a colleague publishing @acme/ui 1.0.1 after alice's 1.0.0:
#   403 '@acme/ui' is owned by another publisher

# with this RFC — one organisation, managed by its owners
$ batlehub-cli org create acme --name "ACME"                # admin, or anyone if granted
$ batlehub-cli org namespace attach acme npm-local @acme
$ batlehub-cli org namespace attach acme maven-local fr.acme
$ batlehub-cli org member add acme group:oidc1:acme-dev --role maintainer
$ batlehub-cli org member add acme user:bob --role owner
# the colleague publishes @acme/ui 1.0.1: 201
# https://hub.example/orgs/acme lists members, namespaces and every package
```

```mermaid
flowchart LR
    subgraph T["today"]
        direction TB
        P1["npm publish @acme/ui"] --> C1{"team_namespaces:<br/>caller in acme-dev?"}
        C1 -->|yes| O1{"package_owners:<br/>caller owns @acme/ui?"}
        O1 -->|"no — first publisher owns it"| X1["403 owned by<br/>another publisher"]
        O1 -->|yes| G1["TOML grants<br/>(registry, namespace)"]
        G1 --> W1["201"]
    end
    subgraph A["with this RFC"]
        direction TB
        P2["npm publish @acme/ui"] --> R2["resolver: TOML grants<br/>∪ org acme's role grants<br/>at namespace @acme"]
        R2 -->|"maintainer → releases:publish"| O2{"org write gate:<br/>caller a writing member?"}
        O2 -->|"yes — package owners<br/>are not consulted here"| W2["201"]
    end
```

The `403` step on the left is the one this RFC removes: a package published
under an organisation's namespace belongs to the organisation, so the first
publisher no longer locks out the rest of the team.

---

## 2. Motivation

1. **The first publisher locks the team out.** `claim_unowned_package` makes
   the first publisher the package's sole owner [R3], and `can_publish`
   refuses everyone else once an owner row exists [R4]. A second member of the
   very group that holds the namespace claim gets `'<name>' is owned by
   another publisher` on the next version, and only someone holding
   `owners:write` *at registry tier* can fix it [R5], one package at a time.
   In practice that is an administrator.
2. **There is no page for a namespace.** `MyNamespace.vue` holds the chosen
   prefix in component state ("there is no URL for a chosen namespace") [R6];
   a namespace cannot be linked, shared or bookmarked, and a non-member has no
   way to see what a team publishes except searching the catalogue by name.
   Package owners have no screen at all: no UI code calls the owners API.
3. **A namespace has no owner who can act.** Claiming, releasing and listing
   claims, and the owner endpoints, all require a *registry*-tier verb through
   `require_verb` [R7]. The people who run a namespace cannot change who is in
   it, and the docs tell them to ask an administrator to run `curl` against
   `/api/v1/admin/registries/{r}/namespaces` [R8].
4. **Membership changes only in the IdP.** A claim is one group string
   (`team_namespaces.group_id`) [R2]. Adding a contractor to one team's
   packages means a new IdP group or an IdP change, made by somebody outside
   BatleHub.
5. **One team, N registries, N unrelated claims.** A team publishing npm, a
   Maven library and a VS Code extension holds three claims that know nothing
   of each other, and `/me/namespaces` is the only place that lists them
   together — by group, not by team.
6. **Two stores answer "who owns this namespace" and they disagree.** The TOML
   node has grants and no owner; the claim has an owner group and no grants.
   `visibility = "team"` reads the claim, `releases:publish` reads the TOML,
   and a package under a TOML namespace with no claim set to `team` is denied
   to everyone except admins (`check_team_visibility`) [R9].
7. **Roles are stored and never read.** `package_owners.role` is `admin` or
   `maintainer` [R10]; none of `can_publish`, `explicit_owner` or the grant
   projection reads it. Conversely, any member of the claim group may change
   any package's visibility, owner or not, through
   `require_verb_or_namespace_member` [R11].
8. **Defects that live in this area today**, each confirmed against the tree:
   Galaxy collection names are dotted [R12] but `namespace_separator` gives
   Galaxy the `/` default [R13], so a Galaxy claim covers only the exact name;
   `local_packages.visibility` is still `CHECK IN ('public', 'internal',
   'team')` [R14] while the enum and the `policy` table carry `private`; the
   docs still name `/my-namespace` [R8], a legacy path the console only
   redirects to `/me/namespace`; the CLI tags `visibility set` `[admin]` and the
   server accepts any claim-group member [R11].

### 2.P Personas and journeys

Personas from [the catalogue](/contributing/personas), which this RFC creates
(the repo had none); P4's entry there names the organisation owner.

| Persona | Context | Uses it for | How (client, surface) | Frequency |
| --- | --- | --- | --- | --- |
| P4 Namespace admin — the organisation owner | team lead, browser and CLI | create the org, attach prefixes, add and remove members | console `/orgs/acme`, `batlehub-cli org` | weekly, and on every arrival or departure |
| P1 Developer | laptop, PAT or SSO | publish and install the team's packages; find what the team publishes | `npm` 11 / `mvn`, console `/orgs/acme` | many times a day |
| P2 CI runner | pipeline, machine token | publish releases under the team's prefix | `npm publish` with a `token:` subject granted in TOML | every release |
| P3 Operator | Helm values, TOML | open or keep closed self-service, seal, set floors | `[grants]`, `[[registries.namespaces]]`, admin organisations page | at setup, then rarely |
| P5 Security officer | audit trail | see who added whom, and who published what | audit events, `/admin/access/organisations` | on demand |
| P6 Air-gapped consumer | disconnected instance | the same org workflow with no egress | as P1 and P4, inside the gap | daily |
| P1 Developer, as an outsider | not a member | find what a team publishes, and whom to ask | `/orgs`, `/orgs/acme` (anonymous where allowed) | occasionally |
| P1 Developer, as an existing package owner | owns `@acme/ui` before the upgrade | keep publishing; learns the org now owns it | `npm publish`, release notes, `/orgs/acme` | once, at upgrade |
| P3 Operator, after the upgrade | admin console | name an owner for every migrated organisation | `/admin/access/organisations` | once per team, at upgrade |

**P4 — give a colleague publish rights**

```mermaid
flowchart LR
    A["colleague joins"] --> B["/orgs/acme → Members"]:::new --> C["Add: user:carol,<br/>role maintainer"]:::new --> D["next npm publish<br/>by carol: 201"]
    classDef new stroke-width:3px
```

Today this journey is "ask an IdP admin to add carol to `acme-dev`, then ask a
BatleHub admin to `owner add` her on every package" (motivations 1 and 4);
both new steps take a person off the path.

**P1 — publish the next version of a teammate's package**

```mermaid
flowchart LR
    A["npm version patch"] --> B["npm publish"] --> C{"org write gate"}:::new
    C -->|"maintainer of acme"| D["201"]
    C -->|"not a member"| E["403"]
    classDef new stroke-width:3px
```

The gate replaces the per-package owner check, so a maintainer is never
refused for having published second; a non-member is still refused. What npm
prints for that `403` is observed by §6.P case 4, not assumed here.

**P2 — a release bot publishes**

```mermaid
flowchart LR
    A["pipeline, token:release-bot"] --> B["npm publish @acme/cli"] --> C{"org write gate"}:::new
    C -->|"TOML grant on @acme<br/>names token:release-bot"| D["201"]
    classDef new stroke-width:3px
```

A machine token cannot be an organisation member (members are people and
their groups); the operator's TOML grant on the namespace node is what lets a
bot through, and the gate honours it explicitly.

**P3 — open self-service**

```mermaid
flowchart LR
    A["edit config.toml"] --> B["[grants] role:user =<br/>orgs:create"]:::new --> C["reload"] --> D["any user creates an org"]
    classDef new stroke-width:3px
```

Absent that line nothing changes for the estate: organisations are
admin-created, today's posture.

**P6 — run a team inside the gap**

```mermaid
flowchart LR
    A["admin creates acme<br/>on the inside"]:::new --> B["attach @acme<br/>on a local registry"]:::new --> C["publish, install"] --> D["no upstream request"]
    classDef new stroke-width:3px
```

An organisation is database rows and local IdP subjects; it needs nothing
from outside (§15 decision 9).

**P3 — after the upgrade**

```mermaid
flowchart LR
    A["upgrade"] --> B["claims become<br/>ownerless orgs"] --> C["/admin/access/organisations:<br/>'3 without an owner'"]:::new --> D["add the team lead<br/>as owner"]:::new --> E["P4 takes over"]
    classDef new stroke-width:3px
```

Migration cannot guess who leads a team, so it names nobody (§15 decision
15); the admin page turns that into a worklist rather than a silence.

**P1 as an existing package owner — the upgrade**

```mermaid
flowchart LR
    A["alice owns @acme/ui"] --> B["acme attaches @acme"] --> C["alice's owner row removed,<br/>audited"]:::new --> D["alice publishes as<br/>a maintainer of acme"]
    classDef new stroke-width:3px
```

Attach only proceeds when every such owner is already a member (§4.2 rule
5), so nobody loses publish; what changes is that a colleague gains it.

---

## 3. Goals / non-goals

**Goals**

- One **organisation** entity spanning registries: a slug, a display name, a
  description, members, and the namespaces it owns.
- Members are **users or IdP groups**, each with one of three roles; owners
  manage membership without an administrator and without the IdP.
- A **page per organisation** (`/orgs/<slug>`) that its members and anyone
  allowed to read one of its packages can open, and a **`/me/orgs`** page
  replacing `/me/namespace`.
- Creating an organisation and attaching a prefix are **verbs**, admin-only by
  default, opened to everyone by one grant line.
- The config file remains **the floor**: an organisation narrows inside it and
  never widens past it.
- A package published under an organisation's namespace is **owned by the
  organisation**; nobody is locked out by having published second.
- Retire `team_namespaces` into organisations with no loss of access on the
  day of the migration.
- Fix the four defects of motivation 8 on the way through.

**Non-goals**

- **Nested organisations or teams inside an organisation.** Groups stay flat
  (RFC 0011-bis §8); an IdP group as a member already gives "a team inside an
  org" without a second hierarchy.
- **Custom roles.** Three fixed roles. A finer split is a TOML grant at
  namespace tier, which still works (RFC 0015 §8.3 rejected roles as the
  primary axis, and this RFC keeps them a preset, not an axis).
- **Invitations with acceptance, e-mail or pending state.** An owner adds a
  member and it applies; a forge's invite flow is a later convenience, not a
  model change.
- **Seals, rules, versioning, quotas or retention from the API.** These stay a
  reviewed config diff (RFC 0015 §4.3, RFC 0017 §3). The organisation page
  shows them read-only.
- **Organisations on proxied namespaces.** An organisation owns what is
  *published here*; claiming `@types` on a proxy registry would claim someone
  else's name. Attaching a prefix requires a registry in `local` or `hybrid`
  mode.
- **Billing, per-organisation quotas, usage dashboards.** A per-namespace
  aggregate quota is already deferred by RFC 0015; nothing here depends on it.
- **Renaming a package or moving it between organisations.** A name is a
  coordinate (RFC 0016 §4.4); detaching a prefix leaves the packages where
  they are.
- **Carrying an organisation's definition in an air-gap bundle.** Each side
  runs its own organisations (§15 decision 9).
- **Avatars, links or contact fields on an organisation.** A description
  only; an avatar is an upload surface and earns its own change (§15
  decision 10).
- **Authentication.** How a caller is identified stays RFC 0011's and the
  providers'.

---

## 4. User-facing design

### 4.1 Configuration

Nothing new is required, and an estate that changes nothing keeps today's
posture: only admins create organisations and attach prefixes. Two optional
additions:

```toml
[grants]                       # instance tier, RFC 0015 §4.1
"role:user" = ["orgs:create"]  # open organisation creation to every signed-in user

[[registries]]
name = "npm-local"
[registries.grants]
"role:user" = ["namespaces:claim"]   # let them attach prefixes on this registry

[[registries.namespaces]]
match       = "@acme"
visibility  = "internal"   # the floor: the org may choose internal, org or private
org_grants  = true         # default; false = the org's role grants are not applied here
```

- `orgs:create` and `namespaces:claim` are held by no subject but
  `role:admin`'s `*` by default — the closed side.
- `org_grants` absent means `true`. `false` keeps an attached namespace's
  authority entirely in TOML: the organisation still exists, has a page and
  members, and its roles grant nothing on that node. It is the operator's off
  switch short of a seal.
- A namespace block with no `visibility` sets no floor; absent on both the
  TOML and the organisation means `public`, today's behaviour.

### 4.2 Behaviour rules

#### Vocabulary

One word per thing, and the words this RFC retires:

| Term | Means | Replaces |
| --- | --- | --- |
| **organisation** (org) | the entity: slug, name, members, namespaces | "team namespace", the claim's group |
| **namespace** | a `(registry, prefix)` node, RFC 0015 §4.1, unchanged | — |
| **attach** | an organisation taking ownership of a namespace | "claim" for namespaces (`claim` stays for packages and for 0016's coordinate claim) |
| **member** | a user or IdP group in an organisation, with a role | "in the claim group" |
| **owner / maintainer / member** | the three roles | `package_owners.role` for packages under an org |
| **`team` visibility, labelled *Organisation*** | readable by the organisation's members | "readable by the claim group" — same stored value |

#### Roles

A role is a fixed set of verbs, granted at **every namespace node the
organisation owns**, plus the organisation's own management actions:

| Role | Verbs at each owned namespace | Organisation actions |
| --- | --- | --- |
| `member` | `releases:read`, `releases:list`, `catalogue:browse`, `source:read` | see the org page, including `team`-visible packages |
| `maintainer` | the above + `releases:publish`, `releases:yank`, `owners:read` | — |
| `owner` | the above + `releases:delete`, `owners:write` | edit name and description, add/remove/re-role members, attach/detach namespaces, set default visibility |

`releases:overwrite`, `gates:exempt`, `packages:block` and every
control-surface verb are deliberately **in no role**: they are operator
decisions and stay a TOML grant. `owners:write` at namespace tier is RFC 0015
§4.3's delegation unchanged: it can never write the namespace's own grants.
What it opens in practice is the package owner and visibility endpoints
(§4.4); the package grant editor of RFC 0017 stays gated on `grants:write` at
registry tier and is not changed here (§6.P).

A user who is a member several ways (directly and through a group) holds the
union of the roles, as grants compose.

A `group:` member matches ignoring spaces on both sides, the claim check's
rule, so a migrated `PlatformTeam` still reaches an IdP sending `Platform Team`;
a `user:` member matches exactly. This holds for membership only (role grants,
`team` visibility, `/me/orgs`), in Rust and in SQL alike: an RFC 0015 grant
naming the same group stays exact.

#### Writes are exclusive to the organisation

Grants only add (RFC 0015 §4.3), so a registry-tier `"role:user" =
["releases:publish"]` would, by union alone, let anyone publish under an
attached prefix. Today `check_namespace_membership` narrows that [R15], at
every mutation call site and whatever the verb — publish, yank, delete,
deprecate, unlist, channel assignment, retention pin [R27]. This RFC keeps
the narrowing at **the same call sites, whatever the verb**, and moves it
onto the organisation. Under an attached namespace, a mutation that already
passed the resolver for its verb is allowed only to:

- an admin, as today;
- a member in a **writing role** (`maintainer` or `owner`) — the verb itself
  still has to come from the union, as today: the role's own verbs, or a
  TOML grant at any tier. A migrated group that held `releases:delete` from
  a registry grant keeps it (§15 decision 12);
- a subject named, **for the verb being exercised**, by a grant written **on
  that namespace node itself** in TOML (the node whose prefix is the attached
  prefix, not an ancestor's), or on the package or version by the RFC 0017
  editor — the release bot or machine token the estate wrote down explicitly,
  which today's claim check refuses and nothing should. A grant of one verb
  opens that verb only. The ownership projection of a `package_owners` row
  (`releases:publish`, `owners:read`, `owners:write`) does not count: a legacy
  owner row kept by §15 decision 13 is not an explicit grant.

A `member` (read role) is refused every mutation. Read verbs are not
narrowed: they keep the union, cut by visibility (below). Because the gate
runs after the resolver and only removes, it adds no way to widen access.
The bulk endpoints go through it too: `bulk.rs` today takes its
"admin arm" for any instance-tier holder of the verb and calls the backend
directly [R25]; that arm becomes admins-only, everyone else goes item by
item through the service (phase 1, a defect today).

**Package owners stop existing under an attached namespace.** The
organisation is the owner. Attaching removes the `package_owners` rows under
the prefix — rule 5 below guarantees every one of them is a member — and
`OwnershipGrants` removes their projected package-tier grants with them, each
removal audited (§15 decision 13). Under an attached namespace
`claim_unowned_package` is skipped, so no new owner row is ever written;
`can_publish` is consulted only for a package that still has rows — which
only the migration leaves behind, until *Hand packages to the organisation*
(§13) removes them — so a migrated package keeps exactly today's owners
until then, neither narrower nor wider. `cargo owner`
answers from the organisation: it lists the org's owners and maintainers and
refuses `--add`/`--remove` with `409` and the org page's URL [R26]. That is
what fixes motivation 1 for the packages a team already has, and leaves no
stale owner able to change visibility or add owners behind the org's back.

#### Creating an organisation

`orgs:create` is a new verb at **instance** tier, admin-only unless §4.1's
grant opens it. The creator becomes the organisation's first `owner`. The
slug is lower-case `[a-z0-9][a-z0-9-]{0,38}`, unique, and never reused once
deleted (the 0016 rule for names, applied to slugs, so a deleted org's page
cannot be taken over by a lookalike).

#### Attaching a namespace

`POST /api/v1/orgs/{slug}/namespaces { registry, prefix }`. Allowed when
**all** hold:

1. the caller is an `owner` of the organisation (or an admin);
2. the caller holds `namespaces:claim` at the registry's tier — a new verb
   that generalises `openvsx:namespace:claim`, admin-only by default,
   grantable per registry;
3. the registry is in `local` or `hybrid` mode;
4. no other organisation's namespace on that registry **overlaps** the prefix
   on segment boundaries — neither contains the other (`namespace_matches`
   both ways) [R13];
5. every package already published under the prefix either has no package
   owner or only owners who are members of the organisation — otherwise `409`
   naming the packages, and only an admin may attach (they decide the
   takeover);
6. the TOML does not seal the node (`grants = {}` on a matching
   `[[registries.namespaces]]`) — otherwise `409 namespace is sealed by the
   operator`.

Detaching (`DELETE …/namespaces/{registry}/{prefix}`) is owner-only while no
package lies under the prefix, and **admin-only once one does**. A detached
namespace's packages have no owner rows, so anyone holding `releases:publish`
at registry tier could publish the next version of them; an owner walking
away must not open that, an admin deciding to may. The packages stay; their
org grants disappear on the next resolve, and they fall back to whatever the
TOML grants.

#### Visibility

Visibility keeps RFC 0015's composition — one scalar, deepest wins [R1] —
and its mechanism: a namespace's visibility is the default **written onto a
package at its first publish** [R21], and every `local_packages` row carries
its own value afterwards. Changing the organisation's default therefore
changes new packages only; the Settings tab offers *Apply to existing
packages*, an owner action that rewrites the rows under the org's prefixes
within the cap below, audited once per run. Two rules for the node two
sources now write:

- **At an attached namespace, the effective default is the narrower of the
  TOML `visibility` and the organisation's default.** Order, widest first:
  `public` › `internal` › `team` › `private`. An owner may pick anything at or
  below the operator's value; picking wider is a `422` naming the floor.
- `team` keeps its stored and wire spelling, labelled *Organisation* in the
  console (§15 decision 16), and now means: a subject that is a member of the
  organisation owning the covering namespace, in any role. Outside any
  attached namespace it resolves to admins only, as today [R9] — and is now
  refused at write time with `422` rather than silently locking the package.
  The check stays a per-request query, as `check_team_visibility` is today,
  so it is exact and fails closed (§10.2).
- Package and version overrides keep RFC 0015's semantics, where a deeper
  value may be wider than its parent (a public build inside a private
  package). Setting one now requires `owners:write` at the package (org
  owners and admins), not "any group member", and **a non-admin may not set
  one wider than the TOML namespace `visibility`** (`422`, names the floor).
  Without that cap an org owner would widen past the operator one package at
  a time. An admin still may; that is the operator's own decision.

#### Who sees the organisation

The page and `GET /api/v1/orgs/{slug}` open for **a member of the
organisation, whatever it holds**, and for anyone — anonymous included, on an
instance with anonymous read — who can read at least one of its packages. A
member must reach a new organisation with no namespace yet, or nobody could
attach the first one from the console. Everyone else gets the same `404` as
an unknown slug, with the same body: the existence of a private team is not
disclosed (the rule RFC 0011-bis §4.5 set for hidden packages).

### 4.3 Validation

Refused at the API:

| Condition | Answer | Rationale |
| --- | --- | --- |
| removing or demoting the last `owner` (non-admin caller) | `409` | an ownerless org can only be run by admins; that must be a decision, not an accident |
| attach overlaps another org's prefix | `409`; names the org only if the caller can see its page | two owners of one subtree is the ambiguity this RFC removes |
| attach over packages owned by non-members | `409`, names the packages | silent takeover of someone's package |
| attach a sealed node | `409` | a seal is the operator's; an org cannot unseal it by union |
| attach on a `proxy` registry | `422` | an org owns what is published here |
| detach a namespace that holds packages (non-admin caller) | `409`, names the count | an owner cannot leave packages publishable by the whole registry |
| default visibility wider than the TOML floor | `422`, names the floor | the org narrows, never widens |
| package or version override wider than the TOML namespace `visibility` (non-admin caller) | `422`, names the floor | the org narrows, never widens, at every tier |
| `team` visibility on a package outside any attached namespace | `422` | today this locks the package to admins with no warning |
| member subject `*`, `role:`, `token:` | `422` | members are people and groups |
| slug malformed, taken, or previously used | `422` / `409` | no lookalike takeover of a deleted org's links |
| name over 100 or description over 1 000 characters | `422` | bounded input (§7.3) |
| over 500 members, 100 namespaces, or 20 orgs created by one user | `422` | bounded state (§7.5) |
| `user:` subject this instance has never seen — not declared by a static token of the loaded config, owning no personal access token (in any state), and absent from the access log | `422`, "no user by that name is known here" | a typo is otherwise a member nobody holds (§15 decision 17) |
| `cargo owner --add/--remove` under an attached namespace | `409`, the org page's URL | ownership is the organisation's (§4.2) |

`AppConfig::validate()` rejects nothing new; `org_grants` is a boolean the
schema already types. Warnings, shown on the organisation's Settings tab
**and** on the admin organisations page, never only in a log:

| Condition | Behaviour |
| --- | --- |
| a reload seals a node an org already owns | the org keeps the namespace, its roles grant nothing there; the Namespaces tab marks it "sealed by operator" |
| a reload narrows the TOML visibility below the org's default | the TOML value applies (narrowest wins); Settings shows the effective value and why |
| `org_grants = false` on an attached namespace | same marker, "roles disabled by operator" |
| an org has no owner | listed on the admin organisations page |

### 4.4 API surface

| Method / path | Gate | CLI |
| --- | --- | --- |
| `GET /api/v1/orgs` | any caller; one page (`page`, `per_page` ≤ 100) of the orgs whose page they may see | `org list` |
| `POST /api/v1/orgs` | `orgs:create` (instance) | `org create <slug> [--name] [--description]` |
| `GET /api/v1/orgs/{slug}` | page visible (§4.2) | `org show <slug>` |
| `PATCH /api/v1/orgs/{slug}` | owner | `org edit <slug> …` |
| `DELETE /api/v1/orgs/{slug}` | owner, and no attached namespace | `org delete <slug>` |
| `GET /api/v1/orgs/{slug}/members` | member, or admin | `org member list <slug>` |
| `GET /api/v1/orgs/{slug}/subjects?q=` | owner; `q` ≥ 3 characters, ≤ 10 results | — (console autocomplete) |
| `PUT /api/v1/orgs/{slug}/members/{subject}` `{ role }` | owner | `org member add <slug> <subject> --role …` |
| `DELETE /api/v1/orgs/{slug}/members/{subject}` | owner, or the member themselves (leave) | `org member remove <slug> <subject>` |
| `GET /api/v1/orgs/{slug}/namespaces` | page visible | `org namespace list <slug>` |
| `POST /api/v1/orgs/{slug}/namespaces` | §4.2 *Attaching* | `org namespace attach <slug> <registry> <prefix>` |
| `DELETE /api/v1/orgs/{slug}/namespaces/{registry}/{prefix}` | owner; admin when packages exist | `org namespace detach …` |
| `GET /api/v1/orgs/{slug}/packages` | page visible; filtered per caller | `org packages <slug> [--registry]` |
| `POST /api/v1/orgs/{slug}/handover` | admin; or owner when every package owner under its prefixes is a member | `org handover <slug>` |
| `GET /api/v1/me/orgs` | authenticated | `me orgs` |

`{subject}` is RFC 0015's subject spelling, `user:<provider>:<id>` as stored
(`user:oidc:alice`) or `group:<provider>:<name>`; `role:`, `token:` and `*` are
refused. A `user:` subject must be one this instance has seen — a
`static-token:<user_id>` a loaded `[[auth.tokens]]` entry declares (a static
token never signs in, and a read writes no event), the `<provider>:<id>` owner
of a personal access token in any state, or a subject of the access log, each one
exact lookup — or it is refused (§4.3); the `subjects` lookup draws its prefix
matches from the same three sources. A `group:`
subject is accepted as written, because a sign-in records no group, and the
Members tab shows "not seen yet" (`seen: false` on the member row) beside a
group no personal access token has carried — `user_tokens.groups`, the one
place a group is recorded, so the marker is a hint and never a refusal. The
`subjects` lookup gives an owner the exact spelling without the admin-only
`/api/v1/admin/subjects`, and answers only prefix matches of three characters or
more, so it is not an enumeration of the directory. The Packages tab's Upload
reuses the per-registry upload endpoints `NamespaceUpload.vue` calls today; no
upload route is added. Every success declares `body = T`, which
`openapi_contract.rs` enforces, and the generated TypeScript client is
regenerated from the spec.

The package owner endpoints keep their paths and change their gate:
`owners:write` is evaluated at the **package's** resource, not the
registry's, so an org owner (who holds it at namespace tier) and a package
owner can use them; the console gains the owners list on the package page's
Admin tab. Under an attached namespace adding an owner there answers `409`, as
`cargo owner --add` does; `owners:read` and removal keep working, for the
hand-over. Three routes the table leaves implicit are served as
`GET /api/v1/admin/orgs` (the admin list and its ownerless worklist), `PATCH`'s
`slug` field (the one admin rename) and `POST /api/v1/orgs/{slug}/visibility/apply`
(the Settings tab's *Apply to existing packages*).

The console's §4.5 screens read four more things, each only by a caller the
rule names. `OrgMemberDto.via_groups`, to owners and admins: the org's group
members that a **live** token of a `user:` member carries, the remove dialog's
warning — a group a user carries only on a sign-in is recorded nowhere and is
never named. `OrgNamespaceDto.operator`, to members and admins: the TOML
visibility floor, the seal, `org_grants = false` and the node's gate overrides.
`package_count` on `/me/orgs` (every package: a member sees them all) and on
the admin list, and `owner_rows_left` (packages whose owner rows survive, the
hand-over's worklist) on the admin list and, for owners and admins, the page.
And `organisation` on the package detail (`GET /api/v1/explore/packages/{r}/{name}`),
present only when the caller may see the org's page — the rule of
`GET /api/v1/orgs/{slug}`, so the header is never an oracle (T8). The subjects
lookup returns bare subjects: no display name is stored, so none is shown.

The old surfaces — `GET/POST/DELETE /api/v1/admin/registries/{r}/namespaces`,
`/api/v1/me/namespaces*`, `namespace list|claim|remove` — stay for one minor
release as thin adapters over organisations (§13), then go.

### 4.5 Mocks

Personas named per mock; every string below is the one to ship, and goes into
`en.json` and `fr.json`.

**`/orgs/acme`, Packages tab — P1, P4 (nominal)**

```text
┌──────────────────────────────────────────────────────────────────────────┐
│ ACME                                                         acme        │
│ Internal platform libraries.                                             │
│ ──────────────────────────────────────────────────────────────────────── │
│ [Packages 3]  Members 4   Namespaces 2   Settings                        │
│                                                                          │
│ Registry: [All ▾]                                         [Upload]       │
│ Package            Registry      Latest   Visibility   Updated           │
│ @acme/ui           npm-local     1.0.1    org          2 h ago           │
│ @acme/cli          npm-local     0.4.0    internal     3 d ago           │
│ fr.acme:lib        maven-local   1.0.0    org          5 d ago           │
└──────────────────────────────────────────────────────────────────────────┘
```

Decides that the page is one list across registries, filtered rather than
split; Upload is shown to maintainers and owners only, Settings to owners
only, Members to members only.

**Empty organisation — P4, just after `org create`**

```text
│ [Packages 0]  Members 1   Namespaces 0   Settings                        │
│                                                                          │
│   No namespace yet.                                                      │
│   Attach a prefix on a registry so this organisation can publish.        │
│   [Attach a namespace]                                                   │
```

The empty state carries the next action; a member who is not an owner sees
the first two lines without the button.

**Members tab — P4 (owner view)**

```text
│ Packages 3   [Members 4]   Namespaces 2   Settings                       │
│                                                         [Add member]     │
│ Member                       Kind    Role                                │
│ alice                        user    owner        [▾] [Remove]           │
│ bob                          user    owner        [▾] [Remove]           │
│ oidc1:acme-dev               group   maintainer   [▾] [Remove]           │
│ carol                        user    maintainer   [▾] [Remove]           │
```

A member who is not an owner sees the same table without the controls and
without Add member. Remove on a user a live access token of whom carries a
member group asks:

```text
┌ Remove carol ─────────────────────────────────────────────┐
│ carol is also a member through oidc1:acme-dev            │
│ (maintainer) and keeps that access.                       │
│                                [Cancel]  [Remove anyway] │
└───────────────────────────────────────────────────────────┘
```

so "revoke" never silently leaves access in place.

**Add member dialog — P4**

```text
┌ Add a member ─────────────────────────────────────────────┐
│ Kind   (•) User  ( ) Group                                │
│ Who    [car____________]                                  │
│          oidc:carol                                       │
│          oidc:carlos                                      │
│ Role   [Maintainer ▾]  can publish and yank               │
│                                     [Cancel]  [Add]       │
└───────────────────────────────────────────────────────────┘
```

Suggestions come from `GET …/subjects` after three characters; the role
select says in one line what the role may do.

**Settings tab — P4**

```text
│ Name           [ACME                    ]                                 │
│ Description    [Internal platform libraries.            ]                 │
│ Default visibility for new packages                                       │
│   ( ) Public      disabled — the operator allows at most Internal here    │
│   (•) Internal                                                            │
│   ( ) Organisation                                                        │
│   ( ) Private                                                             │
│   ( ) Not set — the registry's default applies                            │
│   [Apply to existing packages]                                            │
│ Set in config (read-only)                                                 │
│   npm-local/@acme     floor internal · rules: release_age 0 · not sealed  │
│   maven-local/fr.acme ⚠ roles disabled by operator                        │
│                                                     [Delete organisation] │
```

*Not set* is checked for an organisation without a default; saving it sends
`default_visibility: null`, which clears (an absent field is left alone).
Delete is disabled with "Detach every namespace first" while one is attached.

**`/me/orgs` — P1, P4 (nominal and empty)**

```text
│ My organisations                                                          │
│ Organisation   Role         Namespaces   Packages                         │
│ acme           owner        2            3                                │
│ platform       maintainer   1            12                               │
```

```text
│ My organisations                                                          │
│   You are not a member of any organisation yet.                           │
│   An owner of an organisation can add you; ask your team lead.            │
│   [Create an organisation]       (shown only with orgs:create)            │
```

The empty state replaces today's "you are not a member" card [R6].

**Admin organisations — P3, P5**

```text
│ Organisations                                       [Create]             │
│ ⚠ 3 organisations have no owner — migrated from namespace claims.         │
│ Slug         Owners   Namespaces   Packages   Created                    │
│ acme-dev     —        npm-local/@acme   3    migrated  [Add owner]       │
│                       5 packages keep their owners  [Hand to the org]    │
│ platform     2        2                12    2026-12-04                  │
```

The banner is the P3 worklist of §2.P; the slug of a migrated org can be
changed once by an admin while it has no owner (§6.3). The page opens to
administrators only, as `GET /api/v1/admin/orgs` does, read from `/api/v1/me`'s
`role` rather than a verb.

**Package page header — P1**

```text
│ @acme/ui  1.0.1     npm-local · Organisation: acme ›                      │
```

The link is shown only when the org's page is visible to the caller; the
Admin tab gains the owners list, read-only under an organisation with "Owned
by organisation acme".

**Unknown or hidden organisation**

```text
│ Organisation not found                                                    │
│ There is no organisation at this address, or you cannot see it.           │
```

One page for both cases, so the page itself is not an oracle.

**Errors as the owner sees them — P4**

```text
✕ alice is the last owner. Add another owner first.
✕ @acme/tools overlaps a namespace another organisation owns.
✕ @acme is sealed by the operator; it cannot be attached.
✕ "public" is wider than the operator allows here (internal).
✕ 3 packages exist under @acme; only an administrator can detach it.
✕ @acme/legacy is owned by someone outside this organisation; only an
  administrator can attach @acme.
✕ No user by that name is known here.
```

Each error names what to do or who can; none discloses a hidden org's name.

**Namespaces tab, with an operator marker — P4, P3**

```text
│ Registry      Prefix     Status                       Setup              │
│ npm-local     @acme      ok                           [Show snippet]     │
│ maven-local   fr.acme    ⚠ sealed by operator          [Show snippet]     │
```

The marker is §4.3's warning, where the owner looks; the same line appears on
the admin organisations page for P3.

**Refusal as P1 sees it — `npm publish` by a non-member**

```text
$ npm publish
npm error code E403
npm error 403 403 Forbidden - PUT http://hub.example/proxy/npm-local/@acme%2fui
npm error 403 '@acme' belongs to an organisation you cannot publish to; ask one of its owners
$ echo $?
1
```

The body names the organisation only to a caller who can see its page (the
§4.3 overlap rule), so a hidden team stays hidden; a caller who can see it
reads `belongs to organisation 'acme' (https://hub.example/orgs/acme)`.
Whether npm 11 prints the response's message line is a client fact not yet
observed; §6.P case 4 settles it, and the mock is corrected if it does not.

**CLI — P4**

```text
$ batlehub-cli org show acme
ACME (acme)
Internal platform libraries.

NAMESPACES  npm-local/@acme  maven-local/fr.acme
MEMBERS     4 (2 owners, 2 maintainers)
PACKAGES    3
DEFAULT     org

$ batlehub-cli org member remove acme user:alice
error: alice is the last owner of acme; add another owner first   [red]
$ echo $?
1
```

Exit code non-zero on every refusal, the message the API returned, coloured
red on a terminal only.

---

## 5. Architecture

### 5.1 The organisation is a grant source, not a second model

```mermaid
flowchart TD
    REQ["request on registry R,<br/>package P"] --> NS["find covering namespace<br/>(longest prefix, one matcher)"]
    NS --> T["TOML grants on the path<br/>(instance, registry, namespace)"]
    NS --> ORG{"namespace attached<br/>to an org?"}
    ORG -->|no| U["union"]
    ORG -->|yes| SEAL{"sealed, or<br/>org_grants = false?"}
    SEAL -->|yes| U
    SEAL -->|no| RG["role grants: each membership row<br/>→ subject → role's verbs,<br/>at this namespace node"]
    RG --> U
    T --> U
    DB["package / version grants<br/>(policy table)"] --> U
    U --> V{"visibility gate:<br/>TOML floor, org default,<br/>package, version"}
    V --> W{"write verb under<br/>an attached namespace?"}
    W -->|"yes"| OW{"org write gate:<br/>admin, writing member,<br/>or TOML grant on this node"}
    W -->|"no"| OWN{"package owners<br/>(narrowing, 0015 §5.1)"}
    OW --> D["decision"]
    OWN --> D
```

The resolver gains one input and no rule. Because role grants enter the same
union (RFC 0015 §4.3), everything that holds of grants holds of them: they
only add, they are order-independent, `explain` names their tier and source
(`org:acme role maintainer`), and RFC 0015 §11.2's shuffle test covers them
unchanged.

**Invariant: an organisation can never grant more than the role table.** The
verbs a membership row expands to are a `const` table in `crates/core`, not
data; no API writes a verb list at namespace tier, so the "namespace grants
are TOML only" property of RFC 0015 §4.3 and RFC 0017 §3 still holds for
*arbitrary* grants. What becomes writable is *who* holds one of three fixed
sets.

**Invariant: attaching a namespace only narrows writes.** The org write gate
runs after the union and can only refuse; a registry-tier publish grant
cannot reach an attached prefix, which is today's claim behaviour kept.

**Invariant: an organisation cannot revoke the operator.** Role grants are
union members, the seal and `org_grants = false` both suppress them, and RFC
0015's administrative floor survives a seal — so neither an owner nor a
compromised owner account can lock an admin out of a subtree.

### 5.2 Membership is resolved per request, not projected into the grants table

The membership store is the only copy. Role grants are not rows in `grants`
— RFC 0015 §13.10's ownership projection is the counter-example: five doors
wrote `package_owners`, one wrote the copy, and the two diverged. They are
nodes inserted at resolve time, the way stored package and version grants
already are (`stored_nodes`, read through `hot.grant_repo`) [R28]:
`resolution_path` and `Readable::scope` gain the attached namespace's role
node, built from an `OrgGrants` snapshot that sits on `HotConfig` beside
`grant_repo`. `build_grants` stays a TOML-only builder.

The snapshot is rebuilt from a full read of the org tables, behind one mutex,
so two concurrent writers (or a write and a config reload) both end with the
same, current snapshot: a rebuild is idempotent and never merges. Every org
write then calls `ClusterStatePort::bump("orgs")`, and the existing
`spawn_cluster_sync` tick (every 15 s) rebuilds the snapshot on a replica
whose `orgs` generation moved [R23]. Two reads stay per-request queries and
never use the snapshot: the org write gate, and the `team` visibility check —
exactly as `check_namespace_membership` and `check_team_visibility` query
today — so neither can be stale or fail open (§10.2).

```mermaid
sequenceDiagram
    participant O as org owner (console)
    participant W as crates/web /api/v1/orgs
    participant S as OrgService (core)
    participant DB as org_members
    participant H as OrgGrants snapshot
    participant N as npm client (new member)
    O->>W: PUT /orgs/acme/members/user:carol {role: maintainer}
    W->>S: authorize owner, validate subject
    S->>DB: upsert row, audit event
    S->>H: full rebuild under the mutex, swap Arc
    S->>DB: bump("orgs") for the other replicas
    N->>W: npm publish @acme/cli
    W->>H: resolve (one read of the snapshot)
    H-->>W: releases:publish at npm-local/@acme
    W->>DB: org write gate reads the membership row
    W-->>N: 201
```

The diagram proves the property motivation 4 asks for: carol can publish on
the next request, and no IdP change and no admin was involved. The write gate
reads the store, so a membership change is exact on every write path even
across replicas; only a role-granted read verb on another replica may lag,
by at most one 15 s tick (§10.2).

### 5.3 One matcher

`TeamNamespace::covers` [R2], the `find_namespace` SQL and
`LOCAL_VISIBILITY_PREDICATE` [R16] are three spellings of "does this prefix
cover this name" kept equal only by tests. The org namespace store keeps
exactly one Rust matcher (`namespace_matches`) [R13] and one SQL predicate.
The separator stays **stored on each row**, as migration 045 put it on the
claim [R29], so SQL never derives it per query: `org_namespaces.separator`
is filled from `namespace_separator(kind)` at attach and copied as-is from
`team_namespaces` by the migration. Phase 1 fixes the Galaxy rows already
stored with `/`. Longest prefix wins where two rows nest — which only the
migration can produce, since attach refuses overlap — and the existing
`pg_namespace_separator.rs` equivalence test is extended to the new table.

---

## 6. Detailed design

### 6.1 `crates/core`

- `entities/organisation.rs`: `Organisation { slug, name, description,
  default_visibility }`, `OrgRole { Member, Maintainer, Owner }`, `OrgMember
  { subject: SubjectMatcher, role }`, `OrgNamespace { registry, prefix }`.
  `OrgRole::verbs() -> &'static [Action]` is the §4.2 table.
- `entities/permission.rs`: `Action::OrgsCreate` (`orgs:create`, instance
  tier) and `Action::NamespacesClaim` (`namespaces:claim`, registry tier);
  `openvsx:namespace:claim` becomes an alias that implies it (kept in `ALL`
  so existing TOML still parses) [R17].
- `entities/local_package.rs`: `Visibility` unchanged (§15 decision 16).
- `entities/grant.rs`: `namespace_separator` gains `RegistryKind::Galaxy =>
  '.'` [R13].
- `ports/governance/organisation.rs`: `OrganisationPort` — CRUD, members,
  namespaces, `find_owner(registry, package)`.
- `services/organisation.rs`: `OrgService` — the §4.2 and §4.3 rules, the
  audit events of §10.1, and the snapshot swap.
- `services/authz/chain.rs` (`resolution_path`) and `filter.rs`
  (`Readable::scope`) [R28]: insert the attached namespace's role node from
  the `OrgGrants` snapshot, after the TOML namespace node, and skip it when
  that node is sealed or `org_grants = false`; `explain` labels the source.
  `translate.rs`'s `build_grants` is untouched.
- `services/hot_config.rs`: `HotConfig.org_grants: Arc<OrgGrants>`, beside
  `grant_repo`; the reload keeps the current snapshot rather than rebuilding
  one, so a reload can never overwrite a newer membership.
- `services/local_registry/`: `check_namespace_membership` [R15] becomes the org
  write gate of §4.2 — same eleven call sites (publish and every lifecycle verb,
  channel assignment and retention pin included [R27]), reading the organisation
  and its roles from the store instead of one group, with a 2 s statement
  timeout; a store error answers `503` (retryable), never `403` and never a
  pass. The ownership checks (`check_ownership_publish_access`,
  `check_ownership_lifecycle_access`, `claim_unowned_package`,
  `register_initial_owner`) [R3] are skipped under an attached namespace
  (motivation 1). A lookup error there does not skip `register_initial_owner`:
  the row is written, because an unowned package outside any organisation
  would be claimed by the next publisher, and a row under one (held by a
  member the gate just accepted) is what the hand-over removes. `check_team_visibility` [R9] reads org membership.

### 6.2 `crates/config`

- `NamespaceConfig.org_grants: Option<bool>` (absent = `true`), schema
  regenerated (`task docs:config-schema`).

### 6.3 `crates/adapters`

- Phase 1, migration `075_visibility_private.sql`:
  `local_packages.visibility` CHECK gains `private` [R14], added `NOT VALID`
  and validated in a second statement. Both statements run in the
  migration's one transaction, so the split saves nothing: the `ADD
  CONSTRAINT` takes an `ACCESS EXCLUSIVE` lock, held to the commit, and the
  table is closed to reads and writes for the whole `VALIDATE` scan, one row
  per published version — as long as a plain `ADD CONSTRAINT` would take.
  (The file's own comment still says otherwise; it is left as it is, because
  the embedded migrator checksums the SQL text and an edited comment would
  fail every database that has applied 075.) Galaxy claims stored with `/` [R29] cannot be told apart in SQL,
  because the registry kind is config and not a column: the server repairs
  them at startup, after the migrations, by registry name
  (`fix_dotted_separators`), in `team_namespaces` and in `org_namespaces`
  (which 076 fills from it), idempotently. The same phase sets `set_ignore_missing(true)` on the embedded migrator
  [R24], so a binary can start on a database one migration ahead of it.
  It ships in the same release as 076, so it helps only rollbacks after
  that release, not this one (§13).
- Phase 2, migration `076_organisations.sql`, one transaction:
  `organisations`, `org_members` (`UNIQUE(org, subject)`), `org_namespaces`
  (`UNIQUE(registry, prefix)`, a `separator` column), `org_slug_tombstones`
  (with the deleted organisation's `created_by`, so §7.5's per-creator cap
  still counts an organisation its creator deleted).
  Data move: one organisation per distinct space-stripped `group_id` (today's
  matching rule, so `Platform Team` and `PlatformTeam` stay one, and §4.2's
  member matching keeps that rule), the group as a `maintainer` whose role
  verbs are pending (`org_members.verbs_pending`, §15 decision 21), **no owner** (§15 decision 15), every claim as an
  `org_namespaces` row with its stored separator. Slug: lower-case,
  `[^a-z0-9]` runs → `-`, trimmed, cut to 39, `org--<n>` when empty,
  `<base>--<n>` on collision (`n` unique per group). A derived base never
  holds `--`, so neither form can collide with a base or with each other; a
  plain `-<k>` suffix could, with a group literally named `<base>-2`, and
  abort the migration. An admin may rename a migrated slug once
  while it has no owner. Nested claims are copied as they are and flagged on
  the admin page. A claim on a sealed node is migrated anyway with §4.3's
  warning: refusing it would drop an access the estate has today.
  `team_namespaces` is dropped in the following minor (§13).
- Attach takes a per-registry advisory lock before its overlap check, so two
  concurrent attaches cannot both pass rule 4. Rule 5 against a concurrent
  publish is closed without that lock, which the ownership store does not
  take: the attach re-checks owner rows after it commits (and takes itself
  back on a foreign one), and a publish re-checks for an attached namespace
  after writing its owner row (and takes the row back). Each writes before it
  reads, so they cannot both miss each other. A failure to remove owner rows
  after a committed attach leaves the attach standing, logged and audited
  with the count left, for the hand-over to finish.
- `local_packages.visibility` CHECK gains `private` in phase 1's migration
  (below); no row is rewritten, because `team` keeps its spelling (§15
  decision 16).
- `erase_elsewhere` [R18] pseudonymises `org_members.subject`,
  `organisations.created_by` and `org_slug_tombstones.created_by` for the
  erased user (§9), matching the id after the provider and never a suffix
  (`oidc:corp:jdoe` is someone else). An id that is a member under two
  providers collapses into one pseudonymised row with the strongest role,
  and the token revocation commits before the membership rows, so a failure
  there never rolls it back. The `org.*` audit events are covered by the
  trail's own pseudonymisation, as every event is.
- Postgres and in-memory `OrganisationPort` implementations;
  `TeamNamespacePort` removed once the adapters of §4.4 go.

### 6.4 `crates/web`

- `handlers/back_office/orgs.rs`: the §4.4 routes, `utoipa` tag `orgs`, DTOs
  with `ToSchema`.
- `governance/ownership.rs`, `back_office/visibility.rs`: gate at the package
  resource instead of `require_verb` at registry [R7] /
  `require_verb_or_namespace_member` [R11].
- `governance/team_namespaces.rs` and `/me/namespaces*`: adapters over
  `OrgService` for one minor, response shapes unchanged.
- `proxy/vsx/api.rs` `namespace/create` (§15 decision 18): still gated by
  `openvsx:namespace:claim` at the namespace coordinate, as today, which here
  stands in for both `orgs:create` and `namespaces:claim`. The OpenVSX name
  maps to a slug by lower-casing and `_` → `-`; a name that does not then
  match the slug rule is refused `422`. An org of that slug that the caller
  does not own answers the same `404` as an unknown one; otherwise the org is
  created with the caller as owner, the request's `group_id` added as
  `maintainer`, and the prefix attached under §4.2's rules 3–6.
- `back_office/bulk.rs`: the admin arm only for `identity.is_admin()` [R25];
  every other caller item by item through `LocalRegistryService` (phase 1).
- `proxy/cargo/ownership.rs`: under an attached namespace, `cargo owner`
  lists the org's owners and maintainers and refuses add/remove with `409`
  [R26].

### 6.5 `cli`

- `org` command group (§4.4), `me orgs`. `namespace claim|remove` print a
  deprecation line pointing at `org namespace attach|detach`. `visibility
  set` loses its wrong `[admin]` tag. `task docs:cli-commands` covers the new
  examples.

### 6.6 `ui`

- `pages/OrgPage.vue` at `/orgs/:slug` with the §4.5 tabs; `pages/MyOrgs.vue`
  at `/me/orgs`; `/me/namespace` and `/my-namespace` redirect.
- `AdminTeamNamespaces.vue` becomes `AdminOrganisations.vue`
  (`/admin/access/organisations`): every org, ownerless ones flagged, create.
- `PackageDetailPage.vue`: an "Organisation" link in the header when the
  package lies under one; the Admin tab gains `PackageOwners.vue`.
- `config/visibility.ts`: `private` offered beside the three existing values;
  `visibility.team` and `visibilityShort.team` in `en.json`/`fr.json`
  relabelled *Organisation — members of the owning organisation*, and a
  `private` label added. The Settings picker shows the operator's floor and
  disables the values above it.
- Navigation that points at the old pages: `components/app/UserMenu.vue`,
  `config/navigation.ts` (the `account.namespace` tab and its redirect chain),
  `config/adminSections.ts`, `config/redPaths.ts`. Every old path —
  `/my-namespace`, `/me/namespace`, `/admin/namespaces/team-namespaces`,
  `/admin/access/team-namespaces` — stays a redirect, and
  `tests/heavy/console_security.mjs`'s redirect assertion is re-pointed.
- `pnpm run generate` after `task dump-spec`; strings in `en.json` and
  `fr.json`.

### 6.7 Docs

- `docs/use/organisations.md` (new, `docs/use/` sidebar): what an
  organisation is, creating one, members and roles, attaching a namespace,
  the page. It replaces `docs/use/index.md` § Team Namespace dashboard.
- `docs/guide/access-control.md` § Team Namespaces & Package Visibility
  becomes § Organisations for the operator: the two verbs, the floor, the
  warnings, the migration. The "all endpoints require an Admin token"
  sentence and the `/my-namespace` route [R8] are corrected.
- `docs/use/cli.md` §7 gains `org`; `owner` loses "requires an admin token".
- `docs/operations/air-gap.md`: one paragraph — organisations work on the
  disconnected instance and are managed there; a bundle carries packages,
  not organisation definitions (§15 decision 9).
- `docs/operations/compliance-gdpr.md`: membership rows join the erasure
  list.
- `docs/contributing/personas.md`: created with this RFC (§2.P).
- RFC 0015 header gains a pointer to this document.

### 6.P Proof against a real client

The change is a credential boundary, so its suite is `tests/heavy/authz.sh`,
with a new phase `orgs` added to its phase list and as a `target` of the
`heavy-authz` job in `.github/workflows/test.yaml` [R19]. Clients: `npm` 11
as installed with that job's Node 24 [R19] (the `phase_npm` setup, caches
under `$HEAVY_WORK`), `mvn` as `phase_maven` runs it, and `batlehub-cli`
built from the tree for the organisation calls. Tokens: `T_ADMIN`, PATs for
`alice`, `bob`, `carol` and `mallory`, none of whom shares an IdP group, and
a release bot `release-bot` — a static token whose user the namespace grant
names, `"user:release-bot"`, because a `token:` subject matches no caller yet
(`SubjectMatcher::Token`, RFC 0015 phase 2). The npm and Maven registries grant
`"role:user" = ["releases:read", "releases:list", "source:read",
"releases:publish", "namespaces:claim"]` at registry tier and
`"user:release-bot" = ["releases:publish"]` on the `@acme` namespace block,
so every refusal below is the organisation's and not a missing grant. What
it proves, on the wire, through the tap:

1. `batlehub-cli org create acme` as `alice` with no `orgs:create` grant
   exits non-zero; the tap shows `POST /api/v1/orgs -> 403`. With
   `"role:user" = ["orgs:create"]` reloaded in, the same call shows `-> 201`.
2. `alice` attaches `@acme` on the npm registry and `fr.acme` on the Maven
   one; both `POST /api/v1/orgs/acme/namespaces -> 201`. `mallory` creates
   `evil` and attaches `@acme/tools` on npm: `-> 409`, and the body, her own
   prefix taken out, does not contain `acme` — `@acme` holds no package yet, so
   she cannot see its page. Observed: *"@acme/tools overlaps a namespace
   another organisation owns"*.
3. `alice` adds `bob` as `maintainer`. `npm publish` of `@acme/ui@1.0.0` as
   `alice`, then `@acme/ui@1.0.1` as `bob`: both `PUT /proxy/<npm>/@acme%2fui
   -> 200` (the npm publish route answers `200`, as it always has). **This is motivation 1**, which today ends `-> 403` with *owned
   by another publisher*.
4. `npm publish @acme/ui@1.0.2` as `carol` (not a member, but holding
   `releases:publish` at registry tier) exits non-zero with npm's `E403`; the
   tap shows the `PUT -> 403` and no request after it (npm 11 reads the
   packument first), and the refused `1.0.2` tarball answers `404` to the
   admin — nothing was stored. npm prints the body's message on its own line
   (npm 11.19, Node 24.21): *"403 Forbidden - PUT …/@acme%2fui - '@acme'
   belongs to an organisation you cannot publish to; ask one of its owners"*,
   followed by npm's generic *"In most cases, you or one of your dependencies
   …"* paragraph. This is
   the org write gate: the union alone would have let her through.
5. `alice` adds `carol` as `maintainer` through the API; the **next** `npm
   publish` as `carol` shows `-> 200`, with no reload between the two (§5.2).
6. `npm publish @acme/cli@0.1.0` with the `release-bot` token shows `-> 200`:
   a TOML grant on the namespace node passes the gate (P2's journey).
7. `alice` sets the org default to `team` and publishes `@acme/secret@1.0.0`
   (the default applies at first publish, §4.2); `npm install @acme/secret`
   as `mallory` with a cold cache exits non-zero, the tap shows the packument
   `GET /proxy/<npm>/@acme%2fsecret -> 403` and **no** tarball request; as
   `carol` the tarball request is `-> 200`. `@acme/ui`, published before the
   change, is still installable by `mallory` until *Apply to existing
   packages* runs, after which her packument request is `-> 403` too. *`403`,
   not the `404` first written here:* the visibility gate refuses as it has
   for `team` since before this RFC, and its reason — *"package visibility is
   'organisation'; you must be a member of the owning organisation"* — names
   no organisation. That it tells `mallory` the package exists is the existing
   `team` behaviour, not something this RFC adds. Running this case found a
   defect: the local packument wrote a scoped `dist.tarball` unencoded
   (`…/@acme/secret/1.0.0/tarball`, four segments, `404`), so no scoped local
   package was installable; it now writes `@acme%2Fsecret`, as the proxy path
   already did.
8. `mvn deploy:deploy-file` of `fr.acme:lib:1.0.0` as `bob` exits 0 (`PUT
   …lib-1.0.0.jar -> 201`), and `GET /api/v1/orgs/acme/packages` lists both
   `@acme/ui` and `fr.acme:lib` — one org across two registries.
9. The operator reloads a TOML `grants = {}` on `@acme`: `bob`'s next `npm
   publish` is `-> 403`, `GET /api/v1/orgs/acme/namespaces` marks the node
   sealed, and the admin's `GET /api/v1/admin/registries/<npm>/grants` on
   the node still answers `200` — RFC 0015 §4.3's floor is the ability to
   administer a sealed node, not to publish into it, so the admin's own
   publish is refused too. The seal is lifted again for the next cases.
10. `alice`, the only owner, removes herself: `DELETE
    /api/v1/orgs/acme/members/user:alice -> 409`.
11. `alice` tries to detach `@acme`: `-> 409` (packages under it). An admin
    detaches it: `-> 204`; `@acme/ui`'s packument still answers the admin
    `200` and still refuses `mallory` (`403`) — after case 7's *Apply* it is
    `team`, and `team` outside any organisation is readable by nobody but an
    admin, so a detach widens nothing — and `bob`'s next publish now rests on
    the registry grant alone (`-> 200` in this config). Detaching moved no
    package and is why it is admin-only. *Corrected: the first wording had a
    reader install `@acme/ui` after the detach, which case 7 had made `team`.*
12. Run right after case 7's *Apply to existing packages*, before case 9:
    `mallory` requests `GET /api/v1/orgs/acme`: `-> 404`, byte-identical body
    to `GET /api/v1/orgs/no-such-org`.

Beside it, the console: `tests/heavy/console_fetch.sh` gains `/orgs/acme`,
`/me/orgs` and `/admin/access/organisations` in its route list, asserting
each page's API calls answer `2xx` for an owner (for an admin on
`/admin/access/organisations`, an admin page), that a freshly created org
with no namespace opens for its owner (§4.5's empty state), and that
`/orgs/acme` is the `404` page for `mallory` — the same page as an unknown
slug.

An organisation needs nothing from outside the instance, so it must work
unchanged on a disconnected one. `tests/heavy/airgap.sh` proves it on the
disconnected server, the tap watching for egress:

13. On the disconnected instance, an admin creates `acme`, attaches `@acme` on
    a local npm registry and adds `bob` as `maintainer`; `npm publish
    @acme/offline@1.0.0` as `bob` shows `PUT -> 200`, `npm install` of it as
    a member shows the tarball `-> 200`, both clients under the suite's
    egress denial; every request of the case is to the org API or the local
    registry, and the instance's miss log holds nothing for that registry — it
    asked no upstream for anything. `GET /api/v1/orgs/acme/packages` lists
    exactly `@acme/offline`.
14. *Not written: the claim does not hold.* It said `GET
    /api/v1/orgs/acme/packages` lists `@acme/offline` beside a package
    imported from a bundle under the same prefix. A bundle import writes the
    **proxy cache** (`artifact:{key}`, `crates/web/src/handlers/air_gap.rs`),
    never `local_packages`, and an organisation lists and governs
    `local_packages` only — while an organisation attaches only local or
    hybrid registries. So an imported package under an attached prefix is
    neither listed by the organisation nor given its visibility, and on a
    local registry it is not served at all. Case 13 asserts the listing of
    the published package alone. Whether import should land in a local
    registry is an open question for the maintainer, not something this RFC
    can assert.

No registry kind is added, so the closed-world and soak gates are not owed.

**Deliberately untouched**, so reviewers do not go looking:

- `crates/adapters/migrations/041_grants.sql`'s `node_kind` CHECK — role
  grants are not rows in `grants`; the table still cannot hold a namespace
  grant, which is the point (§5.1).
- `crates/web/src/handlers/back_office/governance/grants.rs` — the RFC 0017
  editor keeps `grants:write` at registry tier; an organisation needs roles,
  not arbitrary package grants.
- `RegistryPolicy` — nothing per-org goes on it; per-registry state belongs
  on `HotConfig`.
- RFC 0051's namespace `rules` overrides — they stay TOML and stay
  last-match.
- Proxy-mode handlers — an org never covers a proxy registry (§3).
- `crates/web/src/handlers/air_gap.rs` import — gated by `system:write` and
  writing storage directly, as today: an import is an operator action, and
  what it brings under an attached prefix is **not** governed by the org,
  because it never reaches `local_packages` (case 14, §15 decision 20).

---

## 7. Security

**Rating:** high — the change hands membership, and with it publish rights
under a prefix, to non-admins, and adds an authenticated self-service API
that decides who may publish what.

### 7.1 Threat model

Assets: the right to publish under a prefix (a supply-chain asset: whoever
holds it ships code to every consumer of the team's packages), the
confidentiality of `team`- and `private`-visible packages, the existence of
private teams, and the audit history of who granted what. Actors: P1, P2, P3,
P4 and P5 from §2.P, plus a signed-in non-member (`mallory`), an anonymous
caller, and a compromised owner account or PAT.

```mermaid
flowchart LR
    ANON["anonymous / non-member"] -- "B1: /api/v1/orgs,<br/>/orgs/:slug" --> WEB["crates/web<br/>org handlers"]
    MEM["member / owner<br/>(PAT, SSO)"] -- "B2: membership<br/>and attach writes" --> WEB
    CLI["npm / mvn"] -- "B3: publish under<br/>attached prefix" --> GATE["org write gate"]
    WEB --> SVC["OrgService"] --> DB["org tables"]
    OP["operator TOML"] -- "B4: floor, seals,<br/>org_grants" --> RES["resolver"]
    DB --> RES --> GATE
```

The four boundaries: B1 reads that must not disclose, B2 writes that must not
escalate, B3 the publish that must stay exclusive, B4 the operator's floor
that the org must not cross.

| # | Threat (STRIDE) | Where | Mitigation | Residual risk |
| --- | --- | --- | --- | --- |
| T1 | Elevation — a non-member publishes under an attached prefix through a registry-tier grant | B3 | the org write gate (§6.1, successor of `check_namespace_membership` [R15]) runs after the union and only refuses | a user removed from an IdP *group* that is a member keeps it on an existing PAT until the PAT expires (≤ 90 days), as today; removing a user directly is immediate |
| T2 | Elevation — a maintainer or member adds members or raises roles | B2 | `OrgService` requires `owner` in **that** org for every membership write | none |
| T3 | Elevation — an owner grants a verb outside the role table (overwrite, `gates:exempt`) | B2 | no API takes a verb list; `OrgRole::verbs()` is code | none |
| T4 | Elevation — an owner widens visibility past the operator | B4 | narrower-of rule and the non-admin cap on overrides (§4.2), `422` | an admin can still widen; intended |
| T5 | Elevation — attach takes over a prefix holding someone else's packages | B2 | attach rule 5 (§4.2), admin-only takeover | an admin can decide a takeover; audited |
| T6 | Elevation — detach leaves packages publishable by the whole registry | B2 | detach admin-only once packages exist | none |
| T7 | Elevation — an org unseals a sealed node by union | B4 | attach refused on a seal; a seal suppresses role grants (§5.1) | none |
| T8 | Info disclosure — a hidden org's existence or members leak | B1 | `404` parity with an unknown slug; member list for members and admins only; the overlap `409`, the publish `403` and the package page's `organisation` name the org only to a caller who can see it; the operator's facts only to members and admins | slug-taken `409` on create discloses existence to holders of `orgs:create`, accepted (§7.2) |
| T9 | Info disclosure — `team`-visible packages listed to non-members | B1 | visibility gate shared with listings (one matcher, §5.3) | none known; §6.P case 7 |
| T10 | Spoofing — a member added as `group:*:name` matches a same-named group from another provider | B2 | subjects use `SubjectMatcher`; the console writes `group:<provider>:<name>`; `group:*:` comes only from migration, where the claim already matched any provider | as today for migrated orgs; an owner can re-add the group provider-scoped |
| T11 | Repudiation — who added a member or attached a prefix is unknowable | B2 | an audit event per write with actor, org, subject, before/after (§10.1) | none |
| T12 | Denial of service — squatting every free prefix once self-service is open | B2 | both verbs closed by default; `namespaces:claim` per registry; 20-org cap per user; admin detach | an estate that opens self-service accepts squatting risk; reserved list deferred (§15 decision 8) |
| T13 | Elevation — owners lock admins out | B4 | admins bypass the gate and the last-owner rule; RFC 0015's floor survives a seal | none |
| T14 | Elevation — a non-member mutates through a verb outside the publish family (channel assign, retention pin) or through the bulk endpoints | B3 | the gate applies at every `check_namespace_membership` call site whatever the verb [R27]; `bulk.rs`'s admin arm becomes admins-only [R25] | none; today's bulk bypass is closed in phase 1 |
| T15 | Elevation — a former package owner, or someone removed from the org who kept an owner row, changes visibility or adds owners | B2 | attach removes the owner rows and their projected grants; `cargo owner` refuses under an org [R26] | none |
| T16 | Elevation / disclosure — `ovsx create-namespace` attaches a prefix to someone else's org, or probes a hidden slug | B2 | §4.2 rules 3–6 on that path; an org the caller does not own answers `404` like an unknown one | holders of `openvsx:namespace:claim` can still create orgs, as they create namespaces today |

### 7.2 Authentication and authorisation

- Every write endpoint is authenticated; reads follow §4.2 *Who sees the
  organisation*, anonymous included where anonymous read is on.
- Default deny: no `orgs:create` and no `namespaces:claim` outside
  `role:admin`; an org with no members grants nothing.
- Authorisation is on the object: every `/orgs/{slug}/…` handler loads the
  org and checks the caller's role in that org, not a route-level role.
- The check precedes any side effect: role and §4.3 rules are evaluated before
  the row is written and before the snapshot swaps.
- A PAT resolves to its creator's subject and a capped snapshot of groups
  (RFC 0011-bis §4.4); it can never act as an owner its user is not.
- Accepted disclosure: `POST /api/v1/orgs` on a taken slug answers `409`, so
  a holder of `orgs:create` learns a slug exists. A unique name cannot be
  refused without saying it is taken; this is the author's reasoning, and the
  bound is that only holders of the verb can ask.
- What a bypass of the org write gate gains: publish under one prefix, a
  supply-chain injection into that team's consumers — the reason the rating
  is high and the gate has a negative test at every layer (§14).

### 7.3 Input handling and injection

- Slug: `[a-z0-9][a-z0-9-]{0,38}`, checked before any query; it appears in a
  URL path and is never a storage key.
- Prefix: validated with `validate_package_name` as the publish path does and
  never used to build a storage key; matched literally, never as a pattern
  [R13].
- Subject: parsed by the RFC 0015 subject parser; `*`, `role:`, `token:`
  refused.
- Name ≤ 100 and description ≤ 1 000 characters, rendered as text in the
  console (no HTML, no Markdown), so no stored XSS.
- All SQL is bound parameters (sqlx), as the rest of the adapters.

### 7.4 Secrets and cryptography

No new secret, key or token, and no cryptography: membership is rows, and
authentication stays the existing providers'.

### 7.5 Abuse and resource exhaustion

- Writes need an authenticated caller. The existing rate limiter keys its
  buckets on a registry (`[registries.rate_limit]`) and does not cover
  `/api/v1/orgs`; nothing here adds one, because the caps below bound what a
  caller can create, and a membership write is one indexed upsert.
- At most 500 members and 100 namespaces per organisation, and 20
  organisations created per user (`422` beyond) — bounds on the snapshot and
  on squatting.
- `GET /api/v1/orgs/{slug}/packages` is paginated (50 per page, as the namespace
  table today [R22]) and filtered in SQL by the shared predicate, never in
  memory.
- `GET /api/v1/orgs` is open to anonymous callers, so its cost must not grow
  with the packages behind each organisation: it is paginated (`per_page` ≤
  100, by slug) and visibility is one query — a member, an admin, or an
  `EXISTS` over the org's packages through the explore listing's own gate
  (`local_visibility_predicate_at` and the grant tier's readable scopes) — and
  the page's rows (owner count, namespaces; the caller's roles) two more. `GET /api/v1/orgs/{slug}`
  runs the same query narrowed to the slug, so a hidden organisation costs
  what an unknown one does, not a package scan. `private` packages, whose
  readers come only from grants on the package, never open an organisation
  to a non-member, as they never appear in explore: hiding is the safe
  direction (RFC 0015 §6.3).

### 7.6 Existing defences that still hold

- RFC 0015's union, seals and administrative floor; RFC 0017's package grant
  editor gated at registry tier; RFC 0016's coordinate tombstones; the PAT
  group snapshot of RFC 0011-bis; `validate_package_name` and
  `ensure_safe_key` on every publish path; the authz matrix over every route.

---

## 8. Supply chain

No new dependency, image, action or tool: the change is Rust on the existing
crates (sqlx, actix-web, utoipa, serde) and Vue on the existing console
stack, and `task security` is unchanged.

---

## 9. Data and privacy

| Data | Personal? | Where stored | Retention | Who can read it | Leaves the instance? |
| --- | --- | --- | --- | --- | --- |
| `org_members.subject` (`user:<id>`) | yes: a user id | Postgres `org_members` | while the membership exists; erased by `gdpr erase` | org members; admins | no |
| `org_members.subject` (`group:…`) | no (a group name) | Postgres `org_members` | while the membership exists | org members; admins | no |
| `organisations.created_by` | yes: a user id | Postgres `organisations` | life of the org; erased by `gdpr erase` | admins | no |
| `org_slug_tombstones.created_by` | yes: a user id | Postgres `org_slug_tombstones` | life of the instance (a slug is never reused); erased by `gdpr erase` | nobody through the API; counted for §7.5's cap | no |
| org name, description | no, unless an owner types one in | Postgres | life of the org | whoever sees the page | no |
| audit events `org.*` | yes: actor and subject ids | the audit trail | the trail's retention class | `audit:read` | through the JSON audit stream, as every event |

- Purpose: authorization. No new kind of collection: user ids already live in
  grants, tokens and the audit trail.
- Erasure: `erase_elsewhere` [R18] gains the three columns above, so `gdpr
  erase` covers them; `docs/operations/compliance-gdpr.md` lists them.
- No metric label carries a user, group, slug or prefix (§10.1).

---

## 10. Operability

### 10.1 Observability

- **Metrics**: `batlehub_org_write_refusals_total{reason}` with `reason` in
  `not_member`, `role`, `sealed`, `org_grants_off` — bounded, no org or user
  label; `batlehub_orgs` and `batlehub_org_members` gauges for the instance.
- **Audit trail**: `org.created`, `org.deleted`, `org.edited`,
  `org.member.set` (with before/after role), `org.member.removed`,
  `org.namespace.attached`, `org.namespace.detached`,
  `org.visibility.default_set` — each with actor, org, subject or namespace,
  and outcome. The existing `claim_namespace` / `release_namespace` access
  actions [R20] stay for the deprecated adapters.
- **Logs**: an org write refusal logs at `info` with org and verb; a reload
  that seals or disables an attached namespace logs at `warn` once per
  reload, and surfaces on the pages of §4.3.
- **Alerts**: none new. A spike of
  `batlehub_org_write_refusals_total{reason="not_member"}` is a team
  misconfiguration, not an incident.

### 10.2 Failure modes

| Failure | Detected by | Behaviour (fail open / closed) | Recovery |
| --- | --- | --- | --- |
| the org store is unreachable or slow (> 2 s) | the gate's statement timeout | **closed**: mutations under attached namespaces answer `503`; `team`-visible reads refused (the check queries the store, as today) | DB back; clients retry |
| the snapshot is stale on another replica after a membership change | the `orgs` generation, read every 15 s [R23] | a role-granted read verb on a `public`/`internal` package may lag by one tick — a removed member keeps it, a new one lacks it; mutations and `team` reads are exact | next tick |
| the snapshot cannot be built at startup | startup | the replica refuses to start, as for a failed migration | DB back |
| migration 076 fails midway | the migrator | one transaction: nothing applied, the old claims keep working | fix and re-run |
| a reload seals an attached node | §4.3 warning | closed: role grants suppressed | operator lifts the seal |

The one lag that remains is on reads the union grants anyway to a wider
audience (`public`, `internal`); a `team` or `private` package never lags,
and no mutation does.

### 10.3 Performance and capacity

- Resolve: one read of an in-memory snapshot per request, no extra query on
  the read path; the org write gate adds one indexed query on write paths
  only.
- Storage: three small tables; at the §7.5 bounds an org is under 100 KB.
- The packages tab reuses the explore listing's predicate in one paginated
  query (one row per package, its newest visible version) plus its count;
  `GET /api/v1/orgs` is two statements for visibility (page, count) and two
  for the rows (summaries, the caller's roles), plus up to two per configured registry hierarchy whose package grants the
  caller's readable scope needs. Statements per request on both to be
  measured by the `db_calls` suite. `/me/orgs` adds one grouped package count,
  the admin list that and one grouped owner-row count; the member list adds two
  bounded token reads; the package page adds the write gate's namespace lookup
  and the page check. None is per row.

---

## 11. Other concerns

- **Accessibility**: the org page uses the console's existing tab, table,
  dialog and form components; tabs are keyboard-reachable in the order of
  §4.5; the errors of §4.5 are announced in the form's live region; the
  warning marker carries text, not only an icon. Covered by the console's
  axe and rendered gates on the new routes.
- **Internationalisation**: every string of §4.5 in `en.json` and `fr.json`;
  `catalogues.test.ts` fails on a missing key.
- **Compliance**: ISO 27001 access-control and access-rights evidence gains
  the membership audit events; the compliance mapping page names them. CRA:
  no change to the vulnerability-handling process.
- **Licensing**: no change to our obligations.
- **Documentation**: §6.7; the `docs/fr/` counterparts of touched pages
  follow the translation freshness gate.
- **Deprecation**: the old namespace routes and commands, one minor with a
  `Deprecation` header and a CLI warning (§13).

---

## 12. Alternatives considered

| Alternative | Why rejected |
| --- | --- |
| Do nothing; document the admin steps | motivations 1 and 3 stay: every second publisher and every new colleague needs an admin |
| Per-registry namespaces with roles, no org entity | keeps motivation 5: a team on three registries manages three member lists, and there is still no page to link |
| IdP groups only (no local members) | keeps motivation 4: adding a contractor needs an IdP admin, and a team with no IdP group of its own cannot exist at all |
| Write role grants as rows in `grants` at `node_kind = 'namespace'` | a second copy of the membership, the RFC 0015 §13.10 divergence again; and it makes arbitrary namespace grants writable, which RFC 0017 §3 refused |
| Org owns packages via `package_owners` rows (`group:org:acme`) | the narrowing layer would then decide publish for org packages, and every attach/detach rewrites N owner rows |
| Move namespaces out of TOML entirely | breaks GitOps estates and the reviewed-seal property RFC 0015 §4.3 is built on: a seal or a gate rule would become an API write a compromised owner account can undo |
| Self-service by default (forge-like) | an estate upgraded without reading the notes would open prefix squatting overnight; one grant line opens it deliberately |
| Approval queue (request → admin approves) | a queue, notifications and a pending state for something one grant line already expresses; revisit if an estate asks |
| Keep `team_namespaces` beside organisations | two answers to "who owns this namespace" is motivation 6 |

---

## 13. Rollout and compatibility

- **Default behaviour.** After migration every claim is a namespace of an
  ownerless organisation whose claim group is `maintainer` — the group keeps
  publish and lifecycle on its prefixes. Two deliberate changes, both in the
  release notes: a group member who is **not** a package owner no longer
  edits its visibility (motivation 7), and every maintainer may publish every
  package under the prefix, including those a single member published first
  (motivation 1) — for a migrated claim, once its packages are handed to the
  organisation (below). A third, for migrated groups: a member keeps every
  mutation its verbs allowed before (§4.2), so nothing is lost there.
- **Motivation 7 is solved under organisations only.** Outside one,
  `package_owners.role` is still read nowhere; that is unchanged and out of
  scope.
- **Existing package owners** under a namespace attached after the upgrade
  are removed at attach, audited (§4.2); claims migrated by 076 keep their
  rows until an owner or admin runs *Hand packages to the organisation* on
  the admin page, because the migration cannot know whether every owner is a
  member. The release notes say both.
- **Migration.** Config: `visibility = "team"` is unchanged, so no config,
  schema or API value moves; `openvsx:namespace:claim` keeps parsing (implies
  `namespaces:claim`); `CURRENT_CONFIG_VERSION` does not move; the JSON
  Schema gains `org_grants`. Schema: migrations 075 and 076, one transaction
  each; undone only by a database restore (below).
- **API/CLI.** The old namespace routes and commands answer for one minor
  release as adapters, with a `Deprecation` header (RFC 9745,
  `Deprecation: @1796342400`, i.e. 2026-12-04) and a CLI warning, then are
  removed in the next. No `Sunset` header: the removal is a release, not a
  date.
- **Operator prerequisites.** None.
- **Rolling upgrade.** Old replicas must be drained before 076 runs: they
  would keep writing `team_namespaces` claims the new code no longer reads.
  The changelog's upgrade notes and the operator guide
  (`/guide/access-control#orgs-migration`) say so for this minor.
- **Rollback.** A rollback from this release to 1.11.x **needs a database
  restore**. The plan was a phase-1 minor carrying 075 and
  `set_ignore_missing(true)` [R24], whose binary would start on a database
  where 076 is applied; no such release exists: 075, 076 and
  `set_ignore_missing` ship together in this one. A 1.11 binary has no
  `set_ignore_missing`, finds two migrations it does not know, and refuses to
  start (sqlx's missing-migration check). Rolling back therefore means
  restoring the database from a backup taken before the upgrade, which loses
  every organisation, membership and publish made since, and removing
  `org_grants` from the config, because `NamespaceConfig` denies unknown
  fields [R30]. From this release on, `set_ignore_missing` lets the next
  rollback skip the restore while the schema change is additive; once
  `team_namespaces` is dropped, rollback across that is a restore again.
- **Feature flag.** None: the default posture is today's, and self-service is
  §4.1's grant.

---

## 14. Test plan

- **Unit** (`crates/core`): `OrgRole::verbs` is the §4.2 table; resolver
  union with role grants, seal and `org_grants = false` suppressing them, the
  administrative floor (`owners:*`, `audit:read`) surviving a seal and
  `releases:publish` not; the org write gate (registry publish grant refused
  under an attached prefix, TOML grant on the node accepted, admin accepted);
  package owners not consulted under an org; visibility narrower-of and the
  override cap; every §4.3 refusal; slug rules; `namespace_separator(Galaxy)
  == '.'`.
- **Integration** (`crates/web/tests/organisations.rs`, new): every §4.4
  route for owner / maintainer / member / outsider / anonymous / admin; the
  motivation-1 regression (`second_maintainer_publishes_after_first`); the
  empty org opening for its owner; the adapters of the old routes;
  `openapi_contract.rs`.
- **Proof**: §6.P.
- **Security** — one negative test per §7.1 row, in
  `crates/web/tests/organisations.rs` unless marked unit: T1
  `non_member_with_registry_publish_refused_under_org`; T2
  `maintainer_cannot_add_member`; T3 `role_table_has_no_control_verb` (unit);
  T4 `owner_cannot_widen_past_floor`, `owner_override_capped`; T5
  `attach_over_foreign_owned_package_refused`; T6
  `owner_cannot_detach_with_packages`; T7 `attach_sealed_refused`,
  `seal_suppresses_role_grants` (unit); T8 `hidden_org_404_parity`,
  `overlap_409_omits_hidden_name`, `members_list_member_only`; T9 the listing
  equivalence test of §5.3; T10 `member_subject_provider_scoped`; T11
  `every_org_write_audited`; T12 `orgs_create_closed_by_default`,
  `org_create_cap_per_user`; T13 `admin_bypasses_last_owner_rule`; T14
  `non_member_channel_assign_refused`, `non_member_retention_pin_refused`,
  `bulk_yank_instance_grant_refused_under_org`; T15
  `removed_member_cannot_change_visibility`,
  `attach_removes_owner_rows_and_grants`, `cargo_owner_add_refused_under_org`;
  T16 `ovsx_create_namespace_on_foreign_org_404`.
- **Resilience**: two replicas on one database — a membership written on one
  is enforced on writes by the other at once and on role reads within one
  tick; concurrent attaches of `@acme` and `@acme/tools` — exactly one
  succeeds; `set_ignore_missing` — a binary starts on a database one
  migration ahead of it (for rollbacks after this release; §13).
- **Authz matrix** (`crates/web/tests/authz_matrix.rs`): the new routes in
  both route inventories.
- **Migration** (`crates/adapters/tests/pg_organisations.rs`, `task
  test:pg-*`): claims → orgs, a bare group → `group::<name>` (a
  `provider:name` group → `group:provider:name`), no
  access lost (each pre-migration allowed call still allowed), erasure covers
  the new columns, slug cases (spaces, provider prefix, DN, non-ASCII, empty,
  collision), nested claims from two groups.
- **Matcher equivalence**: `crates/adapters/tests/pg_namespace_separator.rs`
  extended to `org_namespaces`, including Galaxy rows migrated from `/`.
- **Audit**: `task security` unchanged (no new dependency).
- **Existing suites**: `authz.sh`'s owner checks at the registry-tier owners
  path are re-pointed to the package resource, and its `writes` phase keeps
  relying on `can_publish` outside attached namespaces only; everything else
  must pass unchanged: `authz.sh`'s other phases (the credential boundary per
  kind), `hybrid.sh` (local vs proxy under a
  namespace), `cargo test --workspace`, `ui` unit and rendered gates,
  `task docs:design`.

---

## 15. Decisions and open questions

### Resolved

| # | Question | Decision |
| --- | --- | --- |
| 1 | Per-registry namespace or one organisation across registries? | **One organisation, prefixes attached per registry.** It is what a forge org is, and the only shape that gives a team one page and one member list. |
| 2 | Where do members live? | **Locally, as users or IdP groups.** Owners act without the IdP; existing groups keep working as members. |
| 3 | Who creates an organisation and attaches a prefix? | **Two verbs, admin-only by default, opened by a grant.** RFC 0015's mechanism; no new policy concept. |
| 4 | What happens to TOML namespace grants and policy? | **TOML is the floor, the organisation narrows inside it.** Seals, rules, versioning and quota stay reviewed diffs; roles are a union member a seal suppresses. |
| 5 | Should this be a new RFC or a bis? | **A bis of 0015.** It gives 0015's namespace node an owner and retires 0011-bis's claim store, which 0015 absorbed. |
| 6 | Does `maintainer` get `releases:yank`, and `owner` `releases:delete`? | **Yes and yes.** A yank is reversible and a team needs it; a delete is what an npm org owner can do, and RFC 0016's tombstone keeps the coordinate. |
| 7 | Does `member` get `source:read`? | **Yes.** Reading is the point of membership. The cost is stated: a role is a fixed table, so an estate cannot remove the verb from `member`, only withhold the namespace with `org_grants = false` or a seal. |
| 8 | A reserved-prefix list in TOML for estates that open self-service? | **Deferred.** The attach rules 4–5 already refuse overlap and the takeover of owned packages; revisit when an estate opens `namespaces:claim` to `role:user` and asks. |
| 9 | Organisations on an air-gapped estate? | **Supported, and managed on each side.** An organisation is database rows and local IdP subjects, so a disconnected instance creates and runs its own exactly as a connected one does (§6.P cases 13–14). What a bundle does **not** carry is an organisation's definition: the two sides usually have different IdPs and different teams, and importing members across the gap would make the connected side's owners authoritative on an instance they cannot reach. A bundle import does not bring packages under the organisation either: it writes the proxy cache, never `local_packages` (§6.P case 14, decision 20). *Corrected 2026-12-04: the first wording said an air-gapped instance shows no org pages, which was wrong.* |
| 10 | Avatar, URL or contact fields on an organisation? | **Description only.** An avatar is an upload surface (SVG sanitising included) and earns its own change; listed in §3's non-goals. |
| 11 | Is `/orgs/<slug>` readable anonymously on an instance with anonymous read? | **Yes, by the §4.2 rule and no special case:** the page is visible when the caller, anonymous included, can read at least one of its packages. |
| 14 | How does the organisation's default visibility reach packages? *(raised by the last-review panel)* | **At first publish, as the namespace default does today [R21]; an explicit, capped, audited action rewrites existing packages.** Settled in the text because the code already decides it; no alternative was argued. |
| 12 | What does the org write gate check? *(last-review panel)* | **A writing-role member, the verb taken from the union**, at every `check_namespace_membership` call site whatever the verb (§4.2). "The role carries the verb" would drop `releases:delete`/`releases:overwrite` from migrated groups that hold them by a registry grant today, breaking "no loss of access". |
| 13 | What happens to `package_owners` rows under an attached namespace? *(last-review panel)* | **Removed at attach, kept for migrated claims until an explicit hand-over.** Rule 5 guarantees the removed owners are members; keeping the migrated rows means the upgrade changes nobody's rights silently, and T15 is closed once the hand-over runs. |
| 15 | Migrated organisations: ownerless, or the claim group as `owner`? *(last-review panel)* | **Ownerless, with the admin page's worklist** (§2.P, §4.5). Seeding the group as owner would hand every group member powers no claim member has today. |
| 16 | Rename the visibility value `team` to `org`? *(last-review panel)* | **No: `team` stays the stored and wire value**, labelled *Organisation* in the console and docs. Renaming breaks old replicas mid-upgrade, the `policy` CHECK, every API consumer and the JSON Schema, for a word. |
| 17 | How does an owner name a member? *(last-review panel)* | **A `user:` this instance has never seen is refused (`422`); groups are accepted as written with a "not seen yet" marker; owners get a bounded prefix lookup of three characters or more** (§4.4). |
| 18 | How does `ovsx create-namespace` map onto organisations? *(last-review panel)* | **The old verb, at the namespace coordinate as today, stands in for both new verbs; the call's group becomes `maintainer`; a foreign organisation answers `404`** (§6.4). Requiring `orgs:create` would break estates that opened `openvsx:namespace:claim` to users. |
| 19 | A non-member asks for a `team` package: `403` or `404`? *(§6.P case 7, real-client run)* | **`403`, as every visibility refusal answers today.** The body names no organisation, so T8 holds; it does confirm the package exists, which a `404` would hide, but that would change every visibility refusal, not only organisations' — a change for its own RFC if it is wanted. |
| 21 | A migrated claim group is `maintainer`: does it gain the role's verbs? *(PR #465 review, finding 6)* | **No: it keeps `maintainer` with its verbs pending until an owner or an administrator sets its role, even to the same one.** As `maintainer` the row passes the org write gate, so whoever publishes today through a registry grant still does (decision 12); with its verbs it would also hold `releases:publish` and `releases:yank` where the TOML withheld them, which decisions 13 and 15 rule out. A pending row still counts for the `team` audience; the Members tab marks it and offers the confirmation, audited as `verbs=confirmed`. |

### Still open

Decisions 6 to 11 were the draft's open questions 1 to 6; decisions 12, 13
and 15 to 18 were raised by the last-review panel; decision 19 by the
real-client run (2026-12-05); decision 21 by the review of PR #465.

20. ~~**Should a bundle import land in an organisation's registry?**~~ **Deferred (2026-12-27) to a bis of RFC 0008, as recommended below; shipped in #465 with the claim limited to case 13.** The
    real-client run found that an import writes the proxy cache only, never
    `local_packages`, so a package imported under an attached prefix is
    neither listed nor governed by the organisation (§6.P case 14). Making
    imports land in a local registry is an air-gap design change (RFC 0008)
    rather than an organisation one. *Recommendation: settle it in a bis of
    RFC 0008, and keep this RFC's claim limited to what case 13 proves.*

---

## 16. Implementation phases

| Phase | Content |
| --- | --- |
| 1 | Standalone, lands first, useful alone: migration 075 (`private` in the CHECK, Galaxy separator rows), `namespace_separator(Galaxy)`, `set_ignore_missing(true)` on the migrator, `bulk.rs`'s admin arm admins-only (a live defect), docs routes, CLI tag. Planned as its own release, so that a rollback of phase 2 needed no restore; it shipped together with phase 2 instead, so rolling this release back is a restore (§13). |
| 2 | Core + adapters: entity, port, migration 076 (data move, `team_namespaces` kept), role nodes in `resolution_path`/`Readable::scope`, the `orgs` generation on cluster sync, **the org write gate together with the ownership skip** (never one without the other: the skip alone would open publish), the override cap, the two verbs, erasure columns. Old routes become adapters. No public shape changes: `team` keeps its value. |
| 3 | Web API `/api/v1/orgs*` with every §7.1 negative test, gates on owners and visibility moved to the package resource, `cargo owner` and `ovsx create-namespace` under orgs, CLI `org`, `authz.sh` phase `orgs`, `airgap.sh` cases. |
| 4 | UI: `/orgs/:slug`, `/me/orgs`, admin organisations page, package owners on the Admin tab, `en`/`fr` strings; `console_fetch.sh` routes; docs. |
| 5 | One minor later: remove the old routes and commands, drop `team_namespaces`. |

Phases 2 and 3 can land apart (2 changes no public shape); 4 needs 3. No
security control lands after the surface it protects: the write gate ships in
the same phase as the ownership skip, and the API's negative tests with the
API.

---

## 17. References and sources

| # | Source | Pinned at | Supports |
| --- | --- | --- | --- |
| R1 | RFC 0015, §4.1, §4.3, §4.5, §5.1, §13.10 | Implemented; tree `54ce5760` | the hierarchy, union, seals, visibility composition, ownership projection (§1, §4.2, §5) |
| R2 | `crates/core/src/entities/team_namespace.rs:9`, `:47` `has_member`, `:63` `covers`; migration `015_team_namespaces.sql` | `54ce5760` | the claim is one group string (§1, motivation 4, §5.3) |
| R3 | `crates/core/src/services/local_registry/publish.rs:204` `check_ownership_publish_access`, `:930` `claim_unowned_package` | `54ce5760` | the first publisher becomes owner (motivation 1, §6.1) |
| R4 | `crates/adapters/src/db/governance/ownership.rs:80` `can_publish` | `54ce5760` | owner rows refuse everyone else (motivation 1) |
| R5 | `crates/web/src/handlers/back_office/governance/ownership.rs:133` `add_package_owner`, `:142` `require_verb(OwnersWrite, registry)` | `54ce5760` | the owner fix needs a registry-tier verb (motivation 1) |
| R6 | `ui/src/pages/MyNamespace.vue:118` | `54ce5760` | "there is no URL for a chosen namespace" (motivation 2) |
| R7 | `crates/web/src/handlers/back_office/mod.rs:61` `require_verb` | `54ce5760` | control endpoints checked at registry tier (motivation 3) |
| R8 | `docs/guide/access-control.md:1026`, `docs/use/index.md:180` | `54ce5760` | the docs send users to `/my-namespace` and to an admin (motivations 3, 8) |
| R9 | `crates/core/src/services/local_registry/mod.rs:378` `check_team_visibility` | `54ce5760` | `team` with no claim denies all but admins (motivation 6, §4.2) |
| R10 | migration `011_package_ownership.sql` | `54ce5760` | the `role` column, `admin`/`maintainer` (motivation 7) |
| R11 | `crates/web/src/handlers/back_office/mod.rs:79` `require_verb_or_namespace_member`; `back_office/visibility.rs:95–110` | `54ce5760` | any claim-group member sets visibility (motivations 7, 8) |
| R12 | `crates/core/src/services/protocols/galaxy.rs:121` `collection_package` | `54ce5760` | Galaxy names are `namespace.name` (motivation 8) |
| R13 | `crates/core/src/entities/grant.rs:733` `namespace_separator`, `:757` `namespace_matches` | `54ce5760` | Galaxy falls to `/`; literal segment matching (motivation 8, §4.2, §5.3) |
| R14 | migrations `016_package_visibility.sql:3`, `043_policy.sql:85` | `54ce5760` | the CHECK lacks `private`; `policy` has it (motivation 8) |
| R15 | `crates/core/src/services/local_registry/lifecycle.rs:658` `check_namespace_membership` | `54ce5760` | today's narrowing on publish and lifecycle (§4.2, §6.1, T1) |
| R16 | `crates/adapters/src/db/governance/team_namespace.rs:79` `find_namespace`, `:89`; `db/packages/explore.rs:453` | `54ce5760` | three copies of the matcher (§5.3) |
| R17 | `crates/core/src/entities/permission.rs:330–381` | `54ce5760` | the verb vocabulary and `openvsx:namespace:claim` (§6.1) |
| R18 | `crates/adapters/src/db/packages/audit_trail.rs:281` `erase_elsewhere` | `54ce5760` | GDPR erasure lists its tables (§6.3, §9) |
| R19 | `.github/workflows/test.yaml:1232` `heavy-authz`, `:1300` `NODE_VERSION: "24"`, `:1375` | `54ce5760` | where the `orgs` phase runs and the Node it uses (§6.P) |
| R20 | `crates/core/src/entities/access_log.rs:49` `ClaimNamespace`; `governance/team_namespaces.rs:173`, `:218` | `54ce5760` | the existing namespace audit actions (§10.1) |
| R21 | `crates/core/src/services/local_registry/publish.rs:706–745` | `54ce5760` | the namespace visibility is the default written at publish (§4.2) |
| R22 | `ui/src/components/namespace/NamespacePackagesTable.vue:32` `PAGE_SIZE = 50` | `54ce5760` | today's page size (§7.5) |
| R23 | `server/src/watcher.rs:259` `CLUSTER_SYNC_SECS = 15`, `spawn_cluster_sync`; `crates/core/src/ports/cluster.rs:30` `bump`, `:38` `heartbeat` | `54ce5760` | the cross-replica refresh this RFC rides (§5.2, §10.2) |
| R24 | `crates/adapters/src/db/packages/mod.rs:370` `run_migrations` (no `ignore_missing`) | `54ce5760` | an older binary refuses a newer database (§6.3, §13) |
| R25 | `crates/web/src/handlers/back_office/bulk.rs:78` instance-tier `require_verb` → `Arm::Admin`, `:254` `backend.bulk_yank` | `54ce5760` | the bulk bypass of the namespace check (§4.2, T14) |
| R26 | `crates/web/src/handlers/proxy/cargo/ownership.rs:190` `require_owner_mutation` → `can_publish` | `54ce5760` | `cargo owner` reads owner rows, not grants (§4.2, T15) |
| R27 | `crates/core/src/services/local_registry/lifecycle.rs:381` `assign_channel`, `:427` `set_retention_pin`, both calling `check_namespace_membership` | `54ce5760` | the gate's call sites carry other verbs (§4.2, T14) |
| R28 | `crates/core/src/services/authz/chain.rs:182` `stored_nodes`, `:437` `resolution_path`; `filter.rs:618` `Readable::scope`; `hot_config.rs:470` `grant_repo` | `54ce5760` | where resolve-time nodes are added today (§5.2, §6.1) |
| R29 | migration `045_team_namespace_separator.sql` | `54ce5760` | the separator is stored per claim (§5.3, §6.3) |
| R30 | `crates/config/src/schema/registry.rs:60` `deny_unknown_fields` on `NamespaceConfig` | `54ce5760` | a new key breaks an older binary's config load (§13) |
| R31 | `crates/web/src/handlers/back_office/governance/subjects.rs:82` `list_subjects` | `54ce5760` | the identities this instance has seen, and that the lookup is admin-only today (§4.4) |

---

## 18. Revision against the tree (2026-12-06)

A review of PR #465 found five defects in the implementation. Each is fixed in
the tree with a regression test that fails before the fix; §4.2 is corrected
in place where the rule was stated too loosely.

- **Owner-row grants opened the write gate.** The explicit path read the
  stored package tier, which carries the `OwnershipGrants` projection of every
  `package_owners` row, so a former claim member or an org `member` who kept a
  legacy owner row published under the organisation. The gate now subtracts
  the projection's three verbs from the rows of the package's current owners
  (`explicit_write_path`'s `owners`); the resolver elsewhere still reads them.
  An operator grant of `releases:publish` written through the editor for a
  subject who is also an owner shares that row (there is no `source` column)
  and is not counted either: the gate errs on the refusing side.
  Test: `legacy_owner_row_does_not_pass_the_org_gate`.
- **An ancestor's TOML grant opened an attached namespace, and any verb
  opened every verb.** The path kept every TOML namespace node covering the
  package and the gate passed on any of four mutation verbs. It now keeps only
  the node written on the attached prefix and tests the verb the call site is
  exercising (`check_namespace_membership` and `namespace_gate` carry the
  `Action` and the version). The version tier is read too, so an RFC 0017
  version grant counts as §4.2 says. Tests:
  `ancestor_toml_grant_does_not_open_an_attached_namespace`,
  `toml_grant_of_one_verb_does_not_open_another`.
- **The whole-registry document cache replayed `team` packages across users.**
  `DocumentAudience` keyed on role and groups, while org membership can be a
  `user:` subject. The digest now carries the sorted slugs of the
  organisations with a namespace in the registry that count the caller as a
  member, from the in-memory snapshot (no new statement on the read path),
  and every snapshot rebuild bumps the document generation of each registry
  with an attached namespace before or after. Test:
  `team_document_is_not_replayed_to_a_non_member`.
- **Cluster sync missed the first `orgs` bump and failed rebuilds.** The
  `orgs` row only appears on the first bump, so `None → Some(1)` was taken for
  the startup tick, and the seen generation advanced when the rebuild failed.
  The loop now tracks "read yet" apart from the value and advances only after
  a successful rebuild (`orgs_moved`, unit-tested).
- **Migration 076 aborted on a claim with an empty group.** An all-spaces
  claim body was stored as group `''`, whose organisation name failed the
  length check. Such an organisation is now named after its slug and gets no
  member, since the claim matched nobody: it is ownerless like every migrated
  organisation, and an admin names an owner. Test:
  `migration_076_empty_group_becomes_an_ownerless_org`.
