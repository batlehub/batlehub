# RFC 0054 — RPM epoch in the storage path

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Draft                                                         |
| Short       | RPM epoch storage                                             |
| Settles     | Where an RPM with a non-zero epoch is stored, so no two NEVRAs share a file |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-11-30                                                    |
| Supersedes  | —                                                             |
| Touches     | `crates/adapters/src/repo/rpm.rs` (`storage_id` → `storage_path`), `crates/web/src/handlers/proxy/repo/publish.rs` (`rpm_publish`, the collision check), `crates/web/src/handlers/proxy/repo/mod.rs` (`repo_get`, the legacy read), a one-shot migration of epoch-bearing objects, `crates/web/tests/repo_deb_rpm_pacman.rs`, `crates/adapters/tests/repo_interop.rs` + `tests/interop/verify.sh`, docs (`registries/rpm.md`), TD-0007 M4 |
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
   depth: with rule 2 it can only fire for a legacy object not yet moved.

### 4.3 Validation

No new validation: `check_coordinate` already refuses a `/` in every field
(`validate_path_segment`), which is what makes rule 2 unambiguous. An epoch is
a `u32` from the header, so its segment is digits only.

### 4.4 API surface

No route changes: `GET /proxy/{registry}/rpm/{path:.*}` already serves nested
paths, and the publish route is unchanged.

### 4.5 Mocks

No visible surface changes: the publish answer (`published <nevra>`) and every
error text stay as they are; only a storage path a client reads from
`primary.xml` differs.

## 5. Architecture

### 5.1 The invariant

Because `check_coordinate` refuses `/` in a name, version, release and arch,
the only `/` in a stored RPM path below `packages/` is the epoch's. So
`packages/<n>/<x>.rpm` and `packages/<y>.rpm` can never be the same key, and
two different `(epoch, NEVRA)` pairs never share a file.

## 6. Detailed design

### 6.1 `crates/adapters/src/repo/rpm.rs`

`RpmPackage::storage_id` becomes `storage_path`, returning
`<nevra>` or `<epoch>/<nevra>`. Its callers in `rpm_publish` already build
`packages/{id}.rpm` and `_index/rpm/{id}.json` from it, so the change is one
function and its tests (`storage_id_includes_epoch_only_when_nonzero`).
`validate_path_safe` already accepts an inner `/`.

### 6.2 The legacy read

`repo_get` (`crates/web/src/handlers/proxy/repo/mod.rs`), for the RPM kind
only: on a miss for `packages/<digits>-<rest>.rpm`, look up the sidecar of
`<digits>/<rest>`; if it exists and records epoch `<digits>`, serve its
`location`. Bounded to one storage read, removed in the following release.

### 6.3 The migration

One pass per RPM registry, at startup, on one replica only (a leader-elected
task, like the existing ones wired in `server/src/stores.rs`), idempotent: for every sidecar whose epoch is
non-zero and whose `location` has no epoch segment, copy the blob to the new
path, write the new sidecar, regenerate repodata, then delete the old blob and
sidecar. A crash between steps leaves both copies; the next start finds the
new sidecar and only deletes.

### 6.P Proof against a real client

The real consumer is `dnf` 4 (AlmaLinux 9 image of `tests/interop/verify.sh`,
the `Repo interop (apt/dnf/pacman)` job), which installs from a repository
this instance generated.

1. Publish `ds-base` at epoch 389 and `389-ds-base` at epoch 0 (two fixture
   RPMs built by `crates/adapters/tests/repo_interop.rs`): both answer `201`;
   today the second answers `409`.
2. `dnf install ds-base 389-ds-base` from that repository exits 0, and
   `rpm -q --qf '%{EPOCH}:%{NAME}\n'` prints `389:ds-base` and `(none):389-ds-base`.
3. The server log shows two `GET`s, `packages/389/ds-base-….rpm` and
   `packages/389-ds-base-….rpm`: each name fetched its own file.
