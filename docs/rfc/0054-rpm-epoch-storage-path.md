---
reference: true
---

# RFC 0054 — RPM epoch in the storage path

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | **Implemented** — PR #510; the legacy read goes in the following release (§13) |
| Short       | RPM epoch storage                                             |
| Settles     | Where an RPM with a non-zero epoch is stored, so no two NEVRAs share a file |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-11-30                                                    |
| Supersedes  | —                                                             |
| Touches     | `crates/adapters/src/repo/rpm.rs` (`storage_id` → `storage_path`), `crates/web/src/handlers/proxy/repo/publish.rs` (`rpm_publish`, the collision check), `crates/web/src/handlers/proxy/repo/mod.rs` (`repo_get`, the legacy read), the periodic migration of epoch-bearing objects (spawned by `server`), `.github/workflows/test.yaml` (the `dnf_local` row), `tests/interop/verify.sh` + `crates/adapters/tests/repo_interop.rs` (observations 7 and 8), `tests/heavy/closed_world.sh` + `config.closed-world.toml` (`phase_dnf_local`), `crates/web/tests/repo_deb_rpm_pacman.rs`, `crates/adapters/tests/repo_interop.rs` + `tests/interop/verify.sh`, docs (`registries/rpm.md`), TD-0007 M4 |
| Risk        | low — §7 (a storage path changes shape for epoch-bearing local RPMs; no new input, no new route, a one-shot move with a read fallback) |

---

## 1. Summary

A locally published RPM is stored as `packages/<id>.rpm`, and `<id>` puts a
non-zero epoch in front of the name with a `-`: `(389, ds-base)` becomes
`389-ds-base-2.4-1.fc40.x86_64`, which is exactly the id of the real Fedora
package `389-ds-base` at epoch 0. The second of the two to be published is
refused with a `409`. This RFC moves the epoch into its own path segment —
`packages/389/ds-base-2.4-1.fc40.x86_64.rpm` — which no name can reach,
because a name can never contain a `/`. Epoch-0 packages, nearly all of them,
keep the path they have today; the few epoch-bearing objects already stored
are moved once, with the old path still served for one release.

### Before / after

```text
before   (epoch 389, ds-base)      → packages/389-ds-base-2.4-1.fc40.x86_64.rpm
         (epoch 0,   389-ds-base)  → packages/389-ds-base-2.4-1.fc40.x86_64.rpm   ← same file: 409
after    (epoch 389, ds-base)      → packages/389/ds-base-2.4-1.fc40.x86_64.rpm
         (epoch 0,   389-ds-base)  → packages/389-ds-base-2.4-1.fc40.x86_64.rpm   (unchanged)
```

```mermaid
flowchart LR
  A["PUT a .rpm"] --> B["parse header:<br/>name, epoch, version, release, arch"]
  B --> C{"epoch = 0?"}
  C -- "yes" --> D["packages/NEVRA.rpm<br/>(today's path)"]
  C -- "no" --> E["packages/EPOCH/NEVRA.rpm<br/>(new segment)"]
  D --> F["sidecar _index/rpm/… carries the location"]
  E --> F
  F --> G["regenerate_rpm: primary.xml location href"]
```

The diagram shows the one decision this adds: the epoch picks a directory, and
the sidecar records whichever path was used, so `primary.xml` never has to
recompute it.

## 2. Motivation

1. **A real package name is refused.** `check_coordinate`
   (`crates/adapters/src/repo/rpm.rs`) cannot see the epoch, and its own doc
   comment says so: `(epoch 389, ds-base)` and `(epoch 0, 389-ds-base)` are one
   file. `rpm_publish` refuses the second with a `409`
   (`rpm_publish_refuses_an_epoch_that_collides_with_a_name`,
   `crates/web/tests/repo_deb_rpm_pacman.rs`). Whichever is published first
   wins the id, so a namespace can lose a name it is entitled to.
2. **The refusal is the defence.** Nothing about the id itself is safe; the
   sidecar check in `rpm_publish` is what stops one NEVRA overwriting
   another's bytes. A key that cannot collide removes the need for that check
   to be right.

### 2.P Personas and journeys

Personas from `docs/contributing/personas.md`; none is added.

| Persona | Context | Uses it for | How (client, surface) | Frequency |
| --- | --- | --- | --- | --- |
| P2 CI runner | builds RPMs for a team | publish an epoch-bearing build beside packages of the same name stem; retry a publish during a rolling upgrade | `batlehub-cli publish x.rpm -r <registry>` or `curl -T` on the publish route, with a `releases:publish` token | every release |
| P1 Developer | Fedora or EL host | install both packages from the instance's repository, sometimes from metadata cached before the upgrade | `dnf` 4 with a `.repo` file pointing at the instance | daily |
| P3 Operator | runs the instance | watch the move of stored objects after the upgrade | the server log, §10.1 | once per upgrade |

**P2 then P1: two names that collide today**

```mermaid
flowchart LR
    A["PUT ds-base, epoch 389"] --> B["packages/389/ds-base-….rpm"]:::new
    C["PUT 389-ds-base, epoch 0"] --> D["packages/389-ds-base-….rpm<br/>today: 409"]:::new
    B --> E["primary.xml: two location hrefs"]
    D --> E
    E --> F["dnf install ds-base 389-ds-base"]
    classDef new stroke-width:3px
```

**P1: metadata cached before the move**

```mermaid
flowchart LR
    A["dnf install ds-base<br/>(primary.xml from before)"] --> B["GET packages/389-ds-base-….rpm"]
    B --> C{"legacy path held?"}
    C -->|"no: moved"| D["legacy read serves<br/>packages/389/ds-base-….rpm"]:::new
    C -->|"yes: 389-ds-base, epoch 0"| E["dnf: checksum mismatch,<br/>install refused"]:::new
    E --> F["dnf clean metadata &&<br/>dnf makecache, retry"]
    classDef new stroke-width:3px
```

