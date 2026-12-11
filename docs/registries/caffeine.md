# Caffeine packs

Host [caffeine](https://github.com/getcaffeine/caffeine) pipeline packs — folders of pipelines, prompts, checks and skills — as immutable versions of one `.tar.zst` each. The registry is the team hub caffeine's `packs.hub` points at: it serves each version's metadata, so the client resolves a whole dependency tree before any archive moves, a search over name, description and keywords, the archives themselves, and a policy telling clients whether they may still install packs straight from git.

A caffeine registry has no upstream: packs are published here and nowhere else, so it is `local` only.

## At a glance

| Property | Value |
|---|---|
| **Config type** | `caffeine` |
| **Default upstream** | none — `local` only |
| **Modes** | local |
| **Addressing** | one package per pack, one version per semver release, one `{name}-{version}.tar.zst` archive per version |
| **Private publish** | yes — `caffeine pack publish`, a `PUT` of the archive |
| **Client switch** | `packs.hub` in caffeine's `config.yaml` |

## Setup

Your administrator's registry block:

```toml
[[registries]]
name = "<registry>"
type = "caffeine"
mode = "local"                    # required: proxy and hybrid are refused

[registries.rbac]
anonymous = ["releases:read", "releases:list"]   # or nothing, and tokens
user      = ["releases:read", "releases:list", "releases:publish"]
admin     = ["*"]

[registries.caffeine]             # optional: the git policy and imports below
direct_git        = "allow"       # "allow" (the default) or "deny"
allowed_git_hosts = []            # with "allow": hosts clients may fetch from; empty means any
import_from       = ["github"]    # forge registries imports may read; empty: no import
import_repos      = ["acme/*"]    # repos of those forges imports may read; empty: no import
```

The instance refuses to start when a `caffeine` registry has another mode, an `upstreams` or `path_allow` key, `allowed_git_hosts` with `direct_git = "deny"`, or an `import_from` entry that is not a `github`, `gitlab` or `forgejo` registry. Without `[registries.security]` it warns `caffeine.no-security` at every start: published packs are then served with no first-sight hold.

Point caffeine at the registry:

```yaml
# caffeine's config.yaml
packs:
  hub: https://batlehub.example.com/proxy/<registry>/caffeine
```

caffeine reads its token from `CAFFEINE_HUB_TOKEN`; without one, its reads are anonymous. A token comes from `batlehub-cli auth token`.

```sh
caffeine pack add hub:notify@2.1.0
```

## Publishing

```sh
export CAFFEINE_HUB_TOKEN=<token>
caffeine pack publish
```

`caffeine pack publish` packs the folder and `PUT`s it to `{name}/{version}/{name}-{version}.tar.zst`; `curl -T` does the same with an archive built elsewhere:

```sh
curl -T notify-2.1.0.tar.zst -H "Authorization: Bearer <token>" \
  https://batlehub.example.com/proxy/<registry>/caffeine/notify/2.1.0/notify-2.1.0.tar.zst
```

The publish needs `releases:publish` on the name, and the archive is read only after that right and the quota have passed. A new version answers `201` with its metadata.

### What a pack must be

The server validates the archive inside the publish, and refuses it whole, storing nothing:

| Condition | Answer |
|---|---|
| not a zstd-compressed tar | `400` |
| an entry that is not a regular file or a directory, an absolute path, a `..` segment, a backslash, a duplicate path or two paths equal but for case | `400` |
| above 16 MiB compressed, 64 MiB unpacked or 5 000 entries | `413` |
| no `pack.yaml` at the root, one above 64 KiB, or one that does not parse | `400` |
| `pack.yaml`'s `name` or `version` differs from the URL's | `400` |
| no `pipelines/` folder with at least one `.yaml` or `.yml` | `400` |
| a `requires` entry that is not `{ hub, version }` — a git source, a path | `400`, listing them |
| a `requires` entry whose `hub@version` is not held here or not visible to you | `400`, listing them |

The name is one path segment and never `-`; the version is semver. A zstd frame made with `--long` or `--ultra -22` needs a window above 16 MiB and is refused. The error body is `{"error": "<the reason>"}`, which caffeine prints as it is.

`requires` is checked at publish time only: a dependency yanked later still installs, and one deleted later makes the install of its dependents fail with a `404`.

### Immutability

A version, once published, is never replaced:

- the same bytes again answer `200` with the stored metadata, and write nothing, so a retried CI job is not an error;
- other bytes under a held version answer `409`: publish a new version;
- a version deleted by an administrator is burned — its coordinate answers `409` for good, so a lock that pinned it can never install different bytes;
- a version whose earlier publish is still in progress answers `409` with "a publish of this version is in progress": retry later.

## Importing from a forge

A pack that lives in a forge repository is imported by its tag or branch, through a forge registry this instance already proxies:

```sh
batlehub-cli caffeine import <registry> --from github acme/notify --ref v2.1.0
batlehub-cli caffeine import <registry> --from github acme/tools --ref main --subdir packs/notify --name notify
```

```text
imported notify 2.1.0 from https://github.com/acme/notify @ 9d01b7c4 (sha256 9b1d04c2…)
  held: SCAN_PENDING
hint: batlehub-cli wait <registry>/notify@2.1.0
```

`--name` defaults to the repo's last segment and must equal the packed `pack.yaml`'s `name`; the version is that file's `version`. The route is `POST /api/v1/admin/registries/{registry}/caffeine/import` with `{ "from", "repo", "ref", "subdir", "name" }`.

Before the forge is asked anything, the import checks, in this order, and answers with the reason and "nothing was fetched":

1. `from` is in `import_from` and `repo` matches `import_repos` (each `*` matches within one path segment, so `acme/*` never reaches `acme/sub/project`); otherwise `404`. `repo` is exactly `owner/repo` (GitLab: the project path), and `ref` and `subdir` are plain relative paths; otherwise `400`.
2. `ref` is a tag or a branch: a commit SHA is refused (`400`), because GitHub serves a fork's commit under any repository's name.
3. You hold `releases:publish` on the name here, and own it once it has an owner (`403`).
4. You hold `source:read` on the repo **in the forge registry**, and its package allowlist admits it (`403`). The forge registry's credential is never spent for a caller who could not read the repo through it.

Then the ref is resolved to a commit and recorded as the forge registry records every resolution; a name that is both a tag and a branch is refused (`400`). The source tarball of **that commit** is fetched through the forge registry's own client — its credential, its trusted origins, and the guard that re-issues a redirect leaving them (GitHub's `codeload.github.com`) without the credential. It is capped at 64 MiB, and the forge has 2 minutes (`504`, nothing stored). The `subdir` folder is repacked deterministically, so the same commit always gives the same sha256, and the result crosses exactly the publish above, as you: the same validation, the same quota, the same hold. Its metadata records where it came from:

