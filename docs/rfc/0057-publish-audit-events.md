---
reference: true
---

# RFC 0057 — Publish audit events

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Accepted                                                        |
| Short       | Publish audit                                                 |
| Settles     | Every publish, allowed or refused, is a row in the audit trail with who, from where and what |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-12-09                                                    |
| Supersedes  | —                                                             |
| Touches     | `crates/core` (`entities/access_log.rs`, `services/local_registry/{publish,lifecycle,eco_nix,eco_huggingface,eco_huggingface_commit,eco_huggingface_upload,eco_openvsx}.rs`, both imports), `crates/web` (every publish handler, `handlers/proxy/repo/publish.rs`, `handlers/proxy/huggingface/write.rs`, the lifecycle routes, `back_office/bulk.rs`), `crates/adapters` (phase 0: the unknown-action decoder; phase 1: a migration narrowing the 083 stats triggers), `ui` (`codeLabels.ts`, catalogues, generated client; phase 4: `pages/AuditLog.vue`), `cli` (`api/admin.rs` `AuditEntry`, the audit table), `deploy/siem`, `tests/heavy/{authz,apk}.sh`, `tests/heavy/db_calls.budget.json`, docs |
| Risk        | low — §7 (no new input, route or credential; the row adds IP and User-Agent to a security-class trail, §9) |

---

## 1. Summary

A publish writes a version row (`published_by`, `published_at`), and on most
kinds a `PackagePublished` notification. It does not write an audit row. Yank,
unyank, deprecate, unlist and delete are all in `access_events`, but publish,
the one action that puts new bytes in front of every consumer, is not. Two
compliance pages already claim it is.

This RFC adds `AccessAction::Publish`, written in `core` by the paths a
publish goes through: `LocalRegistryService::publish` for most kinds, the repo
kinds' `publish_with_quota_rollback` (deb, rpm, pacman, apk) and the Hugging
Face commit, repository and ref writes (§5.1). There is one row for each version written
and one for each publish refused on the caller's rights or the version's
history, and each row carries the caller's IP and User-Agent. Nothing new is
configured: the row reaches the audit log, the export, the seal chain and the
SIEM stream by the same paths every other row takes. The lifecycle actions,
which today record no IP or User-Agent, get the caller's network data the same
way.

### Before / after

```text
# illustrative, one line per row (the API answers JSON, the CLI a table)
# today: GET /api/v1/admin/audit-log?registry=npm-local&package_name=left-pad
2026-12-09T10:04:12Z  alice  yank      left-pad@1.3.0  allowed   ip=—  ua=—
                                       (the publish of 1.3.0 at 09:58 is not there)

# with this RFC
2026-12-09T09:58:40Z  alice  publish   left-pad@1.3.0  allowed   ip=10.2.0.14  ua=npm/11.6.2 …
                                       detail: checksum=sha512-9Fq… size=4182 via=npm
2026-12-09T10:01:03Z  bob    publish   left-pad@1.3.1  denied    ip=10.2.0.77  ua=npm/11.6.2 …
                                       reason: not an owner of left-pad
2026-12-09T10:02:30Z  carol  publish   left-pad@1.3.0  denied    ip=10.2.0.91  ua=npm/11.6.2 …
                                       code: VERSION_EXISTS  reason: left-pad@1.3.0 already exists …
2026-12-09T10:04:12Z  alice  yank      left-pad@1.3.0  allowed   ip=10.2.0.14  ua=batlehub-cli/1.11.0
```

```mermaid
flowchart LR
    subgraph T["today"]
        C1["client PUT"] --> H1["kind handler"] --> F1["write path"]
        F1 --> R1["version row / sidecar"]
        H1 --> N1["PackagePublished<br/>notification"]
        F1 -. "refused: 403 / 409,<br/>no trace" .-> X1["client"]
    end
    subgraph W["with this RFC"]
        C2["client PUT"] --> H2["kind handler<br/>+ caller_net(req)"] --> F2["write path"]
        F2 --> R2["version row / sidecar"]
        F2 --> A2["access_events: publish allowed"]
        F2 -. "refused" .-> D2["access_events: publish denied"]
        H2 --> N2["PackagePublished<br/>notification"]
        A2 --> S2["seal chain · export · SIEM stream"]
        D2 --> S2
    end
```

The row is written where the version is written, below every handler, so the
handlers of a kind never have to opt in. A new kind that adds a write path
outside §5.1 has to opt in once, which the guard test of §14 makes it do.

---

## 2. Motivation

1. **The compliance pages say something the code does not do.**
   `docs/operations/compliance-iso27001.md` control 8.15 reads *"Every
   download, publish, block, grant, purge, config change and authentication
   event in `access_events`, with user, time, IP and user agent"*, marked
   *Implemented* [R2]. `compliance-gdpr.md` describes `access_events` as *"who
   read, published, blocked or signed in"* [R2]. No code path writes a publish
   row: `AccessAction` (`crates/core/src/entities/access_log.rs:10`) has no
   `Publish` variant [R1]. An auditor who filters the log by action finds
   nothing.
2. **A refused publish leaves no trace at all.** A non-owner pushing a version
   of someone else's package, or a client trying to overwrite an immutable
   version, gets a `403` or `409` and the server forgets it. The read side
   already records the equivalent refusals: a denied download is a row, and
   `denied_download_burst.yml` alerts on a burst of them [R3]. A write being
   probed is the stronger signal, and no rule can see it.
3. **"Who published this, from where" cannot be answered.** `published_by`
   gives the user. It gives neither the address nor the client, and it
   disappears with the row when a version is deleted. A leaked token used to
   publish from an unknown host shows up in `token_new_source` only if the
   token was used before. The publish itself is invisible to the SIEM.
4. **The lifecycle rows that do exist carry no network data.**
   `record_lifecycle_action` (`services/local_registry/lifecycle.rs:688`)
   writes `ip_address: None, user_agent: None` for yank, unyank, deprecate,
   unlist and relist [R1]. Those rows exist, but they cannot say where the
   request came from, which control 8.15 also claims.
5. **The notification is not an audit record.** `PackagePublished` is fired
   by the handlers (`publish_and_respond` in `handlers/proxy/common.rs` and
   the handlers that call `publish` directly), not by the write paths, and only
   when a subscription asks for it. It is delivered at most once to a webhook
   and is neither sealed nor exported. RFC 0055 T11 and §10.1 found this gap
   while designing caffeine, and decided it was cross-cutting and belonged in
   its own RFC.

### 2.P Personas and journeys

Personas from `docs/contributing/personas.md` [R4]; none is added.

| Persona | Context | Uses it for | How (client, surface) | Frequency |
| --- | --- | --- | --- | --- |
| P1 Developer | laptop, publishes by hand | publishes; sees nothing new on the wire, but its IP and User-Agent are now kept for the security retention, which `compliance-gdpr.md` states (§11) | any client's publish (`npm publish`, `cargo publish`, `curl -T`) | weekly |
| P2 CI runner | release pipeline with a `releases:publish` token | publishes; its refusals now leave a row | same clients, unattended | every release |
| P5 Security officer | answers the auditor, watches the SIEM | finds who published a version, from where; is alerted on a burst of refused publishes | audit-log page and `GET /api/v1/admin/audit-log?action=publish`, `batlehub-cli admin audit-log --action publish`, the SIEM stream | weekly, and on each incident |
| P3 Operator | runs the instance | nothing to configure; reads the batcher's log if an audit write fails | server log | on incident |
| P4 Namespace admin | owns a team's packages | would ask who published or was refused in the namespace; the audit log is admin-only, so this RFC gives P4 nothing, on purpose (non-goal) | — | — |

**P5: who published this version, from where**

```mermaid
flowchart LR
    A["GET audit-log?action=publish<br/>package_name=left-pad, or the CLI"] --> B["rows: user, IP, User-Agent,<br/>checksum, via"]:::new
    B --> C{"source known?"}
    C -->|no| D["revoke the token named<br/>in detail, yank the version"]
    C -->|yes| E["done"]
    classDef new stroke-width:3px
```

**P2 / attacker: a refused publish is now a signal**

```mermaid
flowchart LR
    A["PUT a version of a<br/>package it does not own"] --> B{"publish checks"}
    B -->|"403 / 409"| C["row: publish / denied"]:::new
    C --> D["SIEM: publish_denied_burst.yml"]:::new
    classDef new stroke-width:3px
```

The developer and the CI runner see no change on the wire: the same status,
the same body. What changes is that the security officer can answer the two
questions of motivations 2 and 3 without asking anyone.

---

## 3. Goals / non-goals

**Goals**

- Every version a publish writes, on every kind and through every entry point
  (a client's `PUT`, a release import, a caffeine import, a Hugging Face
  commit), is one `publish` row with the caller's identity, IP, User-Agent,
  and the coordinate; a scheduled release import, which has no request,
  records its principal and no IP or User-Agent (§15 q12).
- Every publish refused to an authenticated caller for a reason that is about
  its rights or the version's history is a `publish` row with
  `outcome = denied`, repeated refusals from one user and address grouped
  (§15 q14).
- The row reaches the export, the seal chain and the SIEM stream with no code
  of its own.
- The lifecycle actions (yank to relist, delete) carry the caller's IP and
  User-Agent.

**Non-goals**

- **Auditing malformed uploads** (bad archive, bad manifest, oversize body):
  they are client errors, not security events. A row for each would let
  anyone with publish rights fill the security-class trail, which is kept
  longest.
- **Auditing a quota refusal**: decided in §15 q3. It is operational, and the
  quota service has its own metrics.
- **Auditing the refusals the handler answers before the write path** (no
  credential, wrong registry kind, proxy-only registry): the auth middleware
  already records a rejected credential (`credential_rejected`), and the rest
  are routing.
- **A stable code for every `AccessDenied`.** `Denial` carries a message and a
  `credential` flag, no code (`crates/core/src/error.rs:130`) [R1], and it is
  shared by every refusal of the server. A denied publish row carries the
  message in `deny_reason`; giving `Denial` codes is a change to every refusal,
  not to publish.