The CI runner stops losing a name to whichever build published first, and the
developer installs both from one repository. Until a pass has moved the
legacy `ds-base`, the epoch-0 `389-ds-base` is still refused, now with a
`409` that says why and when to retry (§4.5); the window lasts as long as the
migration (§10.3). A developer whose metadata predates the move is served by
the legacy read for one release; only in the collision case itself does dnf
refuse, and the remedy is to refresh the metadata. The operator meets the
change as one log line per registry when the migration is done (§10.1).

Two consumers are outside these journeys and named here so the residual of
§7.1 has an owner. A client that verifies nothing (`rpm -i <url>`, `curl`)
and a mirror that copied the repository before the move (`reposync` into a
P6 air-gapped network) read the legacy `location`s of the old `primary.xml`;
the mirror is refreshed like a dnf cache, by syncing again. Fedora 41 and
later ship dnf5: the `Repo interop` job, which runs Fedora 41, observes it
(§6.P observations 7 and 8) [R9].

## 3. Goals / non-goals

**Goals**

- No two NEVRAs, epoch included, map to one storage path.
- Epoch-0 packages keep their path: no client, cached repodata or mirror sees
  a change for them.
- A client holding repodata from before the move still gets the bytes for one
  release.

**Non-goals**

- *The proxied (upstream) RPM path.* It stores upstream files under the
  upstream's own `location href`, which never collides this way.
- *Deb and pacman.* Deb drops the epoch from pool file names by Debian
  convention and refuses an epoch-only difference on purpose
  (`deb_publish`, `crates/web/src/handlers/proxy/repo/publish.rs`); its `_`
  separators keep two names apart. Pacman's layout is not audited here.
- *Renaming epoch-0 files to a canonical `Packages/<letter>/` layout.* It
  would move every stored RPM for no defect.

## 4. User-facing design

### 4.1 Configuration

No configuration: the path is not a choice an operator makes, and an option
would let two instances sharing a bucket disagree about it.

### 4.2 Behaviour rules

1. Epoch 0: `packages/<name>-<version>-<release>.<arch>.rpm`, as today.
2. Epoch > 0: `packages/<epoch>/<name>-<version>-<release>.<arch>.rpm`. The
   sidecar is `_index/rpm/<epoch>/<nevra>.json` alongside.
3. `primary.xml`'s `location href` is the sidecar's `location`, verbatim, as
   today: a dnf client follows it whatever its shape.
4. After the migration (§13), a `GET` of a legacy path
   `packages/<epoch>-<nevra>.rpm` that holds nothing is answered from the
   moved object, for one release, and then no longer.
5. The `409` for a stored sidecar naming another NEVRA stays, as a defence in
   depth: with rule 2 it can only fire for a legacy object not yet moved. The
   migration runs in the background (§6.3), so every replica serves while it
   runs; until an object is moved, rule 4 and this `409` cover it, and the
   `409`'s text says so (§4.5).
6. A publish of an epoch-bearing NEVRA whose legacy sidecar exists and names
   the same NEVRA, while no new sidecar exists yet (an object not yet moved,
   or one an older replica wrote during a rolling upgrade), is written to that
   legacy path, as today, and answered as today; the next pass moves it. Its
   publish policy is checked against the **legacy** key (§15 q5), so
   `releases:overwrite` and `immutable` apply as they do today. A retry never
   stores a second copy at the new path, and never meets a new error.

### 4.3 Validation

No new validation: `check_coordinate` already refuses a `/` in every field
(`validate_path_segment`), which is what makes rule 2 unambiguous. An epoch is
a `u32` from the header, so its segment is digits only.

### 4.4 API surface

No route changes: `GET /proxy/{registry}/rpm/{path:.*}` already serves nested
paths, and the publish route is unchanged.

### 4.5 Mocks

The publish answer (`published <nevra>`) stays, and rule 6 keeps a retry's
answer unchanged. One error text changes: the rule-5 `409`, which a P2 CI
runner meets for an epoch-0 name while a pass has not yet moved its
epoch-bearing neighbour, now names the cause and the remedy.

```text
$ batlehub-cli publish 389-ds-base-2.4.5-1.x86_64.rpm -r rpm-local
error: 409 Conflict: 389-ds-base-2.4.5-1.x86_64 (epoch 0) would be stored as
'389-ds-base-2.4.5-1.x86_64.rpm', which still holds ds-base-2.4.5-1.x86_64
(epoch 389) at its old path; it moves within 15 minutes of the upgrade,
retry then
$ echo $?
1
```

It decides that the CI runner reads a retry, not a defect. Today's text
(`publish.rs:594-600` [R2]) stays for a collision between two objects at the
new layout, which rule 2 makes impossible.

What a client can also meet is dnf's own refusal in the collision case of
§6.2, with metadata cached before the move; its text is dnf's, and §6.P
observation 5 records it. Only a storage path a client reads from
`primary.xml` differs.

## 5. Architecture

### 5.1 The invariant

Because `check_coordinate` refuses `/` in a name, version, release and arch,
the only `/` in a stored RPM path below `packages/` is the epoch's, and the
epoch is a `u32` rendered as digits only. So `packages/<n>/<x>.rpm` and
`packages/<y>.rpm` can never be the same key, and two different
`(epoch, NEVRA)` pairs never share a file.

This holds for objects published since v1.7.0 [R8]. `check_coordinate` gained
`validate_path_segment` in `7e89a45c` (2026-10-17); before it, only
`validate_path_safe` ran, which allows an inner `/`
(`local_registry/mod.rs:110-131`). An epoch-0 name such as `5/x` published by
v1.6 or earlier can therefore sit at `packages/5/x-….rpm`, the new path of
`(5, x)`. `rpm_publish`'s guard refuses the second of the two with a `409`,
so nothing is overwritten, and the migration re-validates every legacy
sidecar it reads (§6.3).

