---
reference: true
---

# RFC 0056 — Git over smart HTTP from mirrored forge repositories

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Draft                                                         |
| Short       | Git smart HTTP proxy                                          |
| Settles     | How git clone and git fetch reach a forge through BatleHub: a read-only smart-HTTP surface on the forge registries, served in-process from a mirror whose packs live in storage |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-12-08                                                    |
| Supersedes  | — (lifts the first non-goal of RFC 0019 §3)                   |
| Touches     | new crate `crates/git-serve` (the upload-pack server on gitoxide primitives), `crates/core` (`ports/git_mirror.rs` new, `services/git/` new, `entities/registry_kind.rs` doc only), `crates/adapters` (`git/` new: mirror over `gix`, storage layout, lease), `crates/config` (`schema/forge.rs` `GitConfig`, validation, warnings), `crates/web` (`handlers/proxy/git.rs` new, route registration in `lib.rs`, `handlers/air_gap.rs` bundle entries), `server/src/builders.rs`, `ui/src/config/registryTypes.ts`, `cli` (`registry suggest --git`), `helm` (the mirror cache volume), `tests/heavy/git.sh` new, `tests/heavy/{authz,airgap,closed_world,soak}.sh`, `.github/workflows/test.yaml`, docs (`registries/github.md`, `gitlab.md`, `forgejo.md`, `guide/air-gap.md`, `use/git.md` new) |
| Risk        | high — §7 (a protocol implementation the project writes itself, on the path of every clone, fed by an upstream it does not control) |

---

## 1. Summary

BatleHub proxies the three git forges — GitHub, GitLab, Forgejo — for
everything *except* git itself: releases, assets, tarballs and raw files go
through the instance (RFC 0019), and `git clone` goes straight to the forge.
This RFC adds the missing surface: a **read-only smart-HTTP endpoint**
(`info/refs` and `git-upload-pack`, protocol v2 and v0) on each forge registry,
so a client points git at the instance with one `insteadOf` rule and clones,
fetches and shallow-clones through it.

The endpoint is served **in-process, without a `git` binary**: the instance
keeps a **mirror** of each allowlisted repository, fetched from the forge with
`gix`, whose packs and ref snapshots live in the registry's storage like any
artifact; each replica materialises them in a local cache and answers
`upload-pack` from it with a server half written on gitoxide's primitives,
in a new crate shaped to be offered upstream. Every clone is then subject to
what a release download already is — grants, the repository allowlist, the
block list and the age gate on tags, the audit log — and an air-gapped
instance can serve the repositories its bundle carried.

### Before / after

```text
# today — mise installs ruby from source; ruby-build is a git clone
$ mise install ruby@3.4.1          # MISE_RUBY_COMPILE=1
  git clone https://github.com/rbenv/ruby-build        → github.com, directly
  # the egress rule must allow github.com wholesale; BatleHub sees nothing,
  # and on an air-gapped site the install fails at the clone (RFC 0008 §2.3)

# with this RFC — once per workstation or CI image
$ git config --global url."https://hub.example/proxy/github/".insteadOf "https://github.com/"
$ mise install ruby@3.4.1
  GET  /proxy/github/rbenv/ruby-build/info/refs?service=git-upload-pack   → this instance
  POST /proxy/github/rbenv/ruby-build/git-upload-pack                     → this instance
  # served from the mirror; github.com is asked at most once per
  # branch_ttl_secs, by the instance, and never by the workstation
```

```toml
[[registries]]
type     = "github"
name     = "github"
upstream = "https://api.github.com"

[registries.git]
enabled = true
repos   = ["rbenv/ruby-build", "pyenv/pyenv", "asdf-vm/*"]
```

```mermaid
flowchart LR
    subgraph T["today"]
        G1["git / cargo / mise"] -->|"info/refs + git-upload-pack"| F1["github.com"]
    end
    subgraph W["with this RFC"]
        G2["git / cargo / mise"] -->|"info/refs<br/>git-upload-pack"| H["BatleHub<br/>/proxy/github/o/r"]
        H -->|"repo not in repos:<br/>ERR, no upstream call"| X["refused"]
        H -->|"pack built from<br/>the local mirror"| G2
        H -.->|"gix fetch, refs/heads + refs/tags only,<br/>at most once per branch_ttl_secs"| F2["github.com"]
        H <-->|"packs + ref snapshot"| S["storage"]
    end
```

The client's two requests never leave the instance; the only request to the
forge is the instance's own mirror fetch, and it never carries
`refs/pull/*`.

---

## 2. Motivation

1. **The air gap has a hole the size of every git clone.** RFC 0008 §2.3
   lists asdf plugins, `python.pyenv_repo`, `ruby.ruby_build_repo` and
   `ruby.ruby_install_repo` as git clones that BatleHub "does not speak":
   `crates/web` has no `info/refs` and no `git-upload-pack` route, and
   `url_replacements` cannot help because the rewritten URL is still a git
   endpoint. RFC 0048's toolchain table marks compiled ruby **unsupported** for
   that reason alone, and RFC 0047 drops the vfox plugins named by URL and the
   `spm:` source builds the same way. Each of those is a tool an air-gapped
   estate cannot install today, whatever the bundle carries.
2. **A connected estate's git traffic bypasses every control the instance
   enforces.** A release asset of `cli/cli` can be blocked, age-gated and
   audited; `git clone https://github.com/cli/cli` and a build from the tag
   cannot, and the egress rule that lets clones out has to allow `github.com`
   as a whole — the same host the forge registry exists to mediate. The block
   is one command away from being moot.
3. **Package managers resolve git dependencies with their own git client.**
   Measured on 2026-12-08 against a listener that logs request headers:
   cargo's `foo = { git = "…" }` goes through **libgit2 1.9.6**
   (`User-Agent: git/2.0 (libgit2 1.9.6)`, no `Git-Protocol` header, so
   protocol v0); mise 2026.11.12 clones plugins through **gix**
   (`User-Agent: git/oxide-0.61.0`, `Git-Protocol: version=2`); git 2.53 sends
   `Git-Protocol: version=2`. npm's `git+https:`, pip's `git+https://`, Go with
   `GOPROXY=direct` and Terraform's `git::` module sources all clone the same
   way. None of them passes through the instance, so none of them is cached,
   granted or recorded.