- **Making the notification complete**: whichever kinds or entry points
  `PackagePublished` misses (the nix and release-import paths are the ones to
  check) is a separate question. Subscribers ask for a notification; the audit
  trail does not wait to be asked.
- **Proxy cache writes**: a cached upstream artifact is not a publish, and
  its download is already a `download` row.
- **Git mirrors (RFC 0056)**: a mirror is filled from a forge the operator
  declared, not published by a caller.
- **Storing the artifact's digest in a new column**: it goes in `detail`,
  which exists and is sealed. Adding a column would mean migrating a sealed
  table for one field.
- **A publish history page in the UI**: the audit log filtered on `publish`
  is that history, and phase 4 gives the page its action filter (§15 q11).
- **A namespace admin's view of the trail**: the audit log stays admin-only.
- **Air-gap import** (`handlers/air_gap.rs`): it seeds cache keys from a
  bundle, which is not a publish.

---

## 4. User-facing design

### 4.1 Configuration

None. There is no switch: a trail that can be turned off for publish is the
gap this RFC closes. The row's class and retention follow from
`AccessAction::is_access_class`, which stays `Download | ViewMetadata` only
(§15 q1). `publish` is therefore security class, kept for
`[audit] security_retention_days` (RFC 0036 §4.2).

### 4.2 Behaviour rules

- **One row per version written.** A publish that stores a version writes one
  `publish` / `allowed` row after the version is committed, and never before.
  If the write rolls back, there is no row.
- **A retry that writes nothing writes no row.** When the bytes are already
  held (`execute_publish_transaction` returns `Ok(false)`, caffeine's r20
  `200`, a replayed Hugging Face commit), the first publish's row already
  records the event. A second row would count one version twice.
- **A refusal writes one `publish` / `denied` row** when the write path
  answers:
  - `CoreError::AccessDenied` (rights, including `releases:overwrite` on a
    replacement, ownership, namespace, organisation, signing policy): `deny_reason` is the `Denial`'s message, `reason_code`
    is empty (§3);
  - `CoreError::Conflict` on the version's history: `reason_code` is a
    `PublishRefusalCode` (§15 q15),
    `VERSION_EXISTS` (an immutable version with other bytes, a held version
    with another digest, a burned coordinate) or `VERSION_NOT_MONOTONIC` (a
    version older than the latest on a monotonic registry), §15 q2.
- **A caller with no `user_id` writes nothing** (§15 q8): a publish needs a
  credential, and a rejected one is already a `credential_rejected` row. So a
  `denied` row always names a `user_id`.
- **Repeated refusals are grouped** (§15 q14, q17): per user, source address
  and package, one row per 60 seconds, carrying in `throttled_count` how many
  were held back since the last one; a count held back with no refusal after
  it is written by a flush once the window has passed, so no count is lost.
  Each package probed is named by at least one row.
- **A same-bytes retry is not a refusal** (§15 q7): on a history `Conflict`
  the write path reads the held version's checksum; the same bytes write no
  row, on every kind, not only caffeine.
- **Every other refusal writes nothing**: `InvalidInput`, `InvalidVersion`,
  `PayloadTooLarge`, `Unprocessable`, `IntegrityFailure`, `QuotaExceeded`
  (§15 q3), a storage or database error, and the `Conflict` *"a publish of this
  version is in progress"* (`publish.rs:982`) [R1], which is a client racing
  its own retry, not a refused right; the pending row will itself end in an
  `allowed` row or in nothing.
- **`detail`** is `checksum=<as stored> size=<bytes> via=<entry point>`,
  plus `token=<id>` when the caller authenticated with a token (its id, never
  its secret, as `AccessEvent::detail` already allows), so P5 can revoke the
  one that published.
  `via` is the registry kind for a client's publish, `release_import` for a
  forge release import, `caffeine_import repo=<repo> ref=<ref>
  commit=<sha>` for a caffeine import, `commit=<sha>` for a Hugging Face
  commit and `huggingface create_repo` or `create_ref kind=… ref=…` for its
  repository and ref writes. It never carries a token's secret or a
  signature's bytes. `signed=true` is added when the publish carried a
  signature, and `overwrite=true` when a repo-kind publish replaced other
  bytes under `releases:overwrite` (§5.3).
- **IP and User-Agent** come from `extractors::caller_net`
  (`crates/web/src/extractors.rs:29`) [R1], the same values a download row
  records, resolved by the proxy-trust rules. An import records the admin's
  request that started it: for a caffeine import its User-Agent is
  `batlehub-cli/…` or the console, not the forge's. A release import is
  scheduled, has no request, and records neither: its row names the import's
  configured principal (§15 q12).
- **`user_id` and `user_role`** are the publisher's `Identity`, as on
  `published_by`.
- **Lifecycle actions** (yank, unyank, deprecate, undeprecate, unlist,
  relist, delete, from the protocol routes and from `bulk.rs`) take the same
  `CallerNet`. A bulk action records the admin's request once per package, as
  it does today, now with the address.
- **Nothing changes for a reader**: the `GET /api/v1/me/downloads` filter is
  on `download`, and a `publish` row never appears in it. A package's download
  count and "last accessed by" (`package_access_stats`) count `download` and
  `view_metadata` rows only, so a publish or a refusal never raises them
  (§6.3, §15 q18). The publish's HTTP
  answer, status and body are unchanged.

### 4.3 Validation

There is no configuration, so there is nothing to validate at boot. A failed
audit write never fails the publish, exactly as for yank today (§10.2 argues
it). In production `record_access` queues the row for the access batcher and
returns at once (`db/packages/mod.rs:403`); the batcher writes it within
100 ms and emits the stream line after the insert, with
`batlehub.audit.persisted = false` when the insert failed
(`access_batch.rs:103-125`) [R1, R3]. The SIEM therefore sees the publish even
when the database row is lost; a crash inside that window loses both. Publish
rows stay batched like every other security row (§15 q9).

### 4.4 API surface

No route changes. `AccessAction` gains the value `publish` and, from phase 0,
`other`, which only a reader produces, for a row whose action this version does
not know; such a row also carries `action_raw`, the stored text (§15 q16).
`AccessEvent.reason_code` stays a `String`; the new `PublishRefusalCode` enum
(`VERSION_EXISTS`, `VERSION_NOT_MONOTONIC`) is the set of values a publish row
puts there (§15 q15), registered explicitly in the OpenAPI document's
`components(schemas(…))` since no field names it. Verdict schemas, whose
`ReasonCode` is unchanged, see neither. The generated TypeScript client is
regenerated (`task dump-spec`, `task ui:generate`).
`GET /api/v1/admin/audit-log?action=publish&package_name=<name>` and the export
accept the new value through `AccessAction::from_wire` (`access_log.rs:390`)
[R1], which stays strict: `?action=pubish` is still a `400` naming the known
actions (`back_office/audit.rs:58`), and `other` is not one of them.

### 4.5 Mocks

The audit-log page has no action or package filter and no IP, User-Agent or
detail column today (`ui/src/pages/AuditLog.vue:321-357`, `382-389`) [R6]:
it filters on a user text field, a registry field, two dates and a
"Denied only" switch, and its rows draw time, user, registry, package
(`name@version`), action (`CodeLabel`: the label, then the raw code in a
muted monospace) and result (a badge, with the refusal's reason under a
`denied` one). The mocks below are drawn from that code. Phase 1 adds one kind
of row; phase 4 adds the filters and the detail (§15 q11). Until phase 4, P5's
path is the CLI and the API.

**Phase 1, English** (P5 opens the page; the new row is the only change):

```text
Audit log
User [Filter by user…]  Registry [Registry…]  From [    ]  To [    ]  (○) Denied only
─────────────────────────────────────────────────────────────────────────────────────
Time              User   Registry   Package         Action             Result
2026-12-09 09:58  alice  npm-local  left-pad@1.3.0  Publish  publish   [Allowed]
2026-12-09 10:01  bob    npm-local  left-pad@1.3.1  Publish  publish   [Denied]
                                                                        not an owner of left-pad
```

**Phase 1, French**, same rows:

```text
Journal d'audit
Utilisateur [Filtrer par utilisateur…]  Registre [Registre…]  Du [    ]  Au [    ]  (○) Refusés uniquement
Date              Utilisateur  Registre   Paquet          Action                 Résultat
2026-12-09 09:58  alice        npm-local  left-pad@1.3.0  Publication  publish   [Autorisé]
2026-12-09 10:01  bob          npm-local  left-pad@1.3.1  Publication  publish   [Refusé]
                                                                                  not an owner of left-pad
```

**Phase 4**, the second row expanded with Enter on its disclosure button, in
both locales. The reason stays where phase 1 draws it, under the badge; the
detail adds what the row does not show.

```text
Audit log   … (○) Denied only   Action [Publish ▾]   Package [left-pad]
▸  2026-12-09 09:58  alice  npm-local  left-pad@1.3.0  Publish  publish   [Allowed]
▾  2026-12-09 10:02  carol  npm-local  left-pad@1.3.0  Publish  publish   [Denied]
                                                       left-pad@1.3.0 already exists and this node is immutable …
     Code: Version already published  VERSION_EXISTS
     IP: 10.2.0.91    User-Agent: npm/11.6.2 node/v24.1.0 …
     Detail: checksum=sha512-Xq… size=4190 via=npm token=tok_7Hc…   Grouped: 3

Journal d'audit   … (○) Refusés uniquement   Action [Publication ▾]   Paquet [left-pad]
▾  2026-12-09 10:02  carol  npm-local  left-pad@1.3.0  Publication  publish   [Refusé]
                                                       left-pad@1.3.0 already exists and this node is immutable …
     Code : Version déjà publiée  VERSION_EXISTS
     IP : 10.2.0.91    User-Agent : npm/11.6.2 node/v24.1.0 …
     Détail : checksum=sha512-Xq… size=4190 via=npm token=tok_7Hc…   Regroupés : 3
```