## 6. Detailed design

### 6.1 `crates/adapters/src/repo/rpm.rs`

`RpmPackage::storage_id` [R1] becomes `storage_path`, returning
`<nevra>` or `<epoch>/<nevra>`. Its one production caller, `rpm_publish`
(`publish.rs:546`), already builds `packages/{id}.rpm` and
`_index/rpm/{id}.json` from it. `validate_path_safe` already accepts an inner
`/`. Beside the rename:

- `rpm_publish`'s sidecar guard (`publish.rs:585-603` [R2], the `shortcut:`
  comment that points at this RFC) stays; for a non-zero epoch with no new
  sidecar it also reads the legacy sidecar `_index/rpm/<epoch>-<nevra>.json`
  and, when it names the same NEVRA, takes the legacy path (rule 6). That
  decision moves **before** `enforce_publish_policy` (today at
  `publish.rs:555-569`), so the `artifact_key` the policy reads for
  `check_overwrite_grant` and `check_immutable` is the key the bytes will be
  written to;
- the doc comment of `check_coordinate` (`rpm.rs:90-102`) and the test
  comments at `repo_deb_rpm_pacman.rs:316` and `1045` stop describing the
  collision;
- the test `storage_id_includes_epoch_only_when_nonzero` (`rpm.rs:621`)
  becomes `storage_path_puts_a_nonzero_epoch_in_its_own_segment`, the test
  `check_coordinate_refuses_what_storage_id_cannot_split_back` (`rpm.rs:478`)
  is renamed with it, and so is the doc comment of `storage_id` itself
  (`rpm.rs:70-77`);
- `regenerate_rpm` (`publish.rs:635` [R2]) keeps one entry per
  `(epoch, NEVRA)`, preferring the epoch-segment `location`, so a moment where
  both sidecars of one package exist (§6.3, a downgrade, an older replica's
  publish) is listed once by a new replica. An older replica's
  `regenerate_rpm` has no such dedup and lists it twice (§13).

### 6.2 The legacy read

`repo_get` (`crates/web/src/handlers/proxy/repo/mod.rs`), for the RPM kind
only: on a local miss for a path matching
`^packages/[1-9][0-9]{0,9}-[^/]+\.rpm$` whose digits parse as a `u32` and
whose `<rest>` passes `validate_path_segment`, look up the sidecar of
`<digits>/<rest>` and, if it exists, serve its `location`. Any other miss
reads no sidecar, so the fallback is not a general path rewrite. In a hybrid
registry this runs **before** the fall-through to the upstream
(`repo/mod.rs:135` [R5]), so a legacy path is never fetched upstream. Bounded to
one sidecar read and one blob read after the miss, removed in the following
release.

The legacy path cannot say which split it meant: a request for
`packages/12-foo-….rpm` is both the epoch-0 name `12-foo` and the legacy path
of `(12, foo)`. The lookup runs only when the epoch-0 file is absent, and
then answers with `(12, foo)` if that exists; a client that wanted a
`12-foo` the registry does not hold gets another package's bytes, which dnf
refuses on the checksum, as in the next paragraph.

The fallback only fires on a miss. In the collision case this RFC exists for,
the legacy path of `(389, ds-base)` *is* the path of `(0, 389-ds-base)`: once
the latter is published, a client still holding pre-move repodata that asks
for `ds-base` gets `389-ds-base`'s bytes. dnf refuses them on the checksum
`primary.xml` gave it, so the install fails until the client refreshes its
metadata; nothing is installed under the wrong name. A client that verifies
nothing (`rpm -i <url>`, `curl`, a mirroring tool) does get the other bytes;
that is the residual of §7.1. `docs/registries/rpm.md`, which says nothing
about epochs today, gains a section on epoch-bearing packages: their path,
and the remedy `dnf clean metadata && dnf makecache`.

### 6.3 The migration

A pass runs per RPM registry, **at every start and every 15 minutes** (§15
q4), under `lead_once` (`crates/adapters/src/db/packages/audit_trail.rs:431`
[R4]), the transaction-scoped advisory lock: one replica runs a given pass,
and the lock is released when it ends. The template is `spawn_hf_sweep`
(`server/src/stores.rs:122-139` [R4]), which runs `lead_once` per tick for
the same reason: the fill sweep's `PgAdvisoryLeader` keeps its lock for the
life of the process, so only the first replica would ever run the pass. The
key is a new `RPM_EPOCH_MIGRATION_LEADER_KEY` in `batlehub_core::services`,
beside `HF_SWEEP_LEADER_KEY`, one for all registries. Without Postgres
(in-memory storage, one process) there is no other replica, and the task runs
the pass on the same tick without a lock.

`lead_once` holds a pooled connection for its transaction, and the pass does
storage I/O inside it. So a pass is bounded three ways: at most 100 objects,
at most 1 GiB copied, and no object started after 5 minutes. A copy that
reads nothing for 60 seconds fails, through the backends' own error cleanup,
and one wedged elsewhere is cut after an hour; an error on one object is a
`WARN` and the pass goes on to the next. An object left pending is skipped by
the rest of the round, so a batch that hits a bound has always made progress
and the batches of a round end. The regeneration of step 8 is never cut, and
runs once per round, not per batch: a cut between
`primary.xml.gz` and `repomd.xml` would leave the whole repository failing its
checksums. Only the proxies run the pass, since a scan worker may hold a stale
signer for the repodata it would sign; the steps below resume from any point. While legacy objects remain, the next batch starts right
away, under a new `lead_once`, instead of waiting for the next tick; the
15-minute tick is what notices new legacy objects once none remain. On each
pass the task reads the RPM registries and their signers from the current
`RoutingMaps` (`registry_map`, `repo_signer_map`,
`crates/web/src/services/reload/routing.rs:468` [R4]),
so a registry added or a key rotated by a reload is used by the next pass.

