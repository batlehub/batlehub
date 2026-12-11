---
reference: true
---

# RFC 0055 — Caffeine pack registry

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Implemented — phases 1 to 3 built 2026-12-08 → 2026-12-09, phase 4 2026-12-10 (§18) |
| Short       | Caffeine packs                                                |
| Settles     | A registry kind for caffeine packs: versions with dependencies, search, publish, import from a forge, and a policy on direct git |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-12-08                                                    |
| Supersedes  | —                                                             |
| Depends on  | RFC 0015 (grants), RFC 0016 (tombstones, retention), RFC 0018 (first-sight holds), RFC 0019 (forge refs), RFC 0051 (allowlists) |
| Risk        | high — §7 (a new write surface whose content runs on clients, and an import that spends the operator's forge credential) |
| Touches     | `crates/core` (`entities/registry_kind.rs`, `services/local_registry/eco_caffeine.rs`, `services/local_registry/publish.rs` validation hook, `services/caffeine/` for policy and import, `ports/` a `PackArchiver` port, a migration for `yank_reason`), `crates/adapters` (`registry/caffeine/` archive reader and repacker behind `registry-caffeine`, `sbom/extractor` README from `.tar.zst`), `crates/config` (`schema/mod.rs`, `schema/registry.rs`, `schema/warnings.rs`), `crates/web` (`handlers/proxy/caffeine.rs`, `handlers/back_office/ops/caffeine_import.rs`, `handlers/security.rs`, `lib.rs` `kind_scope`, `openapi.rs`, `tests/registry_kind_coverage.rs`, `tests/air_gap.rs`, `tests/soak_kind_coverage.rs`, `tests/authz_matrix.rs`, `tests/caffeine.rs`), `server/src/builders.rs`, `cli` (`caffeine import`, `coverage.rs`), `ui` (`config/registryTypes.ts`, `openapi.json`, locales), `fuzz/` (`validate_pack`, repack), `tests/heavy` (`caffeine.sh`, `closed_world.sh`, `authz.sh`, their configs), `.github/workflows/test.yaml`, docs (`registries/caffeine.md` and its French twin, `registries/index.md`, `internal/authorization-matrix.md`, generated schema, endpoint, listing, README and CLI tables, config generator) |

---

## 1. Summary

[caffeine](https://github.com/getcaffeine/caffeine) runs AI-agent pipelines
from *packs*: folders of pipelines, prompts, checks and skills. Its RFC 0001
[R1] gives packs dependencies, a lock file and a client for a team hub. This
RFC is that hub: a new registry kind, `caffeine`, local only, that holds packs
as immutable versions of one `.tar.zst` each, and serves what the caffeine
client needs and nothing else:

- each version's **metadata** — SHA-256, size, the packs it requires,
  description, keywords, yanked state with its reason, and provenance — so the
  client resolves a whole dependency tree without downloading an archive;
- **search** over name, description and keywords;
- **publish** by one `PUT`, through the shared publish gate (grants, quota,
  tombstone, signing, first-sight hold) and a pack validation run inside it;
- **import** of a pack from a git forge the instance already proxies (GitHub,
  GitLab, Forgejo), at a tag or branch resolved to a commit, through that forge
  registry's own grants and allowlist, keeping the provenance;
- a **policy** telling caffeine clients whether they may still fetch packs
  straight from git, so a team can route every pack through review here.

Nothing changes for any other kind. There is no public instance: a team runs
its own and points caffeine's `packs.hub` at it.

### Before / after

```text
# today — packs live on forges; nothing here knows them
$ caffeine pack add https://github.com/acme/notify      # HEAD of a repo, from anywhere

# with this RFC
[[registries]]
name = "caffeine-packs"
type = "caffeine"
mode = "local"
[registries.caffeine]
direct_git   = "deny"               # caffeine clients must install from here
import_from  = ["github"]           # forge registries an import may read
import_repos = ["acme/*"]           # repos of those forges an import may read

$ batlehub-cli caffeine import caffeine-packs --from github acme/notify --ref v2.1.0
imported notify 2.1.0 from https://github.com/acme/notify @ 9d01b7c4 (sha256 9b1d04c2…)

$ caffeine pack add hub:notify@2.1.0                    # the client, caffeine RFC 0001
```

```mermaid
flowchart LR
    subgraph T["today"]
        C1["caffeine"] --> F1["any git forge"]
    end
    subgraph W["with this RFC"]
        C2["caffeine"] -- "metadata, archive, policy" --> R["caffeine registry"]
        A["author: PUT"] --> G["shared publish gate<br/>+ pack validation hook"]:::new --> R
        I["admin: import"] --> FR["forge registry<br/>grants + allowlist + import_repos"]:::new --> G
        C2 -. "direct git: refused<br/>when direct_git = deny" .-> F2["forge"]:::refused
    end
    classDef new stroke-width:3px
    classDef refused stroke-dasharray:4 4
```

The newly trusted path is the import: bytes from a forge become a version
here, and only after the forge registry's own read checks and through the same
gate a `PUT` crosses.

---

## 2. Motivation

1. **caffeine has nowhere to resolve a tree.** Caffeine RFC 0001 resolves
   dependencies client-side; to do it without downloading every archive it needs
   each version's `requires`, SHA-256 and size in one small document [R1 §4.2].
   No kind here serves a pack's dependencies: `generic` would only list files
   [R2], and it is proxy-only in the code today (`handlers/proxy/generic.rs:22`:
   "There is no local hosting, publishing, or signing") [R3].
2. **A team has no gate in front of packs.** A pack runs prompts and scripts
   with the user's tools and accounts [R1 §7]. Today the only control is
   reading a forge repo by hand; publish grants, immutable versions, yanks and
   import from reviewed repos apply to every artifact here except these. (The
   RFC 0018 scanners do not read pack content; §7.1 T12 says what a hold does
   and does not give.)
3. **A team cannot stop direct installs from forges.** Without a statement
   from the hub, caffeine has nothing to honour; the decision has to live where
   the team's other supply-chain decisions live.
4. **Packs that live on a forge need a way in.** RFC 0021 imports *release
   assets* into registries [R5]; a pack is a folder of a repo at a ref, not a
   release asset, so it has no import path.
5. **Packs cannot be found.** The caffeine client has `pack search` [R1 §15
   r6]; no registry here answers it.

### 2.P Personas and journeys

Personas from `docs/contributing/personas.md`; none is added.

| Persona | Context | Uses it for | How (client, surface) | Frequency |
| --- | --- | --- | --- | --- |
| P1 Developer | laptop with caffeine | search, install and publish packs | `caffeine pack search/add/publish` (caffeine RFC 0001), `packs.hub`, a token from `batlehub-cli auth token` in `CAFFEINE_HUB_TOKEN` | installs rarely, runs daily |
| P2 CI runner | scheduler or CI | reinstall the locked packs; publish on tag | `caffeine pack install --lock`, `caffeine pack publish` with a token | every run / every release |
| P3 Operator | deploys the instance | declare the registry, set the git policy | `config.toml`, Helm values | once |
| P4 Namespace admin | owns the team's namespace | grant publish, import packs from forges, yank | grants (RFC 0015), `batlehub-cli caffeine import`, the admin API | weekly |
| P5 Security officer | decides what may enter | restrict imports, require signing, forbid direct git | `import_repos`, the forge registry's allowlist, signing policy, `[security]`, `direct_git` | on each incident |
| P6 Air-gapped consumer | an instance with no route out | install packs carried across | `caffeine pack publish` (or `curl -T`) of a `.tar.zst` exported outside, then `pack add hub:…` inside | per transfer |
| P7 Upstream registry | a forge registry already proxied (`github`, `gitlab`, `forgejo` kinds) | source of imports | RFC 0019 ref resolution and source tarballs [R6] | each import |

**P1 — install a pack and its dependencies**

```mermaid
flowchart LR
    A["caffeine pack add hub:site-care@1.4.0"] --> C["GET -/packs/site-care/1.4.0<br/>requires notify 2.1.0"]:::new
    C --> D["GET -/packs/notify/2.1.0"]:::new
    D --> E["one question to P1"] --> F["GET the two archives"]
    classDef new stroke-width:3px
```

The metadata reads are new; they let the client show the whole tree before any
archive moves. caffeine reads `-/policy` only before touching a git source
[R1 §4.2], so a hub-only install does not.

**P2 — publish on tag, then install in the next job**

```mermaid
flowchart LR
    A["tag v1.4.0"] --> B["caffeine pack publish"] --> C["PUT site-care/1.4.0/…tar.zst"]:::new
    C --> D{"gate + pack validation"}
    D -->|ok| E["held SCAN_PENDING<br/>(only with [security])"] --> F["served"]
    D -->|refused| X["4xx with the reason"]:::refused
    classDef new stroke-width:3px
    classDef refused stroke-dasharray:4 4
```

**P4 — import a pack from a forge**

```mermaid
flowchart LR
    A["caffeine import --from github acme/notify --ref v2.1.0"]:::new --> R{"publish on notify?<br/>source:read on github/acme/notify?<br/>import_repos?"}:::new
    R -->|no| X["403/404, no forge request"]:::refused
    R -->|yes| B["resolve tag → commit (RFC 0019)"]
    B --> C["source tarball of the commit,<br/>through the github registry"] --> D["repack subdir as .tar.zst"]:::new
    D --> E["same gate as a PUT,<br/>provenance recorded"] --> F["notify 2.1.0"]
    classDef new stroke-width:3px
    classDef refused stroke-dasharray:4 4
```

**P3 / P5 — forbid direct git**: first import every git pack the team uses and
have users re-add them as `hub:` sources and commit their new lock; then set
`direct_git = "deny"`. From then on caffeine refuses git sources, including git
entries of existing locks (caffeine RFC 0001 §4.2), so doing it in the other
order turns CI red. The docs page carries this order.

**P6 — air gap**: outside, `caffeine pack publish` to an outer instance (or
any `.tar.zst` built from the repo); carried across; inside, the same `PUT`.
Import is not available inside: it needs a forge (§6.7).

---

## 3. Goals / non-goals

**Goals**

- A `caffeine` registry kind, local only, whose versions are immutable packs
  with metadata enough to resolve a dependency tree.
- Publish and import both cross the shared publish gate with one pack
  validation run inside it, so no route lets an unchecked pack in.
- Import reads a forge only where the caller could read it through that forge
  registry, and only from repos the registry lists.
- Search over the registry's visible packs.
- A policy document caffeine clients read to know whether direct git is
  allowed.
- An OpenAPI description (utoipa) of every route, which caffeine's client is
  tested against [R1 §14].

**Non-goals**

- **Proxy or hybrid mode**: there is no upstream pack registry to mirror.
- **Proxying the git protocol**: a future RFC; until then, packs on a forge come
  in through import.
- **Server-side dependency resolution**: the client resolves (it must handle git
  dependencies too) [R1 §15 r18]; the server only checks, at publish, that a
  version's dependencies are held here.
- **Reviewing pack content**: validation checks structure, not behaviour; no
  scanner reads prompts or scripts (§7.1 T12). The review is the people who
  grant publish and choose `import_repos`.
- **Scheduled imports** like `[[release_imports]]` [R5]: an import is a
  deliberate act by P4; a schedule would turn a moving branch into silent new
  versions.
- **Enforcing the git policy on the network**: the policy is advice a
  cooperative client honours; egress filtering is the barrier, and the docs say
  so.
- **A web UI page per pack**: the Explorer lists the registry like any local
  kind; a richer view waits for a request.

---

## 4. User-facing design

### 4.1 Configuration

```toml
[[registries]]
name = "caffeine-packs"
type = "caffeine"
mode = "local"                    # required: the default mode, proxy, is refused

[registries.rbac]
anonymous = ["releases:read", "releases:list"]   # or none, and tokens

[registries.caffeine]
direct_git        = "deny"        # "allow" (default) or "deny"
allowed_git_hosts = []            # with "allow": hosts clients may fetch from; empty = any
import_from       = ["github"]    # forge registries (github, gitlab, forgejo kinds) imports may read
import_repos      = ["acme/*"]    # repos of those forges imports may read; empty = no import
```

- **`[registries.caffeine]` absent** = `direct_git = "allow"`, no host list, no
  import. `allow` is the default because the policy restricts *clients*, and an
  instance that never mentioned it must not start refusing its users' git
  installs on upgrade; it is a statement, not a control (§7.2, §15 r12).
- **`allowed_git_hosts` empty** means any host; absent means the same. With
  `direct_git = "deny"` it is refused as meaningless (§4.4). The name is the
  one caffeine reads (R1 is amended to match).
- **`import_from` or `import_repos` absent or empty**: import is off; the
  import route answers `404` for this registry, as RFC 0021's route does when
  no import is configured [R5]. Both lists closed by default: an operator opts
  each forge and each repo pattern in.
- **Immutability** comes from the row store every row-based kind uses: a
  second publish of a held version is refused before any overwrite grant is
  consulted (`publish.rs:166-172`, `postgres.rs:167-171`) [R9]. The kind sets
  no `artifact_key`, which is what keeps it so, and a test pins it (§14). The
  namespace `immutable` flag has nothing to add here.
- Rights are the existing verbs (§4.5); no new verb.

### 4.2 The protocol

Under `/proxy/{registry}/caffeine/`, the `-/…` routes registered before the
coordinate routes, and the name `-` refused at publish:

| Method and path | Meaning | Action |
| --- | --- | --- |
| `GET -/policy` | `{ "direct_git": "allow" \| "deny", "allowed_git_hosts": [..] }` | `releases:list` |
| `GET -/search?q=…&limit=…` | at most `limit` (1–50, default 50) packs matching every word (at most 10 words of at most 64 characters; more is `400`) in name, description or keywords | `releases:list` |
| `GET -/packs/{name}` | `{ name, latest, versions: [{ version, yanked, published_at }] }`, newest first; `latest` is `null` when no version qualifies | `releases:list` |
| `GET -/packs/{name}/{version}` | the version's metadata (below), also for a yanked version | `releases:list` |
| `GET {name}/{version}/{name}-{version}.tar.zst` | the archive | `releases:read` |
| `PUT {name}/{version}/{name}-{version}.tar.zst` | publish | `releases:publish` |

and under the admin API:

| Method and path | Meaning | Action |
| --- | --- | --- |
| `POST /api/v1/admin/registries/{registry}/caffeine/import` | import `{ from, repo, ref, subdir?, name }` | `releases:publish` on `name` here, and `source:read` on `{repo}` in the `from` registry |

Yank, unyank, deprecate, unlist and delete are the existing admin routes and
`batlehub-cli package …` commands [R7]; yank gains an optional reason (§15
r18).

A version's metadata:

```json
{
  "name": "notify",
  "version": "2.1.0",
  "sha256": "9b1d04c2…",
  "size": 17002,
  "description": "Posts run results to a channel",
  "keywords": ["chat", "notify"],
  "requires": { "fmt": { "hub": "fmt", "version": "0.4.0" } },
  "yanked": false,
  "yank_reason": null,
  "quarantine": null,
  "provenance": { "kind": "import", "from": "github", "url": "https://github.com/acme/notify",
                  "ref": "v2.1.0", "commit": "9d01b7c4…", "subdir": null },
  "publisher": "alice",
  "published_at": "2026-12-08T10:12:00Z"
}
```

The numbers are illustrative (R1's largest measured pack is 17 002 B as
`.tar.zst` [R1 R28]). `provenance.url` is the forge repo's web URL, which is
what caffeine shows [R1 §4.2]; `from` is the registry name, for audit.
`provenance` is `{ "kind": "publish" }` for a `PUT`. Every field is always
present; a field the client does not know is ignored by it [R1 §6.1].

### 4.3 Behaviour rules

- **Coordinates**: `name` is one segment, `validate_package_name`, not `-`;
  `version` is semver (§15 r22), ordered by `version_order::newest_first`
  [R17]; the file name must be exactly `{name}-{version}.tar.zst`. The storage
  key is the shared `publish()`'s `artifact_storage_key`,
  `local:{registry}/{name}/{version}` with no file name, as for Helm, so
  `stores_files_under_version` answers `false` for the kind (§18).
- **`latest`**: `best_latest` [R17] over held versions that are not yanked,
  unlisted, blocked by a rule, or held by a verdict; a pre-release is never
  `latest` while a release exists; `null` when none qualifies.
- **Yanked** versions keep answering `-/packs/{name}/{version}` with
  `yanked: true` and the reason, and keep serving their archive, so a lock that
  pins one still installs [R1 §15 r13]; never `latest`, never in search.
  **Unlisted**: the same for reads by coordinate, absent from `-/packs/{name}`
  and search. **Blocked by a rule** (RFC 0018 `package_statuses`, blocking
  rules): absent from lists and search, refused by coordinate as for every kind.
  **Deleted**: `404`, coordinate burned (RFC 0016 tombstone).
- **Held by a verdict** (RFC 0018), which only happens on a registry with
  `[security]` [R4]: metadata carries `"quarantine": { "reason": … }`; the
  archive gets the kind's hold answer (§15 r19); never `latest` nor in search.
  The list and search filters read verdicts and **fail closed**: a verdict
  store error hides the version rather than showing it.
- **Search** matches each word, case-insensitively, as a substring of name,
  description or a keyword, over visible versions only (each candidate through
  the visibility check of `load_visible_versions_in` [R8]); ordered exact-name
  first, then by name; each row is `{ name, description, latest, publisher }`.
  It reads at most 2 000 candidate names per request and propagates storage
  errors as `503`, never as an empty list.
- **Policy** is read from config on each request; it carries no secret and the
  same rights as listing (§15 r13).
- **Publish** (`PUT`), in order: the handler refuses a body above 16 MiB while
  reading it; then the shared `publish()` [R9]: rights and grants, quota
  reservation, then the **validation hook** (§4.4, §6.1), which on refusal
  revokes the reservation as `publish()` already does for its own early
  failures; then the shared transaction with the metadata of §4.2 as
  `index_metadata`; then first-sight. No decompression happens for a caller
  without the grant.
- **A second publish of a held version** with the same SHA-256 answers `200`
  with the stored metadata; with a different one, `409` (§15 r20). A version
  whose earlier publish is still pending (a crash mid-publish leaves the row
  pending for up to 15 minutes [R9]) answers `409` with "publish in progress,
  retry after …", not the immutability message.
- **`requires` holds at publish time**: a dependency can later be yanked
  (still installable) or deleted (§15 r21); caffeine then reports the `404` on
  install [R1 §4.2].
- **Import**:
  1. `from` must be in `import_from`; `repo` must match `import_repos` and be
     exactly `owner/repo` (GitLab: its group path grammar); `ref`, `subdir` and
     each of its segments pass `validate_path_safe`. Otherwise `400`/`404`,
     nothing sent.
  2. Rights before any forge request: `releases:publish` on `name` here, then
     the `from` registry's own funnel as the caller —
     `authorize_grants_public` with `source:read` on `{repo}` and
     `judge_name_in` (its RFC 0051 allowlist) [R18]. The forge credential is
     never spent for a caller who could not read the repo through that
     registry.
  3. `ref` must name a tag or a branch; a bare SHA is refused, and so is a name
     that is both a tag and a branch, as caffeine refuses it [R1 §4.2] (§15
     r16). It is resolved to a commit by `forge_refs::resolve_ref` [R6], which records
     the resolution.
  4. The source tarball of **that commit** is fetched through the `from`
     registry's client (its credential, trusted origins, SSRF guard on
     redirects [R5]): GitHub and Forgejo `{base}/{repo}/archive/{commit}.tar.gz`,
     GitLab `repository/archive.tar.gz?sha={commit}`. The import caps it at 64 MiB
     compressed and 256 MiB / 20 000 entries decompressed, counted while
     streaming, with a 2-minute total deadline (`504`, nothing stored).
  5. Entries outside `subdir` are skipped unread. Under it, anything but a
     regular file or a directory, a duplicate path after normalisation, or two
     paths equal case-insensitively, refuses the import. pax and GNU long
     names are honoured; the pax global header and the top folder
     (`owner-repo-sha/`) are dropped.
  6. The folder is repacked as `.tar.zst` **deterministically** (entries
     sorted, mtime 0, uid/gid 0, mode 0644/0755), so the same commit gives the
     same SHA-256.
  7. `name` must equal the packed `pack.yaml`'s `name`; the version is that
     file's `version` (required). The result then crosses exactly the publish
     path above, with `provenance` set and the caller as publisher.
- **Concurrency**: no lock is claimed. Two imports of the same version race to
  the row store's uniqueness (`uq_local_package`), and the loser gets the
  identical-SHA `200` or the `409`; forge requests draw on the shared
  `PgRateLimitBudget` [R6]. Each replica runs at most 4 imports at once (a
  semaphore; the rest `429` with `Retry-After`).
- **Uninteresting cases**: a registry with no `[registries.caffeine]` serves
  everything but import, with `direct_git = "allow"`; a `GET` of a coordinate
  never published is `404`; an empty search is `200` with `[]`.

### 4.4 Validation

Pack validation, on publish and import, reading the `.tar.zst` as a stream:

| Condition | Answer | Rationale |
| --- | --- | --- |
| not a zstd-compressed tar | `400` | the format caffeine reads [R1 §15 r5] |
| an entry that is not a regular file or a directory, whose path is absolute or has a `..` segment, or a duplicate path | `400` | links, devices, traversal and last-wins duplicates escape or fool a client's unpack |
| above 16 MiB compressed, 64 MiB unpacked or 5 000 entries (counted while reading) | `413` | caffeine's own caps [R1 §15 r14] |
| no `pack.yaml` at the root, one above 64 KiB, or one that does not parse as the typed `PackFile` | `400` | metadata comes from it |
| `pack.yaml` `name` or `version` differs from the coordinate | `400` | the coordinate is the pack |
| no `pipelines/` folder with at least one `.yaml`/`.yml` | `400` | not a pack, as caffeine refuses [R1 §4.3] |
| a `requires` entry that is not `{ hub, version }` (a git source, a path) | `400`, listing them | a hub version must install from the hub alone [R1 §15 r22] |
| a `requires` entry whose `hub@version` is not held here **or not visible to the caller** | `400`, listing them with the same text for both | the tree would not install; one answer for absent and hidden, so the check is no oracle |

Registry config, at startup (errors, the instance refuses to start):

| Condition | Message | Rationale |
| --- | --- | --- |
| `type = "caffeine"` with `mode` other than `local` (including no `mode`, whose default is `proxy`) | `registry 'caffeine-packs': mode proxy is not supported for caffeine registries` | the wording of the existing mode errors [R13]; nothing to mirror |
| `upstreams` or `path_allow` on a `caffeine` registry | `registry 'caffeine-packs': caffeine registries have no upstream` | nothing for them to govern |
| `import_from` naming an unknown registry or one not of a forge kind | `registry 'caffeine-packs': import_from 'x' is not a github, gitlab or forgejo registry` | an import must go through a forge registry's guards |
| `allowed_git_hosts` with `direct_git = "deny"` | `registry 'caffeine-packs': allowed_git_hosts has no effect with direct_git = "deny"` | contradictory |

Warnings, computed in `schema/mod.rs` with their codes in `schema/warnings.rs`
(`code`, `path`, message [R13]), shown at startup and on the admin config page:

| Code | When |
| --- | --- |
| `caffeine.git-open-with-imports` | `direct_git = "allow"` with an empty host list on a registry that imports: clients may bypass the imports |
| `caffeine.no-security` | a `caffeine` registry without `[security]`: published packs are served with no first-sight hold |

### 4.5 API surface

Every route of §4.2, each with `#[utoipa::path]`, in `collect_routes` [R10]
through `kind_scope(cfg, &[K::Caffeine], …)`; `task dump-spec` regenerates
`ui/openapi.json` and the HeyApi client. The spec is the contract caffeine's
client is tested against.

| Route | Auth | Who may call | Limit |
| --- | --- | --- | --- |
| reads (`-/…`, archive) | token or anonymous per `rbac` | `releases:list` / `releases:read` | the instance's rate limits; search 50 rows, 2 000 candidates |
| `PUT` | token | `releases:publish` on the name | 16 MiB body; quota |
| import | token | `releases:publish` on the name, `source:read` on the repo in the `from` registry, `import_repos` | 4 per replica; 64 MiB download; 2 minutes; the forge's shared rate budget |

### 4.6 Mocks

`batlehub-cli` prints errors as its other commands do: `error: <message>`,
then `  code: …` and `hint: …` lines when the server sends them, and exits with
its status mapping (`403`→4, `404`→5, `409`→6) [R19].

**Import (P4)**

```text
$ batlehub-cli caffeine import caffeine-packs --from github acme/notify --ref v2.1.0
imported notify 2.1.0 from https://github.com/acme/notify @ 9d01b7c4 (sha256 9b1d04c2…)
  held: SCAN_PENDING
hint: batlehub-cli wait caffeine-packs/notify@2.1.0

$ batlehub-cli caffeine import caffeine-packs --from github acme/site-care --ref v1.4.0
error: site-care 1.4.0 requires packs this registry does not hold or you cannot see:
  tools (git: https://github.com/acme/caffeine-tools @ v0.3.0) — a hub version can only require hub packs
hint: import tools first
exit 1

$ batlehub-cli caffeine import caffeine-packs --from github acme/notify --ref v2.1.0   # same commit again
imported notify 2.1.0: already held with the same sha256 9b1d04c2…

$ batlehub-cli caffeine import caffeine-packs --from github acme/notify --ref v2.1.0   # tag moved
error: notify 2.1.0 is already held with another sha256; versions are immutable: release a new version
exit 6

$ batlehub-cli caffeine import caffeine-packs --from github acme/notify --ref v9
error: github: acme/notify has no tag or branch 'v9'
exit 5

$ batlehub-cli caffeine import caffeine-packs --from github acme/notify --ref main --subdir packs/notify
error: pack.yaml in packs/notify is named 'notifier', not 'notify'
hint: pass --name notifier
exit 1

$ batlehub-cli caffeine import caffeine-packs --from github evil/thing --ref v1
error: caffeine-packs does not import from github:evil/thing (import_repos = ["acme/*"])
exit 5

$ batlehub-cli caffeine import caffeine-packs --from gitlab acme/notify --ref v2.1.0
error: caffeine-packs does not import from gitlab (import_from = ["github"])
exit 5

$ batlehub-cli caffeine import caffeine-packs --from github acme/notify --ref v2.1.0   # token without the grant
error: releases:publish on notify is required; nothing was fetched from github
exit 4

$ batlehub-cli caffeine import caffeine-packs --from github acme/notify --ref v2.1.0   # forge down
error: github did not answer (502); nothing was stored
exit 1
```

Decides: every refusal says what was not done (no fetch, nothing stored); a
missing dependency lists them all with their source so P4 knows the order of
imports; a repeat of the same commit is a success, not an error.

**Publish (P2) refusal as caffeine shows it**

```text
$ caffeine pack publish
error: the hub refused site-care 1.4.0 (400): pack.yaml version 1.4.1 does not match the coordinate 1.4.0
```

**Policy**

```text
$ curl -s https://batlehub.example.com/proxy/caffeine-packs/caffeine/-/policy
{"direct_git":"deny","allowed_git_hosts":[]}

$ curl -s https://batlehub.example.com/proxy/team-packs/caffeine/-/policy
{"direct_git":"allow","allowed_git_hosts":["github.com","git.acme.internal"]}
```

**Versions and metadata**

```text
$ curl -s …/caffeine/-/packs/notify
{"name":"notify","latest":"2.1.1","versions":[{"version":"2.1.1","yanked":false,"published_at":"…"},
 {"version":"2.1.0","yanked":true,"published_at":"…"}]}

$ curl -s …/caffeine/-/packs/notify/2.1.0 | jq '{yanked, yank_reason, quarantine}'
{"yanked":true,"yank_reason":"posts to the wrong channel, use 2.1.1","quarantine":null}

$ curl -s …/caffeine/-/packs/draft          # every version yanked
{"name":"draft","latest":null,"versions":[{"version":"0.1.0","yanked":true,"published_at":"…"}]}
```

**Search, empty and nominal**

```text
$ curl -s "…/caffeine/-/search?q=links"
[{"name":"site-care","description":"Keeps a static site healthy, checks links","latest":"1.4.0","publisher":"acme-web"}]

$ curl -s "…/caffeine/-/search?q=zzz"
[]
```

**Startup (P3)**

```text
error: registry 'caffeine-packs': mode proxy is not supported for caffeine registries
warning[caffeine.no-security]: registries[3] (caffeine-packs): published packs are served with no first-sight hold; add [registries.security]
warning[caffeine.git-open-with-imports]: registries[3] (caffeine-packs): imports are configured but clients may still install from any git host
```

The Explorer lists the registry like other local kinds; no new screen.

---

## 5. Architecture

### 5.1 One gate for two entrances

```mermaid
flowchart TD
    P["PUT archive<br/>(16 MiB body cap)"] --> A["publish(): authorize_write,<br/>enforce_publish_policy (quota)"]
    I["import request"] --> IA["publish on name;<br/>source:read + allowlist via the forge registry;<br/>import_from, import_repos"] --> IR["resolve_ref:<br/>tag/branch → commit"] --> FT["fetch tarball,<br/>streamed caps"] --> RP["repack subdir,<br/>deterministic .tar.zst"] --> A
    A --> V{"validation hook<br/>(PackArchiver::validate)"}
    V -->|refused| X["revoke quota, 4xx,<br/>nothing stored"]:::refused
    V -->|ok| T["execute_publish_transaction<br/>index_metadata = pack metadata"]
    T --> Q["first_sight_after_publish<br/>(with [security])"]
    classDef refused stroke-dasharray:4 4
```

**Invariant**: both entrances call the same `publish()` with the same hook, as
the caller; so nothing an import stores could not have been `PUT` by that
caller, and nothing is decompressed for a caller who could not publish the
name.

### 5.2 Reads

```mermaid
sequenceDiagram
    participant C as caffeine
    participant H as caffeine handlers
    participant S as LocalRegistryService
    C->>H: GET -/packs/notify/2.1.0
    H->>S: authorize_listing, load visible version, verdict
    S-->>H: row + index_metadata (+ hold)
    H-->>C: metadata (yanked, yank_reason, quarantine)
    C->>H: GET notify/2.1.0/notify-2.1.0.tar.zst
    H->>S: authorize read, verdict check (RFC 0018)
    S-->>C: bytes, or the hold answer
```

The metadata is rendered from the version row and its `index_metadata`; it is
never derived from the archive at read time.

---

## 6. Detailed design

### 6.1 `crates/core`

- `entities/registry_kind.rs`: `RegistryKind::Caffeine` (`"caffeine"`), in
  `ALL` and `as_str` [R11]; `supports_local_mode` true and a new
  `supports_proxy_mode` false (the reverse predicate does not exist today; the
  `local_mode_support` table test gains it); and an answer in every
  per-kind dispatch: `listing_filter`, `readme_support` (the archive's
  `README.md`), `fetchable_by_version`, `install_actions` (`releases:list` and
  `releases:read`: the `-/packs/…` reads an install starts with are list routes), `has_package_names` (true),
  `upstream_detail` (none), `owner_verbs`, `warm_artifact` (none),
  `blocking::strip` with its `FILTERED_ELSEWHERE` entry, and
  `lifecycle::stores_files_under_version` (false, §4.3). `listing_synthesis::render`
  ends in `_ => None`, so its caffeine arm is listed here to be written, not
  found by a red test [R20].
- `ports/`: a `PackArchiver` port (`validate(bytes, coordinate) -> PackMeta`,
  `repack(tarball_stream, subdir, caps) -> bytes`) so core stays codec-free;
  core has `tar` and `serde-saphyr` but no `zstd` or `flate2` [R12].
- `services/local_registry/publish.rs`: `PublishRequest` gains an optional
  validator (`Option<Arc<dyn PublishValidator>>`), called in `publish()`
  between `enforce_publish_policy_resolved` and `execute_publish_transaction`;
  a refusal revokes the quota reservation through the existing
  `revoke_quota` path [R9]. Kinds that set none are unchanged.
- `services/local_registry/eco_caffeine.rs`: the pack metadata into
  `index_metadata`; `check_requires` through the caller's visibility; the
  caffeine listing and search, written like `get_helm_index` in
  `eco_helm.rs`, walking visible versions (`load_visible_versions_in` is
  `pub(super)`, so it is called from here) and filtering on `index_metadata`
  and verdicts. `search_local` is not reused: it matches the name only,
  returns no description, truncates before filtering and turns storage errors
  into `[]` [R8].
- `services/caffeine/import.rs`: `CaffeineImportService::import` — the checks
  of §4.3 import 1–2 (calling `authz::authorize_grants_public` and
  `judge_name_in` against the `from` registry's policy [R18]), then
  `forge_refs::resolve_ref` [R6], the fetch, `PackArchiver::repack`, then
  `LocalRegistryService::publish` with provenance; a per-replica semaphore of 4.
- A migration adding a nullable `yank_reason` to the version row, and
  `yank()` taking an optional reason [R7] (§15 r18).

### 6.2 `crates/config`

- `schema/registry.rs`: `RegistryConfig.caffeine: Option<CaffeineConfig {
  direct_git, allowed_git_hosts, import_from, import_repos }>`.
- `schema/mod.rs`: `validate_registry_mode` refuses proxy and hybrid when
  `!supports_proxy_mode` [R13]; `validate_registry_upstreams` refuses
  `upstreams`/`path_allow`; `import_from` is checked against the declared
  registries and their kinds; the two warnings of §4.4.
- `schema/warnings.rs`: their codes.

### 6.3 `crates/adapters`

- `registry/caffeine/`: the `PackArchiver` implementation (zstd tar reader,
  gzip source-tarball reader with the caps and entry rules of §4.3–§4.4,
  deterministic repacker), behind `registry-caffeine = ["dep:zstd", "dep:tar",
  "dep:flate2"]`, the house pattern of `registry/helm/archive.rs` [R15]. No new
  crate: all four are in the tree [R12][R14].
- `sbom/extractor`: a README extractor for `.tar.zst` and its
  `README_EXTRACTION_TYPES` entry, which `readme_support_matches_the_extractors`
  requires once `readme_support` says yes [R20].

### 6.4 `crates/web`

- `handlers/proxy/caffeine.rs`: the six routes of §4.2 in a
  `kind_scope(cfg, &[K::Caffeine], …)` [R10], `-/…` routes first; reads
  through `authorize_listing` and the read gate; `PUT` reads at most 16 MiB and
  builds a `PublishRequest` with the caffeine validator.
- `handlers/security.rs`: the `native_body` arm for the kind (JSON
  `{"error": …, "code": …}`), and the kind in `hold_is_retried` if §15 r19
  decides so.
- `handlers/back_office/ops/caffeine_import.rs`: the import route, shaped like
  `import_registry` [R5], authorised as §4.3 says, not on `cache:warm`.
- `lib.rs`: the scope in `collect_routes`; `openapi.rs` picks it up.

### 6.5 `server`, `cli`, `ui`

- `server/src/builders.rs`: `default_upstreams` and `make_one` match every
  kind; the caffeine arm builds an `OfflineRegistryClient` that refuses every
  network call (the Devfile arms do build a real client, `builders.rs:281`,
  `:406`), and `name_injection_probe.rs` skips it with that
  reason [R20].
- `cli`: `batlehub-cli caffeine import <registry> --from <forge-registry>
  <owner/repo> --ref <tag|branch> [--subdir <dir>] [--name <name>]` (name
  defaults to the repo's last segment). The existing `batlehub-cli import
  --tag` imports release assets (RFC 0021); the docs say which is which.
  `cli/src/coverage.rs` gains the kind's cells, each with its `cli/tests` test,
  and `task docs:cli-matrix` regenerates the tables.
- `ui/src/config/registryTypes.ts`: the kind, its sample coordinate and the
  install snippet `caffeine pack add hub:{name}@{version}` (kind labels are not
  localised: they are that file's `label`).

### 6.6 Docs

- `docs/registries/caffeine.md` and `docs/fr/registries/caffeine.md`: config,
  routes (with the `BEGIN endpoints` marker), import, the policy stated as
  client-side advice, the migration order to `deny` (§2.P), immutability,
  validation; `registries/index.md` lists it.
- Regenerated: `task docs:config-schema`, `docs:endpoints`,
  `docs:listing-coverage`, `docs:readme-coverage`, `docs:cli-matrix`, and
  `docs:generator` (the kind in `configToml.ts` and `ConfigGenerator.vue`, and
  its fixtures).

### 6.7 Air gap (RFC 0008-bis)

A `caffeine` registry has no upstream, so publish and reads work air-gapped;
`registry_kind_coverage.rs` records that claim and `air_gap.rs` proves it.
Imports need the forge registry to reach its forge and fail otherwise (`502`,
nothing stored); P6 brings packs across as archives (§2.P).

### 6.P Proof against a real client

Two layers, because the five kind gates (`registry_kind_coverage.rs`,
`soak_kind_coverage.rs`, `authz.sh`, the README extractor check,
`closed_world.sh`) go red the moment the kind joins `ALL` [R20], long before
the caffeine client exists.

**Phase 1, curl as the client**: `closed_world.sh` gains `phase_caffeine`
(listed in `PHASES` and the `test.yaml` matrix), driving publish, metadata,
archive and yank with `curl` against a disconnected instance; `authz.sh` gains
a hermetic caffeine phase; `soak_kind_coverage.rs` gets a `perf/config.soak.toml`
registry, or a `NOT_SOAKED` reason until phase 4.

**Phase 4, the real client**: the `caffeine` binary of caffeine RFC 0001
phase 4, pinned by version when the suite lands, plus `curl` for import and
admin. The suite is `tests/heavy/caffeine.sh` on `lib.sh` (`heavy_init`,
`heavy_need caffeine`, `heavy_done` printing `CAFFEINE-HEAVY-OK` [R16]), with
`config.caffeine.toml` declaring a `caffeine` registry with `[security]` and a
`forgejo` registry on a local Forgejo fixture, in the `heavy-client` matrix.

1. `caffeine pack publish` of `p` 1.0.0, then, once its scan passed,
   `caffeine pack add hub:p@1.0.0` on an empty home: the access log shows
   `GET -/packs/p/1.0.0` then one archive `GET`; caffeine exits 0 and the pack
   runs.
2. A second publish of `p` 1.0.0 with other bytes, by a holder of
   `releases:overwrite`: `409`; caffeine exits 1 quoting the message; the
   stored SHA-256 is unchanged. The same bytes again: `200`.
3. `PUT` of an archive with a symlink entry, one with `../x`, one with a
   duplicate path, one of 1 GiB of zeros (a few KiB compressed): `400`, `400`,
   `400`, `413`; nothing under the storage key; the zero archive is refused
   before 64 MiB are read (counter in the test); the quota counter is back to
   its value before the request.
4. `PUT` of `q` 1.0.0 whose `pack.yaml` requires `{ git: … }`: `400` listing
   it; with `{ hub: p, version: 9.9.9 }`: `400` listing it; with a `p` held in
   a namespace the caller cannot see: the same text as absent.
5. `PUT` of another owner's pack by a user who holds `releases:publish` (every
   `role:user` does on a local registry, RFC 0015 §10 rule 5): `403` "you are
   not an owner of …", and nothing is stored. Ownership is the boundary a user
   meets; withholding the verb itself needs a sealed namespace.
6. Import of the Forgejo fixture `acme/notify` at tag `v2.1.0`: the version
   holds `provenance.commit` equal to the tag's peeled commit; a second import
   of the same commit answers `200` with the same `sha256` (determinism).
7. Import by a user who does not own `notify` (every user holds
   `releases:publish` on a local registry, as in observation 5), then by one
   without `source:read` on `acme/notify` in the forge registry, then of a
   repo outside `import_repos`: `403`, `403`, `404`; the Forgejo access log
   has **no** request for any of them.
8. Import with `ref` a bare SHA, and with a name that is both a tag and a
   branch: `400` each; no tarball request.
9. Yank `p` 1.0.0 with a reason: `caffeine pack search p` no longer lists it,
   `-/packs/p` shows `yanked: true`, and `caffeine pack install` of a lock
   pinning it exits 0 printing the reason.
10. `direct_git = "deny"`: `caffeine pack add https://…` exits 1 with the
    policy message and starts no git process (caffeine's own trace).
11. A token with only `releases:list` on another namespace: `-/search` does
    not reveal `p`, `-/packs/p` is `404`.
12. A freshly published version before its verdict: metadata carries
    `quarantine`, the archive gets the hold answer, and caffeine reports it as
    caffeine RFC 0001 says once §15 r19 is settled.

**Deliberately untouched**, so reviewers do not go looking:

- `services/release_import/` [R5] — release-asset imports keep their own
  config, schedule and `cache:warm` right; pack import shares only the forge
  client.
- `search_local` and `handlers/proxy/search.rs` [R8] — they serve
  ecosystem-shaped search; the pack search is its own method.
- The `generic` kind and RFC 0025 [R2] — unaffected.

---

## 7. Security

**Rating:** high — a new authenticated write surface whose content later runs
on clients' machines with their accounts, and a new outbound fetch that spends
the operator's forge credential on a caller-chosen repo.

### 7.1 Threat model

Assets: the integrity of every pack version (pinned in locks, run with users'
accounts); the operator's forge credential and what it can read; the
instance's storage, CPU and forge rate budget; the visibility of private
namespaces. Actors: P1, P2, P4, P5; a holder of a stolen publish token; a
hostile pack author; a compromised or malicious forge repo or fork.

```mermaid
flowchart LR
    T["token holder (P1/P2/P4 or thief)"] -- "B1: PUT, import request" --> H["caffeine handlers"]
    H -- "B2: forge requests with the operator's credential" --> F["forge (P7)"]
    F -- "B3: tarball bytes" --> H
    H -- "B4: validated pack" --> S["storage + index_metadata"]
    S -- "B5: metadata, archive, search, policy" --> C["caffeine clients"]
```

| # | Threat (STRIDE) | Where | Mitigation (enforced by) | Residual risk |
| --- | --- | --- | --- | --- |
| T1 | Tampering: replace a published version | B1 | the row store refuses a second publish of a held version before any overwrite grant (`publish.rs:166-172`); the kind never sets `artifact_key`; delete burns the coordinate (RFC 0016) | none for a held version; clients pin SHA-256 anyway [R1 T4] |
| T2 | Elevation on clients: an archive with links, devices, traversal or duplicate paths | B1/B3 | `PackArchiver::validate` and the import's entry rules (§4.3–§4.4) | none; caffeine re-checks [R1 T3] |
| T3 | DoS: decompression bomb, huge body or tarball, many entries, slow forge | B1/B3 | 16 MiB body cap in the handler; validation only after rights; streamed caps; import download caps and 2-minute deadline; 4 imports per replica | none |
| T4 | Elevation: import pulls from an arbitrary URL (SSRF) | B2 | only a registry in `import_from` of a forge kind; its client's trusted origins and redirect SSRF guard [R5]; `repo`, `ref`, `subdir` validated before any URL is built | the forge registry's configuration, owned by P3 |
| T5 | Elevation (confused deputy): a caller makes the operator's credential read a repo the caller could not | B2 | `import_repos`, then the forge registry's funnel as the caller (`authorize_grants_public` `source:read` on `{repo}`, `judge_name_in`) before any forge request [R18] | what `import_repos` and the forge registry's grants allow, owned by P5 |
| T6 | Spoofing: import or publish under a name the caller does not own | B1 | `releases:publish` on the name checked first; RFC 0015 ownership | squatting a free name, as for every kind |
| T7 | Tampering: code that is not the repo's comes in under its provenance (moving ref, fork-network SHA) | B2/B3 | tags and branches only, resolved once to a commit by `ForgeRefsService` and recorded; bare SHAs refused (GitHub serves fork-network commits under any repo); deterministic repack | P4 reviews the commit shown, not the ref |
| T8 | Info disclosure: search, metadata or the `requires` check reveal packs the caller cannot see | B1/B5 | every listing through the visibility check [R8]; `check_requires` answers "absent" and "hidden" alike | none |
| T9 | Info disclosure: import errors leak a private repo's content | B2 | rights and `import_repos` before any fetch, so only a caller who may read the repo through the forge registry sees its `pack.yaml` errors | none |
| T10 | Elevation on clients: a hub version depends on git code no one reviewed here | B1/B3 | `requires` accepts hub entries only, each held here | none |
| T11 | Repudiation: who imported or published what | B1 | the version row's `publisher` and `published_at`, as for every kind (there is no publish access event, §18.2), plus `provenance` and an audit event per refused import | none |
| T12 | Elevation on clients: a malicious but well-formed pack | B4/B5 | publish grants, `import_repos`, yank; first-sight hold with `[security]` (warned when absent); **no scanner reads prompts or scripts** (Trivy, OSV and postmortem skip the kind; YARA rules apply if the operator writes them) | accepted: the review is human; stated in the docs |
| T13 | Tampering: a lying policy | B5 | the policy only tells clients to refuse git; it cannot add sources [R1 §5.4] | a compromised instance can already serve any pack |

### 7.2 Authentication and authorisation

- Reads follow the registry's `rbac` (anonymous only if configured); writes
  need a token. Import needs `releases:publish` on the name here and
  `source:read` on the repo through the `from` registry's grants and
  allowlist, plus a match in `import_repos`; all checked before the forge is
  contacted; a missing grant means deny.
- The policy is not a control: a client that ignores it loses nothing
  server-side. It is stated as advice in the docs and here; the control for a
  team is egress filtering.

### 7.3 Input handling and injection

- Attacker-controlled: the archive bytes; `pack.yaml` (YAML); the import
  request (`from`, `repo`, `ref`, `subdir`, `name`); the forge tarball; search
  words.
- `pack.yaml` is capped at 64 KiB and parsed by `serde-saphyr` into a typed
  struct.
- `repo` must be exactly `owner/repo` (GitLab: its group grammar) and match
  `import_repos`: the forge clients do not validate it, and `percent_encode_path`
  keeps `/`, so `a/b/contents/x` would otherwise lengthen API paths that carry
  the token [R18]. `ref` and each `subdir` segment pass `validate_path_safe`.
- Search words are matched as plain substrings, never as patterns or SQL.
- Fuzz targets: `validate_pack` and the repacker over arbitrary bytes.

### 7.4 Secrets and cryptography

- No new secret: imports use the forge registry's credential, never shown in
  errors, provenance or logs; the tagger e-mail from ref resolution is not
  kept. SHA-256 from the existing digest code; signatures through the
  existing signing policy (`check_signing_policy` [R9]).

### 7.5 Abuse and resource exhaustion

- The caps of §4.3–§4.4; quota per publisher; 4 imports per replica; the
  forge's shared `RateLimitBudget` [R6]; search 50 rows, 10 words of 64
  characters, 2 000 candidates.

### 7.6 Existing defences that still hold

- The shared publish gate (grants, quota, tombstone, signing) [R9], first-sight
  holds (RFC 0018) on a `[security]` registry [R4], visibility checks on every
  read [R8], the forge registries' funnel and SSRF guard [R5][R18].

---

## 8. Supply chain

No new dependency, image or action: `zstd`, `tar` and `flate2` are workspace
dependencies already behind other `registry-*` features in adapters, and
`serde-saphyr` is already the YAML parser chosen over `serde_yaml` for
`cargo deny` [R12][R14]. `task audit` is unchanged.

---

## 9. Data and privacy

| Data | Personal? | Where stored | Retention | Who can read it | Leaves the instance? |
| --- | --- | --- | --- | --- | --- |
| pack archives and `index_metadata` | no (content authored for sharing) | storage + version rows | the registry's retention (RFC 0016) | whoever may read/list the version | to clients that fetch them |
| `publisher` in metadata | yes: a username | version row, as for every local kind | with the version | whoever may list it | in metadata responses, as other kinds' publisher fields |
| `yank_reason` | no (free text by P4; the docs say not to put names in it) | version row | with the version | whoever may list it | in metadata responses |
| provenance (forge registry, repo URL, commit) | no | `index_metadata` | with the version | whoever may list it | in metadata responses |
| search words | possibly, in access logs | the existing access log | its retention | P3 | no |

- Nothing new beyond what every local kind already stores, except
  `yank_reason`; erasure of a publisher follows the existing user deletion
  path.

---

## 10. Operability

### 10.1 Observability

- **Metrics**: the existing publish and fetch counters, labelled by registry
  kind (`caffeine` is one bounded label); a new
  `batlehub_caffeine_imports_total{registry,outcome}` (`ok`, `same`, `refused`, `forge_error`,
  `timeout`).
- **Logs and audit**: a publish and an import are recorded by the version row
  (`publisher`, `published_at`, `provenance`) and the `PackagePublished`
  notification, as for every kind; an audit event for each refused import with
  its reason.
- **Alerts**: none new.

### 10.2 Failure modes

| Failure | Detected by | Behaviour | Recovery |
| --- | --- | --- | --- |
| forge down or rate-limited during import | forge client error | closed: `502`/`429`, nothing stored | retry later |
| forge slow | 2-minute deadline | closed: `504`, nothing stored | retry later |
| ref not found, or ambiguous | `resolve_ref`, `ForgeRegistry::has_branch` | `404` / `400` with the ref | fix the ref |
| validation refuses | the hook | closed: `4xx`, quota revoked, nothing stored | fix the pack |
| response lost after a successful publish | client retry | the identical-SHA `200` | none needed |
| crash between reserve and commit | the pending row | `409` "publish in progress" for up to 15 minutes; the hourly sweep deletes the row; the stored bytes stay orphaned and the quota reservation is not refunded (existing behaviour for every local kind) | retry after the window; the coherence sweep |
| storage write fails mid-publish (soft) | the shared transaction | closed: rolled back, quota revoked, as for every kind | retry |
| scanner or verdict store down | RFC 0018 | the hold stays; lists and search hide held versions and fail closed on a store error; first-sight store errors are logged, and the version's first read creates the hold | the scan's own recovery |
| dependency deleted after its dependents were published | caffeine's install | `404` on the dependency; the dependents keep their metadata | republish or yank the dependents (§15 r21) |
| config with a bad `import_from` | startup validation | the instance refuses to start | fix config |

### 10.3 Performance and capacity

- R1 measured the largest existing pack at 17 002 B as `.tar.zst` and the
  whole pack repo at 278 151 B [R1 R28]; the caps bound the worst case at
  16 MiB stored and 64 MiB read per publish, and 64 MiB downloaded and 256 MiB
  read per import. Metadata and policy reads are one row read and one config
  read. Search reads at most 2 000 names and their visible versions; a team
  registry holds hundreds of packs. `-/search` and `-/packs/{name}/{version}`
  join `perf/profile_routes.txt` in phase 2, as gates.

---

## 11. Other concerns

- **Accessibility**: no new screen; the kind's label in the existing UI
  follows the current components.
- **Internationalisation**: the kind label in every shipped locale; docs page
  and its French twin.
- **Compliance**: provenance and immutable versions strengthen the supply-chain
  evidence RFC 0036 lists; no control changes.
- **Licensing**: none.
- **Documentation**: `docs/registries/caffeine.md` (+ French), the registries
  index, the generated tables of §6.6, and the authorisation matrix
  (`docs/internal/authorization-matrix.md`) for the import route.

---

## 12. Alternatives considered

| Alternative | Why rejected |
| --- | --- |
| The `generic` kind (RFC 0025) | not implemented (proxy-only today [R3]); files only, no `requires`, no search, no policy, no import; caffeine would download every archive to resolve a tree |
| An npm-shaped registry for packs | borrows a packument format caffeine would have to emulate, with npm semantics (ranges, dist-tags) caffeine RFC 0001 rejected |
| OCI artifacts | needs an OCI client in caffeine and a mapping of `requires` into annotations; no search |
| Extending RFC 0021 release imports | it imports release assets on a schedule as a service principal; a pack is a folder at a commit, imported deliberately as the caller |
| Server-side tree resolution | cannot include git dependencies, which the client must resolve anyway [R1 §15 r18] |
| Proxying git (`git-upload-pack`) | a larger, separate change; planned in a future RFC |
| Validating in the handler before `publish()`, as Helm does | decompresses up to 64 MiB for a caller who may have no grant, and leaves import and `PUT` with two orderings |
| Import authorised on the target name only | spends the operator's credential on any repo it can read (T5) |

---

## 13. Rollout and compatibility

- **Default**: no effect until a registry of `type = "caffeine"` is declared.
- **Migration**: one, adding the nullable `yank_reason` column; existing rows
  read it as `null`. The project keeps no down files; the reverse `DROP COLUMN` is a comment in the migration.
- **Prerequisites**: for import, a forge registry (`github`, `gitlab`,
  `forgejo`) already declared, and `source:read` grants on it for importers.
- **Moving clients to `direct_git = "deny"`**: in the order of §2.P (import,
  re-add, commit locks, then deny); the docs page carries it.
- **Rollback**: an older BatleHub refuses to start with `type = "caffeine"`
  (unknown kind: `registry_type` is a serde enum with no fallback [R13]), which
  is closed. To start it, the operator removes the registry block; its rows and
  bytes stay, unreferenced, until the upgrade comes back (an older coherence
  sweep may flag them; nothing deletes them). A stray `[registries.caffeine]`
  table is ignored by an older binary.
- **Backup**: the version rows (with `index_metadata` and tombstones) and the
  storage must be backed up together, or the database after the storage: a
  database restored older than its storage would forget tombstones and let a
  burned coordinate be republished with other bytes.
- **Clients**: caffeine RFC 0001 phase 4 starts once this is implemented [R1
  §16].

---

## 14. Test plan

- **Unit** (`adapters/registry/caffeine`): every §4.4 row, a valid pack,
  coordinate mismatch, duplicate and case-colliding paths, pax and GNU long
  names, the pax global header and top folder; deterministic repack (same
  input twice, same bytes).
- **Unit** (`eco_caffeine.rs`): `requires` held / not held / hidden / git;
  `latest` with all versions yanked (`null`), with a held version, with a
  verdict store error (hidden).
- **Unit** (`publish.rs`): a refusing validator revokes the quota and stores
  nothing; a caffeine publish never sets `artifact_key`.
- **Unit** (`schema`): the four startup refusals and two warnings; the
  `local_mode_support` table with `supports_proxy_mode`.
- **Integration** (`crates/web/tests/caffeine.rs`, with its module line in
  `tests/main.rs`): the six routes against the in-memory backend; yanked,
  unlisted, blocked, deleted, held reads; search visibility and word matching
  on description and keywords; identical-SHA `200`; `-` refused as a name;
  `caffeine_publish_traversal_version_returns_400`; import with a fake forge
  port (rights, `source:read`, `import_repos`, bare SHA, ambiguous ref,
  tarball caps, subdir, determinism, no forge request on refusal).
- **Kind gates** (phase 1): `registry_kind_coverage.rs` (closed-world phase,
  air-gap claim), `air_gap.rs`, `soak_kind_coverage.rs`, `authz.sh`
  `authz_check_kinds_covered`, the README extractor check, `openapi_contract.rs`.
- **Authz matrix** (`crates/web/tests/authz_matrix.rs`): each route × each
  role and grant.
- **CLI**: the `coverage.rs` cells and `every_claimed_cell_has_its_test`.
- **Proof**: §6.P, the curl phases in phase 1 and the twelve observations in
  phase 4.
- **Security**: one negative test per T-row — T1 republish with the overwrite
  grant; T2 link, device, absolute, `..`, duplicate entries; T3 bomb, body,
  entries, a slow fake forge; T4 `from` not in `import_from`, a redirect to a
  private address, a `repo` with extra segments; T5 a repo outside
  `import_repos` and one without `source:read`, no forge request; T6 import
  without the grant, no forge request; T7 a bare SHA, a moved tag after import
  leaves the stored version alone; T8 search and `requires` across a hidden
  namespace; T9 a refused import returns no `pack.yaml` detail; T10 a git
  `requires`; T11 audit events for publish, import and refusal; T12 the
  `caffeine.no-security` warning; T13 the policy response is only built from
  config. Fuzz targets `validate_pack` and the repacker in `fuzz/`, checked by
  `task fuzz:check`.
- **Audit**: `task audit` unchanged and green.
- **Existing suites**: `authz.sh`, `quarantine.sh`, `closed_world.sh`, every
  `registry_kind.rs` table test, `blocking`'s
  `every_advertised_filter_is_reachable_from_dispatch`.

---

## 15. Decisions and open questions

### Resolved

Decided with the author on 2026-12-08, while settling caffeine RFC 0001:

| # | Question | Decision |
| --- | --- | --- |
| 1 | A dedicated kind or `generic`? | **A dedicated `caffeine` kind.** `generic` is not implemented and lacks dependencies, search, policy and import. |
| 2 | Who owns the API contract? | **This RFC and its utoipa spec;** caffeine tests its client against it. |
| 3 | Where is the tree resolved? | **In caffeine;** this registry serves `requires`, `sha256`, `size` per version. |
| 4 | Import from git? | **Yes, from a declared forge registry, at a ref resolved to a commit, with provenance; `releases:publish` on the name.** Narrowed by r15–r16 below. |
| 5 | Yanked versions | **Readable and downloadable by coordinate, with the reason; never `latest`, never in search.** |
| 6 | Search scope | **Name, description, keywords; 50 rows at most.** |
| 7 | Direct git policy | **A per-registry `direct_git` statement clients read; advice, not a control.** |
| 8 | Dependencies of a version | **Hub packs held here only; refused otherwise, listing them.** |
| 9 | Validation | **On every publish and import, server-side, in addition to caffeine's.** |
| 10 | Archive format | **`.tar.zst`.** |
| 11 | Proxying git | **Not here; a future RFC.** |

Then, on the draft's three open questions:

| # | Question | Decision |
| --- | --- | --- |
| 12 | Default of `direct_git` | **`allow`**, so an upgrade changes nothing for clients, plus the §4.4 warning when imports exist and git is open. |
| 13 | Policy readable anonymously when reads need a token? | **No: the same rights as listing**, one rule for every read. |
| 14 | Name in the import request | **Required**, so the rights check precedes any forge request; the CLI defaults it to the repo's last segment. |

Corrections made after the last review (2026-12-08) that change no decision:
the policy field is `allowed_git_hosts` in both RFCs (R1 amended); provenance
carries the repo `url`; search defaults to 50 rows; validation and repacking
live in adapters behind a core port; search is its own method, not
`search_local`; the "one import per name" lock is replaced by the row store's
uniqueness and a per-replica semaphore; the five kind gates move to phase 1.

Then, on the eight questions raised by the last review, each confirmed with
the author on 2026-12-08 as recommended; the text above was already written
with them:

| # | Question | Decision |
| --- | --- | --- |
| 15 | Import authorisation | **Both** the forge registry's funnel as the caller (`source:read` on `{repo}`, `judge_name_in`) **and** a closed-by-default `import_repos` list: `fetch_artifact` applies neither rbac nor the RFC 0051 allowlist, which live in `ProxyService` [R18]. |
| 16 | Which refs an import accepts | **Tags and branches only**; a bare SHA (GitHub serves fork-network commits under any repo's name [R6]) and a name that is both a tag and a branch are refused. |
| 17 | Where validation runs | **An optional validator on `PublishRequest`**, called after rights and quota, revoking quota on refusal; a 16 MiB body cap in the handler. Helm's validate-first is in §12. |
| 18 | `yank_reason` | **A nullable column and an optional reason on yank**, one migration (§13). |
| 19 | What a held archive answers | **`503` + `Retry-After` for a `SCAN_PENDING`-only hold**, as cargo (`hold_is_retried` [R21]); caffeine retries for up to 30 s, then reports the hold. |
| 20 | Retrying a publish | **Same SHA-256 → `200` with the stored metadata; different → `409`**; a pending row gets its own message. |
| 21 | Deleting a version others require | **Allowed** (yank is the normal path); the `requires` check holds at publish time, and the delete answer lists the held versions that require it. |
| 22 | Version syntax | **Semver required.** |

No question is open.

---

## 16. Implementation phases

| Phase | Content |
| --- | --- |
| 1 | The kind, its config and startup validation, every per-kind dispatch of §6.1, the `builders.rs` arm, the README extractor; the `PublishRequest` validator hook; `PUT` with the full pack validation; metadata, versions and archive reads; yanked/unlisted/blocked/held behaviour; the `yank_reason` migration; the kind gates with curl-driven `closed_world.sh` and `authz.sh` phases, `air_gap.rs`, a soak entry or `NOT_SOAKED`; `kind_scope`, `dump-spec`, the UI kind entry, `docs:config-schema`; T1–T3, T6, T8, T10, T11 tests; authz matrix; the `validate_pack` fuzz target. Useful alone: caffeine can publish and install. |
| 2 | Search and policy; the two warnings; perf entries; T12, T13 tests; docs pages and the generated tables. |
| 3 | Import: `import_from`, `import_repos`, the forge funnel, `resolve_ref`, the streamed fetch and repacker, the CLI command and admin route, CLI matrix cells; T4, T5, T7, T9 tests; the repacker fuzz target. The import's controls land with it. |
| 4 | `tests/heavy/caffeine.sh` with the caffeine client (§6.P), in the `heavy-client` matrix; the soak entry if phase 1 declared a gap. |

---

## 17. References and sources

| # | Source | Pinned at | Supports |
| --- | --- | --- | --- |
| R1 | caffeine RFC 0001 *Pack library* (In review): §4.1 `pack.yaml`, §4.2 client behaviour, §4.3, §5.4 policy, §6.1 client, §7 T3–T4, §14 contract tests, §15 decisions r5, r6, r13, r14, r18, r22, §16 phase 4, R28 probes (largest pack 46 579 B, 17 002 B as tar.zst; whole repo 278 151 B) | getcaffeine/caffeine `059c216`, `docs/rfc/0001-pack-library.md` | §1; §2; §3; §4; §6.P; §7; §10.3; §12 |
| R2 | RFC 0025 *Generic file mirror in local and hybrid mode* (In review): §4.2 protocol | `942b4a0` | §2; §12 |
| R3 | `crates/web/src/handlers/proxy/generic.rs:22,56` (proxy-only generic handler) | `942b4a0` | §2; §12 |
| R4 | RFC 0018 quarantine; `crates/core/src/services/local_registry/publish.rs:854-879` (`first_sight_after_publish`: no hold without `[security]`, store errors logged) | `942b4a0` | §2; §4.3; §7.6 |
| R5 | RFC 0021 *Forge releases into registries*; `crates/core/src/services/release_import/run.rs:50,58,225-248` (import, the caller's streamed size cap); `crates/web/src/handlers/back_office/ops/release_import.rs:260` (`import_registry`, `cache:warm`); `crates/adapters/src/registry/ssrf.rs:87,123,231`; `crates/adapters/src/registry/github/client.rs:1129-1151` (trusted origins, redirect guard) | `942b4a0` | §2; §4.1; §4.3; §6.4; §7 T4 |
| R6 | RFC 0019; `crates/core/src/ports/forge.rs:40-50` (`resolve_ref`; a full SHA never reaches it; a ref both tag and branch resolves as the tag), `:257` (`RateLimitBudget`); `crates/core/src/services/forge/forge_refs.rs:144` (`ForgeRefsService`, records resolutions); `crates/adapters/src/db/forge.rs:141` (`PgRateLimitBudget`, shared) | `942b4a0` | §4.3; §4.5; §6.1; §7 |
| R7 | `crates/core/src/services/local_registry/lifecycle.rs:35-53` (`yank`, no reason), `:174-250` (delete, tombstone); `crates/web/src/handlers/back_office/bulk.rs:223-579` | `942b4a0` | §4.2; §6.1; §15 r18 |
| R8 | `crates/core/src/services/local_registry/read.rs:1039-1098` (`search_local`: name substring, no description, truncation, `unwrap_or_default`), `:1509` (`load_visible_versions_in`, `pub(super)`); `crates/web/src/handlers/proxy/search.rs:81`; `crates/core/src/services/proxy/handle.rs:1209` (`authorize_listing`) | `942b4a0` | §4.3; §6.1; §7 T8 |
| R9 | `crates/core/src/services/local_registry/mod.rs:409` (`PublishRequest`, `index_metadata`); `publish.rs:60,144,166-172,262,711-820,884` (`check_signing_policy`, `authorize_write`, republish refusal, `enforce_publish_policy`, `publish` and its quota revokes, `execute_publish_transaction`); `crates/adapters/src/local_registry/mod.rs:14` (`STALE_PENDING`), `postgres.rs:167-171` (`uq_local_package`); `server/src/stores.rs:110-123` (pending sweep) | `942b4a0` | §4.1; §4.3; §5.1; §6.1; §7; §10.2 |
| R10 | `crates/web/src/lib.rs:84-99,122,379,668-679` (`kind_scope`, `collect_routes`, `helm_routes`); `crates/web/src/openapi.rs:60,80` | `942b4a0` | §4.5; §6.4 |
| R11 | `crates/core/src/entities/registry_kind.rs:184,288,324,401,467,900,993,1187,1217,1577` (`RegistryKind`, `ALL`, `as_str`, `supports_local_mode`, `has_package_names`, `upstream_detail`, `owner_verbs`, `warm_artifact`, `install_actions`, the local-mode table test) | `942b4a0` | §6.1 |
| R12 | `crates/core/Cargo.toml:66-73` (`tar`, `serde-saphyr` chosen over `serde_yaml`, RUSTSEC-2024-0449; no `zstd`, `flate2`) | `942b4a0` | §6.1; §8 |
| R13 | `crates/config/src/schema/mod.rs:981,2989-2996,3016` (warnings logic, `validate_registry_mode` and its message, `validate_registry_upstreams`); `schema/registry.rs:155-156` (`registry_type` enum); `schema/warnings.rs:20-30` (`code`, `path`) | `942b4a0` | §4.4; §6.2; §13 |
| R14 | `crates/adapters/Cargo.toml:48,50,87,173-254` (`flate2`, `zstd`, `tar` behind `registry-*` features) | `942b4a0` | §6.3; §8 |
| R15 | `crates/web/src/handlers/proxy/helm.rs:459-505` (`helm_publish`, validates before `publish()`); `crates/adapters/src/registry/helm/archive.rs` | `942b4a0` | §6.3; §12 |
| R16 | `tests/heavy/lib.sh:660,700` (`heavy_done`, `heavy_need`); `.github/workflows/test.yaml:897` (`heavy-client` matrix) | `942b4a0` | §6.P |
| R17 | `crates/core/src/services/version_order.rs:46,170` (`newest_first`, `is_prerelease`); `crates/core/src/services/blocking/mod.rs:757` (`best_latest`, semver with a lexicographic fallback) | `942b4a0` | §4.3; §15 r22 |
| R18 | `crates/core/src/services/proxy/handle.rs:370-383` (`authorize_grants_public`, `judge_name_in` only in the proxy funnel); `crates/adapters/src/registry/http_client.rs:40-50,1190` (no total timeout; `percent_encode_path` keeps `/`); `github/client.rs:575` (ref path built from `repo`) | `942b4a0` | §4.3; §6.1; §7 T5; §15 r15 |
| R19 | `cli/src/exit.rs:24-33,~170` (status to exit code, `Report::to_stderr`); `cli/src/cli/mod.rs:121,210-219` (`wait`, `import --tag`) | `942b4a0` | §4.6; §6.5 |
| R20 | `CLAUDE.md:153-163` and `docs/contributing/adding-a-registry.md` §11 (the five kind gates, silent `_ => None`); `crates/web/tests/registry_kind_coverage.rs:52-59,200-215` (`Live`, no pending variant); `crates/web/tests/soak_kind_coverage.rs:130`; `crates/adapters/src/sbom/extractor/mod.rs:148`; `server/src/builders.rs:194-415` (`default_upstreams`, `make_one`); `crates/core/src/services/blocking/mod.rs:1041,1317`; `lifecycle.rs:1001` (`stores_files_under_version`) | `942b4a0` | §6.1; §6.3; §6.5; §6.P; §14; §16 |
| R21 | `crates/web/src/handlers/security.rs:183-216` (`native_body`, `hold_is_always_403`, `hold_is_retried`, `PENDING_RETRY_AFTER_SECS`) | `942b4a0` | §4.3; §6.4; §15 r19 |

---

## 18. Implementation notes

Recorded as each step lands, where the build differs from the text above.

### 18.1 Phase 1, steps A and B (2026-12-08): the kind, config, publish hook, archive

- **Kind**: `RegistryKind::Caffeine` with every dispatch; `supports_proxy_mode`
  added next to `supports_local_mode`. `install_actions` is `releases:list` +
  `releases:read` (§6.1 corrected); `stores_files_under_version` is `false`
  (§4.3 corrected); `render` gets an explicit `(Caffeine, _) => None`, since
  listings come from the version rows. `readme_support` stays `None` until the
  `.tar.zst` README extractor lands (a `shortcut:` comment marks it).
  `native_body` answers `{"error": …, "code": "denied"}`; `hold_is_retried`
  covers cargo and caffeine (r19).
- **Config**: the four startup refusals and two warnings of §4.4; `hybrid` is
  refused with the same wording as `proxy`, and a `[registries.caffeine]` table
  on another kind is refused.
- **Publish hook** (r17): `PublishValidator` on `PublishRequest`, run after
  policy and quota, its answer replacing `index_metadata`; a refusal revokes the
  quota. **Republish** (r20) is decided where the row store refuses the
  reservation, for caffeine only: same SHA-256 → success, nothing written;
  other bytes or a tombstone → the existing `409`; no row → `409` "a publish of
  this version is in progress"; a `monotonic` refusal keeps its own message.
- **`yank_reason`**: migration 078; `yank(…, reason: Option<&str>)` through the
  port and both stores, cleared by unyank. The admin route and the CLI do not
  take a reason yet.
- **Archive** (`registry/caffeine/`, port `ports/pack_archiver.rs`): the port
  takes in-memory slices and its caps are constants (`PUBLISH_CAPS`,
  `IMPORT_CAPS`), not the `(stream, caps)` of §6.1; `repack` receives the
  expected name. `pack.yaml` is parsed in core (`PackMeta::parse`,
  serde-saphyr, `deny_unknown_fields` as caffeine does). Beyond §4.4 it refuses
  a backslash in a path, a path that is both a file and a directory, and
  case-colliding paths on publish as well as import. The zstd window is capped
  at 2^24, so an archive made with `--long` or `--ultra -22` is refused.
- **Two `requires` lists, not one**: the archive refuses non-hub entries before
  the database check, so a pack with both a git dependency and a missing hub
  one lists the git ones first; the §4.6 mock shows exactly that case.
- **Known limit**: the repack is deterministic for one zstd version. After a
  zstd upgrade, re-importing a commit already held answers `409`, not the
  identical-SHA `200`.
- **Against caffeine RFC 0001**: r22 makes versions semver here, while caffeine
  checks only the charset `A-Za-z0-9._+-`; a `version: 1.0` pack passes
  caffeine's own check and is refused here. Caffeine RFC 0001 is to be amended.
  Its `pack.yaml` has no `path:` source; the parser accepts one only to list it
  in the refusal.

### 18.2 Phase 1, step C1 (2026-12-09): reads, publish, README

- **Routes**: the four of §4.2 that phase 1 owns, in `handlers/proxy/caffeine.rs`
  under `kind_scope`. A fresh publish answers `201` with the metadata, a
  repeat with the same bytes `200` with the stored metadata.
- **The archiver reaches core from the handler**: the `PUT` builds
  `CaffeineValidator::new(svc, Arc::new(CaffeinePackArchiver), caller)`, as the
  Helm handler calls adapters directly, so `LocalRegistryService` gains no field.
- **What is stored**: `index_metadata` holds `size`, `description`,
  `keywords`, `requires` and `provenance`; `sha256` is rendered from the row's
  checksum; the README is read from the archive by the new `.tar.zst`
  extractor (`sbom/extractor/caffeine.rs`), and `readme_support` is `Archive`.
- **`requires` at publish**: an entry counts when it is visible by coordinate
  to the publisher, yanked and unlisted versions included; blocked or hidden
  ones do not; holds are not checked, so a dependency chain published back to
  back does not depend on scan timing.
- **Holds** (§5.2 corrected): on the local read path the verdict gate refuses
  as a plain `AccessDenied` (`authz/chain.rs`), and `hold_response` is only
  reached from the proxy funnel. Every other local kind answers a hold `403`
  with its reason. Caffeine re-reads the verdict after grants and visibility
  passed and answers with `hold_response` (`503` + `Retry-After` for
  `SCAN_PENDING`, r19). Known miss: an exempted hold that another rule refuses
  is reported as the hold.
- **Quarantine reason**: shown only to a caller holding `quarantine:read`;
  others read "held by a security verdict". A verdict store error hides every
  version from the list and reports the single version as held.
- **T11** (§7.1 and §10.1 corrected): there is no publish access event for any
  kind (`AccessAction` has none); the trail is the row and the
  `PackagePublished` notification. A publish event for every kind would be its
  own change.
- **Gates**: `authz_matrix` rows, the `air_gap.rs` case and its claim,
  `profile_routes.txt` skips, the README extractor check, `openapi_contract`
  are green. Red until step C2: `registry_kind_coverage`'s live claim
  (`closed_world.sh caffeine` and its CI row) and `soak_kind_coverage`; and the
  UI's `registryTypes.docs.test.ts` until the docs page of phase 2.

### 18.3 Phase 1, step C2 (2026-12-09): the kind gates, curl as the client

- `closed_world.sh caffeine` (egress denied) and `authz.sh caffeine` pass,
  each asserting status and body: publish and its SHA-256, reads and the
  byte-equal archive, identical republish `200` and other bytes `409`, each
  §4.4 refusal with its message (`413` for 65 MiB of zeros), `requires` held,
  unknown and git, yank read back (not `latest`, archive still served).
  `authz_check_kinds_covered` counts 33 kinds. No defect was found in the
  phase-1 code.
- §6.P observation 5 is corrected above: a local registry gives
  `releases:publish` to every user, so both suites test ownership.
- **Soak**: a real entry, not `NOT_SOAKED`: four arms (publish, versions,
  metadata, archive) over a fixed 172-byte pack embedded in base64, since k6
  cannot write zstd; every publish after the first is the identical-SHA `200`,
  which still validates the whole archive. The four routes are `profiled` in
  `perf/profile_routes.txt` now, not in phase 2. The soak pre-flight itself
  has not been run locally.
- Not covered by curl yet: the hidden-namespace `requires` (observation 4),
  holds (no `[security]` registry in the closed world), and `yank_reason` (the
  `bulk-yank` route takes no reason).

### 18.4 Phase 2 (2026-12-09): policy, search, docs

- **Policy**: `HotConfig.caffeine_policy`, built from `[registries.caffeine]`
  at each reload, so a request reads the config in force without touching the
  config crate. Authorised as a registry document (`_policy`) with
  `releases:list`, as every whole-registry listing is.
- **Search** is `LocalRegistryService::caffeine_search`: authorised as a
  registry document (`_search`), then each candidate name through
  `load_visible_versions_in` (the versions list's own filters, RFC 0051
  allowlist included) and the same hold filter and `latest` as
  `-/packs/{name}`. It does not use `visible_registry_versions` (helm's
  one-query walk, §6.1): that reads every row of the registry, past the
  2 000 cap. Cost: one name list, then per candidate its versions, its blocks
  and its verdicts (2–4 queries), walked in name order and stopped at
  `limit` hits; at worst 2 000 × that. The exact name is moved ahead of the
  cap, so it is found on any registry size. Words are matched against the
  `latest` version's description and keywords. No word answers `[]` without
  reading; `limit` outside 1–50 is `400`, not clamped. A blocked-set store
  error still fails open, as on every listing; a verdict store error hides
  the pack.
- **Perf**: `-/policy` and `-/search` are `skip` in `profile_routes.txt`; no
  soak arm reaches them yet (§10.3 said they would join as gates).
- **Docs**: `registries/caffeine.md` and its French twin, without import,
  which lands with phase 3. The config generator learns the kind, locked to
  `local` (`LOCAL_ONLY_TYPES`, mirroring `supports_proxy_mode`).

### 18.5 Phase 3 (2026-12-09): import, and a reason on yank

- **Yank reason**: `batlehub-cli package yank --reason` sends it through
  `bulk-yank`; the route refuses one above 500 characters or with control
  characters (`400`).
- **Order of checks** (`services/caffeine/import.rs`), every refusal before
  the first forge request: import configured, `import_from`, the repo grammar
  and `import_repos` (a glob per segment: `acme/*` never matches
  `acme/sub/project`), safe `ref` and `subdir`, bare SHA refused, then
  `releases:publish` and ownership on the name here (`check_name_publishable`,
  new in `publish.rs`), then `source:read` and the RFC 0051 allowlist in the
  forge registry. Only then a slot (so a refused caller reads `403`, never
  `429`), the 2-minute deadline around the forge part only, the ref, the
  tarball through the forge registry's own client, the 64 MiB cap, the repack
  in `spawn_blocking` and the same `publish()` with `provenance`.
- **Refs**: resolution is the free function `forge_refs::resolve_ref`, which
  answers tag-first; `ForgeRegistry` gains `has_branch` to detect a name that
  is both, and `repo_web_url` for `provenance.url`. GitHub and Forgejo fetch
  `{base}/{repo}/archive/{commit}.tar.gz`, not the API's `tarball/{commit}`.
- **Audit**: a refused import is a structured `tracing::warn!` with its reason,
  not an admin-audit action (`record_admin_action_about` records only
  "allowed"; a new action would need its enum variant, UI and locales).
- **Answers**: a `held` field carries the hold's reason codes so the CLI prints
  `held: SCAN_PENDING`; `Retry-After` on `429` is 30 s; the different-SHA
  `409` reads §4.6's text for `PUT` too. The metric is
  `batlehub_caffeine_imports_total{registry,outcome}`.
- **Tests**: 20 core tests with a fake forge, each refusal asserting zero forge
  calls; the web `import` module; `closed_world.sh caffeine` drives
  observations 6–8 against the loopback forge fixture (`aw-forge`), checking
  the forge's access log for no request on any refused import.
  `authz_matrix.rs` inventories only `/proxy/` routes, so the admin import
  route is covered by the web and core tests, not by it (§14 overstated it).
- **Not verified**: GitLab against a live forge (unit tests only); the
  Postgres path of `yank_reason` beyond the existing pg suites. Phase 4 (the
  real caffeine client, §6.P observations 1–5 and 9–12) waits on caffeine
  RFC 0001 phase 4.

### 18.6 Phase 4 (2026-12-10): the real client

- **Client**: `caffeine` built from getcaffeine/caffeine `b06f4633`
  (caffeine#17, RFC 0001 phases 1 to 4). The public 1.4.0 has no hub, so
  the suite runs locally, not in CI: no CI job builds an unreleased client
  from a private repository. It joins the `heavy-client` matrix with the
  first caffeine release that ships the hub, its tarball pinned by sha256.
- **Suite**: `tests/heavy/caffeine.sh` on `config.caffeine.toml`, ports
  8210/8211, observations 1, 2, 9, 10, 11 and 12 through the client. 3 to 8
  stay in `closed_world.sh caffeine` (curl, egress denied): they are server
  answers no client changes, so the suite does not repeat them, and needs no
  Forgejo fixture of its own.
- **Obs. 1 has no scan before the add.** `min_age_secs` cannot go below an
  hour (RFC 0018), and a pack published here is dated at its publish, so on a
  registry with `[security]` every pack is held `MIN_AGE_NOT_MET` for an hour
  at least, not until its first scan only. The hub of obs. 1 therefore has no
  `[security]`; a second registry with it is obs. 12. §4.3's "first-sight
  hold" holds for that hour, and the archive's answer is the kind's `403`
  with `MIN_AGE_NOT_MET, SCAN_PENDING`: the `503` of r19 is only for a hold
  whose one reason is `SCAN_PENDING`, which a fresh local publish never is.
  The registry page says so.
- **Obs. 12**: caffeine refuses a held version at resolution, before any
  archive request ("is held by the hub (…): try again once it is released"),
  rather than waiting on it (its RFC 0001 §18). The registry page said it
  waited; it now says it refuses.
- **Obs. 11 found a defect**: a pack hidden by package visibility answered
  `403` by coordinate while an absent name answered `404`, so its existence
  showed. The `403` came from `check_visibility` at the end of the shared
  read funnel, and every kind answers it that way (`authz_matrix.rs` pins
  it); the caffeine routes now answer it as the route's own absent answer,
  text included (`caffeine_read_access`, with `check_read_grants` split out
  of `check_read_access`). The grants still run first, so a caller refused
  at that tier reads the same `403` for a hidden pack as for an absent one.
  Other kinds keep the `403`. The suite's outsider reads the whole registry
  and the pack is `private`; a sealed namespace (`grants = {}`) was the
  first try, and refuses the publisher too.
- **Obs. 10**: the policy is read (`GET -/policy`) and the git source refused
  with no git process (`GIT_TRACE` file never created).