```json
"provenance": { "kind": "import", "from": "github", "url": "https://github.com/acme/notify",
                "ref": "v2.1.0", "commit": "9d01b7c4…", "subdir": null }
```

| Outcome | Answer | CLI exit |
|---|---|---|
| imported | `201` | 0 |
| the same commit again | `200`, "already held with the same sha256" | 0 |
| the tag moved to other bytes | `409`: versions are immutable, release a new version | 6 |
| no such tag or branch | `404` | 5 |
| a `requires` entry not held here | `400`, listing them; import them first | 1 |
| the forge failed | `502`, nothing stored | 1 |
| this replica already runs 4 imports | `429` with `Retry-After` | 1 |

A moved tag never changes a held version: the version keeps the commit it was imported from. Each import is counted in `batlehub_caffeine_imports_total{registry, outcome}` (`ok`, `same`, `refused`, `forge_error`, `timeout`), and each refusal is logged with its reason.

This is not `batlehub-cli import --tag` (RFC 0021): that one runs the release-asset imports an operator configured under `[[release_imports]]`, on a schedule, with `cache:warm`. A caffeine import takes a pack folder at a commit, deliberately, as the person asking, with that person's rights on both sides.

## Yank, unlist, delete

The lifecycle commands are those of every kind; a yank can say why, and the metadata shows it as `yank_reason`:

```sh
batlehub-cli package yank <registry>/<name>@<version> --reason "posts to the wrong channel, use 2.1.1"
batlehub-cli package unlist <registry>/<name>@<version>
batlehub-cli package delete <registry>/<name>@<version>
```