A pass lists `_index/rpm/` (recursively, as `list_keys` does [R3]) and reads
only the keys that match the legacy shape `<digits>-…json` at the top level,
skipping those this process has already classified as epoch 0 (a set in
memory, since an epoch-0 sidecar such as `389-ds-base-….json` has that shape
too). For each other one, in this order:

1. read it and run `check_coordinate` on it; a sidecar that fails (a name
   with `/` or `..` stored before v1.7.0, §5.1) is left in place with a
   `WARN` and never moved;
2. if its epoch is 0, remember it and skip it; if its `location` already has
   an epoch segment, skip it;
3. if the new sidecar `_index/rpm/<epoch>/<nevra>.json` exists: with the same
   checksum, go to step 6 (the copy is done, or another replica published it
   there); with another checksum, leave both and log a `WARN` (an older
   replica published other bytes for a NEVRA already moved, §13): the new path
   is never overwritten;
4. stream the blob to `packages/<epoch>/<nevra>.rpm` (`retrieve`, then
   `store_streaming`, so no RPM is held whole in memory). A source blob
   already gone with no new sidecar is not a state this pass can produce: the
   legacy pair is left in place with a `WARN`, and the package stays listed as
   it is. A copy that does not hash to the checksum the sidecar records is
   never recorded: when the legacy sidecar still records that checksum, the
   file and its record disagree, the object is set aside with a `WARN` and a
   marker `_migration/rpm-epoch-corrupt/<legacy id>` holding that checksum,
   which later passes and the rule-5 `409` read instead of copying again; a
   republish changes the checksum and lifts it;
5. write the new sidecar with `store_new`; when it answers that the key
   exists, go back to step 3;
6. write the marker `_migration/rpm-epoch` beside `_index/` in the registry's
   repo space, then re-read the legacy sidecar; if it no longer records this
   epoch and checksum, a rule-6 republish landed during the copy: delete the
   new sidecar and blob this pass wrote, sidecar first, and leave the object
   to the next pass, which copies the republished bytes;
7. delete the legacy **blob**, then the legacy **sidecar**: while the sidecar
   is still there, `rpm_publish`'s guard refuses an epoch-0 publish of the same
   id, so no epoch-0 publish can land on the legacy path between the two
   deletes;
8. at the end of the round (the last batch), if the marker exists, regenerate the registry's
   repodata through `regenerate_until_settled` [R2] with the registry's
   signer, then delete the marker. The marker is outside `_index/rpm/`, so the
   settle loop's key comparison never sees it.

A crash anywhere leaves a state a later pass resumes from: through steps 3
and 4 for the objects, and through the marker for the regeneration, which a
pass that moved nothing still runs when it finds the marker. Between step 7
and step 8 a client following the previous `primary.xml` is served by the
legacy read (§6.2), and a regeneration by a concurrent publish on a new
replica lists the package once (§6.1).

Steps 6 and 7 are read-then-delete, and the storage port has no conditional
delete. A publish of the **same** NEVRA with other bytes (rule 6 on a new
replica, or an older replica) can land between them; step 7 then deletes the
bytes it stored and the new path keeps the earlier ones. The window is the
two storage calls; such a publish already needed `releases:overwrite` and is
refused on an `immutable` registry (rule 6). This residual is §7.1 row 4.

The task is a `pub` entry point in `crates/web/src/handlers/proxy/repo/`
(beside the private `regenerate_rpm`), spawned by the server beside
`spawn_hf_sweep`.

### 6.P Proof against a real client

No heavy suite publishes an RPM today: the `dnf` phase of
`tests/heavy/closed_world.sh` (`phase_dnf`, line 3302) reads a `proxy`
registry over EPEL (`config.closed-world.toml:613-617` [R6]), and the
`Repo interop` job (`tests/interop/verify.sh`, Fedora 41) reads a repository
generated by the adapter over `file://`, with no server [R6]. This RFC adds
the step that publishes:

- a `local` registry `rpm-local-${HEAVY_RUN}` in
  `tests/heavy/config.closed-world.toml`, signed like the apk one;
- a `phase_dnf_local` in `closed_world.sh`, in the same AlmaLinux 9 container
  and dnf 4 as `phase_dnf`, building its fixtures with `rpmbuild` (a spec with
  an `Epoch:` line) in that container and publishing with
  `batlehub-cli publish` (`cli/src/cli/publish.rs:152` handles `rpm` [R7]);
- its `- phase: dnf_local` row under `heavy-closed-world` in
  `.github/workflows/test.yaml`, without which `PHASES` never runs it.

The legacy objects of observations 5 and 6 are written the way they are in
production, by the previous release: the phase first starts the v1.11.0
release image (`ghcr.io/batlehub/batlehub`, the tag the release workflow
pushed) on the same filesystem storage and a fresh database, publishes
`(389, ds-base)` through it, stops it, then starts the build under test,
which migrates the database further. v1.11.0 gets a config of its own naming
only `rpm-local-${HEAVY_RUN}`: the full closed-world config declares kinds
added since (Hugging Face, git, caffeine), which v1.11.0 refuses to parse.

The `Repo interop` job (`tests/interop/verify.sh`, no server) gains
observations 7 and 8, run in its Fedora 41 container (dnf5) and in an
AlmaLinux 9 one (dnf 4) beside it, on repositories `repo_interop.rs`
generates for them.

1. Publish `ds-base` at epoch 389 and `389-ds-base` at epoch 0: both answer
   `201`; today the second answers `409`.
2. `dnf install ds-base 389-ds-base` from that repository exits 0, and
   `rpm -q --qf '%{EPOCH}:%{NAME}\n'` prints `389:ds-base` and
   `(none):389-ds-base`.
3. The server log shows two `GET`s, `packages/389/ds-base-….rpm` and
   `packages/389-ds-base-….rpm`: each name fetched its own file.
