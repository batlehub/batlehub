# RFC 0057 — Publish audit events

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Draft                                                         |
| Short       | Publish audit                                                 |
| Settles     | Every publish, allowed or refused, is a row in the audit trail with who, from where and what |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-12-09                                                    |
| Supersedes  | —                                                             |
| Touches     | `crates/core`, `crates/web`, `cli`, `ui`, `deploy/siem`, `tests/heavy/authz.sh`, docs |

---

## 1. Summary

A publish writes a version row (`published_by`, `published_at`), and on most
kinds a `PackagePublished` notification. It does not write an audit row. Yank,
unyank, deprecate, unlist and delete are all in `access_events`, but publish,
the one action that puts new bytes in front of every consumer, is not. Two
compliance pages already claim it is.

This RFC adds `AccessAction::Publish`, written by the one funnel every kind
goes through (`LocalRegistryService::publish`). There is one row for each
version written and one for each publish the funnel refuses, and each row
carries the caller's IP and User-Agent. Nothing new is configured: the row
reaches the audit log, the export, the seal chain and the SIEM stream by the
same paths every other row takes. The lifecycle actions, which today record
no IP or User-Agent, get the caller's network data the same way.

### Before / after

```text
# today: GET /api/v1/admin/audit-log?registry=npm-local&package=left-pad
2026-12-09T10:04:12Z  alice  yank      left-pad@1.3.0  allowed   ip=—  ua=—
                                       (the publish of 1.3.0 at 09:58 is not there)

# with this RFC
2026-12-09T09:58:40Z  alice  publish   left-pad@1.3.0  allowed   ip=10.2.0.14  ua=npm/11.6.2 …
                                       detail: checksum=sha512-9Fq… size=4182 via=npm
2026-12-09T10:01:03Z  bob    publish   left-pad@1.3.1  denied    ip=10.2.0.77  ua=npm/11.6.2 …
                                       reason: not an owner of left-pad
2026-12-09T10:04:12Z  alice  yank      left-pad@1.3.0  allowed   ip=10.2.0.14  ua=batlehub-cli/1.11.0
```

```mermaid
flowchart LR
    subgraph T["today"]
        C1["client PUT"] --> H1["kind handler"] --> F1["LocalRegistryService::publish"]
        F1 --> R1["local_packages row"]
        H1 --> N1["PackagePublished<br/>notification"]
        F1 -. "refused: 403 / 409,<br/>no trace" .-> X1["client"]
    end
    subgraph W["with this RFC"]
        C2["client PUT"] --> H2["kind handler<br/>+ caller_net(req)"] --> F2["LocalRegistryService::publish"]
        F2 --> R2["local_packages row"]
        F2 --> A2["access_events: publish allowed"]
        F2 -. "refused" .-> D2["access_events: publish denied"]
        H2 --> N2["PackagePublished<br/>notification"]
        A2 --> S2["seal chain · export · SIEM stream"]
        D2 --> S2
    end
```

The row is written where the version row is written, below every handler. A
kind therefore cannot ship a publish route that skips it: the audit trail
covers every publish route without any of them having to opt in.

---

## 2. Motivation

1. **The compliance pages say something the code does not do.**
   `docs/operations/compliance-iso27001.md` control 8.15 reads *"Every
   download, publish, block, grant, purge, config change and authentication
   event in `access_events`, with user, time, IP and user agent"*, marked
   *Implemented*. `compliance-gdpr.md` describes `access_events` as *"who read,
   published, blocked or signed in"*. No code path writes a publish row:
   `AccessAction` (`crates/core/src/entities/access_log.rs:10`) has no
   `Publish` variant. An auditor who filters the log by action finds nothing.
2. **A refused publish leaves no trace at all.** A non-owner pushing a version
   of someone else's package, or a client trying to overwrite an immutable
   version, gets a `403` or `409` and the server forgets it. The read side
   already records the equivalent refusals: a denied download is a row, and
   `denied_download_burst.yml` alerts on a burst of them. A write being probed
   is the stronger signal, and no rule can see it.