**The other states**, the page's existing ones, in both locales:

```text
(loading)          Loading…                                    Chargement…
(empty, no filter) No events recorded yet.                     Aucun événement enregistré.
(empty, filtered)  No events match the current filters.        Aucun événement ne correspond aux filtres actuels.
(error)            The audit log could not be loaded.          Le journal d'audit n'a pas pu être chargé.
                   <server message>  [Retry]                   <message du serveur>  [Réessayer]
(other action)     2026-12-09 09:58 … publish  [Allowed]       (a row an older version reads after a rollback,
                                                                §13: no label, the raw code only)
```

They decide that phase 1 needs no new string but the action's label, and
that a row a rolled-back version cannot name is still listed, with its raw
text. The action filter is a single-choice combobox over the actions'
labels; the package filter is a text field sent as the API's
`package_name`. Server-side prose (the refusal's reason) is not translated.
The English label is "Publish", the French « Publication »; the grouped
count is "Grouped" / « Regroupés ».

**CLI**, `batlehub-cli admin audit-log --action publish` (phase 1): the table
(`cli/src/cli/admin.rs:1933` [R6]) gains the version in the package column
and a `Source` column, and `--json` prints every field the server sends,
since `AuditEntry` (`cli/src/api/admin.rs:116-122`) gains them (§6.5).

```text
$ batlehub-cli admin audit-log --action publish --registry npm-local
╭──────────────────────┬───────────┬───────┬─────────┬────────────────┬────────┬────────────╮
│ Time                 │ Registry  │ User  │ Action  │ Package        │ Denied │ Source     │
├──────────────────────┼───────────┼───────┼─────────┼────────────────┼────────┼────────────┤
│ 2026-12-09T09:58:40Z │ npm-local │ alice │ publish │ left-pad@1.3.0 │ no     │ 10.2.0.14  │
│ 2026-12-09T10:02:30Z │ npm-local │ carol │ publish │ left-pad@1.3.0 │ yes    │ 10.2.0.91  │
╰──────────────────────┴───────────┴───────┴─────────┴────────────────┴────────┴────────────╯
2 entry/entries
$ batlehub-cli admin audit-log --action pubish
error: 400 Bad Request: unknown audit action 'pubish'. Known actions: download, …
$ echo $?
1
```

It decides that P5 answers "which version, from where" from the terminal
before phase 4, and that a typo stays an error rather than an empty answer.

---

## 5. Architecture

### 5.1 Where an `allowed` row is written

**Invariant**: every write that makes a version (or, on Hugging Face, a
commit or a ref) visible to consumers goes through one of the paths below,
and each writes one `allowed` row after the write. Files that complete a
version another path records write none.

| Path | Kinds | Writes | Row |
| --- | --- | --- | --- |
| `LocalRegistryService::publish` → `execute_publish_transaction` (`publish.rs:864`), its only caller [R1] | every kind built on `PublishRequest`, both imports, nix | `backend.publish` / `publish_monotonic` | `allowed`, one per version |
| `publish_with_quota_rollback` (`handlers/proxy/repo/publish.rs:63`) [R1] | deb, rpm, pacman, apk | the storage backend directly, plus their `_index/` sidecars | `allowed`, one per package file |
| `hf_commit_finish` (`eco_huggingface_commit.rs:632`) [R1] | huggingface (RFC 0058) | the commit rows and content keys | `allowed`, one per commit |
| `hf_create_repo` (`eco_huggingface.rs:310`) and `hf_create_ref` (`:390`) [R1] | huggingface | a repository's initial commit (`.gitattributes`, `store_new` at `:331`); a branch or tag | `allowed`, `via=huggingface create_repo` or `create_ref kind=<branch\|tag> ref=<name>` |
| `store_publish_file` (`publish.rs:636`) [R1] | Maven's non-POM files (`maven/proxy.rs:274`), Terraform provider binaries and `SHA256SUMS` (`terraform/providers/write.rs:230`, `445`), PyPI (`eco_pypi.rs:174`), nix NARs (`eco_nix.rs:501`) | further files of a version the first path records | none |
| `attach_vsix_signature` (`eco_openvsx.rs:146`, write at `:189`) [R1] | openvsx | the signature archive of a published version | none |

The paths after the first never reach `execute_publish_transaction`; they
check rights themselves and write themselves. So the invariant is not "one
funnel" but "every path in this table", and §14's guard test checks the
table rather than `PublishRequest` literals alone.

```mermaid
sequenceDiagram
    participant C as client
    participant H as kind handler
    participant L as write path (core)
    participant P as PackageRepository::record_access
    participant S as audit stream
    C->>H: PUT (credential, bytes)
    H->>L: request + caller_net(req)
    L->>L: authorize_write · namespace · ownership · history · quota · validator
    alt refused on rights or history (authenticated caller)
        L->>P: publish / denied, deny_reason, code (throttled)
        P->>S: one JSON line
        L-->>H: Err
    else written
        L->>L: write the version
        L->>P: publish / allowed, detail
        P->>S: one JSON line
        L-->>H: Ok
    else same bytes already held
        L-->>H: Ok, no row
    end
    H-->>C: 201 / 200 / 403 / 409
```

This shows that the decision to record is taken in `core`, below the
handler, and that the handler's answer is unchanged; the repo kinds' wrapper,
in `crates/web`, calls the same `pub` core functions `record_publish` and
`record_publish_refusal` (§5.3). `PublishRequest` is built in 23 places: 20
handler literals, nix's core helper and the two imports. The only change at
each of them is one field, and the compiler lists every place that misses it.

### 5.2 Where a `denied` row is written

Refusals are recorded where they are decided, not where a path ends, because
several paths call the checks directly, before any wrapper
(`repo/publish.rs:555-569`, `hf_commit_begin`, the `store_publish_file`
callers). There are four such places, all in `core` [R5]:

1. **`authorize_write`** (`publish.rs:144`) when its action is
   `ReleasesPublish` or `ReleasesOverwrite`: every rights refusal of a
   publish, and of a replacement (`check_overwrite_grant`, `publish.rs:178`;
   `eco_openvsx.rs:171`), goes through it, on every path of §5.1. Callers: `enforce_publish_policy_resolved`
   (`publish.rs:321`), which both the `pub` `enforce_publish_policy`
   (`285`) and `publish` (`736`) reach; the Hugging Face routes
   (`eco_huggingface.rs:138`, `292`, `399`; `eco_huggingface_upload.rs:163`);
   `attach_vsix_signature` (`eco_openvsx.rs:154`). It gains a `&CallerNet`
   parameter; its other callers (yank, delete, the claims) pass theirs for
   phase 2 and record nothing here.
2. **`enforce_publish_policy_resolved`**: its history `Conflict`s, the
   tombstone (`publish.rs:372`) and the immutability check (`577`), and its
   namespace, ownership and signing `AccessDenied`s.
3. **`claim_unowned_package`** (`publish.rs:1112`): its `AccessDenied`, which
   the repo kinds, Maven (`maven/proxy.rs:264`) and Terraform providers
   (`terraform/providers/write.rs:220`) meet after the policy and before their
   write.
4. **`publish_inner`** and **`store_publish_file`**: the backend's
   `Conflict` (an existing version under `immutable = never`, a
   `publish_monotonic` refusal, `republish_answer` at `944` on every kind but
   caffeine) and `store_publish_file`'s own (`658`).

`publish` becomes a thin wrapper around `publish_inner` so that place 4 has
one exit: it keeps the coordinate, the identity and the `CallerNet` before
`req` is moved, and records refusals on the way out. The `allowed` row is
not written there: `publish_inner` writes it itself, as the statement right
after `execute_publish_transaction` returns `true` (`publish.rs:863-866`),
before the first-sight, cache and owner steps that follow (`876-899`), for
the reason §10.2 gives. `publish_inner`'s success value
becomes `(QuotaCheck, bool)`, the `bool` that `execute_publish_transaction`
already returns; its error a private
`PublishRefusal { error: CoreError, code: Option<PublishRefusalCode>, record: bool }`,
so `CoreError` and every caller's `matches!` stay as they are. The refusal is
classified where it is raised, not by reading its message: the in-progress
`Conflict` (`982`) sets `record: false`, and the policy stage, which records
its own refusals (place 2), returns its errors with `record: false` too, so
the wrapper records only what the backend stage raised and no refusal is
written twice.

```mermaid
flowchart TD
    A["publish(req)"] --> B["keep registry, name, version,<br/>publisher, caller"]
    B --> P["enforce_publish_policy_resolved<br/>(records its own refusals)"]
    P --> C["publish_inner(req)"]
    C --> D{"result"}
    D -->|"Ok, version written"| E["no further row: publish_inner<br/>wrote publish / allowed<br/>right after the commit"]
    D -->|"Ok, same bytes held"| F["no row"]
    D -->|"Err(history Conflict)"| G["classify → row: publish / denied"]
    D -->|"any other Err"| H["no row"]
```

**One sink for every `denied` row.** The four places call
`record_publish_refusal(identity, net, coordinate, error)`, which:

- writes nothing when `identity.user_id` is `None`, whatever the identity's
  role (§15 q8): anonymous callers and id-less identities alike;
- classifies a history `Conflict` once (§15 q7): it reads the held version's
  checksum (one read, on the refusal path only, under the same timeout as the
  publish). The same bytes are a retry and write no row; other bytes, or a
  burned coordinate, are `VERSION_EXISTS`; a version not held but older than
  the latest on a monotonic registry is `VERSION_NOT_MONOTONIC`. If that read
  fails, the row is written with no code, and the client's `409` is unchanged;
- skips a refusal raised with `record: false`, such as the in-progress
  `Conflict` (`982`), a client racing its own retry;
- reads the checksum under its own 2-second timeout, not the publish's; a
  timeout is a failed read (a row with no code);
- throttles per `(user_id, source IP, registry, name)` (§15 q14, q17): the
  first refusal in a 60-second window is written, the next ones are counted
  and the count goes into the next written row's `throttled_count`. A count
  with no later refusal is written by a flush once its window has passed, and
  at shutdown, as `CredentialRejectionAudit::flush_held` does
  (`crates/web/src/middleware/auth.rs:120-127`) [R6]. The throttle is
  `RejectionThrottle` (`auth.rs:135`), moved from `crates/web`, where it is
  `pub(crate)`, to `crates/core` and keyed by a generic key, so the two
  audits share one implementation; `LocalRegistryService` holds one, per
  process. With *n* replicas a probe writes up to *n* rows a minute per key,
  which the burst rule's threshold allows for (§6.6).

### 5.3 The other paths

- **Repo kinds**: `publish_with_quota_rollback` already wraps every repo
  publish (`repo/publish.rs:196`, `572`, `776`, `1001`) [R1], but it sees only
  `op`'s `Result<T, AppError>` (`:63-87`). So `op` returns a
  `RepoPublishOutcome { stored: StoredAs, index: Result<(), AppError> }`,
  where `StoredAs` is `Written`, `Replaced` or `SameBytes`, and the index
  regeneration's result is apart from the store's:
  - `Written` and `Replaced` record `allowed` once the sidecar is stored,
    from inside `op`, right after the store and before the regeneration,
    through a recorder the wrapper hands it (§10.2), and whatever the
    regeneration returns, because the next regeneration lists the
    sidecar and the package is then live; `Replaced` (a same-NEVRA publish
    with other bytes, allowed today under `releases:overwrite`) adds
    `overwrite=true` to `detail`;
  - `SameBytes`: before storing, `op` compares the stored sidecar's checksum;
    the same bytes skip the write and the row, but the regeneration **still
    runs**, so a retry repairs an index a first attempt left stale;
  - the client's answer and the quota rollback still follow the combined
    result, as today.

  The operation's `409`s (the NEVRA and pool-file collisions) are
  `AppError::conflict`s raised in `crates/web`; `op` returns them with the
  code `VERSION_EXISTS`, and the wrapper hands the sink a
  `CoreError::Conflict` carrying the same text. The RPM NEVRA `409` is the
  collision RFC 0054 removes for new objects; whichever lands first, the row
  is written the same way. The guard's lines are `repo/publish.rs:585-603`.
- **Hugging Face**: `hf_commit_finish` records `allowed` when
  `hf_commit_write` returns `Ok((_, true))` (a commit written), nothing on
  `Ok((_, false))` (the same commit replayed); its `Conflict`s go to the sink.
  `hf_create_repo` and `hf_create_ref` record `allowed` after their write; a
  `create_repo` with `exist_ok` that finds the repository writes nothing. The
  coordinate is the repository and the commit id or ref is in `detail`.
- **`store_publish_file`, `attach_vsix_signature`**: no `allowed` row; their
  refusals reach the sink through places 1 and 4.

---

## 6. Detailed design

### 6.1 `crates/core`

- `entities/access_log.rs`: `AccessAction::Publish`, with `as_str`
  `"publish"`, an entry in `ALL`, and `from_wire` support. `ecs_category`
  stays `package` (its fallback arm). `is_access_class` is untouched, so the
  row is security class. The doc comment of `AccessEvent::detail`, which today
  says it is for events not about a package, names `publish` as the
  exception.
- `entities/access_log.rs`: a constructor `AccessEvent::publish(package,
  identity, net, result, detail, reason_code)` beside `allowed_download`
  (line 533), so the write paths do not spell out eleven fields each.
- `entities/access_log.rs`: `PublishRefusalCode { VersionExists,
  VersionNotMonotonic }`, serialised `SCREAMING_SNAKE_CASE`, beside
  `AccessAction`, with an `as_str` that fills `AccessEvent.reason_code`;
  `ReasonCode` (`entities/security.rs:94`), the closed set of verdict
  reasons, is untouched (§15 q15).
- `entities/access_log.rs`, phase 0 (§15 q16): a unit variant
  `AccessAction::Other`, so the enum keeps `Copy` and `as_str`'s
  `&'static str`; it is not in `ALL`, `from_wire` never returns it, the
  server never writes it, and it is security class. `AccessEvent` gains
  `action_raw: Option<String>`, the stored text of an `Other` row,
  `#[serde(skip_serializing_if = "Option::is_none")]` so every row with a
  known action serialises exactly as today.
- `entities/audit_seal.rs`: `canonical_row` (line 74) [R6], for an `Other`
  row, writes `action` as the serde spelling of `action_raw` (the stored
  `as_str` text with its `_` removed, since `rename_all = "lowercase"` writes
  `ViewMetadata` as `viewmetadata`) and omits `action_raw`. A phase-0 and a
  phase-1 replica therefore hash the same text for one row.
- `AccessEvent::publish` and the lifecycle constructor keep the first 512
  bytes of the User-Agent, cut on a character boundary (§15 q8).
- `services/local_registry/mod.rs`: `PublishRequest` and
  `PublishPolicyRequest` gain `pub caller: CallerNet`.
- `services/local_registry/publish.rs`: `authorize_write` gains a
  `&CallerNet`; it, `enforce_publish_policy_resolved`, `claim_unowned_package`,
  `publish` and `store_publish_file` call one `pub` `record_publish_refusal`
  sink (§5.2), which holds the anonymous rule, the conflict classification and
  the throttle; a periodic task beside it flushes held counts.
- `services/rejection_throttle.rs` (new): `RejectionThrottle<K>`, moved from
  `crates/web/src/middleware/auth.rs:135`, which then uses it from here.
- `services/local_registry/eco_huggingface.rs`: `hf_create_repo` and
  `hf_create_ref` record `allowed` (§5.3).
- `services/local_registry/publish.rs`: `publish` wraps `publish_inner` as in
  §5.2. A `pub async fn record_publish(&self, …)` writes through
  `package_repo` the way `record_lifecycle_action` does, logging and never
  failing on error. It is called as the statement right after the commit
  (§5.2), so no `.await` that can suspend separates the two (§10.2).
- `services/local_registry/lifecycle.rs` (phase 2): `yank`, `unyank`, `deprecate`,
  `undeprecate`, `unlist`, `relist`, `delete_version` take `&CallerNet`, and
  `record_lifecycle_action` writes it.
- `services/caffeine/import.rs`: `import` gains a `CallerNet` parameter,
  which the admin route that starts it passes from `caller_net`; it has only
  the caller's `Identity` today (line 155).
- `services/release_import/run.rs`: a release import runs on a schedule as its
  configured principal (`release_import/principal.rs`), with no request, so
  its row has that principal's `user_id`, no IP and no User-Agent, and
  `via=release_import schedule=<name>` (§15 q12); the guard test of §14
  exempts it.
- `services/local_registry/eco_nix.rs`: it passes the `CallerNet` its handler
  hands it.
- `services/local_registry/eco_huggingface_commit.rs`: `HfCommitSession`
  carries the `CallerNet`, and `hf_commit_begin` / `hf_commit_finish` record
  as §5.3 says.

### 6.2 `crates/web`

- Every `PublishRequest { … }` literal in `handlers/proxy/**` adds `caller:
  extractors::caller_net(&req)`.
- `handlers/proxy/repo/publish.rs`: `publish_with_quota_rollback` takes the
  `CallerNet` and the coordinate, its `op` returns `RepoPublishOutcome`, and
  it records as §5.3 says.
- `handlers/proxy/huggingface/write.rs`: passes `caller_net` into the commit
  session.
- The lifecycle routes and `handlers/back_office/bulk.rs` pass `caller_net`.
- `handlers/back_office/audit.rs`: nothing. The filter takes `publish`
  through `from_wire`, which stays strict, so an unknown value is still a
  `400`.
- `lib.rs`: `PublishRefusalCode` in the OpenAPI `components(schemas(…))`.

### 6.3 `crates/adapters`

Phase 0: the row mapper decodes the action with `AccessAction::from_wire` and,
when that returns `None`, sets `AccessAction::Other` and `action_raw` to the
stored text, instead of `str_to_action` (`db/packages/mod.rs:321`) failing
the whole read (§15 q16). Every reader keeps the row. The sealing window
(`audit_trail.rs:49-71`) hashes it through `canonical_row` (§6.1), so
`rows_digest` (`entities/audit_seal.rs:116`) is the same whichever version
computes it; retention and erasure (`candidates`, `audit_trail.rs:95-159`)
treat it as security class; the list and the export show `other` with its
`action_raw`. A counter, `batlehub_audit_unknown_action_rows_total`, says a
reader met one. `access_events.action` is `TEXT` with no check constraint
(`migrations/001_init.sql:10`), and both `record_access` implementations
already emit the stream line (`db/packages/mod.rs:414`,
`in_memory/package_repo.rs:158`) [R1].

Phase 1, one migration (`093_access_stats_actions.sql`): the four statement
triggers of `083_package_access_stats.sql` (`access_stats_ins`, `_del`,
`_upd`, `_trunc`, lines 158-170) count only rows whose action is `download`
or `view_metadata`. Today they count every package-scoped row whatever its
action (`batlehub_access_stats_ins`, `083:52-80`) [R6], so a `publish` row,
allowed or denied, would add to the download count Explore sums
(`explore.rs:341-344`) and make its publisher the version's "last accessed
by" (`crud.rs:469-476`); a yank or delete row already does. There is no
back-fill (§15 q18): the retention purge has already removed part of the rows
a recount would need, so past counts stay as they are. The in-memory store
already counts only `Download | ViewMetadata | Block | Unblock`
(`in_memory/package_repo.rs:163-168`), which is why no in-process test sees
it.

### 6.4 `ui`

- `src/config/codeLabels.ts`: `publish: "auditAction.publish"`, and the
  label in the English and French catalogues (« Publication »). The two
  `PublishRefusalCode`s get a label map of their own,
  `PUBLISH_REFUSAL_LABEL_KEYS`, beside the verdict codes' `REASON_LABEL_KEYS`
  (§15 q15).
- The audit log page draws the action through `CodeLabel` and
  `AUDIT_ACTION_LABEL_KEYS` (`AuditLog.vue:421`), so a `publish` row is
  labelled with no further change.
- Phase 4 (§15 q11): `src/pages/AuditLog.vue` gains an action filter and a
  package filter beside the existing ones, read from and written to the query
  string like them, and an expandable row detail (IP, User-Agent, `detail`,
  the reason code through `CodeLabel` and `PUBLISH_REFUSAL_LABEL_KEYS`, and
  the grouped count). Each row's disclosure button is a `<button>` with
  `aria-expanded` and `aria-controls` naming the detail; it opens with Enter
  or Space. Tab order: the existing filters, then action, then package, then
  the rows' buttons. The code label uses the existing `CodeLabel` tokens, so
  its contrast is the badge's. Both catalogues gain the labels (§4.5).
- `ui/openapi.json` and `ui/src/client/`: regenerated.

### 6.5 `cli`

- `cli/src/api/admin.rs`: `AuditEntry` (lines 116-122) gains `ip_address`,
  `user_agent`, `detail`, `reason_code`, `throttled_count` and `action_raw`,
  all `Option`, so `--json`, which prints the decoded struct
  (`cli/src/cli/admin.rs:953-954`), carries them. Today it drops every field
  the struct does not name.
- `print_audit_log_table` (`admin.rs:1933`): the package column prints
  `name@version`, and a `Source` column prints `ip_address` (§4.5).
- `admin audit-log --action` and `export-audit-log --action` take a free
  comma-separated string (`admin.rs:157`, `256`) that the server parses with
  `from_wire` [R1], so `--action publish` works as soon as the server knows
  the value, and a typo is the server's `400`.

### 6.6 `deploy/siem/sigma`

- `publish_denied_burst.yml`: one `source.ip` refused many publishes,
  modelled on `credential_rejected_burst.yml`, since its rows are throttled
  the same way: it fires on `batlehub.audit.throttled_count|gte: 10` on a
  `publish` / `denied` row, or on refusals for more than 5 distinct packages
  from one `source.ip` in 5 minutes, with *n* replicas each writing its own
  row (the note that rule carries). Its lines are in
  `deploy/siem/fixtures/stream.jsonl` and `expected.json` for
  `task siem:check`.

### 6.P Proof against a real client

The real consumer is `npm` as pinned by `tests/heavy/authz.sh`, the
credential-boundary suite, whose `phase_audit` (RFC 0036) already publishes
through the tap, reads the JSON audit stream from the server log
(`audit_count`) and verifies the seal chain with `batlehub-cli audit
verify`. The cases extend that phase rather than adding one, with the same
per-run `npmrc` files and tokens. Each case reads
`GET /api/v1/admin/audit-log?action=publish&registry=<reg>` with the admin
token, and cases 1 to 3 and 6 also the stream line through `audit_count`.
Cases 4 and 7 need steps that do not exist yet and that this RFC adds:

- a same-bytes republish in `phase_caffeine` (`authz.sh:2452`, which uploads
  with `curl --data-binary`); it reads the audit-log API only;
- a repo-kind publish in `tests/heavy/apk.sh`, beside its local publish
  (`apk.sh:404-410`), which drives `batlehub-cli publish`, not the `apk`
  client: `apk` installs, it does not publish.

1. `npm publish` by the package's first publisher succeeds. The wire shows one
   `PUT /<reg>/npm/<pkg>` answered `201`. The audit log then holds exactly one
   `publish` / `allowed` row for `<pkg>@<v>`, whose `user_agent` begins with
   the `npm/` the tap recorded on that `PUT` and whose `ip_address` is not
   empty.
2. **Refusal.** `npm publish` of a new version by a second user who holds
   `releases:publish` but does not own the package exits non-zero. The wire
   shows the `PUT` answered `403`, the version list does not name the
   version, and the audit log holds one `publish` / `denied` row with that
   user's id and the refusal's text in `deny_reason`.
3. **Refusal.** `npm publish` of the version from case 1 again, with other
   bytes, exits non-zero. The wire shows the `PUT` answered `409`, and the
   audit log gains one `denied` row with `reason_code = VERSION_EXISTS` and no
   second `allowed` row.
4. The caffeine phase's new same-bytes republish (answered `200`) adds
   no row. The `publish` row count for that version is still 1.
5. `batlehub-cli --yes package yank <reg>/<pkg>@<v>` adds a `yank` row whose
   `ip_address` is not empty. This is the lifecycle half, motivation 4.
6. The phase's stream holds one `event.action = "publish"` line for case 1,
   with `batlehub.audit.persisted = true`. The phase's closing
   `audit verify` then passes over windows that contain `publish` rows.
7. `apk.sh`'s local `batlehub-cli publish` adds one `publish` / `allowed`
   row with `via=apk`, and a second identical publish adds none: the
   repo-kind path records, once.
8. **Refusal, probe.** The second user of case 2 publishes to three packages
   it does not own, three times each, within a minute: the audit log holds
   three `denied` rows, one per package, and after the window a flushed row
   carries the held-back count; the package list's download count for those
   packages has not moved.

---

## 7. Security

**Rating: low.** No route, parameter, credential or configuration is added;
the change writes rows below checks that already run.

### 7.1 Threat model

```mermaid
flowchart LR
    P["publisher<br/>(releases:publish)"] -- "PUT" --> H["kind handler"]
    X["hostile publisher<br/>or stolen token"] -- "PUT" --> H
    H --> W["write path"]
    W --> DB[("access_events")]
    W --> ST["audit stream → SIEM"]
    O["security officer"] -- "GET audit-log<br/>(admin)" --> DB
```

| STRIDE | Threat | Mitigation | Enforcement | Negative test | Residual |
| --- | --- | --- | --- | --- | --- |
| Repudiation | A publisher denies having pushed a version | One `allowed` row with identity, IP and User-Agent, sealed | `record_publish` after the write; seal chain (RFC 0036) | §14 `allowed_publish_writes_one_row`; §6.P cases 1 and 6 | a crash between commit and row loses one row; `published_by` remains |
| Repudiation | A probe of someone else's package leaves no trace | A `denied` row per rights or history refusal, written where the refusal is decided, grouped per package | the four places of §5.2, one sink; the flush | `non_owner_publish_writes_one_denied_row`, `overwrite_without_grant_writes_one_denied_row`, `rpm_publish_without_grant_writes_one_denied_row`, `maven_jar_without_owner_writes_one_denied_row`, `hf_create_ref_without_grant_writes_one_denied_row`, `rpm_nevra_conflict_writes_one_denied_row`, `two_packages_probed_in_one_window_write_two_rows`, `held_count_is_flushed_after_the_window`; §6.P cases 2, 3, 8 | grouping hides the order of refusals inside a 60 s window for one package, not their count or their targets |
| Tampering | A new handler or kind ships a publish that writes no row | Rows are written in the §5.1 paths, and the guard test lists them | guard test of §14 | the guard test fails on a fixture write that bypasses the paths | a write path added in a form the scan does not match |
| Tampering | A rollback or a mixed-version fleet breaks the seal chain over `publish` rows | Phase 0 keeps an unknown action's stored text, and `canonical_row` hashes it in the serde spelling, so every version seals and verifies the same digest | `AccessAction::Other` + `action_raw`, `canonical_row` (§6.1, §6.3) | `pg_audit_seal_across_phase0_and_phase1`: seal a window holding a `publish` row and a row with a multi-word fake action (`fake_action`) with the phase-0 decoder, verify it with phase 1, and the reverse | a rollback past phase 0, unsupported (§13) |
| Tampering | Refused publishes inflate a package's download count or rewrite its "last accessed by" | The stats triggers count `download` and `view_metadata` rows only | migration 093 (§6.3) | `pg_publish_rows_leave_access_count_at_zero` | none known |
| Information disclosure | A typo in an action filter reads as "no such events" | `from_wire` stays strict; `other` is not a filter value | `back_office/audit.rs:58` | `audit_log_unknown_action_is_400`, also for `other` | — |
| Information disclosure | A token or signature lands in the row | `detail` built from checksum, size, `via` only; `Identity` carries no token | `AccessEvent::publish` | `publish_row_carries_no_secret`: a publish with a bearer token and a signature, the row's text holds neither | — |
| Denial of service | The trail is flooded with `denied` rows | Only rights and history refusals write; never with no `user_id` (§15 q8): the sink's own rule, since `authorize_write` (`publish.rs:144`) checks grants only and an anonymous caller holding a `"*"` grant passes it, to be refused later at `publish.rs:351`; grouped per user, address and package (§15 q14, q17); User-Agent capped at 512 bytes | `record_publish_refusal`, the one sink (§5.2); `AccessEvent::publish` truncates | `anonymous_publish_writes_no_row` on the npm, repo and Hugging Face paths, including an anonymous caller with a `"*"` grant, `idless_identity_writes_no_row`, `thousand_refusals_write_a_bounded_number_of_rows`, `invalid_input_writes_no_row`, `quota_refusal_writes_no_row`, `user_agent_is_capped` (with a multi-byte character at byte 512) | one row per user, address, package and minute per replica, so a probe over many packages writes one row per package; `publish_denied_burst.yml` raises it |
| Spoofing | A forged `X-Forwarded-For` puts a false IP in the row | `caller_net` resolves the IP through the proxy-trust rules | `proxy_trust::client_ip` (`extractors.rs:31`) | existing proxy-trust tests; §14 integration test sends an untrusted `X-Forwarded-For` and reads the peer address | — |

### 7.2 Authentication and authorisation

Unchanged. The row is written after the existing checks decide; reading it
needs the admin audit-log route's existing authorisation.

### 7.3 Input handling and injection

The User-Agent is attacker-chosen text, stored as `TEXT` through bound
parameters and emitted in a JSON field by `tracing`, as for a download row.
Nothing parses it. `caller_net` copies it whole (`extractors.rs:35-39`);
`AccessEvent::publish` and the lifecycle constructor keep its first 512 bytes
(§15 q8). `to_str` accepts visible ASCII only, so the cut never splits a
character.

### 7.4 Secrets and cryptography

No secret is written (§7.1 row 4). The seal chain signs the new rows like any
other; no key or algorithm changes.

### 7.5 Abuse and resource exhaustion

One insert per publish and per refusal, orders of magnitude below the
`download` rows already written (§10.3). The flood a refusal could cause is
§7.1's denial-of-service row: callers with a `user_id` only, one row per
user, address, package and minute per replica. A token holder that probes a
thousand packages writes a thousand rows, which is the evidence wanted, and
the burst rule fires on it.

### 7.6 Existing defences that still hold

Every publish check, the proxy-trust resolution of the caller's IP, the seal
chain and the security-class retention are unchanged; phase 0 changes how an
unknown action is decoded, not what is sealed. The audit write cannot
change the publish's outcome: it runs after the outcome is decided.

---

## 8. Supply chain

No new dependency, image, action or tool: the change reuses `tracing`,
`sqlx` and the existing audit stream, and `task security` is unchanged.

---

## 9. Data and privacy

| Datum | Personal | Where | How long | Who reads it |
| --- | --- | --- | --- | --- |
| Publisher's `user_id` | yes | `access_events`, the export, the SIEM | `[audit] security_retention_days` | admins, the SIEM's readers |
| Caller's IP, User-Agent (capped at 512 bytes; no row at all for an anonymous refusal, §15 q8; none for a scheduled release import) | yes | same | same; **not** truncated by `pseudonymise_after_days`, which applies to access-class rows only (`db/packages/audit_trail.rs:121`) [R1] | same |
| Coordinate, checksum, size, `via` | no | same | same | same |
| Phase 2: the IP and User-Agent of a yank, unyank, deprecate, undeprecate, unlist, relist or delete, today empty | yes | `access_events`, already security class (`audit_trail.rs:29`) | the security retention, never truncated | same |

The IP and User-Agent of a publish are kept whole for the security retention,
like those of a sign-in or a grant: the source of a publish is the evidence an
incident needs. This is the basis `compliance-gdpr.md` already documents for
security-class rows, Article 6(1)(f) [R2]. An erasure request pseudonymises a
`publish` row's `user_id` like any other row's, and keeps its IP and
User-Agent, as for every security-class row. `published_by` on the version
stays: RFC 0036 q5 exempts it from erasure under the same legitimate interest,
"who published this" having to stay answerable for every consumer of the
package, and `gdpr export` lists it under `publications_retained`
(`db/packages/audit_trail.rs:412`) [R6]. So an erased subject's `publish`
row remains linkable to them through the version it names, by design: this
RFC adds the source of a publication 0036 already keeps, under the same basis
(§15 q19). `compliance-gdpr.md` says so beside `published_by`. Past publishes are not back-filled:
no IP or User-Agent was kept for them. `compliance-gdpr.md` names the publish
and lifecycle rows among the security-class rows (§11), which is where a
developer or CI owner learns that their address is kept. Phase 0's
`other` rows are erased and expired like any security-class row, so a
rolled-back instance still honours an erasure request over `publish` rows.

---

## 10. Operability

### 10.1 Observability

- The row itself is the audit trail, and its stream line the SIEM's input.
- A failed batched insert emits the stream line with
  `batlehub.audit.persisted = false`; a batch the database refuses is dropped
  whole and counted by `batlehub_access_events_dropped_total`
  (`access_batch.rs:121`), its rows then existing only as stream lines.
- `batlehub_audit_unknown_action_rows_total` (phase 0) is non-zero only on a
  version older than the rows it reads.
- `publish_denied_burst.yml` alerts on one source refused N publishes in a
  window. No metric is added: the stream already counts.

### 10.2 Failure modes

The audit write **fails open**: a database error on the row never fails the
publish. This is the existing rule for every audit row (yank, download), and
it holds here for one reason: the version has already been committed when the
row is written, so failing the request would tell the client the publish
failed when it did not. On an insert error the stream line is still emitted
with `persisted = false`, and `published_by` / `published_at` remain on the
version. The row is batched (§4.3): a process killed within the batch window
after the `201` loses the row and its stream line, while the version stays;
this window is accepted, as for every other security row (§15 q9). The seal
chain covers the rows that reached the table; a dropped batch is visible
through its counter and its stream lines, not through the seal. The checksum
read of a refusal (§5.2) fails to a row without a code, never to a different
answer.

A client that resets its connection makes actix drop the handler's future
at its next suspension point (actix-http 3.22.5: an I/O error marks the
connection disconnected and the dispatcher returns, dropping the request it
was polling; a clean half-close does not, `h1_allow_half_closed` being on by
default) [R6]. A publish future dropped after its commit and before its row
would leave the version without one. So the row is written as the statement
right after the commit (§5.2, §5.3), and `record_access` enqueues with
`try_send` (`access_batch.rs:52-59`), which never suspends: once the commit
resumes the future, the row is queued in the same poll, and no drop can fall
between them. Two windows remain, both accepted: a reset while the commit
itself is in flight (the database may commit after the future is gone, as
for any write today), and a full queue, where `record_access` falls back to
an inline insert that does suspend (`db/packages/mod.rs:405-412`).

### 10.3 Performance and capacity

One insert per version written and per refusal recorded, batched. The
batcher writes within 100 ms, inside the window `db_calls.py` waits for
(`settle`, 0.4 s), so the `local-publish` arm of
`tests/heavy/db_calls.budget.json` moves from cold 19 / warm 15 to 20 / 16,
updated in the same change with a check that the extra statement is the
`access_events` insert. A refused publish adds one checksum read, bounded at
2 seconds. The stats triggers' new `WHERE` on the action makes each insert
cheaper for non-access rows, not dearer.

---

## 11. Other concerns

- Accessibility: phase 1 adds one label in an existing table and changes no
  focus, contrast or announcement. Phase 4 adds two filters and a disclosure
  button per row: their keyboard order, `aria-expanded` / `aria-controls`
  wiring and the code label's contrast are in §6.4, and its component tests
  check the keyboard (§14).
- i18n: « Publication » / "Publish", « Regroupés » / "Grouped" and the two
  reason codes' labels, in the English and French catalogues (§4.5).
- Documentation:
  - `docs/operations/siem.md` § *What is recorded*: `publish` in the list,
    its `detail` and the new rule.
  - `docs/operations/compliance-iso27001.md` 8.15 and `compliance-gdpr.md`:
    the sentences become true; they are re-read rather than rewritten, and the
    lifecycle rows' IP is mentioned.
  - `docs/operations/siem.md` and the audit-log guide page: the two
    `PublishRefusalCode`s and the grouped `throttled_count` on `publish` rows.
  - The `docs/guide/` audit-log page: `publish` in the action table.
  - RFC 0055 §10.1 / T11: a pointer to this RFC.
  - `compliance-gdpr.md`, the `published_by` row: the publish row's IP and
    User-Agent are kept with it under the same basis (§9).
- Compliance: closes the gap between ISO 27001 8.15 as documented and the
  code (motivation 1).
- Licensing: unaffected.

**Deliberately untouched**, so reviewers do not go looking:

- `crates/web/src/services/notification/**`: the notification stays a
  subscription, per the non-goals.
- `migrations/`: no column, no constraint; the one migration narrows the 083
  stats triggers (§6.3).
- `AccessAction::is_access_class`: leaving it alone is the decision (§15 q1).
- `services/audit_trail.rs` (seals, erasure, export): the logic is unchanged;
  phase 0 changes how the adapter decodes an action and how `canonical_row`
  spells an `other` one (§6.1, §6.3).
- `published_by` and its erasure exemption (RFC 0036 q5).
- `entities/security.rs`: `ReasonCode` and every verdict schema (§15 q15).
- `crates/web/tests/authz_matrix.rs`: no route is added.
- `CoreError`: refusal codes travel in the private `PublishRefusal` (§5.2).

---

## 12. Alternatives considered

| Alternative | Why rejected |
| --- | --- |
| Write the row in `publish_and_respond` and the handlers that call `publish` directly | `release_import`, `caffeine import`, nix's narinfo, the repo kinds and Hugging Face do not go through it, and a new handler that forgets the helper ships an unaudited publish. The four write paths of §5.1 are four places to get right, not the 23 sites that build a `PublishRequest`. |
| Route the repo kinds and Hugging Face through `LocalRegistryService::publish` first | The right end state, but a rewrite of two publish protocols (sidecars and repodata, the commit session) to add an audit row; recording in their existing write paths costs one call each. |
| Derive the audit from `local_packages` (a view over `published_by`, `published_at`) | It has no IP, no User-Agent and no refusal, and the row disappears with a deleted version. Those are three of the four motivations. |
| Make the `PackagePublished` notification the record | It is delivered at most once, only to subscribers, and is neither sealed nor exported. An auditor cannot query it. |
| Record every refusal, including malformed uploads | Anyone with publish rights could fill the security-class trail, the class kept longest, with 400s. A burst rule would fire on a broken CI job, not on an attack. |
| A row for the same-bytes retry too | It counts one version twice. A CI pipeline that retries on a timeout looks like two publishes, and nothing was written the second time. |
| Leave the lifecycle IP for later | It is the same `CallerNet` plumbing through the same service, and control 8.15 claims it today (§15 q4). |
| Do nothing and correct the compliance pages | Leaves motivations 2 to 4 open, and an ISO 27001 8.15 control that cannot be claimed. |

---

## 13. Rollout and compatibility

- **Default behaviour**: on from the release that ships it, with no switch.
  Existing trails gain `publish` rows from that point. Past publishes are not
  back-filled.
- **Config migration**: none. `CURRENT_CONFIG_VERSION` does not move.
- **Volume**: one row per version published and one per refusal recorded
  (§10.3).
- **API**: `AccessAction` gains `publish` (phase 1) and `other` (phase 0),
  `AccessEvent` an optional `action_raw`, and `PublishRefusalCode` is a new
  schema. A client that matches them exhaustively (the generated TypeScript
  client is regenerated in the same change) sees new variants; every existing
  row serialises as before. The CLI's `AuditEntry` reads `action` as a string
  and ignores unknown fields, so an older CLI still decodes the answer.
- **Rollback**: today a revert breaks the trail. The old binary's
  `str_to_action` (`db/packages/mod.rs:321`) turns an unknown action into
  `CoreError::Database`, and the readers collect rows into one `Result`
  (`explore.rs:64`, `168`; `audit_trail.rs:70`, `158`, `399`), so one
  `publish` row fails the audit-log list, the export, the sealing window,
  retention and the GDPR export for its whole range. Phase 0 (§15 q10, q13)
  removes this: released one version ahead, every reader decodes an unknown
  action to `other` with its stored text and keeps it, so a rolled-back
  instance lists, exports, seals, expires and erases `publish` rows, and
  seals the same digest as the newer version. **A rollback past phase 0 is
  unsupported**: deleting the `publish` rows would break the digest of every
  sealed window holding one, and the stats triggers would rewrite the counts.
- **Stats**: migration 093 changes what the download counts count from the
  release that ships it; its reverse restores the 083 triggers.
- **Rolling upgrade**: phase 1 requires every replica to run phase 0 first.
  A fleet mixing a pre-phase-0 replica with a phase-1 one fails as a rollback
  past phase 0 does, so phase 0 is not skipped and its release notes say so.
---

## 14. Test plan

- **Unit** (`crates/core/src/services/local_registry/tests.rs`):
  `allowed_publish_writes_one_row` (with the request's `CallerNet` and
  `detail`); `non_owner_publish_writes_one_denied_row` (the `Denial`'s text in
  `deny_reason`); an immutable overwrite writes one `denied` row with
  `VERSION_EXISTS`; a monotonic refusal writes one with
  `VERSION_NOT_MONOTONIC`; a same-bytes retry writes none; the in-progress
  `Conflict` writes none; `invalid_input_writes_no_row`;
  `quota_refusal_writes_no_row`; `anonymous_publish_writes_no_row`;
  `same_bytes_retry_on_npm_writes_no_row`; `user_agent_is_capped`;
  `store_publish_file_conflict_writes_one_denied_row`;
  `hf_create_ref_without_grant_writes_one_denied_row`;
  `idless_identity_writes_no_row`;
  `thousand_refusals_write_a_bounded_number_of_rows` (the throttle);
  `two_packages_probed_in_one_window_write_two_rows`;
  `held_count_is_flushed_after_the_window`;
  `overwrite_without_grant_writes_one_denied_row`;
  `policy_refusal_is_recorded_once` (place 2, not again by the wrapper);
  `a_failed_checksum_read_writes_a_row_without_a_code`; a failed audit write
  leaves the publish `Ok`;
  `publish_row_carries_no_secret`, also on the repo-kind and Hugging Face
  paths, whose refusal text is passed through.
- **Unit** (`entities/access_log.rs`): `publish` round-trips through
  `from_wire`, is in `ALL`, is not access class, and is ECS `package`; the
  count pinned at line 800 moves by one. Phase 0: `other` is not in `ALL` and
  `from_wire("other")` is `None`; a row with a known action serialises
  byte-for-byte as before (no `action_raw` key); `canonical_row` of an
  `other` row with `action_raw = "view_metadata"` equals that of a
  `ViewMetadata` row with the same fields.
- **Unit** (`lifecycle.rs`): each lifecycle action records the `CallerNet`
  it is given.
- **Unit** (`eco_huggingface_commit.rs`, `eco_huggingface.rs`): a written
  commit records one row, a replayed commit none, a refused `begin` one
  `denied`; `create_repo` and `create_ref` record one row each, and
  `create_repo` with `exist_ok` on an existing repository none.
- **Integration** (`crates/web/tests/`): one test per path family: the helper
  path (`publish_and_respond`), a direct caller (npm), an import (caffeine),
  each repo kind (deb, rpm, pacman, apk) with
  `rpm_nevra_conflict_writes_one_denied_row`, and a Hugging Face commit and
  its replay; `rpm_publish_without_grant_writes_one_denied_row` and
  `maven_jar_without_owner_writes_one_denied_row`, whose refusals start in
  web handlers; a repo-kind same-bytes retry that regenerates the index and
  writes no row; a repo-kind replacement under `releases:overwrite` that
  writes one row with `overwrite=true`; `audit_log_unknown_action_is_400`.
  Each publishes through the HTTP route with a `User-Agent` and an
  `X-Forwarded-For` from a trusted proxy, then reads the row back through
  `GET /api/v1/admin/audit-log?action=publish`; one sends the header from an
  untrusted peer and reads the peer address.
- **Guard** (integration), scanning the source as
  `every_test_file_is_a_module` does, over `crates/web/src/handlers` **and**
  `crates/core/src/services/local_registry`:
  - every `PublishRequest` literal sets `caller` from `caller_net`, so a new
    handler cannot pass `CallerNet::unknown()`;
  - every call of `.store(`, `store_new(`, `store_bytes(` and
    `store_publish_file(` is inside a §5.1 path, or inside a function on an
    allow-list of the writes that are not publishes: the conda channel
    indexes (`conda.rs:683`, `1296`), the vsx signature archive
    (`eco_openvsx.rs:189`, recorded as a refusal only) and
    `vsx/signing.rs`, the air-gap import (`handlers/air_gap.rs`), the
    lifecycle writes (`lifecycle.rs`), the repo kinds' index writes
    (`regenerate_*` in `repo/publish.rs`), the release import's scheduled
    principal. The list is by enclosing function, so a new write inside an
    allowed function is still caught only if it is a new function;
  - every `authorize_write(…, ReleasesPublish` passes a `CallerNet`.
- **Phase 0** (`crates/adapters/tests/pg_*.rs`): a row with an unknown action
  is returned by the audit-log list and the export as `other` with its stored
  text, sealed and verified with the same digest
  (`pg_audit_seal_across_phase0_and_phase1`, in both directions, with
  `publish` and a multi-word `fake_action`), expired with the security class
  and pseudonymised by an erasure request.
- **Stats** (`pg_*`): `pg_publish_rows_leave_access_count_at_zero`: an
  allowed and a denied `publish` row leave `access_count` and
  `last_accessed_by` as they were; a `download` row still counts.
- **CLI** (`cli/tests/integration.rs`): `admin audit-log --json` prints
  `ip_address`, `user_agent` and `detail`; the table shows `name@version`.
- **UI** (phase 4): component tests of the two filters and the row detail,
  keyboard included.
- **Postgres** (`crates/adapters/tests/pg_*.rs`): a `publish` row recorded
  through the access batcher is read back, and an insert failure emits the
  stream line with `persisted = false`; the in-process tests use the
  in-memory repository and never reach the batcher.
- **SIEM** (`task siem:check`): `publish_denied_burst.yml` fires on its
  fixture and stays silent on a run of allowed publishes.
- **Heavy** (`tests/heavy/authz.sh`, `tests/heavy/apk.sh`): §6.P.
- **Existing suites** that must pass unchanged: `audit_trail` (seals and
  erasure over a new action), `upstream_audit.rs`, `authz_matrix.rs`, the
  `pg_*` audit suites, `db_calls` with its `local-publish` budget moved by one,
  and every
  `local_*_registry.rs` file (each one publishes and must keep doing so).

---

## 15. Decisions and open questions

### Resolved

| # | Question | Decision |
| --- | --- | --- |
| 1 | Is `publish` security class or access class? | **Security** (`is_access_class` untouched). A publish changes what every consumer installs, so it is kept as long as a grant or a block; its volume is too small for the shorter class to matter. As the draft recommended. |
| 2 | Does a `Conflict` get a `reason_code`? | **Yes, two codes**, `VERSION_EXISTS` and `VERSION_NOT_MONOTONIC`, carried by the private `PublishRefusal` (§5.2), as a `PublishRefusalCode` (q15). A SIEM rule then tells an overwrite attempt from a CI pipeline publishing out of order without parsing prose. As the draft recommended. |
| 3 | Is a `QuotaExceeded` refusal recorded? | **No.** It says nothing about the caller's rights; the quota service has its own metrics. As the draft recommended. |
| 4 | Does the lifecycle half (motivation 4) land in this RFC? | **Yes, phase 2.** Same plumbing, and control 8.15 claims it today. As the draft recommended. |
| 5 | Where is the row written? | **In each of the four write paths, below every handler** (§5.1): `LocalRegistryService::publish`, `publish_with_quota_rollback`, `hf_commit_finish`, and `hf_create_repo` / `hf_create_ref`. Earlier drafts named the first alone; the repo kinds and Hugging Face write without it, and the third review counted the fourth. |
| 6 | Where are refusals recorded, given they do not all pass through the three paths? | **In `core`, where each refusal is decided**, through one sink (§5.2): `authorize_write` for `ReleasesPublish`, `enforce_publish_policy_resolved`, `claim_unowned_package`, `publish_inner` and `store_publish_file`. Decided as "in `core`" after the first review; the second review found that `publish` calls `enforce_publish_policy_resolved`, not the `pub` wrapper, and that Hugging Face, Maven, Terraform and vsix refuse through `authorize_write` and `claim_unowned_package`, so the places are those, unchanged in principle. |
| 7 | How is a same-bytes retry told from an overwrite on the non-caffeine kinds? | **One read of the held checksum on a history `Conflict`** (§5.2); the repo kinds compare the stored sidecar's checksum before writing (§5.3): same bytes no row, other bytes `VERSION_EXISTS`, older than the latest `VERSION_NOT_MONOTONIC`. Raised by the last review. As recommended. |
| 8 | Are anonymous refusals recorded? | **No**, for any identity without a `user_id` (second review), and the User-Agent is capped at 512 bytes (§4.2, §7.1). A publish needs a credential; a rejected one is already `credential_rejected`. Raised by the last review. As recommended. |
| 9 | Is a publish row batched or written inline? | **Batched, like every other security row**; the window of about 100 ms is stated in §4.3 and §10.2. Raised by the last review. As recommended. |
| 10 | How does a rollback survive `publish` rows? | **Phase 0, one version ahead** (§13); how it decodes an unknown action is q13. Raised by the last review. As recommended. |
| 11 | Does the audit-log page gain filters and row detail? | **Yes, phase 4**: action and package filters, an expandable row detail with IP, User-Agent, `detail` and the reason code (§6.4). P5 uses the API and the CLI until then. Raised by the last review. As recommended. |
| 12 | What does a scheduled release import record? | **Its configured principal as `user_id`, no IP or User-Agent**, `via=release_import schedule=<name>`; the guard test exempts it (§6.1). Raised by the last review. As recommended. |
| 13 | How does phase 0 decode an unknown action? | **Kept, not skipped** (§6.3), its representation refined by q16: sealed by its stored text, security class for retention and erasure, shown raw. Skipping it, the first answer to q10, would have sealed windows without the `publish` rows (a false tampering report on the next upgrade) and left them out of erasure and retention. Raised by the second review. As recommended. |
| 14 | Are repeated `denied` rows limited? | **Grouped**, one row per 60 s with `throttled_count`, as `credential_rejected` is (§5.2); the key, first per user and source address, is per package since q17. Any token holder, even read-only, can otherwise write one security-class row per attempt. Raised by the second review. As recommended. |
| 15 | Where do `VERSION_EXISTS` and `VERSION_NOT_MONOTONIC` live? | **In a new `PublishRefusalCode` enum** with its own UI label map; `ReasonCode` stays the closed set of verdict reasons and no verdict schema changes. Raised by the second review. As recommended. |

| 16 | How is an unknown action represented in phase 0? | **A unit variant `AccessAction::Other` plus `AccessEvent.action_raw`** (§6.1, §6.3), with `canonical_row` writing the raw text in the serde spelling. A derived `Unknown(String)` would have dropped `Copy` from about a hundred uses, serialised as `{"unknown":…}` (a digest that differs between versions, a schema change that breaks the CLI), and a total `from_wire` would have turned `?action=typo` from a `400` into an empty answer. Raised by the third review. As recommended. |
| 17 | What is the grouping key of `denied` rows? | **`(user_id, source IP, registry, name)`, with a flush of held counts** (§5.2). Per user and address alone, a token probing fifty packages left one row naming the first, and a count with no later refusal was lost. Raised by the third review. As recommended. |
| 18 | Do `publish` rows count as downloads? | **No: migration 093 restricts the 083 stats triggers to `download` and `view_metadata`, without back-fill** (§6.3). The triggers count every package-scoped row today, so publishes and refusals would inflate download counts and name the publisher "last accessed by"; the retention purge makes an exact recount impossible. Raised by the third review. As recommended. |
| 19 | Does erasure reach a publish row through `published_by`? | **No, consistently with RFC 0036 q5** (§9): `published_by` is retained under legitimate interest, and the publish row's IP and User-Agent are kept under the same basis; `gdpr export` lists them. Raised by the third review, which proposed pseudonymising `published_by`; that would reopen 0036 q5. As recommended. |

### Still open

_None._

---

## 16. Implementation phases

| Phase | Content |
| --- | --- |
| 0 | `AccessAction::Other` with `action_raw` in the decoder and `canonical_row`, kept by every `access_events` reader, with its counter and the cross-version seal test, released **one version ahead** of phase 1, and not skippable by an upgrade (§13, §15 q10, q13). |
| 1 | `AccessAction::Publish`, `PublishRefusalCode`, the refusal sink with its per-package throttle (moved to core) and flush, migration 093, `PublishRequest::caller`, the wrapper with allowed and denied rows, the repo-kind and Hugging Face paths of §5.1, `db_calls`' budget, every handler and both imports passing `caller_net`. Unit, integration and guard tests. UI labels, OpenAPI and generated client, the CLI's `AuditEntry` and table. `siem.md` and the compliance pages re-read. Useful on its own: it closes motivations 1 to 3. |
| 2 | `CallerNet` through the lifecycle actions and `bulk.rs`, with tests. This closes motivation 4. |
| 3 | `publish_denied_burst.yml` and its fixture. The §6.P cases in `authz.sh` and `apk.sh`, with the two steps they add. RFC 0055 pointer. |
| 4 | The audit-log page's action and package filters and row detail, with mocks in both locales and component tests (§15 q11). |

---

## 17. References and sources

- [R1] The tree at `11302218` (2026-12-19):
  `crates/core/src/entities/access_log.rs` (`AccessAction` line 10,
  `from_wire` 390, `CallerNet` 443, `AccessEvent` 462 with `detail` and
  `reason_code`, `allowed_download` 533);
  `crates/core/src/error.rs:130` (`Denial`, no code);
  `crates/core/src/services/local_registry/publish.rs` (`execute_publish_transaction`
  called once at 864; `enforce_publish_policy` 285 with its `Conflict` sites 372 and 577; `store_publish_file` 636 with its `Conflict` at 658; `republish_answer` 944, caffeine-only; `Conflict` sites 960 and 982);
  `services/local_registry/lifecycle.rs:688` (`record_lifecycle_action`,
  `ip_address: None` at 708);
  `crates/web/src/handlers/proxy/repo/publish.rs` (`publish_with_quota_rollback`
  63, its four callers 196, 572, 776, 1001);
  `services/local_registry/eco_huggingface_commit.rs` (`PublishPolicyRequest`
  252, `hf_commit_finish` 632);
  `crates/web/src/extractors.rs:29` (`caller_net`);
  `crates/adapters/src/db/packages/audit_trail.rs:121` (pseudonymisation
  limited to access-class actions);
  `crates/adapters/src/db/packages/mod.rs:414` and
  `in_memory/package_repo.rs:158` (stream emission);
  `cli/src/cli/admin.rs:157`, `256` (free-text `--action`).
- [R2] `docs/operations/compliance-iso27001.md` line 51 (control 8.15),
  `docs/operations/compliance-gdpr.md` lines 26 and 52, at `11302218`.
- [R3] `docs/operations/siem.md` § *Field reference*
  (`batlehub.audit.persisted`) and `deploy/siem/sigma/denied_download_burst.yml`,
  at `11302218`.
- [R4] `docs/contributing/personas.md` at `11302218`.
- [R5] Second review, the tree at `11302218`: `authorize_write`
  (`publish.rs:144`) and its `ReleasesPublish` callers (`publish.rs:321`,
  `eco_huggingface.rs:138`, `292`, `399`, `eco_huggingface_upload.rs:163`,
  `eco_openvsx.rs:154`); `publish` calling `enforce_publish_policy_resolved`
  (`publish.rs:736`); `claim_unowned_package` (`1112`); `hf_create_repo`
  (`eco_huggingface.rs:310`), `hf_create_ref` (`390`);
  `attach_vsix_signature` (`eco_openvsx.rs:146`); `RejectionThrottle`
  (`crates/web/src/middleware/auth.rs:135`); `rows_in` and `candidates`
  (`db/packages/audit_trail.rs:49-71`, `95-159`), `rows_digest`
  (`entities/audit_seal.rs:116`); `ReasonCode`'s doc comment
  (`entities/security.rs:90-94`); `batlehub_access_events_dropped_total`
  (`access_batch.rs:121`); the `AccessAction::ALL` count (`access_log.rs:800`);
  `db_calls.py`'s `settle` and `tests/heavy/db_calls.budget.json`
  (`local-publish` cold 19 / warm 15); `tests/heavy/apk.sh:404-410`,
  `authz.sh:2452`.
- RFC 0036 (audit trail, seal chain, retention classes), RFC 0055 §10.1 and
  T11 (where the gap was found).
- [R6] Third review, the tree at `11302218` (2026-12-19):
  `AccessAction`'s derive (`Copy`, `rename_all = "lowercase"`,
  `access_log.rs:7-8`) and `canonical_row` hashing its serde JSON
  (`entities/audit_seal.rs:74-75`); `parse_actions` answering `400` through
  `from_wire` (`back_office/audit.rs:50-62`) and the query field
  `package_name` (`:22`); the 083 stats triggers counting every action
  (`migrations/083_package_access_stats.sql:52-80`, `158-170`);
  `CredentialRejectionAudit::flush_held` and the per-replica note
  (`crates/web/src/middleware/auth.rs:115-130`);
  `credential_rejected_burst.yml` (`throttled_count|gte: 10`);
  `check_overwrite_grant` (`publish.rs:178-191`); the in-progress
  `Conflict` (`publish.rs:982`); the CLI's `AuditEntry`
  (`cli/src/api/admin.rs:116-122`) and table (`cli/src/cli/admin.rs:1933`),
  the global `--yes` (`cli/src/cli/mod.rs:61`); `AuditLog.vue:318-440` and
  the `auditLog` / `accessCheck` catalogue keys; RFC 0036 q5 and
  `publications_retained` (`db/packages/audit_trail.rs:412`). Checked after
  the review, 2026-12-19: actix-http 3.22.5 (`Cargo.lock`)
  `src/h1/dispatcher.rs:1146-1150` (an I/O error calls `client_disconnected`,
  setting `WRITE_DISCONNECT`) and `1578-1581` (the dispatcher returns, the
  request future dropped with it), `src/config.rs:211` (`h1_allow_half_closed:
  true`); `AccessBatcher::send` is a `try_send` (`access_batch.rs:52-59`);
  `publish` runs first-sight, cache invalidation and owner registration after
  the commit (`publish.rs:863-899`). `db_calls.py` counts a statement the
  batcher runs outside the request span, reported as `spawned` (lines 9, 116),
  so the budget's +1 holds.