| State | Versions list (`-/packs/{name}`) | Metadata and archive by coordinate | `latest` and search |
|---|---|---|---|
| yanked | listed, `yanked: true` | served, with `yank_reason` | never |
| unlisted | absent | served | never |
| blocked | absent | `403` | never |
| held by a security verdict | absent | metadata with `quarantine`; the archive is refused | never |
| deleted | absent | `404` | never |
| hidden from the caller (package visibility) | absent | `404`, the answer for a name never published | never |

A yanked version keeps installing from a lock that pins it. `latest` is the newest version that is none of the above, a pre-release only when no release qualifies, and `null` when no version qualifies.

## Holds

With `[registries.security]`, a fresh publish is held until `min_age_secs` has passed (an hour at least: a pack published here is dated at its publish) and its first scan has answered. While it is held, the versions list and search leave it out, its metadata carries `"quarantine": { "reason": … }`, and its archive is refused `403` with the reason (`MIN_AGE_NOT_MET`, `SCAN_PENDING`) in `X-BatleHub-Reason`. caffeine reads the `quarantine` before any download and refuses the version, saying it is held: try again once it is released. A verdict store that cannot be read hides every version from the list and search rather than showing one nobody judged.

No scanner reads prompts or scripts: Trivy, OSV and postmortem have nothing to say about a pack, and YARA rules apply only if you write them. The first-sight hold, publish grants and yank are the controls; reviewing what a pack makes an agent do is a human's job.

## Search

`-/search?q=<words>&limit=<n>` returns the packs whose `latest` matches **every** word, case-insensitively, as part of the name, the description or a keyword. The exact name comes first, then the rest by name; each row is `{ name, description, latest, publisher }`.

- `limit` is 1 to 50, 50 when absent; at most 10 words of at most 64 characters each. Anything else is `400`.
- No word answers `[]`.
- Only versions you may list are searched: a pack you cannot see, and a version yanked, unlisted, blocked or held, never appears.
- A search reads at most 2 000 pack names, in name order with the exact name first; on a registry larger than that, a pack past the first 2 000 is found by its exact name only.
- A store that cannot be read answers `503`, never an empty list.

## The git policy

`-/policy` answers what the registry's `[registries.caffeine]` says, read on each request so a reload applies to the next one:

```json
{"direct_git": "deny", "allowed_git_hosts": []}
```

It is **advice to the client, not a control**: caffeine reads it before touching a git source and refuses the source when the policy says so, but nothing here can stop a client that ignores it, and the policy can only take sources away, never add one. It needs the same right as the versions list, `releases:list`.

### Moving clients to `direct_git = "deny"`

caffeine applies `deny` to the git entries of existing lock files too, so the order matters:

1. Import (or publish) every git pack the team uses to this registry.
2. Have users re-add each one as a `hub:` source, and commit their new lock files.
3. Then set `direct_git = "deny"`.

Done in the other order, every CI job whose lock still names a git source turns red.

### Endpoint reference

::: details Show every endpoint

<!-- BEGIN endpoints: proxy/caffeine -->
| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/proxy/{registry}/caffeine/-/packs/{name}` | A pack's versions, newest first, and its `latest`. |
| `GET` | `/proxy/{registry}/caffeine/-/packs/{name}/{version}` | One version's metadata, yanked and unlisted versions included. |
| `GET` | `/proxy/{registry}/caffeine/-/policy` | The registry's git policy, from its config only. |
| `GET` | `/proxy/{registry}/caffeine/-/search` | Packs whose latest version matches every word of the query. |
| `GET` | `/proxy/{registry}/caffeine/{name}/{version}/{file}` | The pack archive, byte-exact; a yanked version's too. |
| `PUT` | `/proxy/{registry}/caffeine/{name}/{version}/{file}` | Publish a pack version, validated against RFC 0055 §4.4. |
<!-- END endpoints -->

:::

## Air-gapped estates

A caffeine registry has no upstream, so publish and reads work air-gapped; import needs the forge registry to reach its forge, and answers `502` otherwise. To carry packs across, publish them to an instance outside, carry the `.tar.zst` archives, and `PUT` each one inside, dependencies first.

## See also

- [RFC 0055](../rfc/0055-caffeine-pack-registry) — the protocol, the validation and the threat model