3. **"Who published this, from where" cannot be answered.** `published_by`
   gives the user. It gives neither the address nor the client, and it
   disappears with the row when a version is deleted. A leaked token used to
   publish from an unknown host shows up in `token_new_source` only if the
   token was used before. The publish itself is invisible to the SIEM.
4. **The lifecycle rows that do exist carry no network data.**
   `record_lifecycle_action` (`services/local_registry/lifecycle.rs:677`)
   writes `ip_address: None, user_agent: None` for yank, unyank, deprecate,
   unlist and relist. Those rows exist, but they cannot say where the request
   came from, which control 8.15 also claims.
5. **The notification is not an audit record.** `PackagePublished` is fired
   by the handlers (`publish_and_respond` in `handlers/proxy/common.rs` and six
   direct callers), not by the funnel, and only when a subscription asks for
   it. It is delivered at most once to a webhook and is neither sealed nor
   exported. RFC 0055 T11 and §10.1 found this gap while designing caffeine,
   and decided it was cross-cutting and belonged in its own RFC.

---

## 3. Goals / non-goals

**Goals**

- Every version a publish writes, on every kind and through every entry point
  (a client's `PUT`, a release import, a caffeine import), is one `publish`
  row with the caller's identity, IP, User-Agent, and the coordinate.
- Every publish the funnel refuses for a reason that is about the caller or
  the version's history is one `publish` row with `outcome = denied`.
- The row reaches the export, the seal chain and the SIEM stream with no code
  of its own.
- The lifecycle actions (yank to relist) carry the caller's IP and
  User-Agent.

**Non-goals**

- **Auditing malformed uploads** (bad archive, bad manifest, oversize body):
  they are client errors, not security events. A row for each would let
  anyone with publish rights fill the security-class trail, which is kept
  longest.
- **Auditing the refusals the handler answers before the funnel** (no
  credential, wrong registry kind, proxy-only registry): the auth middleware
  already records a rejected credential (`credential_rejected`), and the rest
  are routing.
- **Making the notification complete**: whichever kinds or entry points
  `PackagePublished` misses (the nix and release-import paths are the ones to
  check) is a separate question. Subscribers ask for a notification; the audit
  trail does not wait to be asked.
- **Proxy cache writes**: a cached upstream artifact is not a publish, and
  its download is already a `download` row.
- **Storing the artifact's digest in a new column**: it goes in `detail`,
  which exists and is sealed. Adding a column would mean migrating a sealed
  table for one field.
- **A publish history page in the UI**: the audit log page filtered on
  `publish` is that page.

---

## 4. User-facing design

### 4.1 Configuration

None. There is no switch: a trail that can be turned off for publish is the
gap this RFC closes. The row's class and retention follow from
`AccessAction::is_access_class`, which stays `Download | ViewMetadata` only.
`publish` is therefore security class, kept as long as `[audit]` keeps
security rows (RFC 0036 §4.2).

### 4.2 Behaviour rules

- **One row per version written.** A publish that stores a version writes one
  `publish` / `allowed` row after the version row commits, and never before.
  If the transaction rolls back, there is no row.
- **A retry that writes nothing writes no row.** When the bytes are already
  held (`execute_publish_transaction` returns `Ok(false)`, caffeine's r20
  `200`), the first publish's row already records the event. A second row
  would count one version twice.
- **A refusal writes one `publish` / `denied` row** when the funnel answers
  `CoreError::AccessDenied` (rights, ownership, namespace, organisation,
  signing policy) or `CoreError::Conflict` (an immutable version with other
  bytes, a monotonic version older than the latest, a pending publish). The
  `Denial`'s code goes in `reason_code` and its text in `deny_reason`, as a
  denied download does. A `Conflict` has no code today; §11 q2 decides
  whether it gets one.
- **Every other refusal writes nothing**: `InvalidInput`, `InvalidVersion`,
  `PayloadTooLarge`, `Unprocessable`, `IntegrityFailure`, `QuotaExceeded`, a
  storage or database error (§11 q3 is about quota).
- **`detail`** is `checksum=<as stored> size=<bytes> via=<entry point>`.
  `via` is the registry kind for a client's publish, `release_import` for a
  forge release import, and `caffeine_import repo=<repo> ref=<ref>
  commit=<sha>` for a caffeine import. It never carries a token or a
  signature's bytes. `signed=true` is added when the publish carried a
  signature.
- **IP and User-Agent** come from `extractors::caller_net`, the same values a
  download row records. An import records the admin's request that started
  it. Its User-Agent is therefore `batlehub-cli/…` or the console, not the
  forge's.
- **`user_id` and `user_role`** are the publisher's `Identity`, as on
  `published_by`.
- **Lifecycle actions** (yank, unyank, deprecate, undeprecate, unlist,
  relist, delete, from the protocol routes and from `bulk.rs`) take the same
  `CallerNet`. A bulk action records the admin's request once per package, as
  it does today, now with the address.
- **Nothing changes for a reader**: the `GET /api/v1/me/downloads` filter is
  on `download`, and a `publish` row never appears in it.

### 4.3 Validation

There is no configuration, so there is nothing to validate at boot. A failed
audit write never fails the publish, exactly as for yank today. Instead it
logs `audit log write failed for publish` at `warn!` and, under
`[logging] format = "json"`, emits the stream line with
`batlehub.audit.persisted = false` (RFC 0036 §6.2). The SIEM therefore sees
the publish even when the database row is lost, and
`audit_chain_gap.yml` is not involved, because the chain only seals rows that
exist.

---

## 5. Architecture

### 5.1 One funnel, one write

```mermaid
sequenceDiagram
    participant C as client
    participant H as kind handler
    participant L as LocalRegistryService::publish
    participant B as LocalRegistryBackend
    participant P as PackageRepository::record_access
    participant S as audit stream
    C->>H: PUT (credential, bytes)
    H->>L: PublishRequest { …, caller: caller_net(req) }
    L->>L: rights · namespace · ownership · policy · quota · validator
    alt refused: AccessDenied or Conflict
        L->>P: publish / denied, reason_code, deny_reason
        P->>S: one JSON line
        L-->>H: Err
    else written
        L->>B: publish (reserve → store → commit)
        L->>P: publish / allowed, detail
        P->>S: one JSON line
        L-->>H: Ok(QuotaCheck)
    else same bytes already held
        L-->>H: Ok, no row
    end
    H-->>C: 201 / 200 / 403 / 409
```

This shows that the row is written by the funnel and not by the handlers.
`PublishRequest` is built in 23 places: 20 handler literals, nix's core
helper and the two imports. The only change at each of them is one
field, and the compiler lists every place that misses it.

**Invariant**: every version row a publish writes comes from
`execute_publish_transaction`, which is called only from
`LocalRegistryService::publish` (`publish.rs:863`). `backend.publish` and
`backend.publish_monotonic` have no other caller outside tests and the
in-memory backend. Writing the row after that call therefore covers every
kind, and a new kind cannot add a publish that escapes it without adding a
second write path, which the test in §10 catches.

### 5.2 Where the refusal is recorded

`publish` becomes a thin wrapper: it takes the coordinate, the identity and the
`CallerNet` before `req` is moved, calls the existing body (renamed
`publish_inner`), and records on the way out. This one exit point covers
every check above, including ones added later. Recording at each check would
miss the next one.

```mermaid
flowchart TD
    A["publish(req)"] --> B["keep registry, name, version,<br/>publisher, caller"]
    B --> C["publish_inner(req)"]
    C --> D{"result"}
    D -->|"Ok, version written"| E["row: publish / allowed"]
    D -->|"Ok, same bytes held"| F["no row"]
    D -->|"Err(AccessDenied)<br/>Err(Conflict)"| G["row: publish / denied"]
    D -->|"any other Err"| H["no row"]
```

`publish_inner` has to tell the caller whether it wrote anything, which it does
not do today. Its success value becomes `(QuotaCheck, bool)`, the `bool` that
`execute_publish_transaction` already returns.

---

## 6. Detailed design

### 6.1 `crates/core`

- `entities/access_log.rs`: `AccessAction::Publish`, with `as_str` `"publish"`,
  an entry in `ALL`, and `from_wire` support. `ecs_category` stays `package`
  (its fallback arm). `is_access_class` is untouched, so the row is security
  class.
- `entities/access_log.rs`: a constructor `AccessEvent::publish(package,
  identity, net, result, detail)` beside `allowed_download`, so the funnel
  does not spell out eleven fields twice.
- `services/local_registry/mod.rs`: `PublishRequest` gains `pub caller:
  CallerNet`.
- `services/local_registry/publish.rs`: `publish` wraps `publish_inner` as in
  §5.2. A `record_publish(&self, …)` writes through `package_repo` the way
  `record_lifecycle_action` does, logging and never failing on error.
- `services/local_registry/lifecycle.rs`: `yank`, `unyank`, `deprecate`,
  `undeprecate`, `unlist`, `relist`, `delete_version` take `&CallerNet`, and
  `record_lifecycle_action` writes it.
- `services/caffeine/import.rs` and `services/release_import/run.rs`: they
  pass the starting request's `CallerNet` (already in hand for the admin
  audit) and their `via` text.
