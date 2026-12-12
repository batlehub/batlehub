---
reference: true
---

# RFC 0056 — Git over smart HTTP from mirrored forge repositories

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Implemented — phases 1 to 6 built 2026-12-11 → 2026-12-12 (§16) |
| Short       | Git smart HTTP proxy                                          |
| Settles     | How git clone and git fetch reach a forge through BatleHub: a read-only smart-HTTP surface on the forge registries, served in-process from a mirror whose packs live in storage |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-12-08                                                    |
| Supersedes  | — (lifts the first non-goal of RFC 0019 §3)                   |
| Touches     | new crate `crates/git-serve` (the upload-pack server on gitoxide primitives), `crates/core` (`ports/git_mirror.rs` new, `services/git/` new, `entities/registry_kind.rs` doc only), `crates/adapters` (`git/` new: mirror over `gix`, storage layout, lease), `crates/config` (`schema/forge.rs` `GitConfig`, validation, warnings), `crates/web` (`handlers/proxy/git.rs` new, route registration in `lib.rs`, `handlers/air_gap.rs` bundle entries, `handlers/front_office/registries.rs`), `crates/core/src/services/bundle.rs`, `crates/adapters/src/storage/router/routing.rs`, a migration for the mirror head row (§14 q11), `server/src/builders.rs`, `perf/profile_routes.txt`, `perf/k6/soak_arms.js`, `perf/mock-upstream` (a git upstream for the soak), `crates/config/src/schema/{registry,server}.rs`, `fuzz/fuzz_targets/`, `.tasks/test.yaml`, `ui/src/config/registryTypes.ts`, `ui/openapi.json` and the generated client, `cli` (the git client lines, §14 q20), `helm` (a memory note on `values.yaml`, no volume), `tests/heavy/git.sh` new, `tests/heavy/{authz,airgap,closed_world,soak}.sh`, `.github/workflows/test.yaml`, docs (`registries/github.md`, `gitlab.md`, `forgejo.md`, `operations/air-gap.md`, `use/git.md` new) |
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
artifact; each request reads the packs it needs from storage into memory,
with no local cache, and answers `upload-pack` from them with a server half
written on gitoxide's primitives, in a new crate shaped to be offered
upstream. Every clone is then subject to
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

# with this RFC — once per workstation or CI image, one rule per repos entry
$ git config --global url."https://hub.example/proxy/github/rbenv/ruby-build".insteadOf "https://github.com/rbenv/ruby-build"
$ mise install ruby@3.4.1
  GET  /proxy/github/rbenv/ruby-build/info/refs?service=git-upload-pack   → this instance
  POST /proxy/github/rbenv/ruby-build/git-upload-pack                     → this instance
  # served from the mirror; github.com is asked at most once per
  # branch_ttl_secs, by the instance, and never by the workstation
  # (expected, not yet shown: §6.9 case 13 settles which client mise
  # clones ruby-build with, and whether it applies insteadOf)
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
        H -->|"pack built from<br/>the mirror in storage"| G2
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
   is one command away from being moot. With this RFC the egress rule can
   close `github.com` to workstations and CI, and must, or a user who drops
   the `insteadOf` rule goes straight to the forge (§4.4). Closing it also
   ends every clone of a repository outside `repos`, which then fails as a
   network error rather than the allowlist `ERR` (§4.4); that is the
   intended trade, and the operator lists what the estate needs first.
3. **Package managers resolve git dependencies with their own git client.**
   Measured on 2026-12-08 against a listener that logs request headers:
   cargo's `foo = { git = "…" }` goes through **libgit2 1.9.6**
   (`User-Agent: git/2.0 (libgit2 1.9.6)`, no `Git-Protocol` header, so
   protocol v0); mise 2026.11.12 clones plugins through **gix**
   (`User-Agent: git/oxide-0.61.0`, `Git-Protocol: version=2`); git 2.53 sends
   `Git-Protocol: version=2`. npm's `git+https:`, pip's `git+https://`, Go with
   `GOPROXY=direct` and Terraform's `git::` module sources shell out to `git`
   (read from their documentation, not measured here), so case 1 of §6.9
   covers them. None of them passes through the instance, so none of them is
   cached, granted or recorded.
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
  `sourceware.org`, a bare `cgit`: a `git` kind of its own, §14 q1.
- **Pull-request and merge-request refs.** `refs/pull/*` (GitHub, Forgejo) and
  `refs/merge-requests/*` (GitLab) carry commits authored by anyone who can
  open a PR: 1 466 of ruby-build's 1 809 refs, 1 597 of pyenv's 1 855, are
  `refs/pull/*`. They are never mirrored (§7).
- **Hosting repositories (`local` mode).** Forge kinds have no local mode
  (`supports_local_mode()`); a mirror is not a git server one pushes to.
- **Scanning cloned content (RFC 0018).** The tarball route already hands the
  scanner the same tree at the same commit; a git fetch reuses that verdict
  by commit SHA in phase 6 (§14 q4).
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
max_repo_bytes = 125829120          # 120 MiB of packs per repository; the default (§14 q9)
# remote       = "https://github.com"   # default: derived, see below
# removed_grace_days = 30           # how long a repository dropped from repos keeps its mirror (§14 q12)

[server.git]                        # process-wide, not per registry
memory_budget_bytes = 268435456     # 256 MiB of packs held in memory at once; the default (§14 q9)

[registries.refs]                   # RFC 0019, unchanged — read here too
branch_ttl_secs = 60                # how stale a mirror may be before a client read refreshes it
mutable_refs    = "warn"            # "deny" also hides branches from the advertisement
```

- **Absent `[git]`, or `enabled = false`** — nothing changes: every git path
  answers what it answers today (the registry's `404`), and no mirror is
  fetched.
- **`repos`** — `owner/repo` globs, the grammar of `[registries.raw].repos`.
  Unlike `raw`, **empty is an error, not "any"** (§4.3): a mirror costs storage
  and an upstream fetch per repository, so the set is written down. `"*/*"`
  is accepted and warned.
- **`refs`** — the ref namespaces mirrored *and* advertised. Only patterns
  under `refs/heads/` and `refs/tags/` are accepted in this RFC.
- **`max_repo_bytes`** — the cap on one repository's packs, checked while the
  mirror fetch streams; a fetch that would cross it is abandoned and the
  repository refused (§4.2).
- **`remote`** — the git host. Absent, it is the host the forge client already
  derives for archives (`archive_base_url` in
  `crates/adapters/src/registry/github/client.rs`, a field of the GitHub
  client only): `api.github.com` → `https://github.com`; a GitHub Enterprise
  base URL without its `/api/v3`. GitLab and Forgejo have no such field: the
  remote is their `upstream` with `/api/v4` (GitLab) or `/api/v1` (Forgejo)
  stripped, a derivation this RFC adds to each client.
- **The upstream credential** is the registry's existing one
  (`bearer_token`/`basic_auth`), sent as a header to `remote` only — never to
  another host (the per-forge token rule). The mirror fetch follows no
  redirect, so the token cannot be carried to another host (§14 q15).
- **`[registries.refs] branch_ttl_secs`** is shared with RFC 0019's ref
  resolution: lowering it for git also refreshes release and tarball refs
  more often.
- **Who may clone** is whoever holds `read` on the repository, evaluated as
  the package `{repo}` of the registry through the download funnel: a
  registry-wide grant, a namespace grant that covers it, or the registry's
  anonymous policy, with team visibility applied (§14 q16).
- **Repository paths are lowercased** before they are matched against
  `repos`, keyed and leased, on all three forges (§14 q17).

The client side, which the console's Setup Guide and `batlehub-cli setup`
print (§14 q20): **one `insteadOf` per `repos` entry**, the exact URL for
`owner/repo` and the owner prefix for `owner/*`, so a clone outside `repos`
keeps going where it goes today; a single forge-wide rule only when `repos`
is `"*/*"`. Each rule has an identity `pushInsteadOf` beside it, which git
applies before `insteadOf`, so a push to a mirrored repository still goes to
the forge. Limits of a prefix rule, stated in `docs/use/git.md`: the exact
rule for `rbenv/ruby-build` also rewrites `rbenv/ruby-build-extras`, which
then meets the allowlist `ERR`; an entry that starts with a glob
(`*/ruby-build`) cannot be written as a prefix and gets no rule, only a
note; `group/*` on GitLab keeps the matcher's existing meaning (it also
matches nested subgroups, as the owner prefix does); and a URL typed in
another case than the rule (`github.com/RBenv/…`) is not rewritten and goes
to the forge. CI images get the same lines as `GIT_CONFIG_COUNT` /
`GIT_CONFIG_KEY_n` / `GIT_CONFIG_VALUE_n`, added to any count already set,
and the credential as `http.https://hub.example/.extraHeader`.
`RegistryInfo`'s git `repos` is filtered per caller to the entries the
caller's grants reach (a namespace grant on `rbenv/*` sees `rbenv/…` entries
only), so the Setup Guide prints exactly the rules its reader can use; a
caller who reaches none sees `enabled` only. Grants are evaluated on the
lowercased repository name (§14 q17). SSH remotes (`git@github.com:o/r`) are
never rewritten by these rules and keep going to the forge; `use/git.md`
says so beside the case limit. Whether libgit2 (cargo) reads the
`GIT_CONFIG_*` environment and `http.extraHeader` is not known from source
here; §6.9 case 18 settles it, and if it does not, the CI form for cargo is
`CARGO_NET_GIT_FETCH_WITH_CLI=true` so cargo shells out to git.

```bash
git config --global url."https://hub.example/proxy/github/rbenv/ruby-build".insteadOf "https://github.com/rbenv/ruby-build"
git config --global url."https://hub.example/proxy/github/pyenv/pyenv".insteadOf "https://github.com/pyenv/pyenv"
git config --global url."https://hub.example/proxy/github/asdf-vm/".insteadOf "https://github.com/asdf-vm/"
git config --global url."https://github.com/rbenv/ruby-build".pushInsteadOf "https://github.com/rbenv/ruby-build"
# … one pushInsteadOf per rule
# only when the registry is not anonymous-readable; git asks its credential
# helper after the instance's 401 + WWW-Authenticate: Basic
git config --global credential."https://hub.example".helper store
printf 'protocol=https\nhost=hub.example\nusername=token\npassword=%s\n\n' "$BATLEHUB_TOKEN" | git credential approve
```

### 4.2 Behaviour rules

**Routes.** Under `/proxy/{registry}/`, for a registry with `[git] enabled`:

| Request | Answer |
| --- | --- |
| `GET {repo}[.git]/info/refs?service=git-upload-pack` | the advertisement: v2 capabilities when `Git-Protocol: version=2`, else the v0 ref list |
| `POST {repo}[.git]/git-upload-pack` | `ls-refs` or `fetch` (v2), or the v0 negotiation |
| `GET {repo}[.git]/info/refs?service=git-receive-pack`, `POST …/git-receive-pack` | `403`, `Content-Type: text/plain`, body `pushing is not served by this instance (read-only mirror)` (git prints a `403` body as `remote: …` only for `text/plain`) |
| `GET {repo}/HEAD`, `…/objects/…` (dumb HTTP) | unchanged: the registry's `404` |