4. Refusal: a header whose name is `a/b` (hand-edited after `rpmbuild`) is
   refused `400` at publish (`check_coordinate`), and no object appears under
   `packages/a/`, so the segment the epoch uses cannot be forged from a name.
5. Refusal, stale metadata: a second container runs `dnf makecache` against
   the v1.11.0 repository holding `(389, ds-base)` at its legacy path; the
   new build starts, `389-ds-base` is published once the pass has run.
   `dnf install ds-base --cacheonly` exits non-zero on the package's
   checksum, the text quoted from dnf; after `dnf clean metadata &&
   dnf makecache` it exits 0.
6. Migration: before the pass, publishing `389-ds-base` answers the `409` of
   §4.5; the pass logs `done` for the registry (§10.1), `primary.xml` lists
   `ds-base` once at `packages/389/…`, and the next pass logs nothing.
7. Refusal, dnf5 and dnf 4 over `file://`: a repository whose `primary.xml`
   names a package's checksum and whose file holds other bytes. `dnf install`
   exits non-zero on the checksum in both, the text of each quoted; this is
   what §6.2's "dnf refuses them" rests on for dnf5.
8. Duplicate entry, both dnf: a `primary.xml` listing one NEVRA twice with two
   `location`s, the two files identical, as an older replica writes it (§13).
   The result is recorded as observed (exit code, which `location` was
   fetched); if either dnf refuses, §13's rolling-upgrade note becomes a
   refusal to run old and new replicas together during the migration.

## 7. Security

**Rating: low.** No new input, route or credential; a storage path changes
shape for one class of local RPM.

### 7.1 Threat model

```mermaid
flowchart LR
  P["publisher with releases:publish"] -- "PUT .rpm" --> H["rpm_publish"]
  H -- "storage_path" --> S[("storage")]
  C["dnf client"] -- "GET primary.xml, packages/…" --> R["repo_get"]
  R --> S
```

| STRIDE | Threat | Mitigation | Enforcement | Residual |
| --- | --- | --- | --- | --- |
| Tampering | A publisher crafts a name that lands on another package's file | No field may contain `/`, so a name cannot enter an epoch directory | `check_coordinate` → `validate_path_segment`; §6.P obs. 4 | names stored before v1.7.0 (§5.1): refused by the guard, never moved (§6.3 step 1); test `a_nested_pre_slash_sidecar_is_not_moved` |
| Tampering | The legacy read serves another package's bytes | It fires only on a local miss, before any upstream fall-through; dnf verifies the checksum from `primary.xml` | `repo_get` (§6.2); tests `a_legacy_path_serves_only_its_own_epoch`, `hybrid_legacy_read_never_goes_upstream` | one release of a fallback path; a stale client, or a digit-led name the registry lacks (`12-foo`), gets another package's bytes: dnf refuses them (§6.P obs. 5), a client that checks nothing (`rpm -i <url>`, `curl`) does not |
| Denial of service | First publisher of a colliding name blocks the other | The collision no longer exists for new objects | §5.1; test of §14 replacing `rpm_publish_refuses_an_epoch_that_collides_with_a_name` | legacy objects until a pass moves them (§10.3) |
| Tampering | The migration deletes bytes another replica just published at the legacy path | Blob deleted before sidecar, the sidecar guard refuses an epoch-0 publish while it stands, and the sidecar is re-read before any delete | §6.3 steps 6 and 7; test `migration_never_deletes_a_publish_that_took_the_legacy_path` | a same-NEVRA republish with other bytes between steps 6 and 7 is lost and the earlier bytes stay served (§6.3); it needs `releases:overwrite` and is refused on an immutable registry; accepted by the author for one window of two storage calls. A copy whose bytes no longer match the sidecar it was read with is dropped, never recorded under that checksum (test `the_migration_never_records_a_checksum_the_copy_lacks`) |
| Elevation of privilege | A rule-6 republish replaces bytes at the legacy path without the overwrite grant, or on an `immutable` registry | The policy reads the key rule 6 writes to | `rpm_publish` (§6.1, §15 q5), which chooses the path again just before writing and answers a retryable `409` when the migration moved the object meanwhile; tests `rule6_republish_with_other_bytes_on_immutable_registry_is_409`, `rule6_republish_without_overwrite_grant_is_403`, `a_rule6_retry_overtaken_by_the_migration_is_409_and_writes_nothing` | a move landing between that second choice and the write: two storage calls, with no lock shared between publish and migration |
| Tampering | The legacy read becomes a general path rewrite | It fires only on `packages/<u32 ≥ 1>-<one segment>.rpm` | `repo_get` (§6.2); test `legacy_read_ignores_paths_outside_its_shape` (`packages/1-a/b.rpm`, an epoch-0 `packages/0-…rpm`: `404`) | none known |
| Tampering | The migration overwrites published bytes at the new path | A new sidecar with another checksum stops the move; the new path is never written over | §6.3 step 3; test `migration_never_overwrites_the_new_path` | the legacy copy stays until an operator removes it (`WARN`) |

### 7.2 Authentication and authorisation

Unchanged: publish still requires `releases:publish`, reads still go through
`repo_get`'s grant check, which runs before the legacy lookup
(`repo/mod.rs:122`).

### 7.3 Input handling and injection

The epoch is a header `u32`, rendered as decimal digits; no new parsing.

### 7.4 Secrets and cryptography

None involved; repodata signing (`OpenPgpSigner`) signs the regenerated
`repomd.xml` as it does today.

### 7.5 Abuse and resource exhaustion

The legacy read adds at most one sidecar read and one blob read to a miss,
and only for a path matching `packages/<digits>-…`.

### 7.6 Existing defences that still hold

The sidecar NEVRA check in `rpm_publish` stays (rule 5); traversal checks in
`validate_path_safe` and `ensure_safe_key` are unchanged.

## 8. Supply chain

No new dependency, image, action or tool.

## 9. Data and privacy