- `services/local_registry/eco_nix.rs`: it passes the `CallerNet` its handler
  hands it.

### 6.2 `crates/web`

- Every `PublishRequest { … }` literal in `handlers/proxy/**` adds `caller:
  extractors::caller_net(&req)`.
- The lifecycle routes and `handlers/back_office/bulk.rs` pass `caller_net`.
- `handlers/back_office/audit.rs`: nothing. The filter takes any
  `AccessAction` through `from_wire`.
- `ui/openapi.json` and the generated client: `AccessAction` gains `publish`
  (`task dump-spec`, `task ui:generate`).

### 6.3 `crates/adapters`

Nothing. `access_events.action` is `TEXT` with no check constraint
(`migrations/001_init.sql`), and both `record_access` implementations already
emit the stream line. There is no migration.

### 6.4 `ui`

- `src/config/codeLabels.ts`: `publish: "auditAction.publish"`, and the
  label in the English and French catalogues. The French label is
  « Publication ».
- The audit log page's action filter reads `codeLabels`, so it lists
  `publish` with no further change.

### 6.5 `cli`

- `admin audit-log --action publish` works through the server's `from_wire`.
  If the CLI keeps its own list of actions for completion, `publish` is added
  to it.

### 6.6 `deploy/siem/sigma`

- `publish_denied_burst.yml`: one source refused N publishes in a window,
  modelled on `denied_download_burst.yml`, with its replay fixture for
  `task siem:check`.