4. **The repositories in question are small, and cloned often.** Mirrored on
   2026-12-08: `rbenv/ruby-build` 4.9 MB of packs (21 467 objects, 341 tags),
   `pyenv/pyenv` 10.9 MB (39 868 objects, 254 tags), `asdf-vm/asdf-plugins`
   2.9 MB (10 597 objects); each took 2–3 s. Every CI job that installs a
   compiled ruby clones ruby-build again from `github.com`. A mirror costs
   megabytes and turns those clones into local reads.

---

## 3. Goals / non-goals

**Goals**

- `git clone`, `git fetch`, `git ls-remote` and `git clone --depth N` work
  through a forge registry with one `insteadOf` rule, for git ≥ 2.26
  (protocol v2), libgit2 (protocol v0, so cargo) and gix (so mise).
- The instance answers from a mirror it keeps; the forge is asked by the
  instance, at most once per `branch_ttl_secs` per repository, and never by
  the client.
- No `git` binary, no shell-out, no new process in the image: the server
  half runs in the BatleHub process.
- The mirror's durable state lives in the registry's storage backend, so any
  replica can serve any repository and an air-gap bundle can carry it.
- A repository is served only when it matches the registry's `repos`
  allowlist; a tag is advertised only when the rule chain allows its version;
  every fetch is a row in the access log.
- Refusals reach the user as git's own `fatal: remote error: …` line, not a
  bare HTTP status.

**Non-goals** — deferred, not refused: each is a later RFC, and nothing here
is designed to foreclose it.

- **SSH transport.** A second listener, host keys and key-based identity are a
  design of their own; smart HTTP covers every client named in §2.
- **Push (`git-receive-pack`).** The instance is a read-only mirror; it answers
  `receive-pack` with a refusal (§4.2) and holds nothing a push could land in.
- **Git LFS.** The LFS batch API is a separate protocol with its own objects
  and storage; an LFS pointer is cloned as the pointer it is.
- **Partial clone (`filter`).** `filter` is not advertised, so a client asking
  `--filter=blob:none` falls back to a full clone (§4.2). Serving it needs
  promisor semantics on the mirror.
- **Hosts that are not a forge registry.** `git.savannah.gnu.org`,
  `sourceware.org`, a bare `cgit`: a `git` kind of its own, §11 q1.
- **Pull-request and merge-request refs.** `refs/pull/*` (GitHub, Forgejo) and
  `refs/merge-requests/*` (GitLab) carry commits authored by anyone who can
  open a PR: 1 466 of ruby-build's 1 809 refs, 1 597 of pyenv's 1 855, are
  `refs/pull/*`. They are never mirrored (§7).
- **Hosting repositories (`local` mode).** Forge kinds have no local mode
  (`supports_local_mode()`); a mirror is not a git server one pushes to.
- **Scanning cloned content (RFC 0018).** The tarball route already hands the
  scanner the same tree at the same commit; whether a git fetch reuses that
  verdict is §11 q4.
- **SHA-256 repositories** (`object-format=sha256`). No forge of §2 serves one
  for these repositories; the mirror refuses one at fetch.
- **`bundle-uri` and `packfile-uris`.** Offloading packs to a CDN is an
  optimisation for a load this instance does not have.

---

## 4. User-facing design

### 4.1 Configuration

```toml
[[registries]]
type     = "github"                 # or "gitlab" | "forgejo"
name     = "github"
upstream = "https://api.github.com"

[registries.git]
enabled        = true               # default false: no git route answers
repos          = ["rbenv/ruby-build", "pyenv/pyenv", "asdf-vm/*"]
refs           = ["refs/heads/*", "refs/tags/*"]   # the default
max_repo_bytes = 1073741824         # 1 GiB of packs per repository; the default
# remote       = "https://github.com"   # default: derived, see below
# cache_dir    = "/var/cache/batlehub-git"   # default: $TMPDIR/batlehub-git

[registries.refs]                   # RFC 0019, unchanged — read here too
branch_ttl_secs = 60                # how stale a mirror may be before a client read refreshes it
mutable_refs    = "warn"            # "deny" also hides branches from the advertisement
```

