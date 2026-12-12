---
title: Air-gap runbook
---

# Air-gap runbook

For the estate whose workstations have no route off the site. Read
[pointing mise at BatleHub](/use/mise) first — this page is the operational
loop, not the design.

::: warning Guidance, not a commitment
A template for the runbook *you* write. The cadence, the approvals and the
media below are examples; replace them with your organisation's.
:::

---

## The loop

```text
connected side                          disconnected side
──────────────                          ─────────────────
1. plan      ← the project's lock
2. seed      ← fetch + verify
3. export    ← signed bundle
                         ══ carry ══→   4. import
                                        4b. listings composed from what is held
                                        5. read what was requested, and what was held
                                        └──────── feeds step 1 ────────┘
```

The loop closes on itself. What the disconnected side could not serve is
what the next plan carries, and nobody has to guess. Step 4b needs no
action: an air-gapped instance answers a listing it does not hold — the
packument `npm install` reads, the simple page `pip` reads, the release a
pinned `mise install` asks for, cargo's sparse index, Go's `@v/list`,
`maven-metadata.xml`, NuGet's flat index — from the versions it *does*
hold, marked `X-BatleHub-Listing: synthesised`
([RFC 0008-bis](/rfc/0008-bis-listings-across-the-gap)). A version string
therefore resolves offline, and a version the instance does not hold is
one the listing never names, so the client stops by itself instead of
retrying a `503`. `synthesise_listings = false` in `[air_gap]` restores
the refusal.

---

## 1. Build the plan

On a machine that can reach both the project's source and a **connected**
BatleHub:

```bash
batlehub-cli mise plan --lock mise.lock --platform linux-x64,darwin-arm64 \
  --include-mise -o mise-plan.json
```

`--platform` defaults to this machine's; name the ones the estate actually
runs, or pass `all`. `--include-mise` adds mise's own release, so the estate
can upgrade the tool that reads the next plan without a second trip across
the gap.

Before going further, read the two lists it prints:

| Line | What to do |
| --- | --- |
| `no mirror: <host>` | Add a registry for it, or accept that the tool needing it will not install. |
| `unsupported: <tool>` | A git-fetched backend. There is no HTTP path; the tool has to be replaced or installed another way. |

A plan with neither is a plan the bundle can satisfy completely.

A plan is a list of proxy paths, and a few kinds need more than one path
per version. A Terraform provider is **three**: the archive
(`/v1/providers/{ns}/{type}/{v}/artifact/{os}/{arch}`), the checksum list
(`…/{v}/shasums`) and its signature (`…/{v}/shasums.sig`) — `terraform
init` verifies the archive against them and refuses without them. The
export reads the provider's download document off the connected instance
and carries its signing keys on the manifest, so the disconnected instance
can compose that document without signing anything; it also prints a note
for any provider archive whose two sidecars the plan does not name.

## 2. Seed and verify

```bash
batlehub-cli mise seed --plan mise-plan.json --verify
```

Non-zero exit means the bundle would be incomplete or wrong. Do not build
one from a failed seed: the failure is either a missing mirror (fix step 1)
or a digest disagreement, which means the lock and the upstream no longer
agree and is worth understanding before it is carried across a gap.

## 3. Export

```bash
batlehub-cli mise export --plan mise-plan.json --sign-key ./estate.key -o estate.bhub
```

```text
estate.bhub · 41 entries · 38 blob(s) · signed
  signed by 3b1fa9c2…
  the disconnected instance must list that key in [air_gap].bundle_trusted_keys
```

The signing key is a file, not a flag: a key on a command line is a key in
the shell history and in every process listing on the machine. The export
prints the **public** half, which is the value the disconnected instance
needs — copy that line rather than deriving it from the private key, which is
how a private key ends up on a command line.

**Keep the public half in the disconnected instance's config** and the
private half wherever your organisation keeps signing material. The
disconnected side accepts nothing else.

Fewer blobs than entries is normal and is the point: the bundle is
content-addressed, so an artifact reachable at two addresses ships once.