### 6.7 `tests/heavy/authz.sh`

This is the credential-boundary suite, and it already has a `phase_audit`
(RFC 0036). That phase publishes with a real `npm` through the tap, reads the
JSON audit stream from the server log (`audit_count`), and verifies the seal
chain with `batlehub-cli audit verify`. The cases below extend that phase
rather than adding one, with the same pinned `npm`, per-run `npmrc` files and
tokens. Case 4 belongs to the caffeine phase, which drives `curl`. Each case
reads both `GET /api/v1/admin/audit-log?action=publish&registry=<reg>` with
the admin token and the stream line.

1. `npm publish` by the package's first publisher succeeds. The wire shows one
   `PUT /<reg>/npm/<pkg>` answered `201`. The audit log then holds exactly one
   `publish` / `allowed` row for `<pkg>@<v>`, whose `user_agent` begins with
   the `npm/` the tap recorded on that `PUT` and whose `ip_address` is not
   empty.
2. `npm publish` of a new version by a second user who holds
   `releases:publish` but does not own the package exits non-zero. The wire
   shows the `PUT` answered `403`, the version list does not name the
   version, and the audit log holds one `publish` / `denied` row with that
   user's id and a non-empty `reason_code`.
3. `npm publish` of the version from case 1 again, with other bytes, exits
   non-zero. The wire shows the `PUT` answered by the immutability refusal,
   and the audit log gains one `denied` row and no second `allowed` row.
4. The caffeine phase's same-bytes republish (`curl -T`, answered `200`) adds
   no row. The `publish` row count for that version is still 1.
5. `batlehub-cli package yank <reg> <pkg> <v>` adds a `yank` row whose
   `ip_address` is not empty. This is the lifecycle half, motivation 4.