`{repo}` is `owner/repo` for GitHub and Forgejo, `group[/subgroup…]/repo`
for GitLab. The `.git` suffix is optional and stripped; `info/refs` without
`service=` is not a git route, so a raw file whose path ends in `info/refs`
(RFC 0019's `/{o}/{r}/raw/{ref}/{path}`) keeps routing where it does.

**Order of checks**, cheapest first, before any upstream contact:

1. registry exists and `[git] enabled` — else the registry's `404`;
2. authentication — an anonymous caller on a registry that is not
   anonymous-readable gets `401` + `WWW-Authenticate: Basic`: the handler
   returns the existing `AppError` that wants a credential, and the auth
   middleware turns it into the challenge on `/proxy/`
   (`challenge_anonymous`, `middleware/auth.rs`); that is what makes git
   consult its credential helper. A `200` is never challenged, so this step
   must not answer `ERR`;
3. grants: `read` on the repository, evaluated as `PackageId { registry,
   name: "{repo}" }` through the same chain a download takes, so namespace
   grants and team visibility apply (§14 q16) —
   an authenticated caller without it gets that same error as a `403`, which
   does not tell a non-reader what the allowlist holds;
4. `{repo}` matches `repos` — else a refusal (below), **and no mirror fetch**;
5. the mirror is fresh, or is refreshed (below);
6. the advertisement is filtered (below), and every `want` is checked against
   it.

**Every request runs every step.** HTTP is stateless and a client may `POST
git-upload-pack` with no `GET` before it, so the `POST` runs steps 1–5 again
and rebuilds the filtered advertisement before it reads a `want`;
`include-tag` (v0) and the v2 tag following only ever add tags from that
filtered set. A `want` naming a blocked tag object by SHA is therefore `ERR
not our ref`, like any other.

**Ref names and ids** read from the upstream, a snapshot or a bundle are
validated (`gix_validate::reference::name`, 40-hex ids) before they are
stored, advertised or used as a rule-chain version: a name carrying a NUL or
a newline would otherwise inject capabilities into a v0 line.

**Refusals speak git.** From step 4 on a refusal is a `200` whose body is one
`ERR` pkt-line, which git prints as `fatal: remote error: <text>`; a `403`
would print only `The requested URL returned error: 403`. Every `ERR` text is
fixed by the instance — never an upstream or gix error string, which can
carry a URL. `repository allowlist:` is a new prefix (the nearest existing
text is `raw_policy.rs`'s *is not in this registry's raw.repos allowlist*), so
`use/refused-downloads.md` gains its row beside `blocked:`; the allowlist
text names the next step, *ask an administrator to add it to
`[registries.git].repos`*. How libgit2 and gix
print an `ERR` line is observed in §6.9, not assumed.

**Freshness.** A mirror older than `[refs] branch_ttl_secs` is refreshed before
the advertisement is answered. One replica fetches at a time (the RFC 0048-bis
lease, keyed `git:{registry}/{repo}`). A refresh runs as a background task that
owns the lease, its heartbeat and its 10-minute deadline; a request never runs
it inline and never cancels it by going away. A request that finds a snapshot
held while a refresh runs, elsewhere or here, waits for it at most 10 s and then
answers from the current snapshot, marked `stale`. A waiter with no snapshot at
all — a first clone — waits on the refresh task for up to 120 s, then answers
`ERR mirror of {repo} is being fetched, retry` (the task keeps running, so the
retry finds it done); if the holder's lease expires inside those 120 s the
waiter starts the refresh task itself; an operator avoids that wait, and the
ingress timeout behind it, by filling the mirrors ahead of time through the
admin warm path (§14 q19). On an upstream failure the stale snapshot is served
when `[registries.cache] serve_stale` is true (the default); git cannot display
that, so the access log records `stale`. A repository the instance has never
mirrored and cannot reach is a refusal: `upstream unreachable and no mirror of
{repo} is held`.

**The advertisement.** Until phase 4 of §15 lands, `AppConfig::validate()`
refuses `[git] enabled` on a registry that has a block list, an age gate,
`[refs] tag_moved = "deny"` or `mutable_refs = "deny"` (§14 q26), so no
release of the instance clones what its tarball route refuses. `ls-refs`
(v2) and the v0 ref list name only refs
under `refs`, then drop:

- a tag whose version the rule chain denies — the block list, the age gate (on
  the tag's tagger date, else its commit date), the package allowlist — with the
  coordinate `PackageId { registry, name: "{repo}", version: "{tag}" }`, the one
  RFC 0019 already gives a tag;
- every branch, when `[refs] mutable_refs = "deny"`. `HEAD` then names no
  advertised ref and git clones without a checkout, warning that the remote
  HEAD refers to a nonexistent ref.

The uninteresting case — nothing blocked, `mutable_refs = "warn"` — is the
forge's own `refs/heads/*` and `refs/tags/*`, peeled, with `HEAD` as a symref.

**Wants.** A `want` must be the tip of an advertised ref, of the current
generation or the one before it (§14 q18), or reachable from one; anything else
is `ERR not our ref {sha}`. This is git's own `allowReachableSHA1InWant`, and it
states the limit of a blocked tag: **hiding a tag stops a client fetching it by
name; it does not erase the commit from the history of a branch that contains
it.** A block that must cover the commit sets `mutable_refs = "deny"` and allows
only the tags that do not contain it.

**Capabilities.** v2 advertises `ls-refs=unborn`, `fetch=shallow`,
`object-format=sha1` and `agent`; v0 advertises `multi_ack_detailed`,
`side-band-64k`, `ofs-delta` (required of a v0 client, §14 q3), `shallow`,
`no-progress`, `include-tag`, `symref=HEAD:…` and `agent`. Neither advertises
`filter`; `thin-pack` is accepted but never produced (gix-pack's thin mode
deltas against any base outside the pack, not only one the client holds),
and `ofs-delta` is required in v2 as in v0; `wait-for-done`,
`server-option`, `packfile-uris` and `bundle-uri` are not advertised. A client
asking `--filter=blob:none` therefore warns that filtering is not recognised by
the server and receives a full clone (§6.9 case 12). `deepen <n>` is served for
`1 ≤ n < 2^31`, anything else is `ERR`; `deepen-since`, `deepen-not` and
`deepen-relative` answer `ERR` (§14 q5).

**Force-pushes upstream.** A ref that moved is re-advertised at its new commit,
and the previous one is recorded as RFC 0019 records a moved tag (`TAG_MOVED`,
under `[refs] tag_moved`, which can also deny serving the moved tag). A `want`
is checked against the refs of the current generation and of the one before it,
so a client that read the advertisement just before the move is not refused (§14
q18). Objects are never pruned from the mirror in this RFC (§14 R6).

### 4.3 Validation

`AppConfig::validate()` rejects:

| Condition | Rationale |
| --- | --- |
| `[registries.git]` on a kind that is not a forge (`is_forge()` false) | The coordinate and the remote derivation exist only for the three forges; a non-forge host is §14 q1. |
| `enabled = true` and `repos` empty | An empty list would mean "every repository", and each one is a mirror in storage and a fetch upstream. |
| A `repos` entry that is not `owner/repo` (or a GitLab group path), or that contains `..`, a backslash or a control character | The entry becomes a storage prefix. |
| A `refs` pattern outside `refs/heads/` and `refs/tags/` | `refs/pull/*` and its kin carry unreviewed commits (§7). |
| `max_repo_bytes` zero, or `2 × max_repo_bytes + 16 MiB` above the process byte budget (§14 q9) | A mirror that can hold nothing is a typo; one the budget cannot hold twice plus a resolving object (consolidation, import) can never be consolidated. The defaults meet it with the default `max_repo_bytes` of 120 MiB. |
| Before phase 4 of §15: `[git] enabled` beside a block list, an age gate, `tag_moved = "deny"` or `mutable_refs = "deny"` (§14 q26) | The advertisement does not filter yet; a tag the tarball route refuses would be clonable. |
| `remote` that is not `https://` | The mirror fetch carries the forge token. |

Warnings (`AppConfig::warnings()`, shown by `explain-config` and on the
console's configuration page):

| Condition | Behaviour |
| --- | --- |
| `repos` contains `"*/*"` (`git.any-repository`) | Served; every clone of the forge through the instance becomes a mirror. |
| No upstream credential on `github` (`forge.anonymous-upstream`, existing) | Served; GitHub's anonymous budget is per source IP, and the instance is one IP for the estate. |
| `[git] enabled` and `[registries.cache] serve_stale = false` (`git.no-stale`) | Served; any forge outage fails every clone. |
| A glob in `repos`, an upstream credential, and a registry that is anonymous-readable (`git.glob-private-exposure`) | Served; any private repository the token reads under the glob is served to anonymous callers (§14 q24). |
| A repository refused as too large at its last refresh (`git.too-large`, a runtime warning on the console's registry view, `/registries/{name}`, not a config one) | Served from its last snapshot, marked `stale`, if one is held; `ERR … exceeds max_repo_bytes` only when none is. Raise `max_repo_bytes` or remove the entry. |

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
With the per-entry rules of §4.1, a repository outside `repos` is not
rewritten at all and the next mock is met only through a forge-wide rule or
an instance URL typed by hand.

**A repository not in `repos`**, reached through a prefix rule that
over-matches or an instance URL:

```text
$ git clone https://hub.example/proxy/github/rbenv/ruby-build-extras
Cloning into 'ruby-build-extras'...
fatal: remote error: repository allowlist: 'rbenv/ruby-build-extras' is not listed for registry 'github'; ask an administrator to add it to [registries.git].repos
```

**A repository outside `repos`, egress to the forge closed** (no rule
rewrites it, so git goes to the forge and the network refuses):

```text
$ git clone https://github.com/torvalds/linux
Cloning into 'linux'...
fatal: unable to access 'https://github.com/torvalds/linux/': Failed to connect to github.com port 443 after 3 ms: Couldn't connect to server
```

**A repository renamed upstream** (the forge answers the mirror fetch with a
redirect, §14 q15; the text is fixed and never quotes the upstream
`Location`):

```text
fatal: remote error: upstream redirected the mirror fetch of rbenv/ruby-build; it was probably renamed, update [registries.git].repos
```

**`mutable_refs = "deny"`** (branches hidden, `HEAD` names nothing
advertised):

```text
$ git clone https://github.com/rbenv/ruby-build
Cloning into 'ruby-build'...
warning: remote HEAD refers to nonexistent ref, unable to checkout
$ git -C ruby-build checkout v20261101
```

**A blocked tag:**

```text
$ git clone --branch v20261101 https://github.com/rbenv/ruby-build
Cloning into 'ruby-build'...
warning: Could not find remote branch v20261101 to clone.
fatal: Remote branch v20261101 not found in upstream origin
```

The refusal is git's own wording for a ref that does not exist, because to the
client it does not. Filtering an advertisement writes no access-log row per
hidden tag (an `ls-refs` would write hundreds); `batlehub-cli why
github/rbenv/ruby-build@v20261101` evaluates the coordinate and names the
rule.

**A registry that is not anonymous-readable, no helper configured:**

```text
$ git clone https://github.com/rbenv/ruby-build
Cloning into 'ruby-build'...
Username for 'https://hub.example': token
Password for 'https://token@hub.example':
```

The username is the literal `token` and the password the BatleHub token, the
form `docs/use/git.md` gives; with `GIT_TERMINAL_PROMPT=0` (CI) git exits 128
with `could not read Username`.

**An authenticated caller without `read`:**

```text
$ git clone https://github.com/rbenv/ruby-build
Cloning into 'ruby-build'...
fatal: unable to access 'https://hub.example/proxy/github/rbenv/ruby-build/': The requested URL returned error: 403
```

A `403`, not an `ERR`: step 3 does not tell a non-reader what the allowlist
holds (§4.2). `batlehub-cli why` and the access log carry the reason.

**The forge unreachable, nothing mirrored yet; the repository too large; the
instance busy:**

```text
fatal: remote error: upstream unreachable and no mirror of rbenv/ruby-build is held
fatal: remote error: rbenv/ruby-build exceeds max_repo_bytes for registry 'github'
fatal: remote error: server busy, retry
```

**Filling the mirrors ahead of time** (§14 q19; admin only):

```text
$ batlehub-cli git warm github
warming 'github': 2 repositories, 1 glob (job 7f3c…)
  rbenv/ruby-build    updated   4.9 MB
  pyenv/pyenv         fresh
  asdf-vm/*           skipped   glob: name the repositories, e.g. `git warm github asdf-vm/asdf-nodejs`
done: 1 updated, 1 fresh, 0 failed, 1 skipped
$ batlehub-cli git warm github torvalds/linux
error: 'torvalds/linux' is not listed in [registries.git].repos of 'github'      (exit 1)
$ batlehub-cli git warm npm
error: registry 'npm' has no [git] facet                                         (exit 1)
```

A refresh refused as too large prints `too_large` on its line and the job
ends `1 failed`, exit 1; with nothing listed the command prints `nothing to
warm` and exits 0.

**The client lines** (`batlehub-cli setup apply`, a registry with `[git]`
enabled; `setup status` reports the block as present or drifted, `setup
remove` deletes it, `setup env` prints the `GIT_CONFIG_*` form):

```text
$ batlehub-cli setup apply --only git
~/.gitconfig (dry run; --yes to write)
+ [url "https://hub.example/proxy/github/rbenv/ruby-build"]
+ 	insteadOf = https://github.com/rbenv/ruby-build
+ [url "https://github.com/rbenv/ruby-build"]
+ 	pushInsteadOf = https://github.com/rbenv/ruby-build
  … 2 more rules
$ batlehub-cli setup apply --only git --yes
~/.gitconfig: written (3 rules for 'github')
$ batlehub-cli setup status --only git
git    ~/.gitconfig    ok (3 rules)
```

`git` is a new `ClientId`, both a file client (`apply`, `status`, `remove`
write and read `~/.gitconfig`) and an env client (`setup env` prints the
`GIT_CONFIG_*` form, numbering from any `GIT_CONFIG_COUNT` already set).

**The console** — the registry view (`/registries/github`) and the Setup
Guide's new `github` entry:

```text
┌ github ───────────────────────────────────────────── forge · proxy ┐
│ ⚠ git.too-large  pyenv/pyenv exceeded max_repo_bytes at its last   │
│   refresh; served from the snapshot of 2026-12-10 10:42 (stale).   │
│ Git mirrors   3 entries · 2 mirrored · 15.8 MB · refreshed 2 min   │
└────────────────────────────────────────────────────────────────────┘
Setup Guide › github › git
  [ global gitconfig ] [ CI environment ]
  git config --global url."https://hub.example/proxy/github/rbenv/ruby-build".insteadOf …
  …
  (only when the registry is not anonymous-readable)
  printf 'protocol=https\nhost=hub.example\nusername=token\npassword=%s\n\n' "$TOKEN" | git credential approve
  ⓘ entries you cannot read are not shown · asdf-vm/* is a glob: rule by owner prefix
```

The warning is the one of §4.3's table; with no warning the box shows only
the mirror line, and with `[git]` off neither the line nor the Setup Guide
tab appears.

**A push that reaches the instance** — only through an instance URL typed by
hand or a `remote.<name>.pushurl` that `insteadOf` rewrites; with the rules
of §4.1 a push goes to the forge (§6.9 case 7):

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
first request (the header capture of §2, motivation 3). git and libgit2 consult
a credential helper after a `401` with `WWW-Authenticate: Basic`; mise passes
credential-helper overrides for `github.com` only (`github_credential_config` in
`crates/mise-util/src/git.rs`, mise v2026.11.12), so an instance read by mise is
either anonymous-readable or reached through a helper the user configured for
its host.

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
piece by piece (§14 q2). **New delta compression is not written**: gix-pack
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
    S->>S: grants read (else 401 challenge / 403)
    S->>S: repos glob
    alt not allowlisted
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
    W->>S: steps 1–5 again, filtered advertisement rebuilt
    S->>M: upload_pack(snapshot, filtered refs, request)
    M->>St: the snapshot's packs and indexes, read into memory
    M->>M: every want reachable from an advertised ref? (git-serve)
    M-->>C: acknowledgments, shallow-info, packfile (streamed, side-band-64k)
```

**Invariant:** the client's requests are answered only from the mirror; the
only process that talks to the forge is the mirror fetch, and it is never
started for a repository outside `repos` or for a caller without `read`,
because steps 1–4 of §4.2 return before `snapshot()` is called — on the
`POST` as on the `GET`.

### 5.4 The mirror: storage is the only copy

A mirror is two kinds of object under the registry's storage prefix:

```text
git/{registry}/{repo}/packs/pack-{checksum}.pack   # immutable, as fetched
git/{registry}/{repo}/packs/pack-{checksum}.idx
git/{registry}/{repo}/refs/{generation}.json       # the snapshot: name → sha, peeled, HEAD,
                                                   # the packs it needs, fetched_at, previous
```

and, in Postgres, one row per repository, **the head** (`registry`, `repo`,
`generation`, `fetched_at`, `last_attempt`, `last_error`), one row per
generation (`generation`, `superseded_at`), and one row per pack being
published (`key`, `lease`) (§14 q11, q12). A generation number comes from a
Postgres sequence, so no two writers ever name the same snapshot, and a
snapshot is written with `store_new`: a snapshot key, once written, is never
overwritten. The snapshot also carries each tag's
date and peeled commit and each pack's size, so the advertisement opens no
pack and a fetch knows how many bytes to acquire (§14 q9).

A refresh fetches with `gix-protocol` into memory: it sends the current
snapshot's tips as `have`s and buffers the pack it receives. `gix_protocol`
always asks for `thin-pack` (`Command::Fetch.initial_v2_arguments` is
`["thin-pack", "ofs-delta"]`, `gix-protocol` 0.68.0 `command.rs`, and v0 keeps
it whenever the server offers it), so the pack may name bases that live in the
older packs. Before indexing it is completed in memory with
`gix_pack::data::input::LookupRefDeltaObjectsIter` over the snapshot's packs
(which need `gix_object::Find` as well as `gix_pack::Find`), charged to the byte
budget, and `max_repo_bytes` is checked on the completed pack, which can be
larger than the stream (§14 q14); the `Find` it reads bases through is backed by
the same 16 MiB-limited `data::File`s, which is what carries the per-object cap
to it. It is indexed in memory
(`gix_pack::index::File::write_data_iter_to_stream`), the new tips are checked
to be connected (every object they reach is in the new pack or an older one),
and the refresh writes at most one new pack: it records the pack as being
published, uploads the pack and its index, **then** writes the new snapshot,
**then** moves the mirror's head. Because the snapshot is written after the
packs it lists, no replica can read a snapshot naming an object whose pack is
not in storage — the ordering RFC 0048-bis relies on for segments, applied to
packs. The storage port has no atomic conditional write (`store` overwrites;
`store_new` is check-then-write by default, `backend.rs`), so the head is not a
storage object: it is the Postgres row, moved by **one statement** that compares
and sets on the generation it expects to replace and requires, in the same
statement, that the writer's lease row still exists with its fill id and an
unexpired `expires_at` (`EXISTS (SELECT 1 FROM fill_leases WHERE storage_key =
$k AND fill_id = $f AND phase = 'filling' AND expires_at > NOW())`). The lease
is always the Postgres one (`PgFillLeases`), whatever `[cache]` says: with the
default `memory` cache the fill leases live in the process
(`server/src/stores.rs`), the row this statement looks for would never exist,
and no head could ever move. The lease port's own calls fence on the fill id
alone and never test expiry (`db/ops/fill_lease.rs`), so a check made before the
update would leave a window; the single statement closes it. A refresh that lost
its lease therefore cannot move the head, backwards or at all, and two holders
cannot both publish (§14 q11). Moving the head stamps the replaced generation's
`superseded_at`. A refresh that found nothing new updates `fetched_at` and
writes no generation.

A refresh is bounded in time as well as bytes: connect and idle-read
timeouts, and a total deadline of 10 minutes. A heartbeat that errors
(Postgres unreachable) interrupts the fetch once the time since the last
good one exceeds the lease TTL. A failed refresh records `last_attempt` and
`last_error` on the head, and the next attempt waits out an exponential
backoff (from `branch_ttl_secs`, capped at one hour), so a forge outage costs
one attempt per backoff step, not one per request. While a refresh is
running or backing off, a request with a snapshot held is answered from it
at once, marked `stale`, rather than waiting.

To serve, a request reads every pack and index the snapshot lists from storage
into memory (`retrieve`, whole objects: the port's only partial read is
`retrieve_from(key, offset)`, a suffix, and object lookups guided by the `.idx`
would cost one storage round trip per object) and opens them with
`gix_pack::{index,data}::File::from_data`, which take any `Deref<Target =
[u8]>`. Each is given its storage key as its path, because a pack's id is the
CRC32 of that path (`data/file/init.rs`) and two in-memory packs with the same
path collide. Reading, opening and generation run on `spawn_blocking`, inside
the semaphore of §6.6, never on an actix worker, so a long clone does not stall
the other connections of its worker. Pack generation reads them randomly from
there; nothing touches a local file system, on the refresh path or the serving
path, so a replica has no volume to provision and nothing to warm after a
restart (§14 q6).

The cost is paid per request: one storage read per pack and index, and the
repository's packs held in memory for the length of the fetch. Two bounds keep
it finite: `max_repo_bytes` caps what one request loads, and the process-wide
byte budget of §6.6 caps what all requests in flight hold together. Both count
compressed pack bytes; an object that inflates far past them is bounded by a
per-object cap of 16 MiB (`with_alloc_limit_bytes`, which caps each single
allocation while decoding, not a total), with delta resolution on one thread, so
a request holds its packs, its indexes and one resolving object (§14 q10,
q21). Two more costs are charged before a pack is opened, read from the
index header: per-object bookkeeping (the counts and the seen-set of pack
generation, about 128 bytes an object), and, for delta resolution (refresh,
thin-pack completion, consolidation, import), the deepest chain of bases
gix-pack keeps alive while children remain (`cache/delta/traverse`), at
16 MiB a level. A pack whose delta tree is deeper than the budget allows,
or a repository over 2 000 000 objects, is `too_large` before anything is
inflated, so a few-KiB pack of a long chain of near-identical 16 MiB
objects cannot reach gigabytes (§14 q25). v0 is stateless:
each negotiation round is its own `POST` and reads the packs again; rounds are
capped at 32 (§6.1), and libgit2's fetch takes one or two. This is the trade the
operator chose over a cache (§14 q6); a cache is a later RFC if §6.9 case 4
shows a clone dominated by the reads.

Packs accumulate, one per refresh that found something new, and each costs
a storage read on every fetch. Whenever a repository holds more than 50
packs it is consolidated into one by copying entries (§14 q7), in the
background and not inside a client's request, under the same lease and
heartbeat as a refresh, publishing a new generation like any refresh does.
It is queued by any publish that leaves more than 50 packs, and the git
sweep, run by one replica elected through a Postgres advisory lock as
`sweep_fills` is, re-checks pack counts so a repository past 50 with nothing
new upstream is still consolidated.

Nothing is deleted when it is replaced. The git sweep (§14 q12) deletes a pack
or a snapshot only when **no generation still needs it**: not the head, not the
head's `previous`, not a generation superseded less than the grace period ago (1
h, measured from `superseded_at`, above the longest fetch and the router's 300 s
lookup cache), and not a pack recorded as being published under a live lease
(rows keyed by key and fill id, so a holder that took over a dead lease and
uploads the same `pack-{checksum}` keeps it alive). A repository unchanged for a
month is therefore served by a month-old generation whose packs the sweep never
touches, and a replica still reading packs a consolidation has just replaced
finishes its fetch. A pack the snapshot lists but storage lacks (a restore out
of step, §12) is answered by falling back along the `previous` chain to a
generation whose packs are all present, and on a connected instance by a refresh
that ignores the TTL. gix-pack copies a delta only when its base is in the same
input pack; a delta whose base sits in another pack is decoded and written
whole, so consolidation trades a few bytes for fewer reads, and never adds a
delta.

```mermaid
flowchart TD
    R["refresh due<br/>(older than branch_ttl_secs)"] --> L{"lease<br/>git:#123;registry#125;/#123;repo#125;"}
    L -->|"held elsewhere"| W["wait up to 10 s, then<br/>serve the current snapshot, stale<br/>(none held: up to 120 s, §14 q19)"]
    L -->|"taken"| F["gix-protocol fetch into memory<br/>refspecs from refs, never refs/pull"]
    F -->|"over max_repo_bytes"| A["abandon; snapshot unchanged;<br/>served stale if one is held, else ERR"]
    F -->|"upstream error"| E{"serve_stale and<br/>a snapshot held?"}
    E -->|"yes"| W
    E -->|"no"| X["ERR upstream unreachable"]
    F -->|"ok"| P["record pack as publishing;<br/>put pack + idx"] --> N["put refs/#123;generation#125;.json"] --> C["compare-and-set the head row<br/>(expected generation, lease unexpired)"]
```

A refresh never leaves the head pointing at a snapshot whose packs are
missing, and a failed refresh never changes what is served.

### 5.5 The air gap

Bundles are built by the client: `batlehub-cli mise export --plan` fetches
each entry through the proxy routes and signs the bundle with the operator's
ed25519 key, which the server never holds (`cli/src/cli/mise.rs`); `POST
/api/v1/admin/bundle/import` verifies and writes it (`handlers/air_gap.rs`).
No proxy route serves a mirror's stored packs, so git mirrors get their own
export (§14 q23):

- `GET /api/v1/admin/registries/{registry}/git/export` (admin only, like
  import's `system:write`) streams, unsigned, the head snapshot of every
  mirrored repository of the registry and the packs it lists, each with its
  digest;
- `batlehub-cli git export {registry} --sign-key … -o git.bundle` reads that
  stream and writes a signed bundle of `git-mirror` entries, as `mise
  export` writes artifact entries; it is a separate file, and the existing
  `mise export` flow does not change.

A bundle carries only what has been mirrored, so an operator fills the
mirrors first through the warm path (§14 q19).

Today's `BundleEntry` has no kind field and the importer accepts only
`{registry}/…` keys, writing each as `artifact:` with a `meta:` row
(`services/bundle.rs`, `refuse()` in `handlers/air_gap.rs`). So
`BundleEntry` gains `kind`, `#[serde(default, skip_serializing_if = …)]`, so
a version-1 entry neither changes nor fails to parse. A manifest carrying a
`git-mirror` entry must declare version 2 (`BUNDLE_VERSION_GIT`), and a
version-2 manifest is the only one that may; `BundleManifest::validate`
then refuses anything above the highest version the build reads, which is
`BUNDLE_VERSION_GIT`, not `BUNDLE_VERSION` (today's check, `bundle.rs`, would
refuse the build's own git bundles). `BUNDLE_VERSION` stays 1 for `mise
export`; an older instance refuses a git bundle as too new rather than
half-importing it, and is never handed one by the artifact flow. The
`a_manifest_from_the_future_is_refused…` test moves to `BUNDLE_VERSION_GIT +
1`, and `fuzz_bundle_read`'s version range widens to it.

Import of a `git-mirror` entry goes through the mirror port's `import`
(§6.2): it takes the `git:{registry}/{repo}` lease and records the packs as
being published, as a refresh does, so the sweep cannot take them and the
head statement's lease clause holds; checks each key is
`git/{registry}/{repo}/…` for a listed repository; re-indexes every pack
(charged to the byte budget, on `spawn_blocking`) and **recomputes** every
tag's date, peeled commit and pack size from the packs rather than taking
them from the signed snapshot, so a signer cannot backdate a tag past the
age gate or under-declare what a fetch acquires; maps the bundle's
generations to fresh local numbers; and writes the packs, then the
snapshot, then the head row, never moving a head to an older generation. No
`meta:` row and no verdict are written. A restart mid-import leaves packs
under an expired lease, which the sweep reclaims after its grace.

On a disconnected instance (`air_gap.enabled`) the refresh path sets RFC
0019's `ForgeRefsPolicy.frozen` from it, as the forge read path already does
(`services/proxy/handle.rs`), so the snapshot the bundle carried is served
as fresh. The advertisement is filtered on the disconnected side by that
side's own rule chain, as every listing is (RFC 0008-bis).

---

## 6. Detailed design

### 6.1 `crates/git-serve` (new)

- A library with no I/O of its own beyond what it is handed: an object source
  (`gix_pack::Find` and `gix_object::Find`; adapters implement them over the
  in-memory `index::File`/`data::File` pairs of §5.4, and the conformance tests
  over packs read from a bare repository the test builds) and a ref view (the
  filtered advertisement). Depends on `gix-packetline`, `gix-pack`
  (`generate`, and `streaming-input` for index writing and thin-pack
  completion), `gix-hash`, `gix-object`, and `gix-parallel`, `gix-utils`,
  `gix-error`, which `generate` needs; the ancestry walks are plain parent
  loops, so neither `gix-revwalk` nor `gix-zlib` is a dependency (phase 1).
- Entry points: `advertise_v2()`, `advertise_v0(refs)`, `ls_refs(args, refs)`,
  `fetch_v2(args, refs, objects)` returning a stream of side-band chunks, and
  `upload_pack_v0(body, refs, objects)`.
- Every parser is bounded: at most 8 192 `want`, 65 536 `have`, 8 192
  `shallow` and 64 `ref-prefix` lines per request, 32 v0 negotiation rounds,
  pkt-lines at most 65 520 bytes (the format's own limit), `deepen` in
  `1..2^31`; unknown commands and arguments are `ERR`, never ignored.
- A conformance module drives real `git` (a CI dev dependency, never in the
  image) against the crate over a pipe, both protocol versions.

### 6.2 `crates/core`

- `ports/git_mirror.rs`: `trait GitMirror` — `snapshot(repo)`,
  `refresh(repo, policy)`, `upload_pack(snapshot, refs, request)` returning
  an opaque byte stream, and `import(repo, entries)` / `export(registry)` for
  the air gap (§5.5). `core` stays free of gix: no gix type
  crosses the port, as §5.3 draws.
- `services/git/`: `GitService::advertise` (grants, allowlist, freshness, the
  rule chain per tag through `rules::evaluate_rules`, as the proxy funnel
  runs it) and `GitService::fetch` (steps 1–5, the filtered refs, then the
  port's `upload_pack`, which calls `git-serve` in adapters).
- `entities/registry_kind.rs`: no new variant; `is_forge()` gates the facet
  and its doc names it. **No new `RegistryKind`** means the exhaustive
  matches do not move — and that the kind-coverage gates do not force the
  heavy phases either, so §6.9 names them by hand.

### 6.3 `crates/adapters`

- `git/mirror.rs`: `GixMirror` implementing `GitMirror`. Fetch with
  `gix-protocol` over `gix-transport` (features `blocking-client` and
  `http-client-reqwest-rust-tls`, run under `spawn_blocking`) rather than
  `gix`'s `Repository`, which needs a git directory on disk; the caller
  implements `Negotiate` and `consume_pack`. Refspecs built from `[git] refs`
  only, `remote` from config, the forge credential sent as a header to that
  host only; the registry's egress proxy and CA bundle applied through
  gix-transport's `configure_client` hook, since it builds its own reqwest
  client and bypasses `UpstreamHttpOptions`; only `http::connect` is ever
  called, and the `authenticate` closure never runs a credential helper.
  Timeouts and the total deadline of §5.4. The
  pack is buffered and indexed in memory (§5.4). The lease is heartbeated
  every 10 s while the fetch runs (`HEARTBEAT_AFTER`, `fill_lease.rs`), and a
  heartbeat answering `Ok(false)` trips the interrupt flag.
- Serving: the snapshot's packs read with `retrieve` and opened with
  `from_data`; a multi-pack object lookup over them is the in-memory database
  `crates/git-serve` counts and copies from.
- `git/layout.rs`: the storage keys of §5.4, through `ensure_safe_key`.
- The lease: RFC 0048-bis's fill-lease port, keyed `git:…`, always the
  Postgres implementation (§5.4).
- `max_repo_bytes`: counted on the pack stream during the fetch, against
  what the snapshot already holds; crossing it trips gix's interrupt flag and
  drops the buffer. Every pack is opened with `with_alloc_limit_bytes` at
  16 MiB, and `write_data_iter_to_stream` takes the same limit and
  `thread_limit: Some(1)`; the budget is charged packs plus 16 MiB per
  resolving thread; a refresh that sees more than 100 000 refs or would write
  a snapshot over 16 MiB is refused as `too_large` (§14 q10, q21). Refreshes
  run under their own cap of 2 per process, outside the generation
  semaphore, so a bomb's inflation CPU cannot starve clones.
- The mirror fetch sets `FollowRedirects::None` (the reqwest backend also
  refuses a redirect once headers are configured, `reqwest/remote.rs`): a
  `3xx` fails the refresh with the fixed `ERR` of §4.4. No `is_blocked_ip`
  on `remote`: it is operator configuration, and a self-hosted GitLab or
  Forgejo on a private address is a legitimate deployment, the rule
  `ssrf.rs` states for every configured upstream (§14 q15).
- A first fetch that fails (the repository does not exist upstream) is
  remembered for `branch_ttl_secs`, and at most 20 repositories a registry
  has never mirrored are fetched per hour, so a glob cannot be walked to
  spend the forge budget or storage (§14 q24). Both live in Postgres beside
  the head rows, shared by every replica and kept across restarts; a
  remembered failure counts once against the quota; a request over it
  answers `ERR new mirrors for registry '{registry}' are rate-limited, retry
  later`; the warm route, admin only, does not draw on it.
- `git/head.rs`: the head, generation and publishing rows of §5.4, with
  their migration (`mig!`, §14 q11). Adapters-internal: no `core` service
  reads them, so no port is added for them.
- `git/sweep.rs`: the git sweep beside eviction (§14 q12), run by one
  replica under a Postgres advisory lock. Mirror objects pass through the
  storage router like any key, so they get `artifact_dedup_refs` and
  `artifact_storage` rows; `clear-cache` works by `artifact:` prefix and
  leaves mirrors alone. It writes no
  `artifact_meta` row, so `max_size_bytes` eviction does not count or evict
  git packs; their size is the separate gauge `batlehub_git_mirror_bytes`.
- `storage/router/routing.rs`: `git/{registry}/` keys routed to the
  registry's backend, like `artifact:` (§14 q13).

### 6.4 `crates/config`

- `schema/forge.rs`: `GitConfig { enabled, repos, refs, max_repo_bytes,
  remote, removed_grace_days }`; `schema/server.rs`'s `ServerConfig` gains
  `git: { memory_budget_bytes }`. Reload tiers in `reload_keys.rs`:
  `server.git` is **restart** (the budget is built once, and a tokio
  semaphore can only grow), `registries[*].git` is **partial** like the rest
  of `registries[*]`; a reload validates `max_repo_bytes` against the
  running budget, not the file's, `JsonSchema` derived; `RegistryConfig.git:
  Option<GitConfig>`; `task docs:config-schema` regenerates the two schema
  files.
- The validation and warnings of §4.3, beside `RawConfig`'s.

### 6.5 `crates/web`

- `handlers/proxy/git.rs`: the routes of §4.2, registered in `lib.rs`
  inside each forge's `kind_scope`, **after** its literal-prefix routes
  (`api/packages/…`, `api/v4/…`, `attachments/…`) and **before** the forge
  catch-alls; with `[git]` off a git path answers `no_route`'s existing
  `404` text and guarded on the `service` query and the
  method, so RFC 0019's routes are not shadowed. The `POST` body is read as a
  stream, not through actix's 256 KiB default payload limit, and capped at
  16 MiB; with `Content-Encoding: gzip` (git compresses large POST bodies) it
  is decompressed through a bounded reader: 1 MiB compressed, 16 MiB
  decompressed.
- A `POST` with a `Content-Encoding` other than `gzip` or none is `415`.
- Responses: `Content-Type: application/x-git-upload-pack-advertisement` or
  `-result`, `Cache-Control: no-cache`, streamed.
- `utoipa` paths with `body = ProtocolDocument` (`handlers/schemas.rs`).
- `tests/authz_matrix.rs`: both route inventories gain the routes;
  `perf/profile_routes.txt` lists the two operations
  (`profile_route_coverage.rs` fails without them); `task dump-spec` and
  `task ui:generate` refresh the spec and the client.
- `handlers/air_gap.rs`: the `git-mirror` entry kind and its version (§5.5).
- `handlers/front_office/registries.rs`: `RegistryInfo` gains the registry's
  git `enabled` and `repos`, which the Setup Guide needs to print the
  per-entry rules (§14 q20).
- `handlers/back_office/`: the warm path, `POST
  /api/v1/admin/registries/{registry}/git/warm` (the convention of the other
  registry-scoped admin routes), admin only like them; body: optional
  repository names, each of which must match `repos`. It answers `202` with
  a job id and runs in the background, one repository at a time, skipping
  any refreshed within `branch_ttl_secs`; `GET …/git/warm/{job}` reports
  progress. Without names it warms every entry that names no glob, and lists
  the globs as skipped (§14 q19). The job and its progress live in
  Postgres, so a poll that lands on another replica, or after a restart,
  finds it.
- `handlers/back_office/`: the git export route of §5.5.

### 6.6 `server`

- `builders.rs`: a `GixMirror` per registry with `[git] enabled`; a semaphore
  of `min(4, cpus)` concurrent pack generations per process, its queue
  bounded at 32 (beyond: `ERR server busy, retry`), and a byte budget on the
  packs held in memory (§5.4): a fetch acquires its repository's pack bytes,
  read from the snapshot, before it reads them. The semaphore and the budget
  are process state, built once and shared, never rebuilt by a reload (a
  rebuilt one would let in-flight fetches hold the old permits while new ones
  take fresh ones); only their sizes are configuration. The budget is
  `[server.git] memory_budget_bytes` (default 256 MiB) and is charged by
  every path that opens or buffers a pack: serving, v0 negotiation, the
  wants walk, the refresh buffer and index, thin-pack completion,
  consolidation, bundle import (§14 q9).

### 6.7 `ui`, `cli`

- `ui/src/pages/…` registry view: the mirror line and the `git.too-large`
  warning of §4.4.
- `ui/src/config/registryTypes.ts`: a *git* snippet with the `insteadOf` and
  credential lines of §4.1, shown when the registry has `[git] enabled`.
  `REGISTRY_TYPE_DEFS` has `forgejo` and `gitlab` entries but no `github` one
  (GitHub appears only in the mise composite tab), so a `github` entry is
  added; the snippet reads `RegistryInfo`'s git fields (§14 q20).
- `batlehub-cli setup`: `apply` writes the git block of §4.4, `status`
  reports it present or drifted, `remove` deletes it, `env` prints the
  `GIT_CONFIG_*` form, all for the registries the caller can read — not
  `registry suggest`, which derives registries from a project's lockfiles.
  `batlehub-cli git warm {registry} [repo…]` starts the warm job and follows
  it (§4.4); `batlehub-cli git export` builds the signed git bundle (§5.5).
  `git` is a new `ClientId` (`cli/src/local/client_setup/`), a file client
  and an env client both.

### 6.8 `helm`

- No volume (§14 q6). The chart's default `limits.memory` stays `512Mi`
  (`values.yaml`), and the default 256 MiB budget fits **inside** it: a
  default install serves little git (§14 q22). The `# --` comment on
  `resources` says a replica with sustained git traffic raises the limit to
  the budget plus about 384 Mi. The
  same comment names the ingress idle timeout a first clone can meet, and
  the warm path that avoids it (§14 q19).

### 6.9 `tests/heavy/git.sh`

A new suite with `config.git.toml`, `task test:git-heavy` and a `git` row in
the `heavy-client` matrix of `.github/workflows/test.yaml`. Clients and pins:
**git** from the runner image, its version logged; **cargo** from the `rust`
toolchain `mise.toml` installs (`rust = "latest"`, not a pin: its libgit2
version is logged from the `User-Agent` on the tap instead); **mise** at
`MISE_VERSION` of `.github/workflows/test.yaml` (2026.11.3 at writing; the
2026.11.12 read for §5.1 is the source consulted, not the pin).
`HOME`, `GIT_CONFIG_GLOBAL`, `CARGO_HOME`, `MISE_DATA_DIR` and
`MISE_CACHE_DIR` live under the run directory; `GIT_TERMINAL_PROMPT=0`. The
upstream is the real `github.com` through the suite's tap, on a small
repository (`asdf-vm/asdf-nodejs`) and a tagged one (`rbenv/ruby-build`).
What it proves, on the wire, through the tap:

1. `git clone` (v2) through `insteadOf` — exit 0 (and once more with the
   path in another case, which settles that the forge serves the lowercased
   path without a redirect, §14 q17); the client tap shows one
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
   `Remote branch <tag> not found in upstream origin`; `batlehub-cli why
   github/rbenv/ruby-build@<tag>` names the rule (an advertisement writes no
   access-log row per hidden tag).
7. `git push` from a clone set up by `setup apply` — the push goes to the
   forge (the `pushInsteadOf` rule; the tap shows no push request at the
   instance); and a push to the instance URL typed by hand — non-zero exit,
   the `403` and `remote: pushing is not served` on stderr; nothing written
   to storage.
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
13. `MISE_RUBY_COMPILE=1 mise install ruby@3.4.1` — the motivation of §1:
    the ruby-build clone reaches the instance (its `User-Agent` logged, which
    settles whether mise clones it with gix or the git CLI), none reaches
    `github.com`, and the install exits 0. The same for `python.pyenv_repo`
    with `MISE_PYTHON_COMPILE=1`. vfox plugins and `spm:` builds (RFC 0047)
    get a case once this one is green, or motivation 1 is narrowed in the
    revision section.
14. A cold `POST git-upload-pack` with no `GET` before it, for a repository
    not in `repos` — `ERR`, no upstream request (phase 2); and a `want` equal
    to a blocked tag object's SHA — `ERR not our ref` (phase 4).
15. An upstream that answers the mirror fetch with a `302` to another host
    (the tap's redirect fixture) — the refresh fails with a fixed `ERR`, and
    the upstream tap shows no `Authorization` sent to the other host.
16. A repository with a blob that inflates past the 16 MiB object cap, and
    one with a deep delta chain — each refresh is refused as `too_large`, and
    `batlehub_git_budget_bytes_in_use` never passes the budget.
17. `batlehub-cli git warm github`, then `batlehub-cli git export github`,
    import on the disconnected instance, then case 1 there — the clone
    succeeds with no route out; the same instance's `mise export` bundle is
    still version 1 and imports into an instance built before this RFC,
    which refuses the git bundle as too new.
18. `cargo fetch` with a `git =` dependency on a registry that is not
    anonymous-readable, configured only by `setup env` (`GIT_CONFIG_*` and
    `http.extraHeader`) — exit 0 if libgit2 reads both; otherwise the case
    records the failure and passes with `CARGO_NET_GIT_FETCH_WITH_CLI=true`,
    and `use/git.md` gives that form (§4.1).

The other proofs the surface owes, one line each:

- **credential boundary** — `tests/heavy/authz.sh` phase `live:git`
  (`AUTHZ_LIVE_KINDS`, `config.authz-live.toml`): a reader without a grant is
  refused after the challenge, a reader with one clones, a token scoped to
  another registry is refused, and a namespace grant covering `rbenv/*`
  clones `rbenv/ruby-build` and is refused `pyenv/pyenv` (§14 q16); a
  non-admin calling the warm route is refused.
- **air gap** — `tests/heavy/airgap.sh` phase `git`: bundle on the connected
  server after case 1, import on the disconnected one, clone with no route
  out; plus a case in `crates/web/tests/air_gap.rs`.
- **closed world** — `tests/heavy/closed_world.sh` phase `git`, its
  `[[registries]]` block and its matrix row: a clone of a real repository,
  asserted with `heavy_wire_re_after` on the client transcript.
- **soak** — an arm in `perf/k6/soak_arms.js` claiming kind `github` (the
  soak kind gate reads that file; `tests/heavy/soak.sh` is npm-only),
  `perf/mock-upstream` gaining a git upstream it can mirror from. An arm is
  one request, so the git arm is an `info/refs` `GET` and a `fetch` `POST`
  composed in its `request(n)`; it is marked out of the weighted mix of
  `10_soak.js` and of `14_breaking_point.js` and run against its own server
  process, so RSS is sampled for git alone; the live heap, the budget in use
  and the pack queue depth are the gated rows.
- **kind gates** — `git` is not a kind, so `registry_kind_coverage.rs`
  (`every_live_claim_names_a_phase_that_exists`) rejects a `closed_world.sh
  git` phase no kind claims; phase 4 adds it to the test's `claimed` set
  with its reason, as `mise-core` and `allowlist` are.

**Deliberately untouched**, so reviewers do not go looking:

- `services/listing_synthesis.rs` (`render`, `render_registry`) — the
  advertisement is not a listing document; it is filtered in `GitService`, so no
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
- `docs/operations/air-gap.md`: the `git-mirror` bundle entry, and that a
  backup restores storage and the database together (the head row of §14 q11
  lives in Postgres).
- `docs/use/refused-downloads.md`: the `ERR` refusals.
- RFC 0008 §2.3 and RFC 0019 §3 get a one-line pointer here; RFC 0047's and
  0048's *unsupported* rows move once the heavy phases are green.

---

## 7. Security

### 7.1 Threat model

| Actor | Can | Must not |
| --- | --- | --- |
| A reader with `read` on a repository (§14 q16) | clone it, if it is allowlisted | reach a repository outside `repos`, a ref outside `refs`, a blocked tag by name, or start a fetch of anything else |
| An anonymous caller | what the registry's anonymous policy allows | spend the forge token on a repository the operator did not list |
| The author of a listed repository, or anyone who can create one under a listed glob (`asdf-vm/*`) | push a blob that inflates a thousandfold, or thousands of refs | exhaust the instance's memory through the mirror (§14 q10) |
| Anyone who can open a pull request upstream | create `refs/pull/N/head` with arbitrary commits | get those commits into the mirror or onto a client |
| The upstream forge, or a path to it | answer the mirror fetch with any bytes, or redirect it | make the instance serve an object under an id that does not hash to it, exhaust its memory or its storage, or receive the forge token on another host |

### 7.2 Authentication and authorisation

- The git routes sit under `/proxy/`, behind the existing auth middleware and
  its `Basic` challenge; grants are checked before the allowlist and before
  any mirror work (§4.2 steps 2–4).
- **The upstream token widens nothing by itself**: the mirror fetches only
  repositories in `repos`, so a private repository the token can read is served
  only if the operator listed it — and then to whoever holds `read` on that
  repository. A glob is a listing too: with an anonymous-readable registry,
  `owner/*` serves to anonymous callers every private repository of that owner
  the token reads, which the `git.glob-private-exposure` warning names (§14
  q24). The registry page states this in its first paragraph about `[git]`.

### 7.3 Input handling and injection

- `{repo}` is validated per segment (`[A-Za-z0-9._-]`, never `.`, `..` or
  `-`, so GitLab's `/-/` routes cannot be read as a repository path; two
  segments on GitHub and Forgejo, at most twenty on GitLab) before it is
  matched, keyed or sent upstream; `ensure_safe_key` still guards the
  storage key. The path is lowercased first (§14 q17), so one repository is
  one mirror, one lease and one cap, and a rule on the canonical name is not
  side-stepped by case.
- Snapshot JSON read back from storage or a bundle is input too: every pack
  name in it is a 40-hex checksum under its own repository's prefix, checked
  on every read.
- The protocol parser is the new attack surface: every length is bounded
  (§6.1), unknown commands and arguments are `ERR`, and the crate gets a
  `cargo-fuzz` target per entry point (`fuzz_git_v2_request`,
  `fuzz_git_pkt_lines` from phase 1, `fuzz_git_v0_negotiation` with phase 3)
  under `task fuzz:check`.
- Request bodies are read as a bounded stream, gzip ones through a bounded
  decompressor (§6.5).
- `ERR` texts are fixed strings (§4.2); the forge credential never appears in
  a URL, so a gix or reqwest error that carries one carries no secret, and
  such errors are logged with the URL redacted.

### 7.4 Integrity

- The mirror fetch is checked by `gix` as any clone is: the pack checksum and
  every object id are recomputed while indexing, and a pack that fails is
  discarded before upload. A client re-verifies on its side (§5.1).
- **SHA-1.** git uses collision-detecting SHA-1, and so does `gix-hash`:
  its `sha1` feature is `sha1dc`, the only SHA-1 implementation it has, and a
  detected collision fails the hash as corruption (§14 q8). The mirror refuses
  a SHAttered-style pair exactly as git does.

### 7.5 Abuse and resource exhaustion

- **Storage:** `max_repo_bytes` per repository; `repos` bounds the count when
  it names repositories, and for a glob the first-fetch quota and the
  negative cache of §6.3 bound how fast it grows (§14 q24).
  No local disk is written (§5.4).
- **CPU:** pack generation is the expensive step; the process-wide semaphore
  and bounded queue of §6.6, with the want/have caps, keep a clone storm from
  starving the package routes.
- **Upstream budget:** at most one fetch per repository per
  `branch_ttl_secs`, single-flight across replicas through the lease, so N
  clients cost one upstream request.
- **Memory:** the pack sent is streamed in side-band chunks, but the packs it is
  copied from are held whole for the length of the fetch (§5.4), and a refresh
  buffers the pack it receives. `max_repo_bytes` bounds one request, the byte
  budget of §6.6 bounds them all and is charged by every path that opens a pack
  (§14 q9); inflation is capped per object (16 MiB), and delta depth and object
  counts are charged before a pack opens (§14 q10). The soak arm of §6.9 gates
  it.

### 7.6 Existing defences that still hold

- The SSRF guard: `remote` comes from config, never from the request. The
  forge clients' redirect guard (`ssrf::fetch_following_redirects_trusting`)
  does **not** cover gix-transport, which builds its own reqwest client and
  follows the first redirect by default (`FollowRedirects::Initial`,
  `gix-transport` 0.62.0). The mirror fetch therefore sets
  `FollowRedirects::None` (§14 q15); §6.9 case 15 proves it. `remote` is not
  passed through `is_blocked_ip`: a private forge is a legitimate upstream.
- The per-forge credential rule: the token goes to `remote`'s host only, and
  no redirect can carry it elsewhere.
- The access log and the audit chain: one row per `fetch`, with the
  repository, the number of wants, the bytes sent and whether the snapshot
  was stale.

---

## 8. Supply chain

New dependencies, all from GitoxideLabs and dual-licensed MIT/Apache-2.0:
`gix-protocol` and `gix-transport` (client side; features `blocking-client` and
`http-client-reqwest-rust-tls`; the `ssh` and `file` transports compile in
regardless, `blocking_io/mod.rs` gates neither, so the guarantee is that only
`http::connect` is ever called and `remote` must be `https://`; they also pull
`gix-command` and `gix-credentials`), `gix-packetline`, `gix-pack` (`generate`,
`streaming-input`), `gix-hash`, `gix-object`, `gix-revwalk`, `gix-zlib`,
`gix-validate` — not the `gix` crate, whose `Repository` this design avoids
(§6.3). `gix-transport` 0.62.0 asks for `reqwest 0.13.4`, the line the workspace
already locks (0.13.5), with `http2` (`h2 0.4`, so the `h2 < 0.4` ban is not
hit); its `rust-tls` feature enables reqwest's `rustls`, which is
`__rustls-aws-lc-rs` in reqwest 0.13.5 — the workspace's provider, so no second
one enters. The local advisory database names gix crates in RUSTSEC-2023-0064
and 2024-0335 (`gix-transport`), 2025-0021 (`gix-features`), 2025-0140
(`gix-date`) and 2024-0351 (`gix-ref`), and RUSTSEC-2024-0355, 0367 and 0371
(`gix-path`, a dependency of both `gix-pack` and `gix-transport`); the versions
pinned are past every fix, and the set pinned is the one in `Cargo.lock` at
phase 1, at least `gix-pack` 0.77.0, `gix-protocol` 0.68.0, `gix-transport`
0.62.0, and the set is one release train (§5.2 cites `gix-pack` 0.78.0; §14 q3
and q8 were read in 0.77.0 and 0.28.1 and are re-read on the pinned versions in
phase 1). Before phase 2 lands, `cargo deny check` and `task security` run on
the branch, and the number of crates the gix tree adds is recorded in the
revision section added at landing. The `git` binary is a dependency of the CI
runner (conformance tests, heavy suite), never of the image.

## 9. Data and privacy

Mirrors hold the repositories' content, including commit author names and
e-mail addresses, as every clone does; they are public repositories, or
private ones the operator listed. The instance adds no datum about its own
users beyond the existing access-log row. A repository removed from `repos`
stops being served at once; the git sweep deletes its storage after
`removed_grace_days` (default 30), so an accidental edit does not drop a
mirror an air-gapped site still needs (§14 q12).

## 10. Operability

### 10.1 Observability

- `batlehub_git_requests_total{registry, command="ls-refs|fetch|v0", result}`
- `batlehub_git_mirror_refresh_total{registry,
  result="fresh|updated|stale|failed|too_large"}`
- `batlehub_git_pack_bytes_total{registry}` and
  `batlehub_git_pack_generation_seconds`
- `batlehub_git_pack_queue_depth` (gauge)
- `batlehub_git_mirror_bytes{registry}` (gauge, the head rows' `pack_bytes`, written with
  each generation;
  separate from the per-registry artifact gauges, whose meaning does not
  change, and not counted by `max_size_bytes` eviction)
- `batlehub_git_budget_bytes_in_use` (gauge)

### 10.2 Failure modes

| Failure | What clients see | What the operator sees |
| --- | --- | --- |
| Forge down, snapshot held | clones succeed, at the snapshot | `refresh_total{result="stale"}`, access-log `stale` |
| Forge down, nothing held | `fatal: remote error: upstream unreachable …` | `refresh_total{result="failed"}` |
| Repository grows past `max_repo_bytes` | clones served from the last snapshot, `stale`; `fatal: remote error: … exceeds max_repo_bytes` only when none is held | `too_large`, the `git.too-large` warning on the console's registry view |
| Byte budget full | the fetch waits, then `fatal: remote error: server busy, retry` past the queue bound | `pack_queue_depth` at its bound |
| Pack queue full | `fatal: remote error: server busy, retry` | `pack_queue_depth` at its bound |
| First clone of a large repository | nothing until the mirror fetch ends; an ingress idle timeout (often 60 s) turns the wait into a `504` | the refresh in progress; the warm path (§14 q19) avoids it |
| Storage down or slow while serving | `fatal: remote error: storage unavailable, retry`, after a per-read timeout | the storage error counters; no partial pack is ever sent, the reads all finish before the first pack byte |
| A pack the snapshot lists is missing | served from the newest generation along `previous` whose packs are present; a connected instance also refreshes, ignoring the TTL | an `ERROR` log naming the key; the sweep's rule (§5.4) keeps it from happening outside a restore |
| The holder of a first clone's lease dies | if the lease expires (30 s after its last heartbeat) inside the waiter's 120 s, the waiter starts the refresh task itself; otherwise `ERR … being fetched, retry` | the lease reaped; one more upstream request |
| Postgres down | every clone fails with `fatal: remote error: storage unavailable, retry`: the head is a Postgres row, and grants are read there too | the instance's existing database alerts |
| Forge down, a refresh backing off | clones answered at once from the snapshot held, marked `stale` | `last_error` on the head, `refresh_total{result="failed"}` once per backoff step |

### 10.3 Performance and capacity

- A clone costs one pack generation; for the repositories of §2 item 4 (3–11 MB)
  it is bounded by reading and copying already-deltified entries. §6.9 case 4
  records the throughput and the size ratio against `github.com`, and the
  numbers land in the revision section added at landing. With no local cache
  (§14 q6) every fetch first reads its packs from storage; case 4 records that
  share of the time too.
- A large repository (linux.git is several GB) is what `max_repo_bytes` and
  the per-process semaphore exist for; it is not a design target.

---

## 11. Alternatives considered

| Alternative | Why rejected |
| --- | --- |
| A pass-through relay of `info/refs` and `git-upload-pack` to the forge | Caches nothing (packs are negotiated per client), so motivation 4 is unmet, and an air-gapped instance has no forge to relay to, so motivation 1 is unmet (R1). |
| `git upload-pack` in a sidecar or the worker image, over a bare repository on a volume | A second deployable, a `git` binary and its CVE stream in an image, and a volume per replica: the volume the operator refused in q6, and a runtime the image does not carry today (R2). |
| `git-internal` 0.10.4 extended in place | v0 only, no shallow and no `multi_ack_detailed` (§5.2): the three things cargo and mise need would be written anyway, in a crate the project does not steer. |
| A fork of `gix-protocol` with a server side | A rebase on every gix release, for a crate gix's maintainer asked to keep outside (q2). |
| An `emptyDir` (or PVC) cache of packs per replica | The draft's design. Rejected by the operator (q6): storage stays the only copy and nothing is provisioned, at the cost of a storage read per pack per fetch and memory bounded by q9. |
| Offset reads guided by the `.idx` through `retrieve_from` | One storage round trip per object, thousands per clone; `retrieve_from` reads a suffix, not a range, and its default implementation reads and discards the prefix (`backend.rs`). |
| A new `type = "git"` kind instead of a facet | Duplicates the forge's host, credential, allowlist grammar and tag coordinate, and costs the six kind gates for nothing the forge registries cannot hold (R4); kept for non-forge hosts (q1). |
| Do nothing; document `GIT_*` egress rules | Leaves motivations 1 and 2 as they are: compiled ruby stays unsupported air-gapped, and the egress rule keeps `github.com` open. |

---

## 12. Rollout and compatibility

- **Default**: no effect until a forge registry sets `[registries.git]
  enabled = true`; every git path answers the registry's `404` as today.
- **Configuration**: a new optional table; `CURRENT_CONFIG_VERSION` does not
  move. `max_repo_bytes` above half the budget is a hard error (§4.3), so an
  operator who copies a large value from an older draft learns it at start.
- **Migration**: one, the head row of q11. The reverse is a comment in the
  migration, as the project keeps no down files.
- **Bundles**: git mirrors travel in their own bundle, built by `batlehub-cli
  git export` (q23); upgrade the disconnected instance before carrying one.
  The artifact bundle of `mise export` is unchanged.
- **Prerequisites**: the memory limit of §6.8 and q22; an ingress idle timeout
  long enough for a first clone, or the warm path of q19; the egress rule of
  §2 item 2 closed to workstations once clients are moved, knowing it ends
  every clone outside `repos` (§4.4).
- **Clients**: one `insteadOf` per workstation or CI image (q20); removing it
  sends the next fetch straight to the forge, which is the rollback on the
  client side.
- **Rollback**: `RegistryConfig` has no `deny_unknown_fields`
  (`schema/registry.rs`), so an older binary ignores `[registries.git]` and
  starts; the `git/` keys and the head rows stay, unreferenced, until the
  upgrade comes back or the operator deletes the prefix. An older importer
  refuses a bundle that carries `git-mirror` entries by its version (q13).
- **Backup**: storage and the database together (the head row is in
  Postgres, the packs in storage); restoring one older than the other
  either names packs that are gone (served from the newest generation along
  `previous` whose packs are all present, `ERR` only when none is, §10.2)
  or leaves packs no head names (reclaimed by q12's sweep).

---

## 13. Test plan

- **Unit** (`crates/git-serve`): every parser bound of §6.1 at and past its
  limit; v2 `ls-refs` and `fetch` argument parsing; v0 `multi_ack_detailed`
  rounds; the haves' closure subtracted from the wants; `deepen` at 1, at
  the bound, and out of range; a want not reachable from the refs.
- **Conformance** (`crates/git-serve`, real `git` as a dev dependency): clone,
  shallow clone and incremental fetch, v2 and v0, against the crate over a
  pipe; the pack `git index-pack --strict` accepts.
- **Fuzz** (`fuzz/fuzz_targets/`): `fuzz_git_v2_request`, `fuzz_git_pkt_lines`,
  `fuzz_git_v0_negotiation` (phase 3), and a pack-input target seeded with the zip-bomb
  blob of q10; `task fuzz:check` in every PR.
- **Unit** (`crates/adapters/src/git/`): a bundle written without
  `?git=true` byte-identical to today's version-1 bundle, and a recorded
  version-1 bundle importing; the layout keys through
  `ensure_safe_key`; a snapshot naming a pack outside its prefix refused; the
  head never moving backwards (q11); the sweep's grace (q12); routing of
  `git/{registry}/` keys beside `routes_by_registry_assignment` (q13).
- **Integration** (`crates/web/tests/git.rs`, new, against an in-memory
  mirror): every row of §4.2's route table; the order of checks with an
  anonymous caller (`401` + challenge), an authenticated non-reader (`403`),
  a repository outside `repos` (`ERR`, and the mirror's `refresh` never
  called); a cold `POST`; a want on a blocked tag; a namespace grant that
  does not cover the repository (q16); `RBenv/Ruby-Build` keyed as
  `rbenv/ruby-build` (q17); the GitLab `/-/` path not read as a repository;
  a git path with `[git]` off answering `no_route`'s `404`; a want valid
  only in the previous generation accepted (q18); a waiter with no snapshot
  answering `ERR … being fetched` after its bound (q19); the warm route's
  `202`, its job report and a non-admin refused (q19); `RegistryInfo`'s git
  fields, `repos` withheld from a non-reader (q20); gzip bodies at and past
  both bounds, and a `deflate` body refused `415`; a ref name with a newline
  refused at snapshot read.
- **Unit** (`crates/adapters/src/git/head.rs`, against Postgres): the head
  statement refused when the lease expired between the heartbeat and the
  update, when the expected generation moved, and when another fill id holds
  the lease (q11); the sweep never deleting the head's packs however old,
  deleting a superseded generation's only after its grace (q12).
- **Unit** (`crates/core/src/services/bundle.rs`): a version-1 manifest with
  a `git-mirror` entry refused, a version-2 one accepted, the future-version
  test at `BUNDLE_VERSION_GIT + 1`; import of a snapshot whose dates and
  sizes lie, recomputed from the packs; a sweep during an import leaving the
  imported packs.
- **Unit** (`crates/adapters/src/git/`): a comb-shaped pack (a long chain of
  near-identical large objects) refused before inflation; a repository over
  the object cap refused; the head statement under a `memory` `[cache]`
  still moving (the lease is Postgres); grants on a mixed-case path
  evaluated on the lowercased name.
- **CLI** (`cli/tests/`): `git warm` nominal, glob skipped, unlisted
  repository, no `[git]` facet; `setup apply --only git`, `status`, `remove`,
  `env` appending to an existing `GIT_CONFIG_COUNT`.
  `air_gap.rs` gains the `git-mirror` round trip and the older-version
  refusal.
- **Heavy** (`tests/heavy/git.sh`): §6.9.
- **Existing suites** that must pass unchanged: RFC 0019's forge route tests
  (no route shadowed), `authz_matrix.rs` (its inventories gain the routes),
  `openapi_contract.rs`, `profile_route_coverage.rs`,
  `registry_kind_coverage.rs` (one `claimed` entry), and the config schema
  drift check after `task docs:config-schema`.

---

## 14. Decisions and open questions

### Resolved

| # | Question | Decision |
| --- | --- | --- |
| R1 | Pass-through relay or mirror? | **Mirror.** A relay caches nothing and cannot serve an air-gapped site, which is motivation 1; packs are negotiated per client, so a mirror is the only cache git allows. (Author, 2026-12-08.) |
| R2 | Where does `upload-pack` run? | **In the server process, without a `git` binary**: gitoxide primitives plus an in-tree server half, extended upstream where possible. A sidecar or the worker image would add a deployable and a runtime for one protocol. (Author, 2026-12-08.) |
| R3 | SSH, push, LFS, partial clone? | **Out of this RFC, not refused**: each is a later RFC, and this one must not foreclose them. (Author, 2026-12-08.) |
| R4 | A new `git` kind, or a facet of the forge kinds? | **A facet, `[registries.git]`.** The forge registries already own the host, the credential, the allowlist grammar, the tag coordinate and the moved-ref record; one `insteadOf` per forge covers releases and clones alike. Non-forge hosts are q1. (Author, 2026-12-08.) |
| R5 | Does an empty `repos` mean any repository? | **No: an error.** Unlike `raw`, each entry costs a mirror and a fetch; `"*/*"` stays possible, written down and warned. (Author, 2026-12-08.) |
| R6 | Prune objects after a force-push? | **Never, in this RFC.** A commit already served stays servable through any ref still advertised; reclaiming space is q12's sweep. (Author, 2026-12-08.) |
| R7 | Shallow in the first version? | **Yes, `deepen <n>` only.** mise's git-CLI path clones `--depth 1` (`crates/mise-util/src/git.rs`); a server without shallow would fail it. (Author, 2026-12-08.) |
| q1 | Non-forge git hosts? | **A later RFC**, a `type = "git"` kind with an explicit `remote` and `repos` as paths, once a client in the estate needs one: ruby-build, pyenv and the asdf plugins all live on GitHub. (Author, 2026-12-11.) |
| q2 | Upstream strategy for the server half? | **In-tree `crates/git-serve`, offered to gitoxide piece by piece**; no fork of `gix-protocol`, which would cost a rebase on every gix release. (Author, 2026-12-11.) |
| q3 | Does `gix-pack` emit `ofs-delta`? | **Yes, always, for a base in the same pack.** Read in `gix-pack` 0.77.0, `data/output/entry/mod.rs`: `Kind::DeltaRef` is written as `Header::OfsDelta`; `Kind::DeltaOid` (a `RefDelta`) only for a base outside the pack, which happens only when `allow_thin_pack` is set; an input `RefDelta` is re-encoded as a base object. So `ofs-delta` is advertised in v0, and a v0 request that does not ask for it answers `ERR` rather than a pack it cannot read; every git since 1.4 asks. (Read from source, 2026-12-11.) |
| q4 | Refuse a fetch whose commit has a quarantined verdict? | **Yes, by commit SHA, in a later phase** (§15 phase 6): RFC 0019 §4.2 already keys the verdict on the commit, and without it a clone reaches what the tarball route refuses. (Author, 2026-12-11.) |
| q5 | `deepen-since`, `deepen-not`, `deepen-relative`? | **`ERR` until a client of §2 sends one**; they need date and ref walks no client here exercises. (Author, 2026-12-11.) |
| q6 | The local cache volume? | **No local cache at all**, against the draft's `emptyDir`: every request reads its packs from storage into memory (`from_data`, §5.4), and a refresh indexes in memory. Slower per fetch, but storage stays the only copy and a replica has no volume to provision or warm. The cost moves to memory, bounded by `max_repo_bytes` and the §6.6 byte budget. (Author, 2026-12-11.) |
| q7 | Pack consolidation and retention? | **50 packs, consolidated whenever a repository holds more** (amended by the second review: in the background under the lease, not by the refresh that crosses it, so a repository past 50 with nothing new upstream is still consolidated); ~~a repository removed from `repos` leaves storage through RFC 0016's retention~~ (superseded by q12), not at once, so an accidental config edit does not drop a mirror an air-gapped site still needs. With no cache (q6), consolidation now also saves a storage read per pack on every fetch. (Author, 2026-12-11.) **The retention half was reopened as q12**: the last review found that RFC 0016's retention deletes only locally published versions (`services/retention/mod.rs`) and never sees a `git/` key. |
| q8 | Is `gix-hash`'s SHA-1 collision-detecting? | **Yes, with no feature to choose.** `gix-hash` 0.28.1: `sha1 = ["dep:sha1dc"]` is the only SHA-1 backend, and `hasher.rs` returns a `Corruption` error on a detected collision. (Read from source, 2026-12-11.) |
| q9 | The memory budget? | **`[server.git] memory_budget_bytes`, default 256 MiB, restart-only, inside the chart's default 512Mi (q22), charged by every path that opens or buffers a pack** — serving, v0 rounds, the wants walk, the refresh buffer and index, thin-pack completion, consolidation, bundle import — for its packs, indexes, per-object bookkeeping and delta depth (q25); `max_repo_bytes` default 120 MiB, validated so that `2 × max_repo_bytes + 16 MiB` fits the budget; each tag's date and peeled commit and each pack's size are stored in the snapshot at refresh (recomputed on import). First draft: 2 GiB and 1 GiB, above the chart's limit. (Author, 2026-12-11; amended by the second and third reviews.) |
| q10 | What bounds inflation? | **A 16 MiB cap per object** (`with_alloc_limit_bytes`, which caps each single allocation, applied to every `data::File` and to `write_data_iter_to_stream`), **delta resolution on one thread, delta depth and object count charged before inflation (q25), at most 100 000 refs and a 16 MiB snapshot**; §6.9 case 16 and a fuzz seed. First draft: the cap at `max_repo_bytes`, which let one object and a second thread pass the budget. (Author, 2026-12-11; amended by the second and third reviews.) |
| q11 | Where does the mirror's head live? | **A Postgres row** (`generation`, `fetched_at`, `last_attempt`, `last_error`), with generation and publishing rows beside it, **moved by one compare-and-set statement on the expected generation that also requires the writer's `fill_leases` row unexpired**; the lease is always `PgFillLeases`, whatever `[cache]` says; generation numbers come from a Postgres sequence and snapshots are written with `store_new`; a refresh that found nothing new writes no generation; a failed one backs off; import takes the lease like a refresh. First draft: a `current` storage object, which the port cannot write conditionally. (Author, 2026-12-11; amended by the second and third reviews.) |
| q12 | How is space reclaimed? | **A git sweep, elected through an advisory lock, never deleting what the head or its `previous` lists, a generation superseded less than 1 h ago (from `superseded_at`), or a pack recorded as publishing under a live lease; a repository dropped from `repos` after `removed_grace_days` (default 30)**. Git bytes are a separate gauge; the artifact gauges and `max_size_bytes` eviction do not count them. Replaces q7's retention half (RFC 0016 retention never sees a `git/` key). First draft's grace-only rule would have deleted any repository unchanged for an hour. (Author, 2026-12-11; amended by the second and third reviews.) |
| q13 | Storage routing and the bundle format? | **`git/{registry}/` routed like `artifact:`; `BundleEntry` gains `kind` (default artifact, not serialised); a `git-mirror` entry requires a version-2 manifest (`BUNDLE_VERSION_GIT`) and `validate` reads up to it, while `BUNDLE_VERSION` stays 1 for `mise export`**; import goes through the port, under the lease, checks keys, re-indexes, recomputes dates and sizes, and writes packs, snapshot, head in that order, never backwards. (Author, 2026-12-11; amended by the second and third reviews.) |
| q14 | How is a thin refresh pack completed? (`gix_protocol` always asks `thin-pack`) | **In memory, with `gix_pack::data::input::LookupRefDeltaObjectsIter` over the snapshot's packs**, charged to the budget. Rejected: hand-driven fetch rounds without `thin-pack`, more protocol code to own. (Author, 2026-12-11, after the last review.) |
| q15 | Redirects on the mirror fetch? (gix-transport follows the first, credential included) | **None followed**: `FollowRedirects::None`; a `3xx` fails the refresh with a fixed `ERR` naming the move (*rename it in `repos`*); §6.9 case 15. Rejected: same-host redirects, a per-hop host check the transport has no hook for. (Author, 2026-12-11, after the last review.) Amended by the second review (2026-12-11): **no `is_blocked_ip` on `remote`**: `ssrf.rs` keeps the public-only resolver off clients that talk to the configured upstream, because a private forge is a legitimate deployment; the registry's proxy and CA apply through `configure_client`; the redirect `ERR` is a fixed text that never quotes `Location`. |
| q16 | Grants per repository? | **Per repository**: evaluated with `PackageId { registry, name: "{repo}" }` through the download funnel, so namespace grants and team visibility apply; a case in `authz.sh live:git`. (Author, 2026-12-11, after the last review.) |
| q17 | Case in repository paths? | **Lowercased on all three forges** before the glob, the storage key and the lease. Rejected: refusing non-canonical case, which breaks URLs copied from the forge. (Author, 2026-12-11, after the last review.) |
| q18 | A `want` across a refresh? | **Checked against the filtered refs of the current generation and of its `previous`**; objects are never pruned (R6), so both are servable. (Author, 2026-12-11, after the last review.) |
| q19 | The first clone and the warm path? | **A waiter with no snapshot follows the lease for up to 120 s, then answers `ERR mirror of {repo} is being fetched, retry`; an admin endpoint and CLI command fill a registry's mirrors ahead of time** (and before a bundle export); §10.2 and the helm comment name the ingress timeout. Rejected: warming every repository at boot, upstream traffic on every restart. (Author, 2026-12-11, after the last review.) Amended by the second review (2026-12-11): the warm route is `/api/v1/admin/registries/{registry}/git/warm`, answers `202` and runs as a background job; it takes explicit repository names, since a glob entry cannot be warmed by itself; a waiter whose holder dies takes the lease over within the same 120 s. |
| q20 | The client lines, and where they are shown? | **One `insteadOf` per `repos` entry** (the exact URL, or the owner prefix for `owner/*`), a global rule only for `"*/*"`; `RegistryInfo` exposes the registry's git `enabled` and `repos`; a `github` Setup Guide entry; the lines printed by `batlehub-cli setup` beside the other client setups, credential lines only when the registry is not anonymous-readable, a CI form (`GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_n`), and the GitLab and Forgejo hosts. Rejected: one global rule per forge, which refuses every clone outside `repos` that works today. (Author, 2026-12-11, after the last review.) Amended by the second review (2026-12-11): each rule carries an identity `pushInsteadOf`; `repos` is shown to callers who can read the registry; the prefix limits (over-match, leading globs, case) are stated in `use/git.md`. |
| q21 | The per-object inflation cap? | **16 MiB, with delta resolution on one thread**; the budget is charged packs plus 16 MiB per resolving thread, and refreshes run under their own cap of 2 per process. A repository with a larger object is `too_large`; none of §2's comes near. Rejected: 64 MiB (two concurrent fetches fill the budget), and a per-registry key (one more thing to size). (Author, 2026-12-11, after the second review.) |
| q22 | The chart's memory limit? | **The 256 MiB budget fits inside the default `512Mi`**, which does not change; the `values.yaml` comment says to raise it to the budget plus about 384 Mi for sustained git traffic; the soak arm runs as its own scenario. Rejected: raising the default to 768Mi for every install, git or not. (Author, 2026-12-11, after the second review.) |
| q23 | How do mirrors travel to an air-gapped site? | **In their own bundle**: `GET /api/v1/admin/registries/{registry}/git/export` streams the mirrors unsigned, and `batlehub-cli git export --sign-key` writes the signed version-2 bundle; the `mise export` bundle is unchanged, so an older instance keeps importing it. The disconnected side is upgraded first. Rejected: a `?git=true` on an export the server does not have (bundles are built by the client), and a `git` field in the mise plan with a raw object route, more surface. (Author, 2026-12-11, after the second and third reviews.) |
| q24 | Guarding globs? | **A failed first fetch is remembered for `branch_ttl_secs`; at most 20 never-mirrored repositories are fetched per registry per hour; the `git.glob-private-exposure` warning** when a glob, an upstream credential and anonymous read meet. Rejected: refusing globs on anonymous registries, which breaks the `asdf-vm/*` case motivation 1 is about. (Author, 2026-12-11, after the second review.) |
| q25 | What bounds delta resolution? | **Delta depth and object count, read from the index before anything inflates**: gix-pack keeps every resolved base alive while it has children, so a comb of near-identical 16 MiB objects reaches gigabytes from a few KiB; depth × 16 MiB and about 128 bytes an object are charged to the budget, and a repository over 2 000 000 objects is `too_large`. (Author, 2026-12-11, after the third review.) |
| q26 | The gap between phase 2 and phase 4? | **Refused by configuration**: until phase 4 lands, `[git] enabled` beside a block list, an age gate, `tag_moved = "deny"` or `mutable_refs = "deny"` is a validation error, so no release clones what its tarball route refuses. Rejected: merging phases 2 and 4 into one larger change. (Author, 2026-12-11, after the third review.) |

### Still open

None.

---

## 15. Implementation phases

| Phase | Content |
| --- | --- |
| 1 | `crates/git-serve`: v2 advertisement, `ls-refs`, `fetch` without shallow, over any `gix_pack::Find` (the tests read packs from a bare repository they build); conformance tests against real git; the two protocol fuzz targets (the pack-input target needs adapters and lands in phase 2). No route; useful alone as the piece offered upstream (q2). |
| 2 | Mirror and routes: `GitConfig`, `GixMirror` with its storage layout, head, generation and publishing rows (a `mig!` migration), lease, heartbeat and backoff, the memory budget and inflation bounds, redirects refused, the glob guards, the refresh cap, the q26 validation, delta-depth and object-count charges, `handlers/proxy/git.rs`, auth, per-repository grants and allowlist, `ERR` refusals, metrics, consolidation and the git sweep; `authz_matrix` inventories, `task docs:config-schema`, the pack-input fuzz target, `perf/profile_routes.txt` (the three git paths, receive-pack included, marked `skip: no arm yet` until phase 5), `dump-spec` + `ui:generate`; `tests/heavy/git.sh` cases 1, 2, 4, 5, 7, 8, 10, 12, 14 (its first half), 15, 16. The first phase a user can use. |
| 3 | Shallow (`deepen`) and protocol v0 (`multi_ack_detailed`, stateless rounds): cases 3, 9, 13 — cargo and mise's git-CLI path start working here. |
| 4 | Policy on the advertisement: blocked and age-gated tags, `mutable_refs = "deny"`, moved refs recorded; case 6 and the second half of case 14, lifting the q26 validation, `authz.sh live:git`, `closed_world.sh git` with its `claimed` entry in `registry_kind_coverage.rs`. |
| 5 | Air gap and operations: the git export route and `batlehub-cli git export`, the `git-mirror` entry, `BUNDLE_VERSION_GIT` and the widened `validate`, `frozen`, `serve_stale`, the warm route and job with its `authz_matrix` rows, `perf/profile_routes.txt` line, `dump-spec` + `ui:generate` and `cli/tests` cases, the helm memory note, the Setup Guide and the CLI lines, docs; cases 11, 17 and 18, `airgap.sh git`, the soak arm with its mock-upstream git server. |
| 6 | Quarantine on the fetch (§14 q4): a `want` whose commit has a quarantined RFC 0018 verdict answers `ERR`, and the tag naming it leaves the advertisement; a `quarantine.sh` arm. |

Phase 2 needs 1; 3, 4, 5 and 6 need 2 (phase 3's cases run through the
routes and the suite phase 2 adds). Phase 4 lifts the validation of §14 q26.

## 16. Implementation notes

Where the build differs from the text above, phase by phase. Sections 4–15
are left as accepted; these notes win where they disagree.

### 16.1 Phase 1: `crates/git-serve`

- **Dependencies**: `gix-pack` 0.78 (`generate`, `sha1`), `gix-packetline`,
  `gix-hash`, `gix-object`, plus `gix-parallel`, `gix-utils` and `gix-error`,
  which `generate` needs. The ancestry walks are plain parent loops, so
  neither `gix-revwalk` nor `gix-zlib` is a dependency. gitoxide is on
  `parking_lot` 0.13 while crossterm and sqlx still hold 0.12: four `skip`
  entries in `deny.toml` name the holders.
- **The object source is `gix_pack::Find` alone**, not also
  `gix_object::Find`.
- **No thin pack is produced**, even when asked: gix-pack's thin mode deltas
  against any base outside the pack, not only one the client holds. A delta
  whose base is not in the pack is sent whole.
- **`ofs-delta` is required in v2 as in v0** (gix-pack writes only offset
  deltas).
- **The haves' subtraction is not exact at the edge**: gix-pack's
  tree-diff mode re-sends the parent commit and root tree each diff is taken
  against — correct, slightly redundant.
- **The pack is counted before its first byte**, then streamed.
- **A tag of a tree or blob is served** (linux's `v2.6.11-tree`): the tags,
  then the tree's whole contents or the blob, in a count pass of their own;
  neither depth nor haves apply to them, having no commit. A tag chain deeper
  than 16 is refused.
- **`ls-refs=unborn`** is advertised and the `unborn` argument accepted. A
  `HEAD` naming a branch the snapshot does not hold (an empty repository, or a
  default branch `[git] refs` leaves out) is `unborn HEAD symref-target:…`,
  sent as git sends it, only to a client that asked for both `unborn` and
  `symrefs`; v0 has no way to say it and lists no `HEAD`. A `HEAD` whose branch
  is held or filtered out is not advertised at all. The upstream's own
  `unborn HEAD` is kept as the snapshot's `head`.
- The second fuzz target of phase 1 is `fuzz_git_pkt_lines`;
  `fuzz_git_v0_negotiation` came with phase 3.

### 16.2 Phase 2: mirror, routes, guards

- **Layout**: `git/{registry}/{repo}/-/packs/…` and `…/-/refs/{gen}.json` —
  the `-` segment keeps GitLab's `a/b/packs` out of `a/b`'s prefix. A
  snapshot stores pack checksums only, with a `format`, the registry and the
  repository, so "a pack outside its prefix" cannot be written.
- **Migrations** 079 (head, generations, publishing rows) and 080
  (`first_attempt`, for the hourly quota).
- **gix-protocol 0.69 / gix-transport 0.63**, the train that matches
  gix-pack 0.78, not 0.68 / 0.62; `gix-url` is a direct dependency.
- **Redirects** (q15): `FollowRedirects::None` hands the 3xx back unfollowed
  and the fetch fails with a misleading error, so the mirror sets `All` and
  always installs a `configure_request` hook; gix-transport then answers any
  redirect with an error inside reqwest's redirect policy, before the next
  request is sent. Case 15 proves the token never reaches the target.
- **Delta charge** (q25): `depth × 16 MiB` would refuse ordinary
  repositories, so each chain is charged its real decoded sizes, capped at
  16 MiB an object.
- **Budget** is try-acquire: a full budget answers `Busy` at once rather than
  waiting.
- **Backoff** is the time since the last success, clamped between
  `branch_ttl_secs` and one hour (the head row has no failure count).
  `branch_ttl_secs` has a 10-second floor.
- **Consolidation** runs as a background task, in two passes (count, then
  stream to storage), inside the validated `2 × max_repo_bytes + 16 MiB`.
- **Glob guards** (q24): the 20 new mirrors an hour count every
  never-mirrored repository, not only glob matches; the negative cache is the
  head row's backoff. A refusal is `RateLimited`, not counted in
  `refresh_total`.
- **A bearer goes as Basic to GitHub and GitLab**: their git endpoints answer
  `401` to `Authorization: Bearer`, so a `github` registry's token is sent as
  `x-access-token:<token>` and a `gitlab` one's as `oauth2:<token>`; Forgejo
  keeps the bearer. Found by the closed-world `git` phase on CI.
- **Grants**: the verb is `source:read`, as for the tarball route a clone
  duplicates, not `releases:read`.
- **Routes** are registered last in each forge scope; no forge route matches
  `…/info/refs` or `…/git-*-pack`, and none can shadow them.
- **Metrics**: `command="info-refs"` for the GET; results `ok`, `refused`,
  `denied`. Git routes also emit `batlehub_requests_total`. The mirror-bytes
  gauge is set by the sweep leader, every 15 minutes.
- **`ERR` texts** carry the validated, lowercased repository path. A missing
  pack falls back once to the previous generation.
- **Waiters** (q19): 10 s with a snapshot held, 120 s for a first clone,
  retrying the lease once a second.
- **Defects the tests found**: a refresh that found nothing new did not move
  the cap; consolidation ran inline under a refresh slot and could deadlock;
  consolidation held three times the repository.

### 16.3 Phase 3: shallow and v0

- **"32 v0 rounds"** is per request body: a stateless server cannot count the
  POSTs of one negotiation, and git sends one round per POST.
- **A v0 client must ask for `multi_ack_detailed` and `side-band-64k`**, as
  well as `ofs-delta`; git refuses stateless-rpc without the first anyway.
- **mise** has a third path: with `gix` off it clones through libgit2; the
  git CLI needs `MISE_GIX=false` and `MISE_LIBGIT2=false`.
- **cargo** shows an allowlist `ERR` as "spurious network error" and retries
  three times; its libgit2 fetcher ignores the `GIT_CONFIG_*` environment, so
  `CARGO_NET_GIT_FETCH_WITH_CLI=true` is required (`docs/use/git.md`).

### 16.4 Phase 4: policy on the advertisement

- The chain is `authz::evaluate_chain`, which adds the exemptions, not
  `rules::evaluate_rules`.
- **Moves are recorded for tags only**: a branch that advances is RFC 0019's
  `MUTABLE_REF`, not a move.
- **Cost**: one batched ref-table read, one batched block-list query and at
  most one batched write (first request of a generation) per request,
  whatever the tag count (`get_many`, `upsert_many`, `covering_blocks`,
  `rules/batch.rs`). The opt-in per-version gates read once for all tags
  too: `cve_gate` through `list_for_coordinates`, `license_gate` through
  `sbom_facts_for_versions`, the `[security]` verdict through
  `get_many_with_findings` (two statements: verdicts, then their findings),
  and the exemption read on a refused tag through `policy_for_versions`. The
  verdict is taken from the batch only in an evaluate-only judgement, which
  an advertisement is, since a batch is read before any write.
- **Migration 081** lowercases `ref_resolutions.repo`; the git and tarball
  routes now share one moved-tag record.
- The not-our-ref text is `ERR upload-pack: not our ref <sha>`.
- q26 is lifted: `[git]` sits beside a block list, an age gate or
  `tag_moved = "deny"` (the default).

### 16.5 Phase 5: air gap and operations

- **Migration 082** holds the warm jobs.
- `import` takes `max_repo_bytes`, `export` takes the kind; export is not
  charged to the budget.
- **Warm** skips the hourly quota and the failure backoff. Warm and export
  need `SystemWrite`, reading a warm job `SystemRead`.
- `RegistryGitInfo` gained `remote`. The git environment form is printed only
  with `setup … --only git` and never written to `env.sh`.
- `serve_stale` is `[registries.cache] serve_stale`.
- The import half of case 17 lives in `airgap.sh git`.
- **The mirror line and `git.too-large`** are on the console's registry view
  (`/admin/registry/{name}`), read from `GET
  /api/v1/admin/registries/{registry}/git` (`system:read`; `404` with `[git]`
  off, and the page then draws nothing). It answers `entries`, `mirrored`,
  `bytes`, `refreshed_at` and `too_large` (`repo`, `served_from` when a stale
  snapshot is held), counted from the head rows through `GitMirror::heads`. A
  refusal was already persisted as the head's `last_error`, so no migration
  was needed. Only the entries and repositories the caller may clone
  (`source:read`) are counted, as in the Setup Guide.
- `use/git.md` has its French page, `fr/use/git.md`.
- **`db_calls.sh` has a git arm**: `git-info-refs`, `git-ls-refs` and
  `git-fetch` on a forge repository of 20 tags, 3 to 4 statements a request
  once mirrored, whatever the tag count.

### 16.6 Phase 6: quarantine

- One verdict read per request (`list_for_package_any_case`), keyed by commit;
  an unreadable verdict store refuses the request.
- **The hold is on the history, not on the commit alone.** A fetch whose
  pack would carry a held commit (the commits walked down to the cut, less
  the haves' history) is refused with the verdict's `ERR`, so a `want` of a
  descendant is refused as a `want` of the commit is; a held commit below the
  shallow cut, or one the client already has, is not sent and does not
  refuse. The check runs on the commit set the pack is counted from, no
  second walk. A ref, branch or tag, whose history holds a held commit leaves
  the `ls-refs` and v0 advertisements, `HEAD` with its branch; the fetch path
  still accepts its tip as a want, so the refusal names the verdict rather
  than "not our ref".
- The advertisement's ancestry walk is one memoised pass over every ref of
  the snapshot, each commit settled once, run under the generation slot and
  the byte budget a fetch takes (the packs loaded within `MAX_OBJECTS` and
  their per-object charge): a repository past them is refused, never walked
  unbounded. Its answer, the tips that reach a held commit, is kept per
  generation and held set (at most 256 entries), so a request after the first
  loads nothing for it. A repository with no hold pays nothing.
- On a forge with `[security]`, a tag not yet scanned is withheld as
  `SCAN_PENDING`, as its tarball would be.
- The soak's git arm runs in the shared mix, not its own scenario (q22), so
  every perf script that reads the soak config starts the git fixture forge.

