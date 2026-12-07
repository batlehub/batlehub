# Organisations

An **organisation** owns name prefixes — *namespaces* — on the local and hybrid
registries, has members with a role each, and has a page at `/orgs/<slug>`. A
package published under one of its namespaces belongs to the organisation, not
to whoever published it first: every maintainer of the organisation may publish
its next version.

This page is for the people who use and run an organisation. What the operator
decides — who may create one, seals, the visibility floor, the upgrade — is in
[Access control § Organisations](/guide/access-control#organisations).

## Roles {#roles}

| Role | On every namespace of the organisation | On the organisation |
| --- | --- | --- |
| `member` | download, list and browse the packages, read their sources | see its page and its members |
| `maintainer` | the above, plus publish, yank, and read the package owners | — |
| `owner` | the above, plus delete a version and change package owners | edit it, manage members, attach and detach namespaces, set the default visibility |

A member is a user (`user:<provider>:<id>`, e.g. `user:oidc:alice`) or an
identity-provider group (`group:<provider>:<name>`). Someone who is a member
several ways — directly and through a group — holds the strongest of the roles.
A group matches with its spaces ignored, so `group:oidc:Platform Team` and
`group:oidc:PlatformTeam` are the same member; a user matches exactly.

Under an attached namespace, **only a maintainer or an owner writes**: publish,
yank, delete, deprecate, unlist, channel assignment and retention pins are
refused to everyone else, including someone the registry otherwise lets
publish. The exceptions are administrators and the subjects the operator names
for that verb on the namespace itself, such as a release bot. A refused publish
carries the reason, which npm prints after its `403`:

```text
'@acme' belongs to an organisation you cannot publish to; ask one of its owners
```

Replacing a version's bytes, exempting a version from a gate and blocking a
package are in no role: they stay the operator's grants.

## Finding an organisation {#finding}

**My account → Organisations** (`/me/orgs`) lists the organisations you belong to,
with your role and their package count. `batlehub-cli me orgs` prints the same.

An organisation's page opens for its members, and for anyone — anonymous
included, where the instance allows anonymous reads — who can read at least one
of its packages. Anyone else gets the same *Organisation not found* as for a
slug that does not exist, so a private team's existence is not disclosed. A
package page names the organisation in its header when you may see that page.

## Creating one {#create}

Creating an organisation needs the `orgs:create` permission, which only
administrators hold unless the operator opened it. When you hold it,
**Create an organisation** appears on `/me/orgs`:

```bash
batlehub-cli org create acme --name "Acme" --description "Front-end team"
```

You become its first owner. The slug is lower-case letters, digits and dashes,
starts with a letter or digit, and is at most 39 characters; it is the page's
address and **is never reused**, even after the organisation is deleted. A
name is at most 100 characters, a description 1 000, and one person may create
at most 20 organisations.

## Members {#members}

The **Members** tab is shown to members and administrators; owners manage it.

- **Add member** takes a user or a group and a role. A user must be someone this
  server knows — signed in before, owns a personal access token, or is declared
  by a static token — or the answer is `422` *no user by that name is known
  here*. The user field suggests matches from three characters on.
- A group is accepted as written, because a sign-in records no groups. Until a
  personal access token has carried it, the row is marked **not seen yet**:
  check the spelling against your identity provider.
- Change a role with the role selector on the row; **Remove** takes a member
  out. Any member may remove themselves. When a live token of the user carries
  a group that is itself a member, the confirmation names that group: the
  access through it stays.
- The last owner cannot be removed or demoted (`409`), except by an
  administrator. An organisation has at most 500 members.

```bash
batlehub-cli org member list   acme
batlehub-cli org member add    acme user:oidc:carol --role maintainer
batlehub-cli org member add    acme group:oidc:acme-dev --role member
batlehub-cli org member remove acme user:oidc:carol
```

The console's dialog proposes `maintainer`; `org member add` without `--role`
adds a `member`.

## Namespaces {#namespaces}

An owner attaches a namespace from the **Namespaces** tab (**Attach a
namespace**). Attaching also needs the `namespaces:claim` permission on that
registry — administrators only, unless the operator opened it — and is refused
when:

| Refusal | Why |
| --- | --- |
| `422`, a proxy registry | an organisation owns what is published here, so the registry must be `local` or `hybrid` |
| `409`, overlaps another organisation | another organisation owns this prefix or one inside or around it, on the ecosystem's segment boundaries (`@acme` and `@acme/tools` overlap, `@acme` and `@acmex` do not); the answer names the other organisation only if you can see its page |
| `409`, packages owned outside the organisation | a package already under the prefix has an owner who is not a member; the answer names the packages, and only an administrator may attach over them |
| `409`, sealed | the operator sealed this namespace |

Attaching removes the per-package owners under the prefix — every one of them is
a member by then — and from then on the organisation is the owner:
`cargo owner --add` and `--remove` answer `409` with the organisation page's
address.

**Detach** gives the prefix up. An owner may detach a namespace that holds no
package; once one does, only an administrator may, because a detached package
has no owner left and anyone allowed to publish in the registry could then
publish its next version. The packages stay; the organisation's roles stop
applying to them.

A namespace marked **sealed by operator** or **roles disabled by operator** is
still the organisation's, and only its maintainers and owners still write
there, but the roles grant nothing on it: what anyone may do there comes from
the configuration alone. **Setup** shows the client snippet for the registry.

```bash
batlehub-cli org namespace list   acme
batlehub-cli org namespace attach acme npm-local @acme
batlehub-cli org namespace detach acme npm-local @acme
```

An organisation holds at most 100 namespaces.

## Packages and visibility {#visibility}

The **Packages** tab lists the packages under the organisation's namespaces
that you may see, filtered by registry. A maintainer or an owner gets
**Upload**, which publishes a file from the browser to a local or hybrid
registry:

| Registry type | File | You also give |
| --- | --- | --- |
| RubyGems | `.gem` | — |
| Composer | `.zip` | — (read from its `composer.json`) |
| OpenVSX / VS Code Marketplace | `.vsix` | the extension id (`publisher.name`) and version |
| Go modules | `.zip` in the `go mod zip` layout (`{module}@{version}/…`) | the module path and version |
| deb | `.deb` | the distribution and component (`main` by default) |
| rpm | `.rpm` | — |

Every other kind shows its client's commands instead; see
[Publishing packages](/use/publishing).

A package's visibility is one of four values, widest first:

| Value | Shown as | Who can download |
| --- | --- | --- |
| `public` | Public | anyone, anonymous included |
| `internal` | Internal | anyone signed in |
| `team` | Organisation | the members of the organisation that owns the namespace, in any role |
| `private` | Private | only the grants written on the package itself |

A non-member asking for an `Organisation` package gets `403`. Outside every
attached namespace `team` would reach nobody but administrators, so setting it
there is refused with `422`.

**Settings → Default visibility for new packages** is written onto a package
when its first version is published; changing it later leaves existing packages
alone. The operator may allow less than all four values on a namespace: the
wider ones are disabled in the picker, and a wider value sent through the API
is a `422` naming the limit. When both set one, the narrower of the operator's
and the organisation's applies. **Apply to existing packages** then rewrites the
packages under the organisation's namespaces to the saved default, without ever
widening a package that is already narrower.

In the Packages tab, an owner changes one package's visibility from its row; a
value wider than the operator allows is refused and the row keeps the old one.
Other members see the value only. The CLI does the same:

```bash
batlehub-cli org edit acme --default-visibility internal   # public, internal, org, private, or none
batlehub-cli visibility set npm-local/@acme/ui team
```

## Settings and deleting {#settings}

**Settings** (owners and administrators) edits the name, the description and
the default visibility, and shows what the operator set on each namespace.
**Delete organisation** is offered once every namespace is detached; its slug
stays taken.

```bash
batlehub-cli org edit   acme --name "Acme Front-end"
batlehub-cli org delete acme
```

## After the upgrade: migrated namespace claims {#migrated}

Before organisations, an administrator *claimed* a prefix for an
identity-provider group. The upgrade turned every claim into an organisation:

- one organisation per group, its claims as its namespaces, marked **migrated**;
- the group as its `maintainer`, marked **migrated, role not yet confirmed**;
- **no owner**: the upgrade cannot tell who leads the team.

Until its role is confirmed, the group keeps exactly what the claim gave it: its
members pass the organisation's write check and publish wherever a grant
already let them, and they can read `Organisation` packages, but the
`maintainer` role grants them none of its own permissions. An owner or an
administrator confirms it with **Confirm role** on the Members tab, or by
setting the role again — the same one or another:

```bash
batlehub-cli org member add acme group:oidc:acme-dev --role maintainer
```

The packages under a migrated claim also keep their per-package owners until
someone hands them to the organisation. Administrators do both from
**Administration → Organisations** (`/admin/access/organisations`), which lists
every organisation and says how many have no owner: **Add owner** opens the
Members tab, and **Hand to the org** removes the package owners left under its
namespaces. An owner may hand over too, with `batlehub-cli org handover acme`,
when every remaining package owner is a member; otherwise the answer is `409`.
`batlehub-cli org list --all` is the same worklist, with `owners` at `0`. An
administrator may also rename a migrated organisation's slug, once, while it has
no owner (`batlehub-cli org edit <slug> --rename <new-slug>`).

The old **Team Namespace** page (`/my-namespace`, `/me/namespace`) now opens
`/me/orgs`. `batlehub-cli me namespaces` and `namespace list|claim|remove` still
answer for one more minor release, print a deprecation warning, and act on
organisations.

## Command reference {#cli}

Every `org` command, with its flags, is in the
[CLI reference](/use/cli#organisations).