6. The phase's stream holds one `event.action = "publish"` line for case 1,
   with `batlehub.audit.persisted = true`. The phase's closing
   `audit verify` then passes over windows that contain `publish` rows.

**Deliberately untouched**, so reviewers do not go looking:

- `crates/web/src/services/notification/**` — the notification stays a
  subscription, per the non-goals.
- `migrations/` — no column, no constraint.
- `AccessAction::is_access_class` — leaving it alone is the decision (§4.1).
- `services/audit_trail.rs` (seals, erasure, export) — a new action needs
  nothing there. Erasure pseudonymises the `user_id` of a `publish` row like
  any other row, while `published_by` stays, under RFC 0036 q5.
- `crates/web/tests/authz_matrix.rs` — no route is added.

### 6.8 Docs

- `docs/operations/siem.md` § *What is recorded*: `publish` in the list, its
  `detail` and the new rule.
- `docs/operations/compliance-iso27001.md` 8.15 and `compliance-gdpr.md`: the
  sentences become true. They are re-read rather than rewritten, and the
  lifecycle rows' IP is mentioned.
- `docs/guide/` audit-log page: `publish` in the action table.
- RFC 0055 §10.1 / T11: a pointer to this RFC.

---

## 7. Security considerations

- **No new surface.** No route, no parameter and no configuration. The row is
  written by a code path a caller already reaches only through every publish
  check.
- **No secret in the row.** `detail` holds a checksum, a size, a kind or an
  import's repo, ref and commit. The credential never reaches the funnel:
  `Identity` carries the user id, not the token. The signature's bytes are
  not copied, only `signed=true`.
- **The trail cannot be flooded by malformed uploads.** Only `AccessDenied`
  and `Conflict` write a refusal, and both need a caller with a credential
  the registry accepts and a coordinate that names a real package or version.
  A burst of them is the signal `publish_denied_burst.yml` exists to raise.
  It is not noise.
- **An attacker gains nothing by skipping the write.** The write happens after
  the outcome is decided and cannot change it. A database failure on the
  audit write loses the row, but the stream line is still emitted with
  `persisted = false`, which is RFC 0036's answer for every action.
- **Ordering.** The `allowed` row follows the commit, so a row never records a
  version that does not exist. A crash between the commit and the row loses
  one row: the version row's `published_by` and `published_at` remain, and
  this is the same window yank has today.

---

## 8. Alternatives considered

| Alternative | Why rejected |
| --- | --- |
| Write the row in `publish_and_respond` and the six direct callers | `release_import`, `caffeine import` and nix's narinfo do not go through it, and a new handler that forgets the helper ships an unaudited publish. The funnel is one place to get right, not twenty-three. |
| Derive the audit from `local_packages` (a view over `published_by`, `published_at`) | It has no IP, no User-Agent and no refusal, and the row disappears with a deleted version. Those are three of the four motivations. |
| Make the `PackagePublished` notification the record | It is delivered at most once, only to subscribers, and is neither sealed nor exported. An auditor cannot query it. |
| Record every refusal, including malformed uploads | Anyone with publish rights could fill the security-class trail, the class kept longest, with 400s. A burst rule would fire on a broken CI job, not on an attack. |
| A row for the same-bytes retry too | It counts one version twice. A CI pipeline that retries on a timeout looks like two publishes, and nothing was written the second time. |
| Leave the lifecycle IP for later | It is the same `CallerNet` plumbing through the same service, and control 8.15 claims it today. Splitting it would mean touching the same signatures twice. |

---

## 9. Rollout and compatibility

- **Default behaviour**: on from the release that ships it, with no switch.
  Existing trails gain `publish` rows from that point. Past publishes are not
  back-filled, because no IP or User-Agent was kept to fill them with.
- **Config migration**: none. `CURRENT_CONFIG_VERSION` does not move.
- **Volume**: one row per version published and one per refusal. On any
  instance this is orders of magnitude below the `download` rows already
  written. The DB-call budget suite (`db_calls`) gains one insert per
  publish, and its budget for the publish arm moves by one.
- **API**: `AccessAction` gains a value. A client that matches the enum
  exhaustively (the generated TypeScript client is regenerated in the same
  change) sees a new variant. The CLI and UI ship with it.