No new datum: the sidecar already records the epoch and location.

## 10. Operability

### 10.1 Observability

- `INFO`, once per registry, by the pass that leaves nothing movable after
  this process moved something: `rpm epoch migration: <registry>: done,
  moved <n>`.
  It is the line that tells the operator the migration is finished; a
  registry with nothing to move logs nothing.
- `WARN`, once per object per process (not every pass), for the states only
  an operator resolves and for per-object storage errors;
  `docs/registries/rpm.md` gives each remedy. The RPM registry has no delete
  route, so removing a pair means deleting its two storage objects:
  - `rpm epoch migration: <registry>: <sidecar key> fails check_coordinate
    (<reason>); left in place` — a name stored before v1.7.0, top-level or
    nested. Remedy: remove the pair and publish under a name without `/`;
  - `rpm epoch migration: <registry>: <nevra> is held at both paths with
    different checksums (<legacy>, <new>); the new path is kept` — an older
    replica's publish. Remedy: compare both with the build's own checksum and
    remove the legacy pair if the new one is right;
  - `rpm epoch migration: <registry>: <sidecar key> has no blob; left in
    place` — a blob lost outside the migration. Remedy: publish the version
    again.
- A failed batch is a `WARN` and is retried by the next pass.
- A gauge `batlehub_rpm_epoch_legacy_objects{registry,state}`, the
  legacy-shaped non-zero-epoch sidecars a full pass saw: `pending` for those a
  later pass moves, `held` for those set aside, so an operator can see both
  reach zero before the release that removes the legacy read (§13). The rule-5
  `409` promises a retry only for a `pending` object.

### 10.2 Failure modes

A failed copy leaves the legacy object in place and served. A failed delete
leaves the legacy object beside the new one; no sweep reaches `local:` repo
objects (the coherence sweep lists `artifact:` keys only,
`crates/core/src/services/eviction/mod.rs:552`), so it is the next pass, at
most 15 minutes later, that retries it (§6.3); the index lists the package
once meanwhile on a new replica (§6.1). A failed or interrupted regeneration
leaves the marker, and the next pass regenerates whether or not it moves
anything; the legacy read covers the old `location` until then. Both
directions keep every package installable. The lock is transaction-scoped: a
replica that dies mid-pass releases it with its connection. A copy that
reads nothing for 60 seconds fails and the pass goes on; the
regeneration is not cut, and a hang there holds the lock until the storage
call returns.
If Postgres ends the session instead (failover, `idle_in_transaction`
timeout), the lock is gone while the pass runs on, and a second replica can
start one: every step is idempotent (§6.3 steps 3 and 5), so two overlapping
passes move each object once. Step 4 writes the new blob before step 5 claims
the sidecar, so an overlapping pass can overwrite, with the same bytes, a blob
another writer has just committed at the new path: a republish of the same
NEVRA during the copy, under a lost lock, is the residual (§7.1).

### 10.3 Performance and capacity

Each pass lists every key under `_index/rpm/` of every RPM registry, so its
cost is one key listing proportional to the number of RPM packages held, every
15 minutes, for as long as the migration stays (§13); this cost is accepted.
It reads a sidecar only for legacy-shaped keys it has not classified yet, so
after the first pass of a process the epoch-0 ones cost nothing more. The
objects moved are streamed once each, at most 100 objects or 1 GiB per batch,
batches back to back while work remains: 10 000 epoch-bearing packages move
in 100 batches, not 25 hours of ticks. A batch holds one pooled connection for
its length, at most 5 minutes. The publish path gains one sidecar read for a
non-zero epoch (rule 6).

## 11. Other concerns

- Accessibility and i18n: no text of the server's changes; dnf's own refusal
  is the only new message a user can meet (§4.5).
- Documentation: `docs/registries/rpm.md`, which says nothing about epochs
  today, gains a section "Epoch-bearing packages": their path
  (`packages/<epoch>/…`), the `409` of §4.5 during the migration, the
  `dnf clean metadata && dnf makecache` remedy of §6.2 (and resyncing a
  mirror), and the three `WARN`s of §10.1 with their remedies. The release
  notes of the release that removes the legacy read say: "clients holding
  metadata from before vX.Y get `404` for epoch-bearing packages until they
  run `dnf makecache`; check that `batlehub_rpm_epoch_legacy_objects` is 0
  before upgrading".
- Compliance and licensing: unaffected.

## 12. Alternatives considered

- **A `:` between epoch and name** (`389:ds-base-…`), the TD-0007 proposal [R10].
  Works only if no name can contain `:`, which `check_coordinate` would have
  to start refusing (a hand-built header carries any character, whatever
  rpmbuild allows); the file name then carries a character the filesystem
  backend has to escape (`%3A`); and it buys nothing over a directory, whose
  separator is already refused in every field.
- **Keep the `409`** (do nothing). Leaves a real Fedora name unpublishable
  beside an epoch-bearing neighbour.
- **Lazy migration on collision**: move a legacy object only when a publish
  needs its path. Avoids a startup pass, but makes one publish rewrite another
  package's repodata entry under load, and leaves legacy paths indefinitely.

## 13. Rollout and compatibility

Phases 1 and 2 ship in **one release**: without the migration, a legacy
`(389, ds-base)` would keep refusing `389-ds-base` with a `409` forever, and
the defect this RFC settles would stay for every object stored before it. The
release after removes the legacy read, once
`batlehub_rpm_epoch_legacy_objects` reads 0 (§10.1); the migration stays, as
long as an object of the legacy shape can still arrive (a rolling upgrade, a
downgrade, a restore of an older backup). A deployment that skips the
intermediate release loses the legacy read before its clients' metadata is
refreshed: they meet the `404` of a moved path until `dnf makecache`, which
the release notes say.