**An estate that serves its own tools by short name** (mise auto-wire with
`overlay = true`) adds `--include-mise-registry`: the bundle then carries
mise's registry archive, raw, and the disconnected instance merges its own
overlay into it, so overlay names resolve with no egress. The archives'
digests are part of the default bundle id, so re-exporting the same plan
after the archive changed is a new bundle, not one the import skips. See
[mise § Overlay names across the gap](/use/mise#_2-3-export-carry-import).

## 4. Carry and import

```bash
batlehub-cli mise import estate.bhub
```

```text
signature ok (3b1fa9c2) · 41 blob(s) · 0 rejected
```

The signature is verified before a single blob is read. A rejection line
names what was refused and why — a blob whose bytes do not hash to its name,
a key that is not a storage key, a registry this instance does not have.
Rejections do not fail the whole import: the rest lands, and the count is
what you check.

Importing the same bundle twice writes once and says so.

## 5. Reconcile

```bash
batlehub-cli air-gap missing --kind artifact
batlehub-cli air-gap missing --kind document
batlehub-cli air-gap missing --kind unmirrored_host
```

or the console's **Air gap** page. The first list is content the next bundle
should carry. The second is listings nothing could be composed for — a
package with no held version, or a kind whose index is not composed (see
the registry's page) — and, for a forge release by tag or a Go `.info`,
the version the client wanted. The third is hosts nothing mirrors — each
one is a rewrite rule you do not have, and no bundle will ever fix it.

Every row carries two more columns, **Requested** and **Held**: the
version the request named, when it named one (an artifact from a lock, a
release by tag), and what the instance held of that package at the time —
what the composed listing had offered. Read together they are the next
plan's diff: not "left-pad is missing" but "1.2.0 was asked for; 1.3.0 is
held". `Requested` stays empty for a client that resolved a version string
against the composed listing and stopped (npm's `ETARGET`, pip's "no
matching distribution"): it never asked for a version this instance could
record, and only a lock naming that version will.

Feed both into the next plan, and purge what you have satisfied:

```bash
batlehub-cli air-gap missing            # confirm the list first
curl -X DELETE "$BATLEHUB/api/v1/admin/air-gap/missing?before=$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  -H "Authorization: Bearer $TOKEN"
```

---

## What an operator should expect to see

| Symptom | Meaning |
| --- | --- |
| `503` with `"code": "content_unavailable"` | Normal. The instance does not hold it and will not fetch it. The body names the coordinate; it is already recorded. |
| `501` with `"code": "unmirrored_host"` | The catch-all rule caught a host nothing mirrors. Nothing was fetched. |
| `403` naming a block | Not a gap. An administrator blocked this coordinate, and it will not be proposed for the next bundle. |
| A hybrid registry behaving as local | Expected, and warned about at load: the fall-through to upstream cannot happen here. |
| `200` with `X-BatleHub-Listing: synthesised` | A listing composed from what the instance holds; `X-BatleHub-Listing-Held` counts the versions. Every version it names is served by the next request. |
| A `503` under `--kind document` | A listing nothing could be composed for: no version of the package is held, the kind's index is not composed (the registry page says), or — with `Requested` filled — a forge release by tag or a Go `.info` for a version not held. An install from a lock does not need one. |
| `pip (simple-json)` in the miss log, once per run | pip's own version self-check, `/simple/pip/`, ignored by pip. `PIP_DISABLE_PIP_VERSION_CHECK=1` on the client removes it. |
| `github.com (versions)`, `github.com/google (versions)` beside a Go module | `go get` probing the parent paths for the module boundary before it settles on the module. Nothing to carry. |
| `.sha1` and `.md5` misses beside a Maven artifact | Maven asks for a checksum file beside every file. Carry them for the real files (the plan can name them); the composed `maven-metadata.xml` answers its own. |
| A `503` on a Terraform provider's `download/{os}/{arch}` while its `versions` lists the version | The archive is held but its `shasums` or `shasums.sig` is not, so the document Terraform would verify through cannot be composed. Add the two paths to the plan. |

Both lists on the page name registries that hold **nothing at all**, which is
worth reading first: such a registry refuses every request, and an empty miss
log beside it means "nobody has asked yet", not "complete".

## Before the gap

Two things are worth doing while the instance can still be reached:

- **Seed it.** An air-gapped registry with no content answers `503` to
  everything, which is correct and useless. The server says so once at boot
  and the Air gap page keeps saying it until a bundle lands.
- **Check the trusted keys.** `enabled = true` with an empty
  `bundle_trusted_keys` is refused at load, and a malformed key is refused
  too — but a key that is *valid and wrong* is only discovered at the first
  import, on the wrong side of the gap.
- **Make sure every project commits its `mise.lock`,** with
  `lockfile = true`. It is the difference between an install that works and
  one that does not: from a lock, mise attempts exactly the asset URL the
  bundle carries; without one it asks the forge to resolve the version
  against the release list, which is a document, and gets a `503`.
- **Turn mise's own signature verification off on the disconnected side.**
  All five of them:

  ```toml
  [settings]
  github_attestations = false
  [settings.github]
  slsa = false
  [settings.aqua]
  cosign = false
  slsa = false
  minisign = false
  ```

  Each reaches Sigstore or the forge before it will install anything, and a
  transparency log is not something a proxy can cache — an offline inclusion
  proof proves nothing. Left on, an install gets through download and
  checksum and then fails at the attestation fetch; turn only that one off
  and SLSA stops it at the release document instead. The connected side's
  attestation relay (RFC 0052) does not help here: a bundle carries no
  attestations.

  The checksum in `mise.lock` is still verified locally — it needs nothing but
  the bytes — and BatleHub's own verdict crossed with them. See
  [RFC 0008 §14.8](/rfc/0008-mise-in-an-air-gapped-estate) for exactly how
  much of the connected-side verification is built.

## Provisioning the workstations

Every machine on the disconnected side — a Che workspace, a devcontainer, a CI
runner — has to send its package managers to the instance and nowhere else.
`batlehub-cli setup apply` writes that into each installed client's user-level
configuration, from the instance's own registry list
([RFC 0038](/rfc/0038-client-setup-apply)), so the estate provisions one
server URL instead of one snippet per client.

Run it where the machine starts — a Che `postStart` command, a devcontainer
`postCreateCommand`, an image entrypoint — as the user, at every start (it is
idempotent), and gate a CI step or a readiness probe on `setup status`:

```sh
BATLEHUB_SERVER=https://pkg.example.com batlehub-cli setup apply --yes
```

Everything it does on this side of the gap fails closed: Go gets no
`,direct`, a block whose registry left the list stays on its dead URL, and an
empty registry list is refused. The flags, the files written, the exit codes,
the root rule and each of those behaviours are in the
[CLI reference](/use/cli#setup-apply).

## Git mirrors {#git-mirrors}

A forge registry with `[git]` enabled (see [Cloning with git](/use/git))
crosses the gap as its own bundle. On the connected side, fill the mirrors,
then export them:

```bash
batlehub-cli git warm github
batlehub-cli git export github --sign-key ./estate.key -o git.bhub
```

The server streams every held pack, index and ref snapshot of the registry;
the CLI checks each object against its digest, signs the manifest with the
same key as a `mise export`, and prints the public half. Import it on the
disconnected side as any other bundle:

```bash
batlehub-cli mise import git.bhub
```

The import does not trust the bundle's facts: it re-indexes every pack,
recomputes sizes and commit dates from the packs themselves, checks that the
ref snapshot is complete, and refuses a repository the disconnected
registry's `repos` does not list, or one over its `max_repo_bytes`. An
imported mirror is served frozen: with `[air_gap]` enabled the instance never
tries to refresh it, whatever its age.

A git bundle declares `bundle_version` 2. An instance built before git
mirrors refuses it whole as too new; a `mise export` bundle is still version
1 and imports anywhere. The disconnected registry needs `[git]` enabled with
the same repositories listed.

**Backups.** A mirror's packs are in storage, and the generation it serves is
a row in Postgres. Restore the two together, from the same point in time: a
database older than the storage names a generation whose packs the sweep may
already have removed.

## Organisations inside the gap

[Organisations](/use/organisations) need nothing from outside: they are
database rows and the instance's own identity-provider subjects, so the
disconnected instance creates and runs its own, on its local registries, as a
connected one does. A bundle does **not** carry them. The two sides usually
have different identity providers and different teams, and importing members
across the gap would let owners on the connected side decide access on an
instance they cannot reach, so create and staff each organisation on the side
that uses it. Nor does an import bring packages under an organisation: it
writes the proxy cache, never a local registry, so a package imported under an
attached prefix is neither listed on the organisation's page nor given its
visibility, and on a `local` registry it is not served at all. Publish to the
local registry inside the gap what the organisation should own.

## See also

- [Pointing mise at BatleHub](/use/mise) · [Configuration](/guide/configuration#air-gap)
- [`setup apply` in the CLI reference](/use/cli#setup-apply)
- [Disaster recovery](/operations/disaster-recovery) · [Incident response](/operations/incident-response)