- **Rollback**: revert the release. `publish` rows already written stay in
  the table and in sealed windows, readable as an action the old version does
  not know. `from_wire` on the old version returns `None` for them, and the
  audit-log page shows the raw string.

---

## 10. Test plan

- **Unit** (`crates/core/src/services/local_registry/tests.rs`): an allowed
  publish writes one `publish` / `allowed` row with the request's `CallerNet`
  and `detail`; a non-owner's publish writes one `denied` row carrying the
  `Denial`'s code; an immutable overwrite writes one `denied` row; a
  same-bytes retry writes none; an `InvalidInput` from the validator writes
  none; a failed audit write leaves the publish `Ok`.
- **Unit** (`entities/access_log.rs`): `publish` round-trips through
  `from_wire`, is in `ALL`, is not access class, and is ECS `package`.
- **Unit** (`lifecycle.rs`): each lifecycle action records the `CallerNet`
  it is given.
- **Integration** (`crates/web/tests/`): one test per publish path family,
  the helper path (`publish_and_respond`), a direct caller (npm), and an
  import (caffeine). Each publishes through the HTTP route with a
  `User-Agent` and an `X-Forwarded-For` from a trusted proxy, then reads the
  row back through `GET /api/v1/admin/audit-log?action=publish`.
- **Integration**: a guard test that every `PublishRequest` literal under
  `crates/web/src/handlers` sets `caller` from `caller_net`, so a new handler
  cannot pass `CallerNet::unknown()`. It works by scanning the source, as
  `every_test_file_is_a_module` does.
- **SIEM** (`task siem:check`): `publish_denied_burst.yml` fires on its
  fixture and stays silent on a run of allowed publishes.
- **Heavy** (`tests/heavy/authz.sh`): §6.7.
- **Existing suites** that must pass unchanged: `audit_trail` (seals and
  erasure over a new action), `upstream_audit.rs`, `authz_matrix.rs`, the
  `pg_*` audit suites, and every `local_*_registry.rs` file (each one
  publishes and must keep doing so).

---

## 11. Decisions and open questions

### Resolved

| # | Question | Decision |
| --- | --- | --- |
| 1 | Where is the row written? | **In `LocalRegistryService::publish`, once, below every handler.** It is the only caller of `execute_publish_transaction`, so it is the only place that covers every kind and every import. |

### Still open

1. **Is `publish` security class or access class?** Recommendation:
   **security** (leave `is_access_class` alone). A publish is a change to
   what every consumer installs, so it should be kept as long as a grant or a
   block. Its volume is too small for the shorter class to matter.
2. **Does a `Conflict` get a `reason_code`?** The vocabulary is documented
   (`reason_code_docs_url`) and adding codes is a public change.
   Recommendation: **yes, two codes**, `VERSION_EXISTS` (immutable, other
   bytes) and `VERSION_NOT_MONOTONIC`. A SIEM rule then tells an overwrite
   attempt from a CI pipeline publishing out of order without parsing prose.
3. **Is a `QuotaExceeded` refusal recorded?** It is a policy refusal, but it
   says nothing about the caller's rights. Recommendation: **no**. The quota
   service has its own metrics, and an exhausted quota during a release is
   operational, not a security event.
4. **Does the lifecycle half (motivation 4) land in this RFC or later?**
   Recommendation: **in this RFC, phase 2**. It is the same plumbing, and
   control 8.15 claims it today.

---

## 12. Implementation phases

| Phase | Content |
| --- | --- |
| 1 | `AccessAction::Publish`, `PublishRequest::caller`, the funnel wrapper with allowed and denied rows, every handler and both imports passing `caller_net`. Unit, integration and guard tests. UI label, OpenAPI and generated client. `siem.md` and the compliance pages re-read. This phase is useful on its own: it closes motivations 1 to 3. |
| 2 | `CallerNet` through the lifecycle actions and `bulk.rs`, with tests. This closes motivation 4. |
| 3 | `publish_denied_burst.yml` and its fixture. The `authz.sh` `phase_audit` cases, §6.7. RFC 0055 pointer. |