- **Rolling upgrade.** An older replica still publishes epoch-bearing objects
  at the legacy path while new replicas run passes. Those are served as before
  (the old repodata names them), listed once by a new replica (§6.1), and
  moved by the next pass at most 15 minutes later. An older replica that
  regenerates while both sidecars of a package exist lists it twice, with two
  `location`s; dnf's handling of a duplicate entry is not probed [R9], and the
  window closes with the next regeneration by a new replica. An older replica has no rule 6: it can store at
  the legacy path a NEVRA a new replica already moved. With the same bytes the
  next pass removes the legacy copy; with other bytes it leaves both and warns
  (§6.3 step 3), and the new path, which the current `primary.xml` names, is
  never overwritten.
- **Downgrade.** The old version reads `location` verbatim from the sidecars,
  so it serves the moved objects. It would also re-accept an epoch-bearing
  NEVRA at the legacy path beside its moved copy; after the next upgrade the
  pass treats it as in the rolling-upgrade case.

## 14. Test plan

- Unit: `storage_path` for epoch 0 and non-zero (`rpm.rs`).
- In-process (`crates/web/tests/repo_deb_rpm_pacman.rs`): both NEVRAs of §2
  motivation 1 publish `201` and are listed in `primary.xml` with distinct
  `location href`s, replacing
  `rpm_publish_refuses_an_epoch_that_collides_with_a_name` (line 1048); a
  retry of an epoch-bearing NEVRA still at its legacy path is written there
  and answered as today (rule 6);
  `rule6_republish_with_other_bytes_on_immutable_registry_is_409`,
  `rule6_republish_without_overwrite_grant_is_403`; the rule-5 `409` carries
  the text of §4.5; `primary.xml` lists a package once when both its sidecars
  exist.
- Migration (same file): a legacy epoch-bearing object is moved and
  `primary.xml` lists it once at its new path; a second pass moves nothing.
  Each crash case is a storage state seeded by hand, then one pass: new blob
  without new sidecar, both sidecars and both blobs, new pair plus legacy
  sidecar without blob, marker left without any legacy object; each ends with
  one entry in `primary.xml` and no marker. A legacy sidecar whose blob is
  gone with no new sidecar is left in place
  (`a_legacy_sidecar_without_blob_is_not_deleted`). A batch stops after 100
  objects and the next one continues; one failing object does not stop the
  others; a registry added by reload is migrated, by construction (the task
  reads the live routing map on every tick, and `server/src/stores.rs` has no
  in-process test);
  `migration_never_deletes_a_publish_that_took_the_legacy_path`,
  `the_migration_never_records_a_checksum_the_copy_lacks`,
  `a_rule6_retry_overtaken_by_the_migration_is_409_and_writes_nothing`,
  `migration_never_overwrites_the_new_path`,
  `a_nested_pre_slash_sidecar_is_not_moved`.
- Lock: `lead_once`'s exclusion is already proven by
  `pg_huggingface_hosted.rs:550-566`; no new `pg_*` test.
- Negative: `a_legacy_path_serves_only_its_own_epoch`,
  `hybrid_legacy_read_never_goes_upstream` (§7.1 row 2),
  `legacy_read_ignores_paths_outside_its_shape`, the `a/b` name refusal
  (row 1).
- Real client: §6.P observations in the new `phase_dnf_local` of
  `tests/heavy/closed_world.sh`, run by its `test.yaml` row; the
  `Repo interop` job unchanged.

## 15. Decisions and open questions

### Resolved

| # | Question | Decision |
| --- | --- | --- |
| 1 | Directory segment or `:`? | **A directory segment**, `packages/<epoch>/<nevra>.rpm`. The `/` is already refused in every field (§5.1); a `:` would need a new refusal and an escape on the filesystem backend (§12). |
| 2 | Eager migration at startup, or an admin command? | **Automatic, on one replica at a time** (§6.3), when is q4. Idempotent, so there is no moment worth choosing and no step to forget. |
| 3 | How long does the legacy read stay? | **One release** (§13). A client refreshes its repodata far more often than a release ships. The migration itself stays. |
| 4 | When does a pass run? | **At every start and every 15 minutes, under `lead_once`** (§6.3). The fill sweep's leader keeps its lock for the process's life, so "at every start" with it would have run once per fleet; the tick is also what moves what an older replica wrote during a rolling upgrade. Raised by the second review. As recommended. |
| 5 | Which key does rule 6's publish policy check? | **The legacy key, when rule 6 writes there** (§6.1). The policy checked the new-path key, absent for an object not yet moved, so a rule-6 republish skipped `releases:overwrite` and `immutable`. Raised by the third review (security). |

### Still open

_None._

## 16. Implementation phases

1. `storage_path`, new publishes, rule 6 with its policy key, the new `409`
   text, the dedup in `regenerate_rpm`;
   tests. The tree is green: legacy objects are untouched, still served, and a
   retry of one is written where it was.
2. Migration, legacy read, `phase_dnf_local` and its CI row; tests and the
   §6.P observations. Phases 1 and 2 are released together (§13).
3. One release later: remove the legacy read; the migration stays.

**Progress (2026-12-19).** Phase 1 and phase 2's code have landed: the
in-process tests are `crates/web/tests/rpm_epoch.rs` (a file of their own,
not `repo_deb_rpm_pacman.rs`), and `phase_dnf_local` runs §6.P observations
1 to 4, unsigned. Observations 5 to 8 followed the next day, below.