- **Absent `[git]`, or `enabled = false`** — nothing changes: every git path
  answers what it answers today (the registry's `404`), and no mirror is
  fetched.
- **`repos`** — `owner/repo` globs, the grammar of `[registries.raw].repos`.
  Unlike `raw`, **empty is an error, not "any"** (§4.3): a mirror costs disk
  and an upstream fetch per repository, so the set is written down. `"*/*"`
  is accepted and warned.
- **`refs`** — the ref namespaces mirrored *and* advertised. Only patterns
  under `refs/heads/` and `refs/tags/` are accepted in this RFC.
- **`max_repo_bytes`** — the cap on one repository's packs, checked while the
  mirror fetch streams; a fetch that would cross it is abandoned and the
  repository refused (§4.2).
- **`remote`** — the git host. Absent, it is the host the forge client already
  derives for archives (`archive_base_url` in
  `crates/adapters/src/registry/github/client.rs`): `api.github.com` →
  `https://github.com`; a GitHub Enterprise, GitLab or Forgejo base URL →
  the same host without its API suffix.
- **The upstream credential** is the registry's existing one
  (`bearer_token`/`basic_auth`), sent to `remote` only — never to another
  host (the per-forge token rule).

The client side, which the console's Setup Guide and `batlehub-cli registry
suggest --git` print:

```bash
git config --global url."https://hub.example/proxy/github/".insteadOf "https://github.com/"
# a registry that is not anonymous-readable: git asks its credential helper
# after the instance's 401 + WWW-Authenticate: Basic
git config --global credential."https://hub.example".helper store
printf 'https://token:%s@hub.example\n' "$BATLEHUB_TOKEN" >> ~/.git-credentials
```

### 4.2 Behaviour rules

**Routes.** Under `/proxy/{registry}/`, for a registry with `[git] enabled`:

| Request | Answer |
| --- | --- |
| `GET {repo}[.git]/info/refs?service=git-upload-pack` | the advertisement: v2 capabilities when `Git-Protocol: version=2`, else the v0 ref list |
| `POST {repo}[.git]/git-upload-pack` | `ls-refs` or `fetch` (v2), or the v0 negotiation |
| `GET {repo}[.git]/info/refs?service=git-receive-pack`, `POST …/git-receive-pack` | `403`, body `pushing is not served by this instance (read-only mirror)` |
| `GET {repo}/HEAD`, `…/objects/…` (dumb HTTP) | unchanged: the registry's `404` |

`{repo}` is `owner/repo` for GitHub and Forgejo, `group[/subgroup…]/repo`
for GitLab. The `.git` suffix is optional and stripped; `info/refs` without
`service=` is not a git route, so a raw file whose path ends in `info/refs`
(RFC 0019's `/{o}/{r}/raw/{ref}/{path}`) keeps routing where it does.

**Order of checks**, cheapest first, before any upstream contact:

1. registry exists and `[git] enabled` — else the registry's `404`;
2. authentication — an anonymous caller on a registry that is not
   anonymous-readable gets `401` + `WWW-Authenticate: Basic` (the auth
   middleware already challenges on `/proxy/`, `middleware/auth.rs`), which
   is what makes git consult its credential helper;
3. grants: `read` on the registry, through the same chain a download takes;
4. `{repo}` matches `repos` — else a refusal (below), **and no mirror fetch**;
5. the mirror is fresh, or is refreshed (below);
6. the advertisement is filtered (below), and every `want` is checked against
   it.

**Refusals speak git.** After step 3 a refusal is a `200` whose body is one
`ERR` pkt-line, which git prints as `fatal: remote error: <text>`; a `403`
would print only `The requested URL returned error: 403`. The text starts
with the same prefix the other refusals use (`repository allowlist:`,
`blocked:` …) so `use/refused-downloads.md` covers it. How libgit2 and gix
print an `ERR` line is observed in §6.9, not assumed.

**Freshness.** A mirror older than `[refs] branch_ttl_secs` is refreshed
before the advertisement is answered. One replica fetches at a time (the
RFC 0048-bis lease, keyed `git:{registry}/{repo}`); the others wait on it or,
past a 10 s bound, answer from the snapshot they have. On an upstream failure
the stale snapshot is served when `[registries.cache] serve_stale` is true
(the default); git cannot display that, so the access log records `stale`. A
repository the instance has never mirrored and cannot reach is a refusal:
`upstream unreachable and no mirror of {repo} is held`.

**The advertisement.** `ls-refs` (v2) and the v0 ref list name only refs
under `refs`, then drop:

- a tag whose version the rule chain denies — the block list, the age gate
  (on the tag's tagger date, else its commit date), the package allowlist —
  with the coordinate `PackageId { registry, name: "{repo}", version: "{tag}" }`,
  the one RFC 0019 already gives a tag;
- every branch, when `[refs] mutable_refs = "deny"`. `HEAD` then names no
  advertised ref and git clones without a checkout, warning that the remote
  HEAD refers to a nonexistent ref.

The uninteresting case — nothing blocked, `mutable_refs = "warn"` — is the
forge's own `refs/heads/*` and `refs/tags/*`, peeled, with `HEAD` as a symref.

**Wants.** A `want` must be the tip of an advertised ref or reachable from
one; anything else is `ERR not our ref {sha}`. This is git's own
`allowReachableSHA1InWant`, and it states the limit of a blocked tag:
**hiding a tag stops a client fetching it by name; it does not erase the
commit from the history of a branch that contains it.** A block that must
cover the commit sets `mutable_refs = "deny"` and allows only the tags that do
not contain it.

**Capabilities.** v2 advertises `ls-refs=unborn`, `fetch=shallow`,
`object-format=sha1` and `agent`; v0 advertises `multi_ack_detailed`,
`side-band-64k`, `ofs-delta` (§11 q3), `shallow`, `no-progress`,
`include-tag`, `symref=HEAD:…` and `agent`. Neither advertises `filter`;
`thin-pack` is honoured only when the client asks; `wait-for-done`,
`server-option`, `packfile-uris` and `bundle-uri` are not advertised. A client
asking `--filter=blob:none` therefore warns that filtering is not recognised
by the server and receives a full clone (§6.9 case 12). `deepen <n>` is
served; `deepen-since`, `deepen-not` and `deepen-relative` answer `ERR`
(§11 q5).

**Force-pushes upstream.** A ref that moved is re-advertised at its new
commit, and the previous one is recorded as RFC 0019 records a moved tag
(`TAG_MOVED`, under `[refs] tag_moved`, which can also deny serving the
moved tag). Objects are never pruned from the mirror in this RFC (§11 R6).

### 4.3 Validation

`AppConfig::validate()` rejects:

| Condition | Rationale |
| --- | --- |
| `[registries.git]` on a kind that is not a forge (`is_forge()` false) | The coordinate and the remote derivation exist only for the three forges; a non-forge host is §11 q1. |
| `enabled = true` and `repos` empty | An empty list would mean "every repository", and each one is a mirror on disk and a fetch upstream. |
| A `repos` entry that is not `owner/repo` (or a GitLab group path), or that contains `..`, a backslash or a control character | The entry becomes a storage prefix. |
| A `refs` pattern outside `refs/heads/` and `refs/tags/` | `refs/pull/*` and its kin carry unreviewed commits (§7). |
| `max_repo_bytes` zero | A mirror that can hold nothing is a typo. |
| `remote` that is not `https://` | The mirror fetch carries the forge token. |

Warnings (`AppConfig::warnings()`, shown by `explain-config` and on the
console's configuration page):

| Condition | Behaviour |
| --- | --- |
| `repos` contains `"*/*"` (`git.any-repository`) | Served; every clone of the forge through the instance becomes a mirror. |
| No upstream credential on `github` (`forge.anonymous-upstream`, existing) | Served; GitHub's anonymous budget is per source IP, and the instance is one IP for the estate. |
| `[git] enabled` and `[registries.cache] serve_stale = false` (`git.no-stale`) | Served; any forge outage fails every clone. |

### 4.4 Mocks

**A clone through the instance** (git 2.53, the §1 config):

```text
$ git clone https://github.com/rbenv/ruby-build
Cloning into 'ruby-build'...
$ git -C ruby-build remote get-url origin
https://github.com/rbenv/ruby-build
```

The remote URL the user sees is the one they typed; `insteadOf` rewrites it on
every fetch, so removing the rule sends the next fetch straight to the forge.

**A repository not in `repos`:**

```text
$ git clone https://github.com/torvalds/linux
Cloning into 'linux'...
fatal: remote error: repository allowlist: 'torvalds/linux' is not listed for registry 'github'
```

**A blocked tag:**

```text
$ git clone --branch v20261101 https://github.com/rbenv/ruby-build
Cloning into 'ruby-build'...
warning: Could not find remote branch v20261101 to clone.
fatal: Remote branch v20261101 not found in upstream origin
```

The refusal is git's own wording for a ref that does not exist, because to the
client it does not; the access log carries the reason (`blocked`, with the
rule), and `batlehub-cli why` names it.

**A push:**

```text
$ git push origin main
remote: pushing is not served by this instance (read-only mirror)
fatal: unable to access 'https://hub.example/proxy/github/rbenv/ruby-build/': The requested URL returned error: 403
```

These texts are what §6.9 asserts on; where a client words them differently,
the heavy run's capture replaces them here.

---

## 5. Architecture

### 5.1 The protocol as the forges serve it

Observed against `github.com` on 2026-12-08 with git 2.53.0
(`GIT_TRACE_PACKET=1 GIT_TRACE_CURL=1`), cloning `asdf-vm/asdf-nodejs`:

| # | Request | Answer | What the client does with it |
| --- | --- | --- | --- |
| 1 | `GET /{o}/{r}/info/refs?service=git-upload-pack`, `Git-Protocol: version=2` | `200`, `application/x-git-upload-pack-advertisement`, `cache-control: no-cache, max-age=0, must-revalidate`; body `version 2`, `agent=…`, `ls-refs=unborn`, `fetch=shallow wait-for-done filter`, `server-option`, `object-format=sha1` | picks v2 and the capabilities it will use |
| 2 | `POST /{o}/{r}/git-upload-pack`, `command=ls-refs`, args `peel`, `symrefs`, `unborn`, `ref-prefix refs/heads/`, `ref-prefix refs/tags/`, `ref-prefix HEAD` | `200`, `application/x-git-upload-pack-result`; `{sha} HEAD symref-target:refs/heads/master`, one line per ref | chooses the wants |
| 3 | `POST …/git-upload-pack`, `command=fetch`, `thin-pack`, `no-progress`, `ofs-delta`, `want …` × n, `done` | a `packfile` section, side-band framed | writes the pack, indexes it, checks out |

The same `info/refs` answered `200` with the same content type on
`gitlab.com/gitlab-org/gitlab-runner.git` (185 B in v2), `codeberg.org`
(Forgejo, 178 B) and `github.com/pyenv/pyenv` (191 B). **In v0 the
advertisement is the whole ref list**: 5.0 MB for gitlab-runner, 927 kB for
forgejo, 122 kB for pyenv — which is why v2's `ref-prefix` matters, and why
the instance's v0 path streams the filtered list rather than building it.
`GET /{o}/{r}/info/refs` *without* `service=` answered GitHub's `403
text/plain` (dumb HTTP is off upstream too).

**Shallow** (`git clone --depth 1`): the fetch adds `deepen 1`; the answer
opens with a `shallow-info` section (`shallow {sha}`) before `packfile`.

**Incremental fetch** (a clone reset ten commits back and garbage-collected):
the `fetch` carries `want 779c8dc…` and sixteen `have` lines with no `done`;
the answer is `acknowledgments`, `ACK c36e6f0…`, `ready`, then `packfile` in
the same response — two POSTs in all (`ls-refs`, `fetch`), because HTTP is
stateless and each round restates the wants.

```mermaid
sequenceDiagram
    participant C as git 2.53
    participant F as github.com
    C->>F: GET info/refs?service=git-upload-pack (Git-Protocol: version=2)
    F-->>C: version 2, ls-refs, fetch=shallow wait-for-done filter
    C->>F: POST git-upload-pack: command=ls-refs, ref-prefix refs/heads/ refs/tags/ HEAD
    F-->>C: HEAD symref-target, refs/heads/*, refs/tags/* (peeled)
    C->>F: POST git-upload-pack: command=fetch, want…, have… (no done)
    F-->>C: acknowledgments: ACK common, ready, then packfile
    Note over C: indexes the pack (recomputes every object id), updates refs, checks out
```

This is the exchange the instance reproduces from its mirror; §5.3 is the
same exchange with the instance in the forge's place.

**What the clients verify.** git and gix recompute every object id while
indexing a received pack and reject a pack whose trailing checksum does not
match (git's `index-pack`; not re-read for this RFC — long-standing
behaviour, and §6.9 case 1's `git fsck` checks it end to end). An instance
cannot serve altered content under a known id. There is no server signature
to break; signed tags and commits are verified by the user, against keys the
instance never sees.

**Auth on the wire.** None of the three clients sent `Authorization` on its
first request (the header capture of §2.3). git and libgit2 consult a
credential helper after a `401` with `WWW-Authenticate: Basic`; mise passes
credential-helper overrides for `github.com` only (`github_credential_config`
in `crates/mise-util/src/git.rs`, mise v2026.11.12), so an instance read by
mise is either anonymous-readable or reached through a helper the user
configured for its host.

**How mise clones** (`crates/mise-util/src/git.rs`, mise v2026.11.12): with
the `gix` setting on (its default), `gix::prepare_clone(url, dir)` then
`fetch_then_checkout` — a full clone; with it off, `git clone -q --depth 1`
unless a revision is pinned, then `git fetch --prune --update-head-ok origin
{ref}:{ref}` on update. Full and `--depth 1` clones are both on mise's path,
which is why shallow is in scope.

### 5.2 Where the server half comes from

No Rust crate serves `upload-pack` from a local repository without the `git`
binary (survey of 2026-12-08):

- **gitoxide** (`gix` 0.91.0, `gix-pack` 0.78.0) is complete on the client
  side — clone, fetch, `ls-refs`, shallow, negotiation, HTTPS through
  `reqwest` with rustls — and has **no server side**: its `crate-status.md`
  leaves "upload-pack / receive-pack server plumbing" unchecked, and two
  upload-pack pull requests (#2465, #2887) were closed unmerged on
  2026-08-06, the maintainer asking for the work to live outside and to send
  primitives upstream.
- **What gitoxide gives a server:** `gix-packetline` (framing, side-band),
  `gix-pack`'s `generate` feature (`data::output::count::objects` walks
  reachability from the wants, `entry::iter_from_counts` builds entries
  *copying the deltas already in the mirror's packs*, `bytes` writes the
  pack), and `gix`'s ref and commit walks.
- **Elsewhere:** Radicle's node shells out to `git upload-pack`;
  `git-internal` 0.10.4 has a pure-Rust handler but v0 only, no shallow and no
  `multi_ack_detailed`; libgit2 has no server side; go-git and JGit are other
  runtimes.

So the instance writes the server half itself, on those primitives, as
`crates/git-serve`: the capability advertisement, `ls-refs`, the v2 `fetch`
argument parser and acknowledgments section, the v0 `multi_ack_detailed`
state machine over stateless rounds, `deepen`, and the subtraction of the
haves' closure from the wants. Estimated at 1 500–2 500 lines; the crate has
no actix, no storage and no config in it, so it can be offered to gitoxide
piece by piece (§11 q2). **New delta compression is not written**: gix-pack
cannot produce new deltas, so objects the mirror stores whole are sent whole.
Packs fetched from a forge arrive deltified, so this should cost little on a
clone; §6.9 case 4 measures it rather than assuming it.

### 5.3 Request path

```mermaid
sequenceDiagram
    participant C as client
    participant W as web: handlers/proxy/git.rs
    participant S as core: GitService
    participant M as adapters: GixMirror
    participant St as storage
    participant F as forge
    C->>W: GET info/refs?service=git-upload-pack
    W->>S: authenticated identity
    S->>S: grants read, repos glob
    alt not allowlisted or no grant
        S-->>C: 200, ERR repository allowlist: …
    end
    S->>M: snapshot(repo), fresher than branch_ttl_secs?
    opt stale or absent
        M->>F: gix fetch refs/heads/*, refs/tags/* (lease held)
        M->>St: put packs, then the ref snapshot
    end
    M-->>S: ref snapshot
    S->>S: rule chain per tag, filtered advertisement
    S-->>C: capabilities (v2) or ref list (v0)
    C->>W: POST git-upload-pack (wants, haves, deepen)
    W->>S: every want reachable from an advertised ref?
    S->>M: snapshot's packs in the local cache? (else pulled from storage)
    M-->>C: acknowledgments, shallow-info, packfile (streamed, side-band-64k)
```

**Invariant:** the client's requests are answered only from the mirror; the
only process that talks to the forge is the mirror fetch, and it is never
started for a repository outside `repos` or for a caller without `read`,
because steps 1–4 of §4.2 return before `snapshot()` is called.

### 5.4 The mirror: storage is the truth, the disk is a cache

A mirror is two kinds of object under the registry's storage prefix:

```text
git/{registry}/{repo}/packs/pack-{checksum}.pack   # immutable, as fetched
git/{registry}/{repo}/packs/pack-{checksum}.idx
git/{registry}/{repo}/refs/{generation}.json       # the snapshot: name → sha, peeled, HEAD,
                                                   # the packs it needs, fetched_at, previous
git/{registry}/{repo}/refs/current                 # names the newest generation
```

A refresh fetches with `gix` into the replica's local cache directory, which
writes at most one new pack; it uploads the pack and its index, **then**
writes the new snapshot, **then** moves `current`. Because the snapshot is
written after the packs it lists, no replica can read a snapshot naming an
object whose pack is not in storage — the ordering RFC 0048-bis relies on for
segments, applied to packs.

To serve, a replica needs the packs on a local file system (pack generation
reads them randomly, memory-mapped). `[git] cache_dir` holds them, evicted
least-recently-used by repository; a replica that lacks a pack the current
snapshot lists downloads it from storage first. Losing the directory loses
nothing.

This is the one place the design keeps a local directory of the kind RFC
0048-bis removed for fills, and it is deliberate: a fill's scratch was the
only copy until it was stored, while the git cache is a copy of what is
already stored. §11 q6 asks how the volume is provisioned.

Packs accumulate, one per refresh that found something new. A consolidation
job (§11 q7) rewrites a repository's packs into one by copying entries — no
new deltas — once it holds more than 50.

```mermaid
flowchart TD
    R["refresh due<br/>(older than branch_ttl_secs)"] --> L{"lease<br/>git:#123;registry#125;/#123;repo#125;"}
    L -->|"held elsewhere"| W["wait up to 10 s, then<br/>serve the snapshot held"]
    L -->|"taken"| F["gix fetch into cache_dir<br/>refspecs from refs, never refs/pull"]
    F -->|"over max_repo_bytes"| A["abandon; ERR to client;<br/>snapshot unchanged"]
    F -->|"upstream error"| E{"serve_stale and<br/>a snapshot held?"}
    E -->|"yes"| W
    E -->|"no"| X["ERR upstream unreachable"]
    F -->|"ok"| P["put pack + idx"] --> N["put refs/#123;generation#125;.json"] --> C["move current"]
```

A refresh never leaves `current` pointing at a snapshot whose packs are
missing, and a failed refresh never changes what is served.

### 5.5 The air gap

The bundle (`GET /api/v1/admin/bundle`, `handlers/air_gap.rs`) gains one
entry kind, `git-mirror`: the current snapshot and the packs it lists, for
every repository of a registry with `[git] enabled`. Import writes them to
storage as they were. On a disconnected instance `[refs] frozen` (RFC 0019)
already stops ref re-resolution; it stops the mirror refresh the same way, so
the snapshot the bundle carried is served as fresh. The advertisement is
filtered on the disconnected side by that side's own rule chain, as every
listing is (RFC 0008-bis).

---

## 6. Detailed design

### 6.1 `crates/git-serve` (new)

- A library with no I/O of its own beyond what it is handed: an object source
  (gix's object database over a directory of packs) and a ref view (the
  filtered advertisement). Depends on `gix-packetline`, `gix-pack`
  (`generate`), `gix-hash`, `gix-object`, `gix-revwalk`.
- Entry points: `advertise_v2()`, `advertise_v0(refs)`, `ls_refs(args, refs)`,
  `fetch_v2(args, refs, objects)` returning a stream of side-band chunks, and
  `upload_pack_v0(body, refs, objects)`.
- Every parser is bounded: at most 8 192 `want` and 65 536 `have` lines per
  request, pkt-lines at most 65 520 bytes (the format's own limit); unknown
  commands and arguments are `ERR`, never ignored.
- A conformance module drives real `git` (a CI dev dependency, never in the
  image) against the crate over a pipe, both protocol versions.

### 6.2 `crates/core`

- `ports/git_mirror.rs`: `trait GitMirror` — `snapshot(repo)`,
  `refresh(repo, policy)`, `objects(snapshot)`.
- `services/git/`: `GitService::advertise` (allowlist, grants, freshness, the
  rule chain per tag through the same `RuleChain` the proxy funnel runs) and
  `GitService::fetch` (the wants check, then `git-serve`).
- `entities/registry_kind.rs`: no new variant; `is_forge()` gates the facet
  and its doc names it. **No new `RegistryKind`** means the exhaustive
  matches do not move — and that the kind-coverage gates do not force the
  heavy phases either, so §6.9 names them by hand.

### 6.3 `crates/adapters`

- `git/mirror.rs`: `GixMirror` implementing `GitMirror`. Fetch with `gix`
  (feature `blocking-http-transport-reqwest-rust-tls`, run under
  `spawn_blocking`), refspecs built from `[git] refs` only, `remote` from
  config, the forge credential injected as an in-memory config override for
  that host only.
- `git/layout.rs`: the storage keys of §5.4, through `ensure_safe_key`.
- The lease: RFC 0048-bis's fill-lease port, keyed `git:…`.
- `max_repo_bytes`: counted on the pack stream during the fetch; crossing it
  trips gix's interrupt flag and deletes the partial pack.

### 6.4 `crates/config`

- `schema/forge.rs`: `GitConfig { enabled, repos, refs, max_repo_bytes,
  remote, cache_dir }`, `JsonSchema` derived; `RegistryConfig.git:
  Option<GitConfig>`; `task docs:config-schema` regenerates the two schema
  files.
- The validation and warnings of §4.3, beside `RawConfig`'s.

### 6.5 `crates/web`

- `handlers/proxy/git.rs`: the routes of §4.2, registered in `lib.rs`
  **before** the forge catch-alls and guarded on the `service` query and the
  method, so RFC 0019's routes are not shadowed. Request bodies with
  `Content-Encoding: gzip` (git compresses large POST bodies) are
  decompressed through a bounded reader: 1 MiB compressed, 16 MiB
  decompressed.
- Responses: `Content-Type: application/x-git-upload-pack-advertisement` or
  `-result`, `Cache-Control: no-cache`, streamed.
- `utoipa` paths with `body = ProtocolDocument` (`handlers/schemas.rs`).
- `tests/authz_matrix.rs`: both route inventories gain the routes.
- `handlers/air_gap.rs`: the `git-mirror` entry kind.

### 6.6 `server`

- `builders.rs`: a `GixMirror` per registry with `[git] enabled`; a semaphore
  of `min(4, cpus)` concurrent pack generations per process, its queue
  bounded at 32 (beyond: `ERR server busy, retry`). Both settings live on
  `HotConfig`, not on `RegistryPolicy`.

### 6.7 `ui`, `cli`

- `ui/src/config/registryTypes.ts`: a *git* snippet on the three forge
  entries — the `insteadOf` and credential lines of §4.1 — shown when the
  registry has `[git] enabled`.
- `batlehub-cli registry suggest --git`: the same lines, for the registries
  the caller can read.

### 6.8 `helm`

- `gitCache.sizeLimit` (default `2Gi`) on an `emptyDir` mounted at
  `cache_dir`, documented by a `# --` comment in `values.yaml`.

### 6.9 `tests/heavy/git.sh`

A new suite with `config.git.toml`, `task test:git-heavy` and a `git` row in
the `heavy-client` matrix of `.github/workflows/test.yaml`. Clients and pins:
**git** from the runner image, its version logged; **cargo** from the `rust`
pin of `mise.toml`, whose libgit2 version is logged from its `User-Agent` on
the tap; **mise** at the version `mise.toml` pins (2026.11.12 at writing).
`HOME`, `GIT_CONFIG_GLOBAL`, `CARGO_HOME`, `MISE_DATA_DIR` and
`MISE_CACHE_DIR` live under the run directory; `GIT_TERMINAL_PROMPT=0`. The
upstream is the real `github.com` through the suite's tap, on a small
repository (`asdf-vm/asdf-nodejs`) and a tagged one (`rbenv/ruby-build`).
What it proves, on the wire, through the tap:

1. `git clone` (v2) through `insteadOf` — exit 0; the client tap shows one
   `GET …/info/refs?service=git-upload-pack` and two `POST …/git-upload-pack`
   to the instance and none to `github.com`; `git rev-parse HEAD` equals
   `git ls-remote https://github.com/… HEAD` taken directly; `git fsck`
   exits 0.
2. A second clone into an empty directory within `branch_ttl_secs` — exit 0,
   **no request to `github.com`** on the upstream tap, and
   `batlehub_git_mirror_refresh_total{result="fresh"}` moved.
3. `git clone --depth 1` — exit 0, `.git/shallow` holds one line; the POST
   carried `deepen 1` and the answer a `shallow-info` section.
4. Incremental fetch: clone, reset ten commits back, `reflog expire` and
   `gc --prune=now`, then `git fetch` — the POST carries `have` lines, the
   answer `acknowledgments` with `ready`. The bytes received are logged
   against a full clone's and against the same fetch made directly from
   `github.com`: the measured cost of sending no new deltas.
5. A repository not in `repos` — exit 128, stderr
   `fatal: remote error: repository allowlist: …`; **no request** to
   `github.com` for it.
6. A blocked tag of `rbenv/ruby-build` — `git ls-remote --tags` does not list
   it; `git clone --branch <tag>` exits 128 with
   `Remote branch <tag> not found in upstream origin`; the access-log row
   names the rule.
7. `git push` from a clone — non-zero exit, the `403` and the
   `pushing is not served` text on stderr; nothing written to storage.
8. A registry that is not anonymous-readable: without a helper, exit 128 with
   `could not read Username`; with a `store` helper holding a token, exit 0,
   and the retried request carries `Authorization: Basic`.
9. `cargo fetch` of a crate with a `git = "https://github.com/…"` dependency
   (libgit2, v0: the request carries no `Git-Protocol`) — exit 0, and
   `Cargo.lock` pins the commit the mirror advertised. What cargo prints for
   an `ERR` is captured once, for `use/git.md`.
10. `mise plugins install` of an asdf plugin by URL (gix, v2) — exit 0, the
    tap shows `User-Agent: git/oxide-…` at the instance. If gix does not
    apply `url.*.insteadOf` from the global config, the case uses the
    instance URL directly and the registry page says so.
11. Upstream black-holed after a first clone — the next clone succeeds from
    the stale snapshot; with `serve_stale = false` it exits 128 with
    `fatal: remote error: upstream unreachable …`.
12. `git clone --filter=blob:none` — stderr carries git's warning that
    filtering is not recognised, exit 0, and the clone is complete:
    `git rev-list --objects --all --missing=print` reports nothing missing.

The other proofs the surface owes, one line each:

- **credential boundary** — `tests/heavy/authz.sh` phase `live:git`
  (`AUTHZ_LIVE_KINDS`, `config.authz-live.toml`): a reader without a grant is
  refused after the challenge, a reader with one clones, a token scoped to
  another registry is refused.
- **air gap** — `tests/heavy/airgap.sh` phase `git`: bundle on the connected
  server after case 1, import on the disconnected one, clone with no route
  out; plus a case in `crates/web/tests/air_gap.rs`.
- **closed world** — `tests/heavy/closed_world.sh` phase `git`, its
  `[[registries]]` block and its matrix row: a clone of a real repository,
  asserted with `heavy_wire_re_after` on the client transcript.
- **soak** — an arm in `tests/heavy/soak.sh`: clones of one mirrored
  repository in a loop for the soak's duration; RSS and the pack queue depth
  are the gated rows.

**Deliberately untouched**, so reviewers do not go looking:

- `services/listing_synthesis.rs::render_listing` — the advertisement is not a
  listing document; it is filtered in `GitService`, so no
  `(RegistryKind, DocumentKind)` arm is added and no air-gap listing is
  synthesised.
- `services/forge/forge_refs.rs::resolve_ref` — for a git fetch the mirror
  *is* the ref table; resolving through the forge API would spend the
  rate-limit budget on what the fetch has just learned. Moves are recorded
  through the same `previous` field.
- `RegistryPolicy` — the git settings are per registry and go on `HotConfig`,
  whose `Default` every literal spreads.
- RFC 0019's tarball and raw routes — unchanged; a client that wants a tree
  without history keeps using them.

### 6.10 Docs

- `docs/use/git.md` (new): the client lines, the credential helper, what a
  refusal looks like, the `--filter` and push limits.
- `docs/registries/{github,gitlab,forgejo}.md`: the `[git]` block.
- `docs/guide/air-gap.md`: the `git-mirror` bundle entry.
- `docs/use/refused-downloads.md`: the `ERR` refusals.
- RFC 0008 §2.3 and RFC 0019 §3 get a one-line pointer here; RFC 0047's and
  0048's *unsupported* rows move once the heavy phases are green.

---

## 7. Security

### 7.1 Threat model

| Actor | Can | Must not |
| --- | --- | --- |
| A reader with `read` on the registry | clone any allowlisted repository | reach a repository outside `repos`, a ref outside `refs`, a blocked tag by name, or start a fetch of anything else |
| An anonymous caller | what the registry's anonymous policy allows | spend the forge token on a repository the operator did not list |
| Anyone who can open a pull request upstream | create `refs/pull/N/head` with arbitrary commits | get those commits into the mirror or onto a client |
| The upstream forge, or a path to it | answer the mirror fetch with any bytes | make the instance serve an object under an id that does not hash to it, or fill its disk |

### 7.2 Authentication and authorisation

- The git routes sit under `/proxy/`, behind the existing auth middleware and
  its `Basic` challenge; grants are checked before the allowlist and before
  any mirror work (§4.2 steps 2–4).
- **The upstream token widens nothing by itself**: the mirror fetches only
  repositories in `repos`, so a private repository the token can read is
  served only if the operator listed it — and then to whoever holds `read` on
  the registry. The registry page states this in its first paragraph about
  `[git]`.

### 7.3 Input handling and injection

- `{repo}` is validated per segment (`[A-Za-z0-9._-]`, never `.` or `..`;
  two segments on GitHub and Forgejo, at most twenty on GitLab) before it is
  matched, keyed or sent upstream; `ensure_safe_key` still guards the
  storage key.
- The protocol parser is the new attack surface: every length is bounded
  (§6.1), unknown commands and arguments are `ERR`, and the crate gets a
  `cargo-fuzz` target per entry point (`fuzz_git_v2_request`,
  `fuzz_git_v0_negotiation`) under `task fuzz:check`.
- Gzip request bodies are decompressed through a bounded reader (§6.5).

### 7.4 Integrity

- The mirror fetch is checked by `gix` as any clone is: the pack checksum and
  every object id are recomputed while indexing, and a pack that fails is
  discarded before upload. A client re-verifies on its side (§5.1).
- **SHA-1.** git uses collision-detecting SHA-1. Whether `gix-hash`'s build
  does too is confirmed before phase 2 (§11 q8): the mirror must not accept a
  SHAttered-style pair that git itself would refuse.

### 7.5 Abuse and resource exhaustion

- **Disk:** `max_repo_bytes` per repository, `repos` bounding the count,
  `gitCache.sizeLimit` bounding a replica's cache.
- **CPU:** pack generation is the expensive step; the process-wide semaphore
  and bounded queue of §6.6, with the want/have caps, keep a clone storm from
  starving the package routes.
- **Upstream budget:** at most one fetch per repository per
  `branch_ttl_secs`, single-flight across replicas through the lease, so N
  clients cost one upstream request.
- **Memory:** the pack is streamed in side-band chunks; nothing holds a whole
  pack in memory. The soak arm of §6.9 gates it.

### 7.6 Existing defences that still hold

- The SSRF guard: `remote` comes from config, never from the request.
- The per-forge credential rule: the token goes to `remote`'s host only.
- The access log and the audit chain: one row per `fetch`, with the
  repository, the number of wants, the bytes sent and whether the snapshot
  was stale.

---

## 8. Supply chain

New dependencies, all from GitoxideLabs and dual-licensed MIT/Apache-2.0:
`gix` (client side, feature `blocking-http-transport-reqwest-rust-tls`),
`gix-packetline`, `gix-pack` (`generate`), `gix-hash`, `gix-object`,
`gix-revwalk`. gix's HTTP transport uses `reqwest 0.13`, the line the
workspace already locks (0.13.5), with rustls and `h2 0.4`, so the `h2 < 0.4`
ban is not hit. Which rustls crypto provider it selects is checked against
the workspace's `aws-lc-rs` choice before phase 2. Before phase 2 lands,
`cargo deny check` and `task security` run on the branch, and the number of
crates the gix tree adds is recorded in §13. The `git` binary is a dependency
of the CI runner (conformance tests, heavy suite), never of the image.

## 9. Data and privacy

Mirrors hold the repositories' content, including commit author names and
e-mail addresses, as every clone does; they are public repositories, or
private ones the operator listed. The instance adds no datum about its own
users beyond the existing access-log row. A repository removed from `repos`
stops being served at once; when its storage is reclaimed is §11 q7.

## 10. Operability

### 10.1 Observability

- `batlehub_git_requests_total{registry, command="ls-refs|fetch|v0", result}`
- `batlehub_git_mirror_refresh_total{registry, result="fresh|updated|stale|failed|too_large"}`
- `batlehub_git_pack_bytes_total{registry}` and
  `batlehub_git_pack_generation_seconds`
- `batlehub_git_pack_queue_depth` (gauge)
- `batlehub_git_mirror_bytes{registry}` (gauge, read from the snapshots)

### 10.2 Failure modes

| Failure | What clients see | What the operator sees |
| --- | --- | --- |
| Forge down, snapshot held | clones succeed, at the snapshot | `refresh_total{result="stale"}`, access-log `stale` |
| Forge down, nothing held | `fatal: remote error: upstream unreachable …` | `refresh_total{result="failed"}` |
| Repository grows past `max_repo_bytes` | `fatal: remote error: … exceeds max_repo_bytes` | `too_large`, a warning on the registry page |
| Local cache evicted | a slower first fetch, packs pulled from storage | nothing to do |
| Pack queue full | `fatal: remote error: server busy, retry` | `pack_queue_depth` at its bound |

### 10.3 Performance and capacity

- A clone costs one pack generation; for the repositories of §2.4 (3–11 MB)
  it is bounded by reading and copying already-deltified entries. §6.9 case 4
  records the throughput and the size ratio against `github.com`, and the
  numbers land in §13.
- A large repository (linux.git is several GB) is what `max_repo_bytes` and
  the per-process semaphore exist for; it is not a design target.

---

## 11. Decisions and open questions

### Resolved

| # | Question | Decision |
| --- | --- | --- |
| R1 | Pass-through relay or mirror? | **Mirror.** A relay caches nothing and cannot serve an air-gapped site, which is motivation 1; packs are negotiated per client, so a mirror is the only cache git allows. (Author, 2026-12-08.) |
| R2 | Where does `upload-pack` run? | **In the server process, without a `git` binary**: gitoxide primitives plus an in-tree server half, extended upstream where possible. A sidecar or the worker image would add a deployable and a runtime for one protocol. (Author, 2026-12-08.) |
| R3 | SSH, push, LFS, partial clone? | **Out of this RFC, not refused**: each is a later RFC, and this one must not foreclose them. (Author, 2026-12-08.) |
| R4 | A new `git` kind, or a facet of the forge kinds? | **A facet, `[registries.git]`.** The forge registries already own the host, the credential, the allowlist grammar, the tag coordinate and the moved-ref record; one `insteadOf` per forge covers releases and clones alike. Non-forge hosts are q1. |
| R5 | Does an empty `repos` mean any repository? | **No: an error.** Unlike `raw`, each entry costs a mirror and a fetch; `"*/*"` stays possible, written down and warned. |
| R6 | Prune objects after a force-push? | **Never, in this RFC.** A commit already served stays servable through any ref still advertised; reclaiming space is q7's retention question. |
| R7 | Shallow in the first version? | **Yes, `deepen <n>` only.** mise's git-CLI path clones `--depth 1` (`crates/mise-util/src/git.rs`); a server without shallow would fail it. |

### Still open

1. **Non-forge git hosts.** A `type = "git"` kind with an explicit `remote`
   and `repos` as paths would reuse everything below the facet.
   Recommendation: a later RFC, once a client in the estate needs one
   (ruby-build, pyenv and the asdf plugins all live on GitHub).
2. **Upstream strategy for the server half.** An in-tree crate offered to
   gitoxide as primitives (request parsing, an `ls-refs` server, the v2
   acknowledgments), or a maintained fork of `gix-protocol`? Recommendation:
   in-tree first, offered piece by piece; a fork costs a rebase on every gix
   release.
3. **`ofs-delta` output.** Unverified whether `gix-pack`'s writer emits
   offset or reference deltas when copying. `ofs-delta` is advertised in v0
   only if it emits them. Settle by reading `gix_pack::data::output` during
   phase 1.
4. **Quarantine (RFC 0018).** Should a fetch whose wanted commit has a
   quarantined tarball verdict be refused? Recommendation: yes, by commit
   SHA, in a later phase — RFC 0019 §4.2 already keys the verdict on the
   commit.
5. **`deepen-since`, `deepen-not`, `deepen-relative`.** No client of §2 sends
   them; they need date and ref walks. Recommendation: `ERR` until one does.
6. **The local cache volume.** A dedicated `emptyDir` (proposed), or a PVC
   so a restarted pod keeps its packs? Recommendation: `emptyDir`; storage is
   the truth and the repositories are small.
7. **Pack consolidation and retention.** The threshold (50 packs proposed),
   the cadence, and when a repository removed from `repos` leaves storage
   (at once, or through RFC 0016's retention). Recommendation: retention, so
   an accidental config edit does not drop a mirror an air-gapped site still
   needs.
8. **Collision-detecting SHA-1 in `gix-hash`.** Confirm that the feature set
   used selects a collision-detecting implementation; if it does not, enable
   one, or phase 2 does not land.

---

## 12. Implementation phases

| Phase | Content |
| --- | --- |
| 1 | `crates/git-serve`: v2 advertisement, `ls-refs`, `fetch` without shallow, from a local bare repository; conformance tests against real git; fuzz targets. No route; useful alone as the piece offered upstream (q2). |
| 2 | Mirror and routes: `GitConfig`, `GixMirror` with its storage layout and lease, `handlers/proxy/git.rs`, auth and allowlist, `ERR` refusals, metrics; `tests/heavy/git.sh` cases 1, 2, 4, 5, 7, 8, 12. The first phase a user can use. |
| 3 | Shallow (`deepen`) and protocol v0 (`multi_ack_detailed`, stateless rounds): cases 3, 9, 10 — cargo and mise's git-CLI path start working here. |
| 4 | Policy on the advertisement: blocked and age-gated tags, `mutable_refs = "deny"`, moved refs recorded; case 6, `authz.sh live:git`, `closed_world.sh git`. |
| 5 | Air gap and operations: the `git-mirror` bundle entry, `frozen`, `serve_stale`, consolidation, helm `gitCache`, the Setup Guide and `registry suggest --git`, docs; case 11, `airgap.sh git`, the soak arm. |

Phases 2 and 3 land in either order after 1; 4 and 5 need 2.