4. Refusal: a hand-built header whose name is `a/b` is refused `400` at
   publish (`check_coordinate`), and no object appears under `packages/a/`,
   so the segment the epoch uses cannot be forged from a name.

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
| Tampering | A publisher crafts a name that lands on another package's file | No field may contain `/`, so a name cannot enter an epoch directory | `check_coordinate` → `validate_path_segment`; test of §6.P obs. 4 | none |
| Tampering | The legacy read serves another package's bytes | The fallback serves only the sidecar whose recorded epoch equals the digits in the legacy name; dnf verifies the checksum from `primary.xml` | `repo_get` (§6.2); new test `a_legacy_path_serves_only_its_own_epoch` | one release of a fallback path |
| Denial of service | First publisher of a colliding name blocks the other | The collision no longer exists for new objects | §5.1 | legacy objects until migrated |

### 7.2 Authentication and authorisation

Unchanged: publish still requires `releases:publish`, reads still go through
`repo_get`'s grant check, which runs before the legacy lookup.

### 7.3 Input handling and injection

The epoch is a header `u32`, rendered as decimal digits; no new parsing.

### 7.4 Secrets and cryptography

None involved; repodata signing (`OpenPgpSigner`) signs the regenerated
`repomd.xml` as it does today.

### 7.5 Abuse and resource exhaustion

The legacy read adds at most one storage read to a miss, and only for a path
matching `packages/<digits>-…`.

### 7.6 Existing defences that still hold

The sidecar NEVRA check in `rpm_publish` stays (rule 5); traversal checks in
`validate_path_safe` and `ensure_safe_key` are unchanged.

## 8. Supply chain

No new dependency, image, action or tool.

## 9. Data and privacy

No new datum: the sidecar already records the epoch and location.

## 10. Operability

### 10.1 Observability

The migration logs one `INFO` line per registry with the count of objects
moved, and one `WARN` per object it could not move (left in place, served as
before).

### 10.2 Failure modes

A failed copy leaves the legacy object in place and served; a failed delete
leaves an orphan for the coherence sweep. Both directions keep every package
installable.

### 10.3 Performance and capacity

The migration touches only epoch-bearing objects, read once each; nothing else
changes cost.

## 11. Other concerns

- Accessibility and i18n: no visible text changes.
- Documentation: `docs/registries/rpm.md` notes the path of an epoch-bearing
  package.
- Compliance and licensing: unaffected.

## 12. Alternatives considered

- **A `:` between epoch and name** (`389:ds-base-…`), the TD-0007 proposal.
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

Phase 1 changes only new publishes. Phase 2 runs the migration and turns on
the legacy read. The release after removes the legacy read. A downgrade after
phase 2 would serve the moved objects only through repodata regenerated by the
new version, which the old version also reads verbatim from sidecars.

## 14. Test plan

- Unit: `storage_path` for epoch 0 and non-zero (`rpm.rs`).
- In-process: both NEVRAs of §2.1 publish `201` and are listed in
  `primary.xml` with distinct `location href`s (`repo_deb_rpm_pacman.rs`,
  replacing `rpm_publish_refuses_an_epoch_that_collides_with_a_name`).
- Migration: a legacy epoch-bearing object is moved, idempotently, and a crash
  between copy and delete is resumed.
- Negative: `a_legacy_path_serves_only_its_own_epoch` (§7.1 row 2), the `a/b`
  name refusal (row 1).
- Real client: §6.P observations in `tests/interop/verify.sh`.

## 15. Decisions and open questions

### Resolved

_None yet._

### Still open

1. **Directory segment or `:`?** This draft recommends the directory
   (§12 gives the cost of `:`).
2. **Eager migration at startup, or an admin command?** The draft runs it on
   the leader at startup; an explicit command would let an operator choose the
   moment, at the cost of a step to forget.
3. **How long does the legacy read stay?** The draft says one release.

## 16. Implementation phases

1. `storage_path` and new publishes; tests. The tree is green: legacy objects
   are untouched and still served.
2. Migration and legacy read; tests and the interop observations.
3. One release later: remove the legacy read.