**Observations 5 to 8 (2026-12-20).** `phase_dnf_upgrade` runs 5 and 6: the
v1.11.0 image writes the legacy object, then the build under test starts on
the same storage and a fresh database. The window before the pass is made by
holding the migration's advisory lock from a psql session, and the stale
client keeps its metadata with `metadata_expire=-1`, because `--cacheonly`
also refuses to download the package and would fail on that, not on the
checksum. `tests/interop/verify.sh` runs 7 and 8 in dnf5 and dnf 4 on the
`yum-badsum` and `yum-dup` repositories `repo_interop.rs` generates.
Observation 7, first run (2026-12-20): both refuse, exit 1. dnf5: `Downloading
successful, but checksum doesn't match. Calculated: …`; dnf 4: `Package
"hello-badsum-1.0-1.x86_64" from local repository "badsum" has incorrect
checksum`. Observation 8: both install the duplicated NEVRA, exit 0 (dnf5 on
the second run, the first passed `-v`, which dnf5 does not take); neither says
which `location` it fetched over `file://`, so only the exit code is recorded,
and §13's rolling-upgrade note stands. Observations 5 and 6, second run
(2026-12-20, `phase_dnf_upgrade` green): the publish before the pass answers
the `409`, the pass logs `done, moved 1`, `primary.xml` lists `ds-base` once
at `packages/389/…`, and the next start logs nothing. The stale client
fetches `packages/389-ds-base-1.0-1.noarch.rpm`, which now holds the epoch-0
`389-ds-base`, and dnf 4 (AlmaLinux 9) refuses it on every mirror attempt: `[MIRROR]
389-ds-base-1.0-1.noarch.rpm: Downloading successful, but checksum doesn't
match. Calculated: … Expected: …`; after `dnf clean metadata && dnf
makecache` it installs `389:ds-base`.

**Review (2026-12-20).** A code review of PR #510 found the rule-6 retry
racing the migration, a copy recorded under the checksum it was read with, a
batch timeout able to cut the regeneration, the scan worker running the pass,
one failing object stopping its registry, and a `409` promising a retry for
objects set aside. Each is fixed above, with a test that fails without it.

**Second review (2026-12-21).** A second review found a file that does not
hash to its record re-copied on every pass and never set aside, batches that
hit a bound without moving anything restarting at once forever, a rule-6
republish during the copy leaving the old bytes listed, and the documented
removal of an object set aside not working through the deduplicating storage
router. The first three are fixed in §6.3 steps 4 and 6 and the bounds, with
tests (`the_migration_never_records_a_checksum_the_copy_lacks`,
`migration_never_deletes_a_publish_that_took_the_legacy_path`); the removal
is [TD-0011](/techdebt/0011-no-removal-for-local-repo-objects), paid for rpm by
`DELETE /api/v1/admin/registries/{registry}/rpm/set-aside/{id}`. The rule-5
`409` now runs behind the namespace and ownership checks too, and the
regeneration once per round.

## 17. References and sources

All code references are to the tree at `11302218` (2026-12-19).

- [R1] `crates/adapters/src/repo/rpm.rs`: `RpmPackage::storage_id` (line 78)
  and its doc comment (70-77), `check_coordinate` (line 103) and its comment
  naming the `(389, ds-base)` collision (90-102), the tests
  `check_coordinate_refuses_what_storage_id_cannot_split_back` (478) and
  `storage_id_includes_epoch_only_when_nonzero` (621).
- [R2] `crates/web/src/handlers/proxy/repo/publish.rs`: `rpm_publish`
  (line 513), the policy call (555-569), the sidecar guard and its
  `shortcut:` (585-603) with today's `409` text (594-600),
  `regenerate_until_settled` (351), `regenerate_rpm` (635).
- [R3] `list_keys` recurses on every backend: `walk_dat_files` in
  `crates/adapters/src/storage/filesystem.rs:669`, a delimiter-less prefix
  listing in `crates/adapters/src/storage/s3/backend.rs:286`.
- [R4] Leader and wiring: `lead_once`
  (`crates/adapters/src/db/packages/audit_trail.rs:431`), transaction-scoped;
  `PgAdvisoryLeader::try_lead` keeping its session lock (`:449-490`), the
  pattern §6.3 rejects; `spawn_hf_sweep` (`server/src/stores.rs:122-139`)
  and `HF_SWEEP_LEADER_KEY`
  (`crates/core/src/services/local_registry/eco_huggingface_commit.rs:50`),
  the pattern it follows; `repo_signer_map` on `RoutingMaps`
  (`server/src/hot_config.rs:955`), built by `build_repo_signer_map`
  (`server/src/builders.rs:127`).
- [R5] `repo_get` (`crates/web/src/handlers/proxy/repo/mod.rs`): grant check
  (line 122), hybrid fall-through (135); the coherence sweep lists
  `artifact:` keys only (`crates/core/src/services/eviction/mod.rs:552`).
- [R6] Heavy and interop suites: `phase_dnf` (`tests/heavy/closed_world.sh:3302`),
  AlmaLinux 9 and dnf 4 over a `proxy` registry
  (`config.closed-world.toml:613-617`, filesystem storage at line 82);
  `PHASES` run only through `.github/workflows/test.yaml` rows (`dnf` at
  1653); `tests/interop/verify.sh`: Fedora 41, `file://`, no server.
- [R7] `cli/src/cli/publish.rs:152`: `batlehub-cli publish` for `rpm`.
- [R8] `7e89a45c` (2026-10-17), first in v1.7.0, which added
  `validate_path_segment` to `check_coordinate`; before it only
  `validate_path_safe` ran (`crates/core/src/services/local_registry/mod.rs:110-131`).
- [R9] Not probed in the workspace, which has no container engine and no
  dnf (checked 2026-12-19): dnf 4 and dnf5 refusing a package whose checksum
  differs from `primary.xml`, and their handling of a NEVRA listed twice. They
  are first observed by §6.P observations 5, 7 and 8, in CI. `tests/interop/verify.sh`
  runs `docker.io/library/fedora:41` (line 22), whose `dnf` is dnf5.
  The v1.11.0 tag exists, and the release workflow pushes
  `ghcr.io/<repository>:<version>` (`.github/workflows/build.yaml:127`);
  `crates/config` refuses unknown fields in 18 places.
- [R10] TD-0007 M4, `docs/techdebt/0007-shortcut-ledger.md`, the debt this
  settles.
