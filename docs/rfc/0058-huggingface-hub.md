---
reference: true
---

# RFC 0058 — Hugging Face Hub registry

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Implemented                                                   |
| Short       | Hugging Face Hub                                              |
| Settles     | How huggingface_hub and transformers pull models and datasets through BatleHub: a huggingface kind that answers HF_ENDPOINT, pins every read to a commit, keeps Xet and the CDN off the client's path, serves files up to the Hub's 500 GB limit (HTTP to 50 GB, the Xet read side above), and hosts a team's own models in local and hybrid mode |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-12-13                                                    |
| Supersedes  | —                                                             |
| Depends on  | RFC 0019 (refs), RFC 0048-bis (the fill), RFC 0047 (`path_allow`), RFC 0051 (allowlists) |
| Risk        | high — §7 (bytes that run code on load, files of tens of GiB, an upstream token shared by every reader) |
| Touches     | `crates/core` (`entities/registry_kind.rs` incl. `speaks_refs()` and `admits_path_allow()`, `ports/registry/client.rs` `fetch_artifact_from`, `services/proxy/fill.rs` resume, ranged joins and `oid`-keyed fills, `services/integrity.rs` git-blob SHA-1, `services/listing_synthesis.rs`, `services/blocking/` the path filter, `services/bundle.rs` the export refusal, `services/security/scan_worker.rs` the byte-scanner cap, `services/transfer_budget.rs` the transfer budget, `services/proxy/cache.rs` the `no-store` cap, `services/proxy/resolve.rs` the bounded introspection read, `services/blocking/mod.rs` `ListingContext`, `ports/` `HuggingfaceRepoStore`, `entities/policy.rs`, `entities/permission.rs` `HuggingfaceRepoClaim`, `services/local_registry/eco_huggingface.rs` through `enforce_publish_policy`, `services/protocols/huggingface/` the Xet read side and the chunk decoder), two migrations (ten `hf_*` tables, §6.3; `postgres.rs`), `crates/config` (`schema/registry.rs`, `schema/allowlist.rs`, `schema/server.rs` (`memory_limit_bytes`, `[limits] no_store_buffer_bytes`), `[worker] scan_max_bytes`, `schema/mod.rs` validation, `schema/warnings.rs` incl. the S3 part-ceiling warning for every kind), `crates/adapters` (`registry/huggingface/` behind `registry-huggingface`, with `xet/` for the upstream reconstruction client; `registry/{guard,fanout,offline}.rs` forwarding `fetch_artifact_from`), two new dependencies in `crates/core`, `lz4_flex` and `blake3` (§8), `crates/web` (`handlers/proxy/huggingface/` read and write routes, upload tokens, `handlers/proxy/common.rs` `Range`, `middleware/auth.rs` the `hf_` refusal, `handlers/front_office/explore/refs.rs`, `lib.rs`, `tests/huggingface.rs`, `tests/local_huggingface_registry.rs` and the kind-coverage tests), `server` (`builders.rs`, `hot_config.rs`, `grants.rs`, `main.rs` the budget and the cgroup limit), `cli` (`registry suggest`, `coverage.rs`), `ui` (`config/registryTypes.ts`, `openapi.json`, `en.json`/`fr.json`), `helm` (two `# --` notes), `perf` (`mock-upstream` protocol, `k6/soak_arms.js`, `profile_routes.txt`), `fuzz` (`fuzz_xet_chunk`, `fuzz_listing_filter.rs` for the `ListingContext` field), `tests/heavy` (`huggingface.sh` new, `closed_world.sh`, `authz.sh` and `config.authz-live.toml`), `.github/workflows/test.yaml`, docs (`registries/huggingface.md` + French twin, `guide/configuration.md`, generated tables and schema, `techdebt/0008`, `techdebt/0009`, `techdebt/0010`), `ROADMAP.md` |

---

## 1. Summary

Teams that run open-weight models pull them from the Hugging Face Hub with
`huggingface_hub`, `transformers` and the `hf` CLI, straight from
`huggingface.co` and its CDN, anonymously or with a personal token. Issue
[#489](https://github.com/batlehub/batlehub/issues/489) asks for what
BatleHub already gives npm, cargo and PyPI: pull once, keep a copy, serve it
inside, decide what gets in. This RFC adds a registry kind, `huggingface`,
in `proxy`, `local` and `hybrid` mode, that a client reaches by setting one variable,
`HF_ENDPOINT`.

The kind does four things the Hub does not do for a team:

- **every read is pinned to a commit.** A branch or tag is resolved once,
  with RFC 0019's ref machinery, and the cache, the audit log and the block
  list key on the 40-hex commit. A file is cached under its content's
  SHA-256, so a 5 GB shard shared by ten revisions is stored once;
- **the bytes stay on the instance's path.** The Hub answers a weight file
  with a redirect to a signed CDN URL and, for any client with `hf_xet`
  installed (the default on x86_64 and arm64), with the address of a Xet
  content store the client then talks to directly. The kind answers the
  metadata itself and either streams the file or, above the client's HTTP
  ceiling, *is* the Xet content store, so no client request leaves the site;
- **files up to the Hub's 500 GB limit are first-class.** The Hub refuses a
  file above 500 GB and recommends 200 GB; a repository reaches 4.8 TiB
  (§5.1). Up to 50 GB, the client's own HTTP ceiling, downloads stream
  through the existing segmented fill, resume against the upstream when the
  link breaks or the signed URL expires, and answer `Range`. Above it, the
  instance serves the Xet read protocol (token, reconstruction, xorb ranges)
  from its own cache, and checks the SHA-256 the client never checks
  (§5.4.2);
- **policy that means something for a model**: allowlists by organisation
  and repository, the licence the model card declares, a refusal of gated
  and private repositories by default, and a refusal of pickle weights and remote code
  on a registry under quarantine.

The kind also **hosts**: in `local` and `hybrid` mode, `hf upload`,
`push_to_hub` and `create_commit` publish a team's own fine-tuned models
here, through the Hub's own write protocol (`preupload`, the git-LFS batch
API, an NDJSON commit), and every commit crosses the shared publish gate:
grants, quota, tombstones, the first-sight hold. In `hybrid`, a repository
created here owns its whole name, and taking a name the Hub also has is a
separate right (§5.7). Publishing needs one client switch,
`HF_HUB_DISABLE_XET=1`, because an installed `hf_xet` uploads through Xet
without asking the server first (§5.6).

Datasets ride the same mechanism behind one switch. Spaces and the Xet
write side are out of scope (§3).

### Before / after

```text
# today — every pull leaves the site, to two hosts the egress rule must allow
$ hf download Qwen/Qwen3-8B
  HEAD https://huggingface.co/Qwen/Qwen3-8B/resolve/main/model-00001-of-00005.safetensors
       → 302 https://us.aws.cdn.hf.co/xet-bridge-us/…?Expires=…&Signature=…
  # with hf_xet installed (the default), the bytes come from
  # https://cas-server.xethub.hf.co instead, with a token the Hub hands out

# with this RFC
[[registries]]
name = "hf"
type = "huggingface"
max_artifact_size_bytes = 500_000_000_000    # required for this kind (§4.3)
[registries.upstream_auth]                    # optional: gated and private repos
type  = "bearer"
token = "${HF_TOKEN}"
[registries.huggingface]
repo_types = ["model", "dataset"]

$ export HF_ENDPOINT=https://hub.example/proxy/hf
$ export HF_TOKEN=$(batlehub-cli auth token)  # the instance's token, not Hugging Face's
$ hf download Qwen/Qwen3-8B
  HEAD /proxy/hf/Qwen/Qwen3-8B/resolve/main/model-00001-of-00005.safetensors
       → 200, X-Repo-Commit: <sha>, X-Linked-Etag: <sha256>, no redirect, no Xet
  GET  /proxy/hf/Qwen/Qwen3-8B/resolve/<sha>/model-00001-of-00005.safetensors
       → 200, streamed from the fill; the second client is a cache hit

# and, on a local or hybrid registry, a team's own model
$ export HF_HUB_DISABLE_XET=1                 # publishing only (§5.6)
$ hf upload acme/support-llama-ft ./out
  POST /proxy/hf/api/repos/create                             → 200
  POST /proxy/hf/api/models/acme/support-llama-ft/preupload/main
  POST /proxy/hf/acme/support-llama-ft.git/info/lfs/objects/batch
  PUT  /proxy/hf/_upload/<part>?token=…                       → segments
  POST /proxy/hf/api/models/acme/support-llama-ft/commit/main → commit 3f9a…
```

```mermaid
flowchart LR
    subgraph T["today"]
        C1["hf / transformers"] -- "HEAD resolve" --> H1["huggingface.co"]
        H1 -- "302 signed URL" --> C1
        C1 -- "GET bytes" --> CDN1["cdn.hf.co"]
        C1 -. "hf_xet: GET chunks" .-> X1["cas-server.xethub.hf.co"]
    end
    subgraph W["with this RFC"]
        C2["hf / transformers<br/>HF_ENDPOINT = instance"] -- "API, HEAD, GET, Range" --> P["huggingface registry<br/>ref → commit, policy,<br/>200 with no Location,<br/>no Xet hints"]:::new
        P -- "tree, paths-info, resolve" --> H2["huggingface.co"]
        P -- "GET, Range resume<br/>(signed URL, followed server-side)" --> CDN2["cdn.hf.co"]
        C2 -- "above 50 GB: Xet token,<br/>reconstruction, xorb ranges" --> P
        P -- "xorb ranges, once" --> X2["cas-server.xethub.hf.co<br/>+ cdn.hf.co"]
        U["hf upload / push_to_hub<br/>HF_HUB_DISABLE_XET=1"] -- "preupload, LFS batch,<br/>token PUTs, NDJSON commit" --> G["shared publish gate<br/>grants, quota, tombstone, hold"]:::new --> P
    end
    classDef new stroke-width:3px
    classDef refused stroke-dasharray:4 4
```

The one request that changes meaning is the `HEAD` on `resolve`: upstream
answers it with a redirect the client follows on its own, and the instance
answers it with a `200` that carries everything the client needs and points
nowhere else. The newly trusted path is the commit: bytes uploaded by a
user become a revision others load, and only after the gate every other
kind's publish crosses.

---

## 2. Motivation

1. **There is no way to keep a model inside.** A CI job that runs
   `from_pretrained("mistralai/…")` pulls several gigabytes from the Hub on
   every cold runner, and an inference fleet pulls the same shards once per
   node. Nothing in BatleHub can hold them: the `generic` kind could mirror
   `/resolve/` paths only with the CDN host allowlisted, would have to
   follow a redirect to a CDN host it does not know, and has no version to
   block (ROADMAP, *Generic file mirror*).
2. **Anonymous pulls from the Hub may stop being possible.** The TRACE Act
   (H.R. 11301, introduced 2026-12-09) would oblige hosts like the Hub to
   verify and register whoever downloads a covered model (#489). Whether or
   not it passes, the Hub already rate-limits anonymous resolves to 3 000 per
   five minutes (`ratelimit-policy: "fixed window";"resolvers";q=3000;w=300`,
   probed 2026-12-13) and adds `x-hf-warning: unauthenticated` to every
   anonymous answer. A team that pulls through one authenticated instance
   spends one identity and one budget, and keeps what it already pulled.
3. **A branch is what everyone pins, and it moves.** `from_pretrained`
   defaults to `main`; a model's `main` is rewritten by its publisher without
   notice. Today nothing records which commit a job actually loaded. RFC 0019
   solved this for forges (resolve once, key on the commit, warn on a
   branch, refuse a moved tag); a model repository is a git repository and
   needs the same.
4. **A model file can run code.** `pytorch_model.bin`, `.pt`, `.pth` and
   `.ckpt` are Python pickles that execute on load; a repository's `.py`
   files run under `trust_remote_code=True`. No scanner here reads either
   (RFC 0018's scanners are `osv`, `trivy`, `postmortem`, `guarddog`,
   `mlab`, `sigstore`, `socket`, `yara`), and today nobody in the estate can
   say "safetensors only".
5. **Gated models carry a licence the user accepted, not the team.** A gated
   repository (Llama, Gemma) is served by the Hub only to an account that
   accepted its terms. An instance holding one operator's token would hand
   those files to everyone behind it unless the kind decides otherwise.
6. **The client is built to bypass a proxy.** Three behaviours of
   `huggingface_hub` 2.7.0 send bytes around any naive proxy (§5.1): a `302`
   to an absolute signed CDN URL, a `307` with a *relative* `Location` that
   drops a path prefix, and Xet, which talks to `cas-server.xethub.hf.co`
   whenever a response or a tree listing names a Xet hash. A `huggingface`
   kind is worth building only if it closes all three.
7. **A fine-tuned model has no home inside.** A team that fine-tunes a base
   model pushes the result to a private Hub repository today, which puts its
   weights, often trained on internal data, on a third party's storage, and
   makes every internal consumer depend on a Hub account. Nothing in BatleHub
   accepts `push_to_hub`; `generic`'s publish (RFC 0025) takes one file under
   a version, not a commit of a tree of files with branches and tags, which
   is what every Hugging Face client reads back.

### 2.P Personas and journeys

Personas from `docs/contributing/personas.md`; none is added.

| Persona | Context | Uses it for | How (client, surface) | Frequency |
| --- | --- | --- | --- | --- |
| P1 Developer | laptop or notebook | load a model, download a snapshot, push a fine-tune | `transformers`, `hf download`, `HF_ENDPOINT`, an instance token in `HF_TOKEN` | daily |
| P2 CI runner | GPU runner, inference node | load the pinned commit, cold every run; push a training job's output | `from_pretrained(…, revision=<sha>)`, `snapshot_download`, `upload_folder` | every job / every node start |
| P3 Operator | deploys the instance | declare the registry, size its storage, set the upstream token | `config.toml`, Helm values, `[registries.cache]` | once, then on disk alerts |
| P4 Namespace admin | owns a team's models | grant reads and publish, pre-warm the models the team uses, claim a name the Hub also has | grants (RFC 0015), `[registries.cache] warm_packages`, `huggingface:repo:claim` | weekly |
| P5 Security officer | decides what may enter | allowlist organisations, licences, refuse pickle and gated | `package_allowlist`, `license_gate`, `[registries.huggingface]` | on each incident |
| P6 Air-gapped consumer | no route out | load models carried across, or published inside | a `local` registry and `hf upload` inside; bundles out of this RFC (§3, §14 q9) | per transfer |
| P7 Upstream registry | `huggingface.co` and its CDN | source of metadata and bytes | §5.1 | every cold read |

**P1 / P2: a cold snapshot**

```mermaid
flowchart LR
    A["hf download org/model"] --> B["GET api/models/…/revision/main<br/>main → sha, refs TTL"]:::new
    B --> C["GET api/models/…/tree/sha<br/>xetHash stripped, pickle and<br/>path_allow filtered"]:::new
    C --> D["HEAD resolve/sha/file<br/>200 from the tree, no upstream call"]:::new
    D --> E["GET resolve/sha/file<br/>fill: upstream → segments → client"]
    E --> F["second client: cache hit"]
    classDef new stroke-width:3px
```

**P1 / P2: push a fine-tune** (local or hybrid registry, `HF_HUB_DISABLE_XET=1`)

```mermaid
flowchart LR
    A["hf upload acme/ft ./out"] --> B["POST api/repos/create<br/>exist_ok"]:::new
    B --> C["POST preupload/main<br/>regular or lfs per file"]:::new
    C --> D["POST acme/ft.git/info/lfs/objects/batch<br/>held blobs: no action"]:::new
    D --> E["PUT _upload/part?token=…<br/>→ segments, sha256 in flight"]:::new
    E --> F{"POST commit/main<br/>publish gate"}:::new
    F -->|refused| X["4xx with the reason<br/>nothing reachable"]:::refused
    F -->|ok| G["commit 3f9a…, main moves<br/>(held SCAN_PENDING under [security])"]
    classDef new stroke-width:3px
    classDef refused stroke-dasharray:4 4
```

**P5: refuse what should not load**

```mermaid
flowchart LR
    A["from_pretrained(…)"] --> R{"allowlist? licence?<br/>gated? pickle?<br/>commit blocked?"}:::new
    R -->|refused| X["403, X-Error-Message<br/>no upstream byte fetched"]:::refused
    R -->|allowed| S["served, commit recorded"]
    classDef new stroke-width:3px
    classDef refused stroke-dasharray:4 4
```

---

## 3. Goals / non-goals

**Goals**

- A `huggingface` registry kind that, in proxy mode, `huggingface_hub` 2.7.0,
  `transformers` 5.27 and the `hf` CLI use through `HF_ENDPOINT` alone, with
  `hf_xet` installed or not, and with no request of the client's leaving
  for another host, except `transformers`' hard-coded
  `safetensors-convert.hf.space` (§5.1), which `HF_ENDPOINT` does not move
  and the site's egress rule refuses.
- Every read resolved to a commit before anything is fetched; branches and
  tags governed by `[registries.refs]` exactly as on a forge.
- Files up to the client's own HTTP ceiling (50 GB) streamed, cached once by
  content, resumed against the upstream, and served with `Range`; files from
  there to the Hub's 500 GB limit served through the Xet read protocol from
  this instance's cache, with the SHA-256 checked before the client can
  finish.
- Allowlists by organisation and repository, a licence gate on the model
  card's licence, gated repositories refused unless allowed, pickle weights
  and repository code refused on a quarantined registry.
- Models, and datasets behind `repo_types`.
- `local` and `hybrid` mode: `create_repo`, `upload_file`, `upload_folder`,
  `create_commit`, `create_branch` and `create_tag` of `huggingface_hub`
  2.7.0 work against the instance, a commit crosses the shared publish gate,
  a published file is read back by the same routes as a proxied one, and an
  upload of tens of gigabytes is streamed to storage, never held in memory.
- Pre-warming a repository at a revision, and serving what is cached when the
  Hub is unreachable.
- Provenance on every cached file: repository, requested revision, resolved
  commit, upstream SHA-256, fetch time, licence.

**Non-goals**

- **Publishing through Xet.** With `hf_xet` installed the client uploads
  through Xet *without asking the server* (`_commit_api.py:_upload_files:395`):
  no hint to strip, so publishing needs `HF_HUB_DISABLE_XET=1` on the
  publishing machine, and the instance's `xet-write-token` refusal says so
  (§5.6). Reads need no switch.
- **Pull requests, discussions, repository settings.** `create_pr=1` is
  refused; review happens in the forge the training code lives in. Deleting
  a repository is the existing admin delete, with RFC 0016's tombstones, not
  `DELETE /api/repos/delete`.
- **Rewriting history.** `super_squash_history` and a branch reset to an
  older commit are refused: a published commit is a version, and a version
  here is never rewritten (RFC 0016).
- **`git clone` of a hosted repository.** A hosted commit's id *is* its git
  commit hash (§5.6 P4), so a proxied and a hosted id are the same kind of
  thing, but no git object is written and no `info/refs` route is added for
  `huggingface`. Serving one through RFC 0056's `git-serve` is a follow-up
  (§14 q11). Proxied repositories are not cloned either: RFC 0056's git
  surface is for the forge kinds and leaves LFS out, so a model cloned with
  git would arrive as pointer files, and the libraries never use git.
- **Xet below the HTTP ceiling, and the Xet write side.** Files up to 50 GB
  keep the HTTP path, whose cache, verification and `Range` already exist
  (§14 q16); publishing through Xet needs the shard and xorb upload protocol
  and a merkle hasher, and the one client variable above is cheaper.
- **Files above 500 GB.** The Hub refuses them; so does this kind.
- **Hosting files above `xet_above_bytes`.** A hosted file has no Xet
  reconstruction to relay, and the client refuses it over HTTP above 50 GB
  (`fd.py:380-385`): the LFS batch of a `local` or `hybrid` registry refuses
  it with the reason (§14 q24). Serving one needs the Xet write side.
- **Spaces, kernels, inference endpoints, the discussions API.** None of them
  is a download a team needs to keep.
- **Other model sources** (Ollama's registry, ModelScope, OCI artifacts).
  Ollama's registry is OCI, and OCI stays *Not planned* (ROADMAP). ModelScope
  is a different protocol and a different RFC when someone asks.
- **Scanning weights.** No scanner here reads safetensors or GGUF, and none
  could usefully read hundreds of GB per file. The defence against a model that runs
  code is a format policy, decided at the edge, not a scan (§5.5).
- **The air gap.** A bundle of a 641 GiB snapshot raises questions of its own
  (transfer media, bundle format limits, per-file entries) that RFC 0008's
  bundle was not sized for. The kind ships with a case in `air_gap.rs`
  proving an export refuses it, declared `AirGap::Case` (§6.7, §14 q9, q28).
- **A filtered `/api/models` search.** `HfApi.list_models` is a discovery
  surface for humans; the instance answers it `404` (§4.4) rather than relay
  a catalogue it cannot police.

---

## 4. User-facing design

### 4.1 Configuration

```toml
[[registries]]
name = "hf"
type = "huggingface"
mode = "hybrid"                              # "proxy" (default), "local" or "hybrid" (§4.2)
upstreams = ["https://huggingface.co"]       # the default when empty
max_artifact_size_bytes = 500_000_000_000    # required (§4.3); the Hub's own per-file limit, from phase 7 (§15)
path_allow = ["**/*.safetensors", "**/*.json", "**/*.txt", "**/*.model",
              "**/*.gguf", "**/*.md", "**/tokenizer*"]   # optional, RFC 0047 glob rules

[registries.upstream_auth]                   # optional
type  = "bearer"
token = "${HF_TOKEN}"                        # a read token of the operator's Hub account

[registries.refs]                            # RFC 0019's table, unchanged
branch_ttl_secs = 60
tag_ttl_secs    = 3600
mutable_refs    = "warn"                     # "deny": only a commit or a tag is served
tag_moved       = "deny"

[registries.huggingface]
repo_types  = ["model"]                      # "model", "dataset"; default ["model"]
gated       = "deny"                         # "deny" (default) | "allow"
private     = "deny"                         # "deny" (default) | "allow"
pickle      = "deny"                         # "deny" | "warn" | "ignore"; absent: §4.2
xet_above_bytes = 50_000_000_000             # files larger than this are served over Xet (§5.4.2)
remote_code = "warn"                         # same vocabulary, for *.py; absent: §4.2

[registries.cache]                           # the existing table
max_size_bytes = 2_000_000_000_000           # LRU cap, 2 TB
idle_days      = 30
warm_packages  = ["Qwen/Qwen3-8B@main", "mistralai/Mistral-7B-v0.3@<sha>"]

[[registries.rules]]
kind     = "package_allowlist"               # RFC 0051, unchanged
packages = ["Qwen/*", "mistralai/*", "datasets/HuggingFaceFW/fineweb"]

[[registries.rules]]
kind  = "license_gate"                       # reads the model card's licence (§5.5)
allow = ["apache-2.0", "mit", "llama3.1"]
block = true
```

- **`[registries.huggingface]` absent** is `repo_types = ["model"]`,
  `gated = "deny"`, `private = "deny"` and the two format actions of §4.2. Every default refuses
  rather than serves, except where refusing would break the common case: a
  repository's `.py` files are warned on, not refused, outside quarantine,
  because `transformers` downloads `configuration_*.py` for many
  architectures without running them unless asked.
- **`gated = "deny"`** refuses every file of a repository the Hub reports
  `gated: "auto"` or `"manual"`, before any upstream request for its bytes.
  `"allow"` serves them with the upstream token, to anyone with a read grant
  on the registry: the operator is redistributing under the terms the token's
  account accepted, and §7.2 says what that means.
- **`private = "deny"`** refuses every file of a repository the Hub reports
  `private: true`, before any upstream request for its bytes. `"allow"`
  serves what the operator's token can read to every read grant on the
  registry, with the `huggingface.private-redistribution` warning; the docs
  recommend a fine-grained token scoped to the repositories meant to be
  served (§14 q31).
- **`upstream_auth` absent** reads anonymously: public repositories only, the
  anonymous rate limit, and the `huggingface.anonymous-upstream` warning
  (§4.3).
- **`path_allow`** is the existing registry field, extended to this kind
  with RFC 0047's semantics (`*` inside one segment, `**` across). Absent
  admits every path. A path it refuses is absent from every listing and
  refused on `resolve`.
- **`warm_packages`** takes `repo@revision`; a bare `repo` means `@main`.
  Warming resolves the revision, lists the tree, and fetches every file the
  listing would serve (after `path_allow`, `pickle`, `gated`), so a warm of a
  GGUF repository without a `path_allow` can be a warm of terabytes (the
  largest of the four probed in §5.1 is 4.8 TiB): §4.3 warns.
- Rights are the existing verbs: `releases:read` for files, `releases:list`
  for the API documents, `releases:publish` to create a repository and push a
  commit to it, `releases:overwrite` to move a branch to a commit that does
  not descend from its head (refused otherwise, §4.2). One new verb,
  `huggingface:repo:claim`, on a hybrid registry only: creating a repository
  whose name the Hub also has (§5.7).
- **The memory limit** is read at startup from the container's cgroup
  (`/sys/fs/cgroup/memory.max`), so each pod, proxy or worker, sees its own,
  with no chart change. `[server] memory_limit_bytes` (new, any instance)
  overrides it, for a process with no cgroup limit. The transfer budget
  (§5.3 L5) and the scan warning (§4.3) are derived from it (§14 q52).
- **`mode`** is `proxy` by default, as on every kind. `local` serves only
  what was published here and never asks the Hub. `hybrid` serves a
  repository from here when it was created here and from the Hub otherwise;
  never a mix inside one repository.

### 4.2 Behaviour rules

**Coordinates.** A file is
`PackageId { name: "<org>/<repo>", version: "<commit>", artifact: Some("<path>") }`;
a dataset's name carries the `datasets/` prefix the URL carries
(`datasets/HuggingFaceFW/fineweb`), so one allowlist reads both. A legacy
name with no organisation (`gpt2`) is canonicalised server-side: upstream
answers `/api/models/gpt2` with a `307` to
`/api/models/openai-community/gpt2`, the instance follows it, and every rule,
grant and cache key sees the canonical name. Because rules see the canonical
name, `gpt2` cannot slip past an allowlist of `openai-community/*` or a block
of it.

**Revisions.** The revision in the URL is percent-decoded once, as the client
encoded it (`quote(revision, safe="")`, `file_download.py:290`), so
`refs%2Fpr%2F1` is the ref `refs/pr/1`. A 40-hex revision is a commit and is
not looked up. Anything else is resolved through `forge_refs::resolve_ref`,
which classifies tag, then branch, records the commit, and applies
`[registries.refs]`: a branch is served with the `MUTABLE_REF` warning (or
refused under `mutable_refs = "deny"`), a tag that moved is refused under
`tag_moved = "deny"`. `refs/pr/N` is a branch for this purpose, and the
uninteresting case is the common one: `main`, a branch, warned on, served.

**What the client is told.** Every `resolve` answer carries
`X-Repo-Commit` (the commit), `X-Linked-Etag` and `ETag` (the LFS SHA-256 in
bare hex, or the git blob SHA-1 for a file stored in git, as upstream does),
`X-Linked-Size`, and RFC 0019's `X-BatleHub-Ref-*` headers. Every warning
of the verdict (`MUTABLE_REF`, `PICKLE_WEIGHTS`, `REMOTE_CODE`) is also sent
as `X-HF-Warning: <code>; <message>`, the header `huggingface_hub` 2.7.0
logs once per topic (`utils/_http.py:1022-1043`), because no client prints
an `X-BatleHub-*` header (§14 q36). It never carries
`Location`, `rel="xet-reconstruction-info"` or `X-Xet-Refresh-Route`. For a
file at or below `xet_above_bytes` it carries no `X-Xet-Hash` and no
`rel="xet-auth"` either, and every JSON document (`revision`, `tree`,
`paths-info`) loses that entry's `xetHash`; for a larger file both stay,
pointing at this instance (§5.4.2). A `tree` page's `Link: rel="next"`
points back at the instance.

**Published repositories (local, hybrid).** A repository exists here once
`POST /api/repos/create` made it, with an initial commit on `main` holding a
`.gitattributes` that marks LFS paths, as the Hub's does (§5.6 P4); its revisions are the commits pushed to it,
each a version in the publish gate's sense, and its branches and tags are
refs this instance stores. A commit names its parent (the head of the branch
it was pushed to, or the client's `parentCommit`), names its tree, stored
directory by directory and shared with every commit that did not change it,
and refers to each file by its SHA-256, so an unchanged
50 GB shard in the next commit costs one database row, not one upload (the
same holds across repositories the publisher can read, §5.6 P1). The
uninteresting cases: a commit with no operation is refused (`400`), a commit
whose `parentCommit` is not the branch head is refused (`412`, the client's
optimistic lock), a push to a branch that does not exist creates it from
`main` (which always has the initial commit) the way the Hub does when `hf upload --revision` names a new branch
(after `create_branch`). A tag is immutable here: once created it never
moves, and its name is spent even after the repository is deleted
(RFC 0016). A branch moves only forward unless `releases:overwrite`.

What is read back is the same as from the Hub, synthesised from the
database: `revision` (with `sha`, `siblings`, `lastModified`, `private`,
`gated: false`, and `cardData` from the YAML front matter of the commit's
`README.md`, so `license_gate` reads `license:` exactly as it reads a Hub
model card), `tree` and `paths-info` (with `oid` the git blob SHA-1 the
instance computed at upload, and `lfs.oid` the SHA-256), and `refs`. The
read routes, the `HEAD` and the `Range` handling are the proxy's own: a
reader cannot tell a hosted repository from a proxied one but by its
`X-BatleHub-Origin: local` header.

**Format actions.** `pickle` governs files whose extension is `.bin`, `.pt`,
`.pth`, `.pkl`, `.pickle`, `.ckpt` or `.joblib`; `remote_code` governs `.py`.
`deny` removes them from every listing and refuses them on `resolve`;
`warn` serves them with a `PICKLE_WEIGHTS` or `REMOTE_CODE` warning on the
verdict and in `X-HF-Warning`; `ignore` says nothing. **Absent, both are `deny` on a registry with
`[registries.security]` and `warn` on any other**, RFC 0019 §11 q2's rule
for raw scripts, for the same reason: opting into a quarantine is opting into
"nothing unscanned that runs is served". `.bin` is matched by extension
alone, which also catches non-pickle binaries; §14 q5 records why that is
accepted. The other side of matching by extension is the gap it
leaves: a pickle under an extension not in the list (`.pt2`, `.model`, a
renamed file) is not governed by `pickle`. An estate that cannot accept that
names what it serves with `path_allow` (`["*.safetensors", "*.json", …]`),
which refuses everything else whatever its bytes.

Format actions apply to publishing too: under `pickle = "deny"` a commit
that adds `pytorch_model.bin` is refused whole, before any upload, at
`preupload`, so a training job learns it at the first request and not after
an hour of upload.

**Refusals.** A refusal is `403` with the reason in `X-Error-Message` and the
JSON body every other kind returns, and **no `X-Error-Code`**. The client
then raises `HfHubHTTPError("403 Forbidden: <message> … Make sure your token
has the correct permissions.")` (`utils/_http.py:885-990`). The codes the
client knows are avoided on purpose: `EntryNotFound` writes a `.no_exist`
marker into the client's cache that outlives the policy
(`file_download.py`), and `GatedRepo` prints the Hub's own *"You must have
access to it and be authenticated"*, which sends the user to the wrong
place. A repository or revision that does not exist upstream keeps
upstream's code (`RepoNotFound`, `RevisionNotFound`) so the client's own
error stays exact. The client's trailing *"Make sure your token has the
correct permissions."* is appended to every `403` and cannot be removed; the
message before it says what was refused.

**A Hugging Face token.** `huggingface_hub` sends whatever token it holds
(`HF_TOKEN`, or the one `hf auth login` stored) to any `HF_ENDPOINT`, so a CI
runner with an `hf_…` secret sends it here. A bearer that starts with `hf_`
is refused `401` with *"this is a Hugging Face token; use this instance's
(`batlehub-cli auth token`)"*, and the refusal does not count towards the IP
ban of rejected credentials, so a fleet behind one address is not banned for
its configuration. Anonymous reads set `HF_HUB_DISABLE_IMPLICIT_TOKEN=1`
(`constants.py:289`).

**The client's own cache.** A `HEAD` that fails with anything but
`RevisionNotFound` or `EntryNotFound` makes the client fall back to its local
cache (`file_download.py:1868-1888`). A file a user already downloaded
before it was blocked keeps loading on that machine. The instance cannot
reach into it; the docs page says so.

**A cold `HEAD`.** The client gives a `HEAD` 10 s (`DEFAULT_ETAG_TIMEOUT`,
`constants.py:37`). On a commit not yet listed, the instance asks
`paths-info` for the one path, applies the path filters to it, and answers;
the commit's tree index fills in the background, one walk per commit
cluster-wide (§5.2, §14 q38, q45).

**When the Hub is down.** Metadata is served stale under the existing
`serve_stale` (default on); a cached file is served from storage with no
upstream call at all, since its key is a commit. A branch that cannot be
re-resolved is served at the last commit it resolved to, with the
`MUTABLE_REF` warning and a new `X-BatleHub-Ref-Stale: true` header.

### 4.3 Validation

`AppConfig::validate()` rejects:

| Condition | Rationale |
| --- | --- |
| `type = "huggingface"`, `mode = "local"`, with `upstreams` or `upstream_auth` | a local registry never asks the Hub; an upstream token configured on it is a secret with no use |
| `type = "huggingface"` with no `max_artifact_size_bytes` | the instance default, 500 MiB, refuses the weights of almost every model on its first byte past the limit; a number this large is a disk decision the operator has to make, not one to inherit silently (§14 q2) |
| `[registries.huggingface]` on any other kind, `[registries.refs]` on a kind that is neither a forge nor `huggingface` | the RFC 0019 class: a silently ignored option looks like a proxy bug |
| `xet_above_bytes` above 50 000 000 000 | a file between it and 50 GB would be offered over HTTP, which the client refuses |
| `max_artifact_size_bytes` above 500 000 000 000 on this kind | the Hub has no such file; a larger number is not a decision |
| `repo_types` empty, or naming anything but `model` and `dataset` | an empty list serves nothing; `space` is a non-goal |
| `[registries.integrity] verify_on_serve = true` on a `huggingface` registry | *registry 'hf': verify_on_serve re-hashes the whole file before its first byte, which outlasts the client's 10 s timeout; the fill's SHA-256 is the check* (§14 q49) |
| a `huggingface` registry whose transfer budget (§5.3 L5) is under 4 permits | *registry 'hf' needs at least &lt;n> MiB of memory limit (found &lt;m>); see the chart's resources note* (§14 q51) |
| a `huggingface` registry with no `[server.signed_urls]` key | the xorb URLs of §5.4.2 are signed with it (§14 q59) |
| `gated`, `private`, `pickle`, `remote_code` outside their vocabularies | a typo must not fall back to the default |
| an upstream URL with a path (`https://huggingface.co/api`) | the client builds every path from the endpoint root; a path here would double it |

**The S3 part ceiling is not a load error.** S3 allows 10 000 parts per
multipart upload and `assemble_segments` copies one part per 8 MiB segment
(`s3/backend.rs:387`), so a file above `FILL_SEGMENT_BYTES × 10 000`
(83 886 080 000 bytes) fills completely and then fails at promotion: a
latent defect of every kind. Refusing such a limit at load would stop an
instance that runs today from starting after the upgrade, so it is the
`storage.s3-part-ceiling` warning below plus a refusal at the fill or the
upload, before the first byte, with the ceiling in the message; the warning
becomes an error one release later (§14 q27). The check reads the effective
limit, the registry's or else `[limits]`. `huggingface` never reaches it: its
HTTP fills stop at `xet_above_bytes` ≤ 50 GB, its hosted files too (§14 q24),
and its larger files are stored as xorb ranges of at most 64 MiB.

Warnings (logged at load, listed by `batlehub-cli explain-config`, and shown
in the console's config warning list, `ConfigWarningList`):

| Condition | Behaviour |
| --- | --- |
| `huggingface.anonymous-upstream`: no `upstream_auth` | served anonymously; gated and private repositories answer the Hub's `401`; the 3 000-resolves budget is shared with everything else behind the site's address |
| `huggingface.xet-only-above-ceiling`: `max_artifact_size_bytes` > `xet_above_bytes` | allowed; files above `xet_above_bytes` reach only clients with `hf_xet` (the default install), and a client with `HF_HUB_DISABLE_XET=1` gets the client's own *"too large to be downloaded using the regular download method"* |
| `huggingface.unbounded-cache`: no `[registries.cache] max_size_bytes` and no `idle_days` | served; the cache grows until the disk is full, at hundreds of GiB per model |
| `huggingface.unbounded-warm`: a `warm_packages` entry on a registry with no `path_allow` | warmed in full; the size is not known at load, so the warm logs it at `WARN` once the tree listing reports it |
| `huggingface.private-redistribution`: `private = "allow"` | served; every read grant reads what the operator's token can, private organisations included |
| `security.scan-buffer` (any kind, new): a registry has a byte-reading scanner, the process runs the worker role, and `[worker] scan_max_bytes` × `[worker] max_concurrent` exceeds a quarter of the memory limit | allowed; the message names the product and the limit and says what to do: `worker.enabled` in the chart, a higher limit, or a lower `scan_max_bytes` (§14 q55) |
| `server.memory-limit-unknown`: a `huggingface` registry, no cgroup limit and no `[server] memory_limit_bytes` | the budget assumes 1 GiB; the message says to set `[server] memory_limit_bytes` |
| `storage.s3-part-ceiling` (any kind): an effective `max_artifact_size_bytes` above 83 886 080 000 on a registry whose storage routes to S3 | allowed; a file above the ceiling is refused before its first byte; an error from the next release |
| `huggingface.gated-redistribution`: `gated = "allow"` | served; the message names the licence issue of §7.2 |
| `huggingface.publish-without-quota`: `local` or `hybrid` with no quota at any tier | publishes accepted; one `upload_folder` of a 70B checkpoint is 140 GB, and staged bytes are only bounded by the 24 h staging lifetime |

### 4.4 API surface

All under `/proxy/{registry}`, which is `HF_ENDPOINT`. `{rt}` is `models`
or `datasets` (when `repo_types` has it); `{prefix}` is empty or
`datasets/`. Read-only: `GET` and `HEAD`, and `POST` on `paths-info` only.

| Method and path | Answered | Action |
| --- | --- | --- |
| `GET /api/{rt}/{repo}` and `…/revision/{rev}` | upstream JSON, `sha` pinned, `siblings` and `xetHash` filtered, licence and gated recorded | `releases:list` |
| `GET /api/{rt}/{repo}/tree/{rev}[/{path}]` | upstream JSON, filtered, `Link` rewritten; `recursive`, `expand`, `cursor`, `limit` forwarded | `releases:list` |
| `POST /api/{rt}/{repo}/paths-info/{rev}` | upstream JSON, filtered | `releases:list` |
| `GET /api/{rt}/{repo}/refs` | upstream JSON, blocked refs removed | `releases:list` |
| `HEAD /{prefix}{repo}/resolve/{rev}/{path}` | `200` from metadata, headers of §4.2, no body | `releases:read` |
| `GET /{prefix}{repo}/resolve/{rev}/{path}` | the file; `206` on `Range: bytes=N-`, and on `bytes=N-M` once the file is verified (§5.3 L3) | `releases:read` |
| `GET /api/{rt}/{repo}/xet-read-token/{rev}` | a CAS token for this repository at this commit, `X-Xet-*` headers and the JSON body (§5.4.2) | `releases:read` |
| `GET /_xet/v2/reconstructions/{file_hash}` (`Range`) | the reconstruction, xorb URLs rewritten to this instance, after the hash is found in the commit's filtered tree and the rule chain re-run (§5.4.2); a scope or policy failure is `403`, never `404`, which would pin the client to `v1`; `v1` answers `404` | the CAS token (bearer), scoped |
| `GET /_xet/xorbs/{xorb}/{start}-{end}?token=…` (`Range`) | `206` from the xorb range cache, under I1 and I2 | the token in the query, scoped (§14 q33) |
| `POST /v1/telemetry` (host root, registered only when a `huggingface` registry exists) | `204`, kept nowhere; 64 KiB body limit, the anonymous rate-limit bucket | none, on purpose: `hf_xet` sends no credential to it |
| `GET /api/whoami-v2` | the caller's instance identity in the Hub's shape: `name`, and under `orgs` the namespaces where it holds `releases:publish` (§14 q41), so `hf auth whoami` confirms the right token | authenticated |
| `GET /api/{rt}` (search), anything else under `/api/` | `404` | none |

On `local` and `hybrid` registries, the write side, driven by
`huggingface_hub` 2.7.0 in this order (§5.6):

| Method and path | Answered | Action |
| --- | --- | --- |
| `POST /api/repos/create` `{name, organization, visibility, type}` | `200 {url}`; `409` when it exists (the client's `exist_ok` reads that); `400` when `organization` is null and `name` has no `/`, with *"name an organisation: `hf upload <org>/<name>`"*, because no personal namespace exists for grants to name (§14 q41) | `releases:publish` on the name; plus `huggingface:repo:claim` when the Hub has it (hybrid) |
| `POST /api/{rt}/{repo}/preupload/{rev}` `{files: [{path, sample, size}]}` | `{files: [{path, uploadMode, shouldIgnore: false}]}`: `regular` up to 1 MiB, `lfs` above; format and `path_allow` refusals here | `releases:publish` |
| `POST /{prefix}{repo}.git/info/lfs/objects/batch` `{operation: "upload", transfers, objects: [{oid, size}]}` | `basic` up to 8 MiB, `multipart` with `chunk_size` above (q12); an object already held in a repository the caller can read gets no `actions` (the client skips it); others get `upload` (one `href`, or one URL per part, all under `/_upload/…?token=…`) and `verify`. Refused here: an object above `xet_above_bytes` (q24) and an object whose size the quota cannot hold, staged bytes included (q34) | `releases:publish` |
| `PUT /_upload/{part}?token=…` | the part, to a segment of the token's own staging key; the response `ETag` is the part's SHA-256; refused once the token is completed | the upload token |
| `POST /_upload?token=…` `{oid, parts: [{partNumber, etag}]}` (completion) | `200` once the object is assembled, its SHA-256 equals `oid`, and it is promoted to its content key (§5.6 P2); idempotent | the upload token |
| `POST <verify href>` `{oid, size}` | `200` when held in this repository or completed by the caller's own upload token for it, `404` otherwise | `releases:publish` |
| `POST /api/{rt}/{repo}/commit/{rev}` NDJSON `header`, `file`, `lfsFile`, `deletedFile`, `deletedFolder` | `{commitUrl, commitOid}`, `commitUrl` the console's page of the package; `412` on a stale `parentCommit`; refusals of the publish gate; a retry of the same commit answers the same `commitOid` (§5.6 P3) | `releases:publish` |
| `POST /api/{rt}/{repo}/branch/{branch}`, `…/tag/{tag}` | `200`; `409` when it exists | `releases:publish` |
| `GET /api/{rt}/{repo}/xet-write-token/{rev}` | `403` *"this registry does not accept Xet uploads; set HF_HUB_DISABLE_XET=1"* | none |
| `create_pr=1` on any of the above, `DELETE` of a tag or branch, `super-squash` | `400` / `405`, with the reason | none |

Every route goes in both `authz_matrix.rs` inventories and in
`perf/profile_routes.txt` (the telemetry route as the one unauthenticated
row with no registry, the `_upload` and `_xet/xorbs` routes as token-scoped), and declares `body = UpstreamDocument` or
`ArtifactBytes` in its `utoipa::path` (CLAUDE.md, step 4).

The console reads the integrity check of §4.5 (phase 8, §14 q61) from
three existing routes and one new one, none under `/proxy`: the version
entries of `GET /api/v1/explore/packages/{registry}/{name}` and the rows of
`GET /api/v1/explore/packages` gain an optional `integrity` object (`state`,
`file`, `progress`, absent when the commit has no Xet file read), under
the grants those routes already check; and `GET /api/v1/admin/integrity`
lists the passes for the `integrity` tab, under the permission
`GET /api/v1/admin/scans` requires. Each declares a named `ToSchema` body.

### 4.5 Mocks

**The Setup Guide** (`ui/src/config/registryTypes.ts`), the snippet the
console renders for a `huggingface` registry:

```text
┌ Hugging Face ─────────────────────────────────────────────────────────┐
│ export HF_ENDPOINT=https://hub.example/proxy/hf                       │
│ export HF_TOKEN=$(batlehub-cli auth token)       # this instance's    │
│                                                                       │
│ hf download Qwen/Qwen3-8B --revision <commit>    # pin what you ship  │
│ python -c 'from transformers import AutoModel;                        │
│            AutoModel.from_pretrained("Qwen/Qwen3-8B")'                │
│                                                                       │
│ ⓘ Files above 50 GB come through hf_xet (installed by default); with  │
│   HF_HUB_DISABLE_XET=1 the client refuses them. Hugging Face tokens   │
│   do not work here; use this instance's.                              │
└───────────────────────────────────────────────────────────────────────┘
```

**The Explorer** lists a repository as a package whose versions are the
commits served, with the RFC 0019 short-SHA chip, the ref that resolved to
each, the licence, the gated flag, and the total size of the files cached at
that commit:

```text
Qwen/Qwen3-8B                         apache-2.0 · not gated
  9c1f0a2  main (branch, warned)   2026-12-11   5 files   16.4 GB cached
  4d7e19b  v1.0 (tag)              2026-10-02   5 files   16.4 GB cached (12.1 GB shared)
```

**The integrity check of a Xet file is visible while it runs** (phase 8,
§14 q61). A file above `xet_above_bytes` is released by the file pass and
audited behind it (§5.4.2); until both end, the console says so, in three
places, from the `hf_file_passes` row and nothing else:

- the **version row** of the package page carries one badge per commit,
  beside the security scan's `ScanBadge` and never merged into it: the
  least advanced state of the commit's Xet files, with the pass's progress
  (`offset / size`) while the Xet hash runs, and the file named on hover;
- the **catalogue row** carries the same badge when any version of the
  repository has a pass that has not ended, or a file that failed;
- **Security → Scans** gains an `integrity` tab beside `queue` and
  `failures`: every pass not ended and every failure of the last 7 days,
  with registry, repository, file, commit, state, progress and rate.

```text
Qwen/Qwen3-235B                       apache-2.0 · not gated   ◔ verifying
  9c1f0a2  main (branch)   2026-12-11   3 files   470 GB cached
           ◔ verifying 38 % · model-00002.safetensors      ✓ scanned
  4d7e19b  v1.0 (tag)      2026-10-02   3 files   470 GB cached
           ✓ verified · ◔ auditing SHA-256 61 %            ✓ scanned

Security › Scans   queue · failures · integrity
  hf   Qwen/Qwen3-235B   model-00002.safetensors   9c1f0a2   Xet hash   38 %   1.9 GB/s
  hf   Qwen/Qwen3-235B   model-00001.safetensors   4d7e19b   SHA-256    61 %   212 MB/s
  hf   acme/broken       weights.safetensors       77e01aa   ✗ SHA-256 mismatch   2026-12-16 14:07
```

The states, in the order a file goes through them: `verifying` (the Xet
hash runs and the last term is held), `auditing` (released; the SHA-256
runs behind), `verified`, and the two failures, `xet hash mismatch` and
`sha256 mismatch`. A commit with no Xet file, or none read yet, shows no
badge: an HTTP file is verified in flight by its fill, before any byte is
served whole (§5.3), so there is no state to show after it. The badge
reads the row on each page load and the page polls nothing; the
`integrity` tab refreshes every 5 s while a pass runs, as the `queue` tab
does.

**A publish**, on a hybrid registry:

```text
$ HF_HUB_DISABLE_XET=1 hf upload acme/support-llama-ft ./out
Processing Files (4 / 4)      : 100%|██████████| 16.1GB / 16.1GB
https://hub.example/packages/hf/acme%2Fsupport-llama-ft/3f9a2c…

$ hf upload meta-llama/Llama-3.1-8B ./out        # a name the Hub has
huggingface_hub.errors.HfHubHTTPError: 403 Forbidden: 'meta-llama/Llama-3.1-8B'
exists on the upstream of registry 'hf'; creating it here replaces it for
every user and needs huggingface:repo:claim
```

**A refusal**, as `hf download` prints it:

```text
$ hf download openai-community/gpt2 pytorch_model.bin
huggingface_hub.errors.HfHubHTTPError: 403 Forbidden: blocked: pytorch_model.bin
is a pickle file and registry 'hf' refuses pickle weights (pickle = "deny")
Make sure your token has the correct permissions.
```

**A warning**, as `huggingface_hub` logs it from `X-HF-Warning`:

```text
$ hf download Qwen/Qwen3-8B config.json
MUTABLE_REF: 'main' is a branch of Qwen/Qwen3-8B; resolved to 9c1f0a2…;
pin --revision 9c1f0a2… to get the same bytes tomorrow
/home/dev/.cache/huggingface/hub/models--Qwen--Qwen3-8B/snapshots/9c1f0a2…/config.json
```

**A Hugging Face token** sent to the instance (exit code 1):

```text
$ HF_TOKEN=hf_xxx hf download Qwen/Qwen3-8B config.json
huggingface_hub.errors.HfHubHTTPError: 401 Unauthorized: this is a Hugging
Face token; use this instance's (batlehub-cli auth token)
```

**Every other refusal**: the text after `403 Forbidden:` (or the status
named), then the client's trailing sentence. Each row is one heavy or
integration case of §6.8 and §13.

| State | Status and message |
| --- | --- |
| allowlist | `403` *blocked: Qwen/Qwen3-8B is not in the allowlist of registry 'hf'* |
| gated | `403` *blocked: meta-llama/Llama-3.1-8B is a gated repository and registry 'hf' refuses gated repositories (gated = "deny")* |
| private | `403` *blocked: acme-hub/internal is a private repository and registry 'hf' refuses private repositories (private = "deny")* |
| licence | `403` *blocked: licence 'other' of org/model is not allowed on registry 'hf'* (`license: other` and a missing licence both refused under `block = true`) |
| branch under `mutable_refs = "deny"` | `403` *blocked: 'main' is a branch; registry 'hf' serves only a commit or a tag* |
| moved tag | `403` *blocked: tag 'v1.0' of org/model moved from 4d7e19b… to 8a0c…* |
| `path_allow` | `403` *blocked: model.onnx is not allowed by path_allow of registry 'hf'* |
| dataset not in `repo_types` | `403` *blocked: registry 'hf' does not serve datasets* |
| over the size limit | `403` *blocked: model-00001-of-00002.safetensors is 52 000 000 000 bytes, above the limit of registry 'hf'* |
| above 50 GB with `HF_HUB_DISABLE_XET=1` | the client's own *"…too large to be downloaded using the regular download method"*, before any request for the bytes |
| held (`SCAN_PENDING`) | `403` *held: commit 3f9a2c… of acme/support-llama-ft is waiting for its scan* |
| stale `parentCommit` | `412` *the branch 'main' moved; fetch and retry* |
| quota | `403` *quota of namespace 'acme' exceeded: 140 GB requested, 12 GB left* |
| `create_pr=1` | `400` *pull requests are not served; push to a branch instead* |
| no organisation | `400` *name an organisation: hf upload &lt;org>/&lt;name>* |
| Hub down, nothing cached | `502` *upstream unreachable and nothing cached for Qwen/Qwen3-8B at main* |
| transfer budget full (§5.3 L5) | `429` on a download (*the instance's transfer budget is full; retry*) with a jittered `Retry-After`, which `http_get` retries (it retries only `408` and `429`, `file_download.py:393-400`); `503` on Xet and upload routes, which `hf_xet` and `http_backoff` retry; nothing printed unless every retry fails |
| tree over the entry cap | `413` *org/dataset at 3f9a2c… has more than 1 000 000 files; this instance serves at most 1 000 000 per commit* |
| commit line, path or size over its bound | `413` *commit line above 1.5 MiB*, *path above 1 024 bytes*, *commit above 100 000 operations* or *regular files above 1 GiB in one commit; split it into several commits* |
| `no-store` artifact above the buffer (any kind) | `502` *upstream marks &lt;name> no-store and it is above the 32 MiB this instance buffers ([limits] no_store_buffer_bytes)* |

---

## 5. Architecture

### 5.1 The protocol as `huggingface.co` serves it

Read from `huggingface_hub` **2.7.0** (the wheel, unpacked, never run) and
`transformers` **5.27.1**, and probed anonymously against `huggingface.co`
on 2026-12-13. `fd.py` is `file_download.py`.

**One cold `hf_hub_download(repo, file)`, then `snapshot_download`:**

| # | Request | Answer | Client does |
| --- | --- | --- | --- |
| 1 | `GET /api/models/{repo}/revision/{rev}` (snapshot only; skipped for a 40-hex `rev`) | `200` JSON, 4 946 B for gpt2: `sha`, `siblings[]`, `gated`, `private`, `cardData.license` | takes `sha` as the commit (`_snapshot_download.py:278`) |
| 2 | `GET /api/models/{repo}/tree/{sha}?recursive=true` (snapshot only) | `200` JSON, 4 996 B for gpt2; 1 000 entries a page with an **absolute** `Link: <https://huggingface.co/…&cursor=…>; rel="next"` (fineweb: 299 548 B a page) | lists files; entries with `xetHash`, `lfs.oid`, `lfs.size` skip step 3 entirely (`fd.py:1938-1969`) |
| 3 | `HEAD /{repo}/resolve/{rev}/{file}`, `Accept-Encoding: identity`, `Accept: application/vnd.xet-fileinfo+json` | small file: `307`, **relative** `Location: /api/resolve-cache/models/{repo}/{sha}/{file}?…`; LFS file: `302` to `https://us.aws.cdn.hf.co/xet-bridge-us/…?Expires=…&Signature=…`, or `200` JSON with the Xet `Accept`. Both carry `X-Repo-Commit`, `X-Linked-Etag`, `X-Linked-Size`; LFS adds `X-Xet-Hash` and `Link: <…/xet-read-token/{sha}>; rel="xet-auth"` | follows redirects itself, stopping at the first answer that carries `X-Linked-Etag` (`utils/_http.py:771-794`), so on a `307`/`302` it takes `Location` as the download URL **without following it** |
| 4 | `GET <Location>` (no Xet) | small file: `200` text from CloudFront (`x-cache: Hit`); LFS: `200` or `206` from the CDN, `cache-control: no-store`, `ETag` = the Xet hash | streams to `blobs/{etag}.incomplete`, renames |
| 4′ | Xet (hf_xet installed, which is the default on x86_64 and arm64): `GET /api/models/{repo}/xet-read-token/{sha}`, then `cas-server.xethub.hf.co` | `200` JSON with a token valid ~15 min, then chunks | `hf_xet` downloads; auth is not sent to CAS (`_xet.py:321`) |

```mermaid
sequenceDiagram
    participant C as huggingface_hub 2.7.0
    participant H as huggingface.co
    participant N as us.aws.cdn.hf.co
    participant X as cas-server.xethub.hf.co
    C->>H: GET /api/models/{repo}/revision/main
    H-->>C: 200 {sha, siblings, gated, cardData}
    C->>H: GET /api/models/{repo}/tree/{sha}?recursive=true
    H-->>C: 200 [{path, oid, size, lfs{oid,size}, xetHash}] + Link rel=next
    Note over C: small file: HEAD then GET
    C->>H: HEAD /{repo}/resolve/{sha}/config.json
    H-->>C: 307 Location: /api/resolve-cache/… (relative), X-Linked-Etag (git sha1)
    C->>H: GET /api/resolve-cache/models/{repo}/{sha}/config.json
    H-->>C: 200 665 B
    Note over C: LFS file with xetHash in the tree: no HEAD at all
    alt hf_xet installed (default)
        C->>H: GET /api/models/{repo}/xet-read-token/{sha}
        H-->>C: 200 {token, casUrl}
        C->>X: chunk reads, no Authorization
    else HF_HUB_DISABLE_XET=1
        C->>H: HEAD /{repo}/resolve/{sha}/model.safetensors
        H-->>C: 302 https://us.aws.cdn.hf.co/…?Expires=+1h&Signature=…
        C->>N: GET (Authorization dropped: other origin)
        N-->>C: 200, 548 105 171 B
    end
```

This is the path the design is checked against: three of its hops leave
`HF_ENDPOINT` (the CDN, the CAS, and, under a path prefix, the relative
`Location`), and the instance has to remove each one.

**Numbers, from probes on 2026-12-13.**

| Fact | Observed |
| --- | --- |
| File size the Hub allows | **500 GB, hard limit**; under 200 GB recommended (*"In all cases, no single file will exceed 500GB"*, `huggingface.co/docs/hub/storage-limits`, read 2026-12-13). The Xet docs mention *"a few TB-scale files"* in Xet storage at large |
| Largest single file in the four repositories probed | 49 999 602 080 B (`unsloth/DeepSeek-R1-GGUF`, `…-Q5_K_M-00009-of-00010.gguf`), cut **just under 50 GB on purpose**, which is the client's HTTP ceiling below; 18.08 GiB (`moonshotai/Kimi-K2-Instruct`); 6.13 GiB (`deepseek-ai/DeepSeek-V3`). The sample shows how publishers split for HTTP clients, not the largest file a client can meet |
| Largest of the four repositories probed | 4 887 GiB (`unsloth/DeepSeek-R1-GGUF`, 118 files: every quantisation), 2 276 GiB (`meta-llama/Llama-3.1-405B`, 583 files), 958 GiB (`Kimi-K2-Instruct`, 83 files), 641 GiB (`DeepSeek-V3`, 185 files) |
| Client HTTP ceiling | `MAX_HTTP_DOWNLOAD_SIZE = 50 * 1000 * 1000 * 1000` (`constants.py:41`); a larger file without Xet raises *"The file is too large to be downloaded using the regular download method"* (`fd.py:380-385`) |
| Signed CDN URL lifetime | `Expires` 3 580 s after the probe: about one hour |
| CDN `Range` | `206`, `Content-Range: bytes 0-15/548105171` |
| Rate limits | resolvers 3 000 / 300 s, API 500 / 300 s, anonymous |
| Missing repository | `401` with `X-Error-Message: Invalid username or password.`, no code |
| Gated repository, anonymous | `model_info` and `tree` `200`; `resolve` `401 GatedRepo` |
| Legacy name | `/api/models/gpt2` → `307 /api/models/openai-community/gpt2`; `/gpt2/resolve/main/config.json` → `200` directly |
| `refs/pr/1` | `resolve/refs%2Fpr%2F1/…` → `307`; unencoded `resolve/refs/pr/1/…` → `404 Invalid rev id: refs` |

**What the client verifies.** Size, and nothing else:
*"Consistency check failed: file should be of size {expected} but has size
{actual}"* (`fd.py:441-445,490-496`). The etag names the blob file
(`blobs/<etag>`) and is checked only against `[\w-]+` (`fd.py:2202`): a
`sha256:`-prefixed etag is refused as *"Invalid ETag returned by the
server"*. A missing `X-Repo-Commit` is refused as *"…does not seem to be
served by a Hugging Face Hub endpoint"* (`fd.py:1825-1849`). The instance's
own SHA-256 check is therefore the only content check anywhere on the path.

**Auth.** `Authorization: Bearer <token>` from `HF_TOKEN`,
`HUGGING_FACE_HUB_TOKEN` or the token file (`utils/_auth.py:147`), sent to
any `HF_ENDPOINT` without a host check. On redirects, sent only to the same
origin or to `_HUB_ORIGINS = {huggingface.co, hf.co, ENDPOINT, …}`
(`utils/_http.py:808-822`): **a redirect from the instance to
`huggingface.co` would hand the client's instance token to the Hub.**

**Spellings.** `ENDPOINT/{prefix}{repo_id}/resolve/{quote(rev, safe="")}/{quote(file)}`
(`fd.py:290`): a `/` in a filename stays literal, a `/` in a revision is
`%2F`. Prefixes are `datasets/`, `spaces/`, `kernels/` (`constants.py:124`).
A commit is `[0-9a-f]{40}` (`fd.py:82`). The client's cache is
`models--{org}--{name}/{blobs/<etag>, refs/<rev>, snapshots/<sha>/<path>}`.

**Resume.** `Range: bytes=N-` is sent only on an in-process retry
(`fd.py:378`); a `200` answer to it makes the client truncate and start over
(`fd.py:404-417`). The `.incomplete` file is process-unique and deleted on
failure, so a killed `hf download` restarts from zero.

**What `transformers` adds.** `cached_files` uses `hf_hub_download` and
`snapshot_download(allow_patterns=…)` (`utils/hub.py:537,552`); `has_file` is
a raw `HEAD` with `follow_redirects=False` (`:690`); the safetensors
auto-conversion posts to a **hard-coded** `https://safetensors-convert.hf.space`
(`safetensors_conversion.py:26`), which `HF_ENDPOINT` does not move.

Not observed, and said so: a repository still on plain LFS (every LFS file
probed was Xet-bridged); a `403` or `429` from the Hub; the authenticated
rate limits; the upload endpoints on the wire; a private repository with a
token. The design rows that rest on them (§10.2's `429` row, §5.7's `401`,
the write side of §5.6) are the design, not observations; each is observed
by a case of §6.8 before the RFC moves to `Implemented`, and a difference is
recorded in its revision section.

### 5.2 Request path

```mermaid
flowchart TD
    R["request under /proxy/hf"] --> K{"route of §4.4?"}
    K -->|no| N404["404"]
    K -->|yes| C["canonical name<br/>(legacy 307 followed)"]
    C --> G{"grant on registry/canonical repo?"}
    G -->|no| D403["403 / 404 per RFC 0015"]
    G -->|yes| V["resolve_ref: rev → commit<br/>[registries.refs]"]
    V --> M["metadata at commit:<br/>revision, and a tree index by path"]
    M --> P{"allowlist, licence, gated,<br/>path_allow, pickle, remote_code,<br/>blocked commit, age gate"}
    P -->|refused| F["403 X-Error-Message<br/>no byte requested upstream"]
    P -->|document| J["JSON filtered,<br/>xetHash stripped, Link rewritten"]
    P -->|HEAD| H["200 from tree entry:<br/>commit, etag, size"]
    P -->|GET| S["ProxyService::handle<br/>cache hit, or join / start the fill"]
```

Every route enters through the two funnels the other kinds use
(`ProxyService::handle` for files, `resolve_metadata_cached` for documents),
so grants run before any fetch of the repository's content and the rule chain
runs on metadata the instance already holds. The one upstream request before
the grant is the legacy-name `307`, which reads nothing of the repository: a
grant is always evaluated on the canonical name, so a grant on `gpt2` cannot
admit `openai-community/gpt2` (§4.2). **The tree is never held whole.** A commit's
recursive tree is walked once, cluster-wide under a lease, page by page, and
each page is written as rows of a per-path index (`hf_tree_entries`: path,
LFS `oid`, size, git blob SHA-1, Xet hash) and dropped; the `HEAD`, the Xet
membership check and the path filters read one row. The walk upserts its
rows and persists its cursor with its lease, so a takeover continues; until
the commit's `complete` marker is set, a missing row is not an absence and
the lookup asks `paths-info` for its one path instead. At most 2 walks run
per process and 1 per identity; a commit refused for its size has its rows
deleted, and the rows of a commit unread for the registry's `idle_days` are
evicted with it (§14 q57). A `tree` request is
relayed page by page through the filter, never assembled. The `revision`
document (its `siblings[]` lists every file) is read from upstream with a
32 MiB bound, and once the index is complete its `siblings` are answered
from the index, and a commit with more than 1 000 000 entries is refused
with its reason (§14 q45). The default metadata cache stores whole entries
and clones them on every `get` (`cache/in_memory.rs:57`), bounded by entry
count only: nothing of a size proportional to a repository goes into it.

**Because the `HEAD` is answered
from the tree entry, a refused file is refused before the instance has asked
the Hub for anything about it but the listing**, and a served `HEAD` costs no
upstream resolve: a 185-file snapshot spends one `revision` and one `tree`
call per commit, not 185 resolves of the Hub's 3 000.

### 5.3 Files of tens of gigabytes

The existing fill (RFC 0048-bis, `services/proxy/fill.rs`) already streams:
upstream bytes go to storage in 8 MiB segments under a staging key, every
concurrent request for the same key joins the one fill, and the last segment
is withheld until the digest is verified. A 46 GiB file holds one segment in
memory per fill. What it does not do, and what this kind needs, is below.

```mermaid
sequenceDiagram
    participant C1 as client A
    participant C2 as client B (joins)
    participant I as instance (fill)
    participant H as huggingface.co
    participant N as cdn.hf.co
    participant S as storage
    C1->>I: GET resolve/sha/shard-9.gguf
    I->>H: HEAD resolve/sha/shard-9.gguf (server-side)
    H-->>I: 302 signed URL (1 h)
    I->>N: GET
    N-->>I: bytes 0 … 21 GiB
    I->>S: segments 0 … 2 687
    I-->>C1: streamed as segments commit
    C2->>I: GET resolve/sha/shard-9.gguf
    I-->>C2: committed segments from storage, then live
    N--xI: connection reset at 21 GiB
    I->>H: HEAD again: a fresh signed URL
    I->>N: GET Range: bytes=22548578304-, If-Range: <etag>
    N-->>I: 206 …
    I->>S: segments 2 688 … 5 887, sha256 continues
    I->>S: verified: promote to blob/<sha256>
    I-->>C1: last segment, end of body
    I-->>C2: last segment, end of body
```

The diagram proves the one property that matters at this size: a broken
upstream link costs a re-request of the remaining bytes, not a second
46 GiB transfer, and neither client sees a byte the digest did not cover.

**L1: the HTTP fill stops at 50 GB; the Hub goes to 500.** The Hub refuses a
file above 500 GB (§5.1); `huggingface_hub` will not take more than 50 GB
over HTTP. With 8 MiB segments, 50 GB is 5 961 parts, under S3's 10 000, and
500 GB would be 59 605, which S3 cannot assemble. So the HTTP fill carries
only files up to `xet_above_bytes` (≤ 50 GB, validated), and everything
above goes over the Xet read side, stored as xorb ranges of at most 64 MiB
that are never assembled (§5.4.2). **Because no file above 50 GB takes the
segmented path and every other kind refuses a file above the segment
ceiling before its first byte (§4.3), a fill that cannot be assembled cannot
start.** The refusal is for every kind: today a `generic` registry with a
100 GB ceiling on S3 fills completely and fails at promotion.

**L2: upstream resume.** New: when the upstream body ends early (reset,
timeout, the signed URL expiring mid-transfer: at 12 MB/s a 46 GiB file takes
68 minutes against a one-hour URL), the fill asks the client for the
remaining bytes from its offset instead of failing. `RegistryClient` gains
`fetch_artifact_from(&self, pkg: &PackageId, meta: &PackageMetadata, offset:
u64, validator: &str)`, the shapes of `fetch_artifact` and `resolve_metadata`,
default `NotSupported` (so every other kind keeps today's behaviour exactly).
Every wrapper forwards it explicitly or resume never runs in production:
`CoordinateGuard` (`registry/guard.rs`, which validates the coordinate as for
`fetch_artifact`), `FanoutRegistryClient` (to the upstream that served the
first bytes) and `OfflineRegistryClient`; the test runs through the client
chain `server/src/builders.rs` builds, not the bare client. The
huggingface client re-resolves the file (a fresh signed URL) and sends
`Range: bytes=<offset>-` with `If-Range: <etag of the first answer>`. A `206`
is appended; a `200` (the object changed, or the CDN ignored `Range`) fails
the fill, because the bytes already written belong to another object. The
running SHA-256 is part of the fill's state, so the digest covers every byte
exactly once. Resumes are bounded (`3` without progress, the counter reset
whenever bytes arrive, then the fill fails), spaced by a jittered backoff
that honours `Retry-After` up to 60 s, the first resume immediate (a read
idle for 10 s counts as a reset on this kind, so a stall is cut before the
client's own 10 s read timeout fires), so a network blip does not send every running
fill to the Hub at once; each one is a metric (§10.1). Resume works within
one replica: a fill taken over by another replica restarts from zero, the
cost §10.2 states and TD-0009 owes. **Because the resume is keyed on the upstream's validator
and the content hash is checked at the end, a resume can make a fill slower,
never wrong.**

**L3: `Range` to the client.** New for artifacts (only the RubyGems compact
index answers `Range` today, `rubygems/range.rs`), and on for this kind only
(§14 q4, TD-0008). A verified cached file answers `bytes=N-` and `bytes=N-M`
with `206` through `StorageBackend::retrieve_from`, which has no end offset,
so a closed range truncates the stream; the S3 and filesystem backends seek,
and the trait's default (read and discard) is not used for this kind. During
a fill only `bytes=N-` joins it, from the segment holding `N`
(`N / FILL_SEGMENT_BYTES`), and so still ends on the withheld last segment;
an `N` beyond what the fill has written (a client reconnecting after a
takeover, whose fill restarted from zero) is not parked behind it, which
would outlast the client's read timeout, but served uncached from
`fetch_artifact_from(N)` under a budget permit (§14 q58);
a closed `bytes=N-M` waits for `Verified`, because a range that ends inside
written segments would otherwise be a complete answer of unchecked bytes
(§14 q21). `verify_on_serve` is refused on this kind (§4.3, §14 q49). A multi-range or unsatisfiable header is answered
`200` or `416` per RFC 9110. This is what makes the client's own retry cheap: on a
`200` it would discard what it had.

**L4: storage cost.** The router stores a verified fill at
`blob/<sha256>` and dedups on it, and an LFS file's identity upstream is
the same SHA-256 (`lfs.oid`), so the dedup the issue asks for already exists:
a shard unchanged between two commits is stored once. It is also fetched
once: before starting a fill, the instance looks up `blob/<lfs.oid>` and
serves a held object directly, and two commits naming one `oid` join one
fill keyed on the `oid`, not on (repository, commit, path). The peak during
promotion is not one copy but two on S3 (segments plus the assembled object,
until `delete_segments`) and one on the filesystem (the staging file is
renamed). Capacity planning in §10.3 uses the S3 figure.

**L5: memory, and one budget for it.** One open 8 MiB segment per running
fill, plus reqwest's read buffer: the fill holds the segment as shared
chunks and writes them without joining (`fill.rs:429-461`,
`s3/backend.rs:325-345`). `snapshot_download` runs eight workers, so one
client cold-pulling a model holds about 64 MiB. What bounds the instance is
not one client but how many run at once, and the failure is an OOM kill
that drops every in-flight fill and restarts each from zero elsewhere
(TD-0009). So every 8 MiB this kind holds in transit takes a permit of one
process-wide **transfer budget** (`services/transfer_budget.rs`), and only
this kind does: other kinds' fills are unchanged (§14 q47, q53).

- **Size.** The memory limit (§4.1) minus 320 MiB of baseline (the soak
  measures 258–300 MiB idle, `docs/contributing/testing.md:714-716`) minus
  RFC 0056's `[server.git] memory_budget_bytes` when a git-serving registry
  exists, at most 40 % of the limit, in 8 MiB permits. Under 4 permits a
  `huggingface` registry is a validation error naming the minimum (§4.3);
  the chart's `resources` note names 1Gi for this kind, about 50 permits
  with or without git's default 256 MiB budget, because at 1Gi the 40 %
  cap binds first (§14 q51).
- **Who takes one.** A fill takes its permit once, before its first byte,
  and returns it after its last `put_segment`, not after promotion (an S3
  `UploadPartCopy` holds no memory); a Xet range being staged, and an upload
  part being received, take one each. The permit is a field of
  `FillWriter`, so its `Drop` returns it on every way out, panic included
  (`fill.rs:614-640`). The order is: look up a running fill first (a joiner
  takes nothing), then wait at most 5 s for a permit, then `join_or_start`
  and the lease, dropping the permit if another replica won the lease.
- **Fairness.** One identity holds at most a quarter of the permits, and
  upload parts at most half; at most 64 requests wait for one.
- **Slow peers.** A segment, range or part that has not received its
  8 MiB within 120 s is cut and returns its permit: the fill resumes (L2),
  the part fails and is retried by the client.
- **Refusal.** A download answers `429` with a `Retry-After` jittered between
  2 and 10 s, because `http_get` retries `408` and `429` only
  (`file_download.py:393-400`); Xet and upload routes answer `503`, which
  `hf_xet` and `http_backoff` retry. The refusal is its own `FillError`, so
  it is never a fill failure seen by a joiner.

The budget is built once in `server/src/main.rs`, before the actix factory
in `server_factory.rs` (which runs per worker), and passed by `Arc`; it is a
gauge (§10.1).

**L6: eviction.** `[registries.cache]` (`max_size_bytes` LRU, `idle_days`)
applies unchanged to HTTP fills. Xet ranges are stored under the registry's
`artifact:` key space (§5.4.2) with an artifact meta row each (size, last
access), so the same LRU and `idle_days` evict them, and a file's ranges are
purged with a failed file verdict. Hosted objects are in the registry's
local key space and carry no meta row: eviction never removes a published
file. A single 46 GiB fill can evict many smaller entries; the
warning of §4.3 makes an unbounded cache a choice. Warmed entries follow the eviction
rules they follow on every kind.

**L7: nothing reads a whole file back into memory.** Two existing paths
would, and both are closed for this kind and capped for every kind
(§14 q42, q43):

- **`no-store`.** The CDN answers LFS files `cache-control: no-store`
  (§5.1, probed), and `serve_no_store` collects a `no-store` body whole into
  a `Vec`, up to the registry's limit, four at a time
  (`proxy/cache.rs:22-24,700-728`). The huggingface client never reports
  `no-store` (the content is addressed by commit and `oid`, and a unit test
  pins it), and for every kind `serve_no_store` stops reading at
  `[limits] no_store_buffer_bytes` (new, 32 MiB by default) bytes actually
  read, declared size or not (`FetchedArtifact` carries none), and answers
  `502` with the reason and a counter (§4.5, §14 q54).
- **Post-fill introspection.** `maybe_introspect_artifact` reads the cached
  artifact whole (`read_cached_artifact` → `collect_byte_stream`,
  `proxy/resolve.rs:458-510`) whenever SBOM is on or the kind's README is
  read from the archive. This kind's `readme_support()` does not read the
  archive (the model card is `README.md`, a file of its own), it is not in
  `README_EXTRACTION_TYPES`, and SBOM introspection skips it. For every
  kind, `read_cached_artifact` reads at most `[worker] scan_max_bytes` and
  stops there (stored size known or not), and runs one at a time per
  process; above the cap neither the SBOM nor the README is extracted, and
  `introspection.skipped-too-large` is logged and counted (§14 q54).

### 5.4 Xet and the CDN: keeping the bytes on the path

Two transports, chosen per file by its size, and the same promise for both:
no byte request of the client's goes anywhere but `HF_ENDPOINT`.

| File | Transport to the client | Stored as | Verified by |
| --- | --- | --- | --- |
| up to `xet_above_bytes` (default 50 000 000 000, the client's HTTP ceiling) | HTTP `resolve`, Xet hints stripped (below) | one object, `blob/<sha256>` (§5.3) | SHA-256 in flight against `lfs.oid` |
| above it, up to the Hub's 500 GB | the **Xet read side, served by this instance** (§5.4.2) | xorb ranges, one object each, ≤ 64 MiB | the Xet hash of the reconstructed file against `xetHash`, before the client can finish (I2); its SHA-256 against `lfs.oid` audited behind (§14 q60) |

#### 5.4.1 Files the client takes over HTTP

Three things would send a client around the instance, and each has one fix,
applied at one place:

| Bypass | Where it comes from | Fix |
| --- | --- | --- |
| Xet | `X-Xet-Hash` and `Link rel="xet-auth"` on `resolve`; `xetHash` in `tree`, `paths-info`, `revision` (`_xet.py:48-81`, `fd.py:1938`) | for a file at or under `xet_above_bytes`, the instance's `resolve` never emits them and one JSON filter removes that entry's `xetHash`. With no hint, the client takes `http_get` whether or not `hf_xet` is installed (`fd.py:2068`). |
| CDN redirect | `302` to `us.aws.cdn.hf.co` | the instance's `HEAD` answers `200` with no `Location`; the redirect is followed server-side by `UpstreamClient`, which re-sends the cross-origin hop through `public_only_dns` without the upstream credential (§6.3). |
| Relative `Location` | `307 /api/resolve-cache/…` resolved by `urljoin` against `HF_ENDPOINT`, which drops `/proxy/hf` | same: no `Location` ever leaves the instance. |

**Because the instance's `resolve` emits no `Location` and no document it
serves names a Xet hash for these files, the client has no URL but
`HF_ENDPOINT` to send a byte request to.** Not emitting a redirect also
closes the token leak of §5.1: a redirect to `huggingface.co` would have
carried the instance token there.

#### 5.4.2 Files above the HTTP ceiling: the Xet read side

`huggingface_hub` refuses a file over 50 GB without `hf_xet`
(`fd.py:380-385`), and the Hub allows 500 GB (§5.1). For those files the
instance **is** the client's CAS. Read from `hf_xet` **1.8.2** (the newest
release `huggingface_hub` 2.7.0's `hf-xet>=1.8.0,<2.0.0` admits; sdist
`hf_xet-1.8.2.tar.gz`, tag `v1.8.2` at `3ff166d5`, read, never built) and
probed against `cas-server.xethub.hf.co` on 2026-12-13:

| # | Request (client → instance) | The instance answers | Source |
| --- | --- | --- | --- |
| 1 | `HEAD resolve/{sha}/{file}` (or the tree entry) | `200`, `X-Xet-Hash: <file hash>`, `Link: <{HF_ENDPOINT}/api/{rt}/{repo}/xet-read-token/{sha}>; rel="xet-auth"`, and the usual `X-Repo-Commit`, `X-Linked-Etag`, `X-Linked-Size`. The `Link` is already under `HF_ENDPOINT`, because Python rewrites only links that start with `https://huggingface.co/` (`_xet.py:76`) | `_xet.py:48-81` |
| 2 | `GET /api/{rt}/{repo}/xet-read-token/{sha}`, with the user's `Authorization` | grants checked as for `resolve`; a CAS token (256 random bits, stored hashed in `hf_cas_tokens` so every replica can check it, 15 min) in **both** `X-Xet-Cas-Url`, `X-Xet-Access-Token`, `X-Xet-Token-Expiration` (Python reads these, `_xet.py:181`) **and** the body `{"casUrl","accessToken","exp"}` (the Rust refresher reads that, `hub_client/types.rs:9-15`). `casUrl` = `{registry base}/_xet`, read once per download group (`xet_session/common.rs:48`) | probe: 483 B, both forms present upstream |
| 3 | `GET {casUrl}/v2/reconstructions/{file_hash}`, `Authorization: Bearer <cas token>`, `Range: bytes=S-E` in blocks of 256 MB growing to 8 GB (16 GB in high-performance mode, `xet_config.rs:177`) | the token's scope must name this file, the file hash must be an entry of the commit's **filtered** tree, and the rule chain of §5.5 is re-run (§14 q32); then the upstream reconstruction for the block, its `xorbs` URLs rewritten to `{casUrl}/xorbs/{xorb}/{start}-{end}?token={cas token}`, `416` past the end. A scope or policy failure is `403`, never `404`: a v2 `404` makes the client fall back to v1 for the session (`remote_client.rs:762-787`) | `remote_client.rs:686-786`, `cas_types/mod.rs:251-277` |
| 4 | `GET <xorb url>`, `Range: bytes=start-end` exactly as advertised, **no `Authorization`** | `206` with the stored range, served when the range is held and has passed the structural checks (I1); the final block's ranges per I2 | `remote_client.rs:113-116,1041-1101` |
| 5 | `POST /v1/telemetry` at the **host root** (the client drops the path prefix, `telemetry/mod.rs:168`) | `204`, forwarded nowhere, the RFC 0043 beacon rule; 64 KiB body limit, the anonymous rate-limit bucket | — |

Upstream, the instance is a Xet client of the Hub. The registry's
`upstream_auth` goes to the Hub's `xet-read-token` only; the CAS token it
returns goes to `casUrl` only (`cas-server.xethub.hf.co`'s
`v2/reconstructions`), and nothing goes to a xorb URL, a signed range on
`us.aws.cdn.hf.co` that refuses a request without `Range` or one byte outside
the signed range, and expires in an hour (probed). `casUrl` and every xorb
URL come from upstream JSON, not from a redirect, so each passes
`ssrf::ensure_public_url` before it is fetched. Each xorb range is fetched
once, single-flight, exactly as signed (a signed range above
`MAX_XORB_BYTES` is refused before the fetch), written as it arrives to the
8 MiB segments of a staging key (`put_segment_parts`, one permit of the
transfer budget per open segment, §5.3 L5), checked under I1 from storage,
and promoted to one object at
`artifact:{registry}/hf-xet/{xorb hash}/{start}-{end}` (the hash checked as
64 hex, the offsets as integers, before the key is built): at most 64 MiB, so
**a file served over Xet never meets the S3 assembly ceiling of §5.3 L1**, a
range shared by two files or two revisions of one registry is stored once,
and no range is shared across registries, whose upstreams may differ. A
client asking 124 ranges at once holds no more permits than the budget
grants; the rest wait under the budget's rules (L5). The upstream
reconstruction's terms are immutable for a file hash and are stored in
`hf_xet_terms` (file hash, block, terms), with no TTL and outside the
metadata cache; only the upstream's signed xorb URLs expire (one hour), so
they are re-asked when stale, and an upstream `403` on a xorb re-asks the
reconstruction once. Each client's answer is cut from the stored terms and
rewritten per request (§14 q59). The file pass fetches any range it lacks
itself, single-flight with clients' fetches, so it never waits on a client
that stopped.

```mermaid
sequenceDiagram
    participant C as hf_xet 1.8.2
    participant I as instance (_xet)
    participant U as cas-server.xethub.hf.co
    participant N as us.aws.cdn.hf.co
    participant S as storage
    C->>I: GET xet-read-token/{sha} (user's token)
    I-->>C: X-Xet-* + {casUrl: …/_xet, accessToken, exp}
    C->>I: GET _xet/v2/reconstructions/{hash}, Range block 1
    I->>U: same, upstream token
    U-->>I: terms + signed xorb ranges
    I-->>C: terms + xorb URLs on this instance
    par client fetches ranges in parallel
        C->>I: GET _xet/xorbs/{x}/{a}-{b}?token=…
        I->>N: GET signed URL, Range a-b (once)
        N-->>I: 206
        I->>S: artifact:hf/hf-xet/{x}/{a}-{b}
        I-->>C: 206 (headers, lengths checked)
    end
    Note over I: the file pass hashes every chunk (BLAKE3, in parallel)<br/>and folds the Xet Merkle tree in order
    C->>I: GET ranges of the last term
    I-->>C: held until Xet hash = xetHash, then 206
    Note over I: the SHA-256 audit follows behind, holding nothing
```

The diagram is what the design has to make true for a client that verifies
nothing: the instance's file pass is the only check, and the last bytes of
the file wait for it.

**What the client verifies: nothing.** `hf_xet` computes no chunk, xorb or
file hash on download and Python checks no size after `xet_get`; it checks
chunk headers and lengths only (*"chunk is corrupted, uncompressed bytes len
doesn't agree with chunk header"*, `xorb_chunk_format.rs:182`;
*"get_file_term_data: expected {expected} uncompressed bytes, got {n}"*,
`remote_client.rs:1150`). **Wrong bytes of the right length are written to
the user's disk silently.** Two invariants make up for it:

- **I1, per range.** The chunk decoder reads a chunk's header, refuses a
  declared length above `MAX_CHUNK_SIZE` before allocating, checks an LZ4
  frame's block size against it, and decompresses into a buffer of exactly
  the declared length, failing on one byte more: a frame cannot expand past
  its header. A xorb range is served only after every chunk header in
  it parsed (`version` 0, scheme `None`, `LZ4` or `ByteGrouping4LZ4`,
  lengths within `MAX_CHUNK_SIZE`, at most 8 192 chunks a range) and every
  chunk decompressed to its declared length: the client's own checks, run
  first, so a malformed range is never promoted. `max_artifact_size_bytes`
  is checked against `lfs.size` before the first range, as `X-Linked-Size`
  is on HTTP.
- **I2, per file.** The first request for a Xet-served file starts a **file
  pass**: the instance walks the reconstruction, decompresses each chunk
  (LZ4 frame; byte-grouping-4 is a fixed regrouping) and computes the
  file's **Xet hash**, the hash the tree publishes as `xetHash` beside
  `lfs.oid`: the keyed BLAKE3 hash of every chunk, folded into xet-core's
  content-defined Merkle tree (`file_hash`, `merklehash/aggregated_hashes.rs`
  at `499541e6`; groups of 2 to 9 nodes cut where a hash is 0 mod 4, each
  node the keyed BLAKE3 of its children's `"{hash} : {size}\n"` lines, the
  root HMAC'd with a zero salt). Chunks hash independently, so the pass
  reads and hashes up to `available_parallelism()` ranges at once; only the
  fold runs in order, over 40-byte leaves, level by level, each level
  holding at most one unfinished group, so its memory is O(log n) whatever
  the file's size. The ranges that hold a chunk of the file's **last
  term**, in the reconstruction block that reaches the end of the file,
  are answered only once that hash equals `xetHash`. **Because the client
  cannot finish a file without its last term, and the last term waits for
  the hash, no client completes a 500 GB file whose bytes do not hash to
  the published `xetHash`**, the same guarantee the HTTP fill gives by
  withholding its last segment. On a mismatch every range of the file not
  also verified for another file is purged, the file is marked failed, and
  the held requests answer `502`, which `hf_xet` treats as retryable and
  then fails on.
- **The SHA-256, audited behind (§14 q60).** A second walk hashes the
  reconstructed stream with SHA-256 against `lfs.oid`, in order and on one
  core, and holds nothing: the client is released by the Xet hash. The Hub
  binds `lfs.oid` to `xetHash` on the uploader's word (the shard's
  `sha256` is computed by the client, optional, and not recomputed by the
  CAS), so a SHA-256 mismatch after the Xet hash matched means the
  uploader declared a digest its bytes do not have: the file is marked
  failed and its ranges purged, so every later read is refused, and
  `batlehub_xet_file_pass_total{outcome="sha256_mismatch"}` counts it. The
  readers it already served are not reached; nothing on the Hub's side
  would have reached them either. A held request holds
  no body bytes while it waits; at most 32 are held per identity and 256 per
  file on each replica, counted by guards released on drop, and a hold
  answers `503` after 240 s, under the client's 300 s, which `hf_xet`
  retries.

The wait for the last term is the time the file pass needs to reach the end
behind the client. Both are bound by the same upstream fetches, and the
pass hashes on every core, so the gap is the pass's lag behind the
client's last ranges, not one core's rate times the file: when the pass
hashed SHA-256 on one core, a client faster than that core fell further
behind with every gigabyte (case 26 waited 247 s, TD-0010). That the gap
stays under the client's 300 s read timeout (`client.rs:63`) is a claim,
measured by case 26 of §6.8 on a multi-GiB file with `hf_xet`'s
high-performance mode on. The pass keeps its checkpoint (offset and the
fold's unfinished groups; the audit, its offset and serialised SHA-256
state) and its verdict in a table (§6.3): a restart resumes it where it
stopped, and requests held on any replica poll the
verdict as fills poll their lease (§14 q35). A range already verified
through one file is served at once to every other file that names it.

**A partial read of an unverified file.** `hf_xet` has ranged downloads
(`download_stream_range`, `FileReconstructor::with_byte_range`), and the
first reconstruction block of a whole-file download (`bytes=0-…`) looks the
same as a partial read of that block: the instance cannot tell them apart.
I2 therefore protects every read that reaches the end of the file, and a
read that ends before the last block, of a file whose pass has not
finished, receives bytes that passed I1 but not yet the Xet hash. That
residual is accepted (§14 q40): the pass still runs to the end, marks the
file failed and purges its ranges on a mismatch, so every later read is
refused; `batlehub_xet_unverified_partial_reads_total` counts the reads it
concerns, and the registry page says so. It concerns only files above
`xet_above_bytes`, read partially during their first pass.

**The CAS token is the authority on the Xet routes.** It is bound to the
identity, the registry, and the `(repository, commit)` pairs it was issued
for; a reconstruction answers only for file hashes of the filtered tree of
one of them, after the rule chain. A xorb URL carries, beside the token, an
HMAC with the `[server.signed_urls]` key over (`bh-hf-xorb:v1`, method,
registry, token id, xorb, start, end, expiry), in the manner of RFC 0012's
`bh_sig` but in its own domain, its expiry at most the token's. Redemption
loads the token row (expiry, registry, scope) as well, so a range is served
only as a reconstruction of that registry handed it out, any replica can
check it, and no per-token list of ranges is kept (§14 q48, q59). The token rides in the xorb URL's query because
`hf_xet` sends no `Authorization` there and parses the URL whole, query
included (`remote_client.rs:550`, its test at `:1678`); the root span logs
the path and not the query (`server_factory.rs:89`), so the token reaches no
log line, which a test asserts (§14 q33). A `403` on a xorb URL makes the client
re-query the reconstruction (`retrieval_urls.rs:98-125`), so tokens can stay
short.

Files at or below `xet_above_bytes` never use this path, and `0` sends every
Xet-backed file through it: §14 q16 says why the default is the client's
HTTP ceiling and not `0`.

### 5.5 Policy on a model

| Control | Reads | Decided |
| --- | --- | --- |
| `package_allowlist`, block list, grants | the canonical repository name | before any upstream call but the legacy-name `307` |
| block list by commit, `release_age_gate` | the resolved commit and its date (`lastModified` of the revision) | at resolve, as on a forge |
| `license_gate` | `cardData.license` of the `revision` document, recorded into the SBOM repository at resolve time | at resolve, so the first download is not "unknown" |
| `gated`, `private` | `gated` and `private` of the `revision` document | at resolve |
| `path_allow`, `pickle`, `remote_code` | the file path | in the listing filter and at `resolve` |

`license_gate` today reads the licence the SBOM extractor found inside an
archive (`rules/license_gate.rs`), which makes the first download of every
kind "unknown". A model's licence is in its metadata, before any byte, so
the kind records it at resolve and the rule needs no change: **because the
licence is recorded before the first file is fetched, `allow_unknown`
matters only for a model card that declares none.** The listing filter is
new semantics, not the `ListingSupport::Filtered` contract, whose unit is a
version: here the unit is a path inside a commit, filtered in this kind's
`blocking::strip` arm (compiler-forced, §6.1), which receives the
registry's `HuggingfacePolicy` through `ListingContext`. A file the policy refuses is absent
from `tree`, `paths-info` and `siblings`, so `snapshot_download` never asks
for it and succeeds with what is allowed, instead of failing on the first
`403` of a 185-file snapshot.

### 5.6 Publishing: the commit protocol as `huggingface_hub` drives it

The client is the same `huggingface_hub` 2.7.0. `hf upload` calls
`create_repo(exist_ok=True)`, then `create_branch(exist_ok=True)` when a
revision is named (`cli/upload.py:219-236`), then `upload_folder`, which is
`create_commit`. There is no real registry to describe here, since the
instance answers this half itself, so this section is the client's side
read from its source, and the endpoint table of §4.4 is the instance's.

| # | Request | Client reads | Source |
| --- | --- | --- | --- |
| 1 | `POST /api/repos/create` JSON `{name, organization, visibility, type}` | `200`, or `409` swallowed under `exist_ok` (also `401`/`402`/`403`, after which it checks the repository is readable) | `hf_api.py:4850-4960` |
| 2 | `POST /api/{rt}s/{repo}/preupload/{rev}`, up to 256 files a call, each `{path, sample: base64 of the first 512 bytes, size}` | `files[].uploadMode` in `lfs`/`regular`, `shouldIgnore`, optional `oid`; an empty file is forced `regular` | `_commit_api.py:741-789`, `_validate_preupload_info:687` |
| 3a | with `hf_xet` importable and paths (not buffers): `hf_xet` asks `/api/{rt}s/{repo}/xet-write-token/{rev}` itself and uploads to the CAS it is given | nothing the instance controls: **no fallback to LFS on a refusal** | `_commit_api.py:_upload_files:395-411`, `_upload_xet_files:629-668` |
| 3b | otherwise: `POST /{prefix}{repo}.git/info/lfs/objects/batch` `{operation: "upload", transfers: ["basic","multipart"], objects: [{oid, size}], hash_algo: "sha256", ref}` | `objects[]`: an object with no `actions` is *"already present upstream - skipping upload"*; others carry `actions.upload` and maybe `actions.verify`; `error` entries abort | `lfs.py:post_lfs_batch_info:185-230`, `_commit_api.py:_upload_lfs_files:514` |
| 4 | `PUT href` with the bytes, **with no `Authorization`**; or, when `upload.header.chunk_size` is set, one `PUT` per part URL in `header["1"]`, `header["2"]`, … **in order, one at a time**, then `POST href` with `{oid, parts: [{partNumber, etag}]}` and LFS headers only | each part response's `ETag` (must be non-empty); the part count must equal `ceil(size / chunk_size)` | `lfs.py:_upload_single_part:351`, `_upload_multi_part:371`, `_upload_parts_iteratively:430-442`, `_get_completion_payload:417` |
| 5 | `POST verify.href` `{oid, size}` with `Authorization` | `2xx` | `lfs.py:lfs_upload:300-309` |
| 6 | `POST /api/{rt}s/{repo}/commit/{rev}`, `Content-Type: application/x-ndjson`: `{"key":"header","value":{summary, description, parentCommit?}}`, then `file` (`{path, content, encoding: "base64"}`), `lfsFile` (`{path, algo: "sha256", oid, size}`), `deletedFile`, `deletedFolder` | `commitUrl`, `commitOid` | `_commit_api.py:_prepare_commit_payload:906-990`, `_send_commit:1013-1080` |

```mermaid
sequenceDiagram
    participant C as huggingface_hub 2.7.0<br/>HF_HUB_DISABLE_XET=1
    participant I as instance (local / hybrid)
    participant S as storage
    participant D as database
    C->>I: POST /api/repos/create
    I->>D: grant + claim check, repository row
    I-->>C: 200
    C->>I: POST preupload/main (path, sample, size)
    I-->>C: regular ≤ 1 MiB, lfs above, or 403 (pickle, path_allow)
    C->>I: POST {repo}.git/info/lfs/objects/batch
    I->>D: held in a repo the caller reads? quota with staged bytes, token rows
    I-->>C: held, no actions, else chunk_size 8 MiB and /_upload/n?token=…
    loop one part at a time
        C->>I: PUT /_upload/n?token=… (no Authorization)
        I->>S: put_segment(n − 1) of staging:<token>/…, sha256 in flight
        I-->>C: ETag
    end
    C->>I: POST /_upload?token=… (completion)
    I->>S: digest = oid, then promote_segments → hosted content key
    C->>I: POST verify
    C->>I: POST commit/main (NDJSON)
    I->>D: one transaction: publish gate (grants, quota, tombstone,<br/>format, hold), commit row, file rows, main → commit
    I-->>C: commitOid
```

The diagram is what the design has to make true: **no request carries file
bytes into the publish gate**. The gate decides on the commit, a list of
paths, sizes and SHA-256 values, after every byte is already in storage and
verified; what it refuses was uploaded and is never reachable, because only a
commit row makes a stored object part of a readable tree.

**P1: the upload streams to storage.** `chunk_size` is `FILL_SEGMENT_BYTES`
(8 MiB) for every object over 8 MiB, so part *n* is segment *n − 1* of the
upload's own staging key, `fill_staging_key(<token id>, <hosted content
key>)`, which every segment method, the router and `delete_stale_staging`
already accept (§14 q20). A part `PUT` is read from the request stream
(`web::Payload`) only after its token, its part number and a
`Content-Length` equal to the expected size are checked, holds one permit of
the transfer budget while it is received (8 MiB within 120 s, L5), and is
answered `503` with `Retry-After` while another part of the same token holds
the token's lease, which expires, so a replica that died mid-part blocks
nothing. A part numbered below the next expected one was already hashed: it
gets the stored ETag back and nothing is written, so a re-sent part cannot
replace hashed bytes. A completed token takes no part, so no byte lands
after the digest was checked. The client sends parts in order, one at a
time, so the SHA-256 is computed in flight, and its state (the `Sha256`
core and its block buffer, `sha2` 0.11's serialisable state, with a format
version) and the next expected part are written to the token row after each
accepted part:
nothing about an upload lives in process memory between requests, so any
replica and any actix worker takes the next part (§14 q48). An
out-of-order part falls back to one read pass over the segments at
completion, which runs single-flight under a lease on the token row. A
publisher holds at most 64 open tokens (§14 q56). **Because completion fails unless the digest equals the `oid` the
client declared, and the staging key is the token's alone, a commit can
only ever refer to bytes that are what it says they are.**

A later batch that names an `oid` already held gets no `actions` only when
the object belongs to a repository the caller can read (§14 q22); otherwise
the caller uploads it and the digest is checked like any other, and storage
dedups the bytes underneath. A held `oid` is therefore never a way to copy a
file of a repository the publisher cannot read, nor `verify` a way to ask
whether a SHA-256 is held somewhere. The size limit applies at the batch,
from the declared `size`, before any byte, and so does the quota: the sum of
the sizes a batch declares is reserved through the quota's atomic
check-and-record (`quota.rs:121-126`) when its tokens are issued, converted
at the commit and not recorded again, and refunded when a token expires, beside
the bytes already staged and not yet committed (§14 q34, q46). A batch names
at most 256 objects, the client's own maximum (`_commit_api.py:52`). On `local` and
`hybrid`, an object above `xet_above_bytes` is refused there (§14 q24).

**P2: the part URLs carry their own authority, and completion promotes.**
The client sends no `Authorization` on a part `PUT` or on the completion
`POST` (`lfs.py:351,439`). The batch answer therefore names
`/proxy/{registry}/_upload/{n}?token=…`, in the query so no log line holds it
(§14 q33), where `token` is 256 random bits bound in the database (hashed)
to one registry, one repository, one `oid`, one `size` and the publisher's
identity. It expires after six hours without an accepted part and 24 hours
after issue at most (§14 q39), so a slow link is not cut mid-file and staging
never outlives `STALE_STAGING` (`fill.rs:172`): a token dies no later than
its first part is swept. Completion checks the digest and **promotes** the object with
`promote_segments` onto its content key in the registry's local key space,
before any commit: the long copy (one `UploadPartCopy` per 8 MiB on S3)
runs in the completion request, which the client retries with
`http_backoff`, and never inside the commit (§14 q34). **Because the token
is bound to the `oid` and the bytes are checked against it, a leaked token
lets its holder upload only the exact bytes the publisher declared, before
the expiry, to a key only that token writes.** Completion and `verify` are
idempotent, so the client's retries are harmless.

**P3: the commit is the publish, and it is one transaction.**
`LocalRegistryService::publish` takes a `PublishRequest` whose `artifact` is
`Bytes`, which a 46 GiB shard cannot be, and its validator, store and SBOM
steps read those bytes. The commit does not go through it: like the
path-addressed publishers (nix, pypi), it calls `enforce_publish_policy`
with a `PublishPolicyRequest` whose `artifact_len` is the sum of the **new**
bytes the commit adds (§14 q29), which runs grants, tombstones, immutability
and quota; the format actions of §4.2 run on the commit's paths, and the
first-sight hold attaches to the commit row as it does to a version row.
`PublishRequest` and every other kind are unchanged. The NDJSON body is
read as a stream, one line per operation: a line above 1.5 MiB (a 1 MiB
regular file in base64 and its JSON) or a commit above 100 000 operations
is refused `413`, a path is at most 1 024 bytes, and the regular files of
one commit at most 1 GiB decoded, because a commit sends every operation in
one body (`_commit_api.py:932-967`). Grants, tombstone, hold and the parent
check run on the `header` line, before any file line is read, so a commit
that will be refused writes nothing (§14 q56). Each `file` line is decoded straight to its
content key once its bytes are counted against the quota; the handler keeps
(path, SHA-256, git blob SHA-1, size) per operation, and feeds the
idempotency hash as it goes (§14 q46). The commit itself is then one
database transaction holding the branch's ref row locked for the branch
move: the commit row, the new tree rows and the move. The quota needs no
lock: it was reserved atomically at the batch. It is idempotent on (parent, header,
operations): `upload_large_folder` retries a commit it did not hear back
from (`_upload_pipeline.py:685`), and the retry finds the same commit and
answers its `commitOid` instead of creating a second one. A promoted object
that no commit references after 24 hours (a refused commit, a crash between
completion and commit, an upload never committed) is removed by a sweep of
the hosted content key space; staging that was never completed is reclaimed
by the existing `delete_stale_staging`. Hosted objects carry no artifact
meta row, so cache eviction never removes one.

**P4: a commit id.** The instance computes the id git would: the hash of a
git commit object over the tree, the parent, the author and committer line
(a random per-publisher pseudonym as both name and `<pseudonym>@<registry>`
address, never a username, a display name or an email, and the commit time,
`+0000`; §9 says why, §14 q26) and the message
(`summary`, then a blank line and `description` when there is one). The tree
is built the way the Hub stores the same files, from the upload mode the
instance itself chose at `preupload` (the client follows it,
`_commit_api.py:771-785`): an `lfsFile` is a blob of its
LFS pointer (`version https://git-lfs.github.com/spec/v1`, `oid sha256:…`,
`size …`), a `file` is a blob of its bytes, every entry mode `100644`, one
tree object per directory, and trees are stored by their SHA-1
(`hf_trees`), so a commit that changes one file of a 100 000-file dataset
writes only the trees on that file's path, and assembly reads the parent's
trees one directory at a time, never the whole file list (§14 q45). Every
tree holds a `.gitattributes` at its root:
`create` writes the repository's initial commit with one, as the Hub does,
and the commit assembly keeps it marking every LFS path, so a later git
surface finds the pointer blobs covered (§14 q25). Only hashes are computed:
the blob ids go in the `hf_trees` entries; `hf_commits` stores the root tree id,
the parent, the pseudonym, the commit time in seconds and the exact message
bytes, everything the commit object is rebuilt from; and no git object is
written. A hosted id is then the same kind of id the Hub hands out for a
proxied commit, which a `hybrid` registry mixes, and serving hosted
repositories over git later needs no re-key (§3, §14 q11).

**P5: Xet is refused with an instruction.** A client with `hf_xet` asks
`xet-write-token` before anything else. The instance answers `403` with
*"this registry does not accept Xet uploads; set HF_HUB_DISABLE_XET=1"*.
Whether `hf_xet` (a Rust wheel) prints that message or a generic one could
not be read from source; §6.8 case 17 observes it, and the registry page
puts the variable in its first publish snippet either way.

### 5.7 Hybrid: who owns a name

```mermaid
flowchart TD
    R["request for repo R on a hybrid registry"] --> L{"R created here?"}
    L -->|yes| H["served from here only:<br/>refs, tree, files; the Hub is never asked about R"]
    L -->|no| U["proxied, exactly as §5.2"]
    C["POST api/repos/create R"] --> E{"does the Hub have R?"}
    E -->|no| OK["created: releases:publish"]
    E -->|yes| CL{"huggingface:repo:claim?"}
    CL -->|yes| OK2["created; the upstream R is<br/>no longer reachable through this registry"]
    CL -->|no| X["403 with the reason"]
    E -->|"cannot ask, or 401 with an unverified token"| X503["503: fail closed"]
```

RFC 0039's rule for devfile stacks, for the same reason: a repository is a
tree of files at commits, and mixing the Hub's commits with this instance's
under one name would give a reader a `main` from one side and a tag from
the other. **Because ownership is decided per repository at creation and a
created repository never falls through, no read of a hosted repository can
reach the Hub, and no hosted commit can be shadowed by an upstream one.**
The claim is a separate verb because taking `meta-llama/Llama-3.1-8B` here
replaces it for every user of the registry; creation fails closed (`503`)
when the Hub cannot be asked, rather than guessing that the name is free.
"Cannot be asked" includes a `401`: the Hub answers a missing repository and
a dead operator token with the same `401` (§5.1), so a `401` counts as
"absent" only when `/api/whoami-v2`, cached for five minutes, says the
operator token is good (§14 q30); otherwise it is a `503`, so an expired
token cannot make every name look free. The refusal text is the same for a
name the Hub has and a name the token cannot see, so a publisher learns
nothing about private repositories from it. A repository deleted here
(RFC 0016) keeps its name spent and never falls through to the Hub.
A cached proxied copy of a name later claimed stays in storage until evicted
and is not served.

---

## 6. Detailed design

### 6.1 `crates/core`

- `entities/registry_kind.rs`: `RegistryKind::Huggingface` (`"huggingface"`)
  in `ALL`; `listing_filter()` returns `Filtered` for `tree`, `paths-info`,
  `revision` and `refs`, the path filter itself living in the kind's
  `blocking::strip` arm (§5.5); `fetchable_by_version()` returns the
  `FetchSupport` variant whose sub-coordinate is the path (a commit is a
  version, a file a path in it); `readme_support()` returns
  `MetadataLinked`: the model card is the repository's `README.md` at the
  commit, a file of its own, linked as `resolve/{commit}/README.md` and
  fetched through the kind's own `resolve` route (§5.3 L7). The kind is
  therefore not in `README_EXTRACTION_TYPES`,
  `readme_support_matches_the_extractors` stays green, and
  `explore_upstream_detail.rs`'s fixture gains the kind's linked README.
- `services/proxy/cache.rs`, for every kind: `serve_no_store` stops at
  `[limits] no_store_buffer_bytes` (32 MiB) bytes read and answers `502`
  with the reason, counted in `batlehub_no_store_refusals_total{registry}`
  (§14 q43, q54).
- `services/proxy/resolve.rs`, for every kind: `read_cached_artifact`
  reads at most `[worker] scan_max_bytes`, one at a time per process, and
  logs and counts `introspection.skipped-too-large` above it; SBOM
  introspection skips this kind (§14 q42, q54).
- `services/transfer_budget.rs` (new): the transfer budget of §5.3 L5,
  a semaphore of 8 MiB permits with per-identity and per-class shares and a
  bounded wait queue, built in `server/src/main.rs` before the actix factory
  and shared by this kind's fill, Xet staging and upload parts; the permit
  is held in `FillWriter`.
- `services/blocking/mod.rs`: `ListingContext` gains
  `huggingface: Option<&HuggingfacePolicy>`, filled at `handle.rs:1460` and
  `:2318` and in `fuzz/fuzz_targets/fuzz_listing_filter.rs:544`.
- `RegistryKind::speaks_refs()` (new, §14 q23): true for the three forges and
  `huggingface`; `is_forge()` is unchanged. Of its 13 call sites, four move to
  `speaks_refs()` because they are about refs and commits: `[registries.refs]`
  admission (`config/schema/mod.rs:4793`), `push_forge_rules`
  (`server/src/builders.rs:1015`, the `MUTABLE_REF` warning and `tag_moved`),
  the Explorer refs view (`explore/refs.rs:87`), and the allowlist's refusal
  of version ranges on commit-keyed kinds (`config/schema/allowlist.rs:99`).
  Nine stay on `is_forge()` because they are forge surfaces this kind does
  not have: the forge warnings (`schema/mod.rs:1436`), caffeine's import
  (`:3717`), `[registries.raw]` (`:4840`), `[registries.git]` (`:4886`),
  `[registries.api_reads]` (`:4959`), the git mirror (`entities/git_mirror.rs:38`),
  the release-URL rewrite (`blocking/mod.rs:739`), the forge provenance
  scanner (`security/scanners.rs:149`) and its wiring (`builders.rs:721`).
  `path_allow` is admitted by a separate `admits_path_allow()`, so
  `is_path_addressed()` and its readers (`upstream_audit`, `mise_wire`, the
  missing-timestamp hold) are untouched.
- `services/listing_synthesis.rs`: explicit arms in the four silent matches
  (`render`, `render_registry`, `render_release`, `render_artifact_document`)
  for `(Huggingface, _) => None` with a comment, because the `_ => None` default is
  the silent tier (CLAUDE.md, step 5) and this kind has no synthesised listing
  until the air-gap RFC.
- `services/forge/forge_refs.rs`: unchanged. The huggingface client
  implements `ForgeRegistry` (`resolve_ref` from `/revision/{rev}` and
  `/refs`, `commit` from `lastModified`), so `resolve_ref`, the ref store and
  `X-BatleHub-Ref-*` come as they are.
- `ports/registry/client.rs`: `fetch_artifact_from` with a `NotSupported`
  default (§5.3 L2), forwarded by `registry/guard.rs`, `registry/fanout.rs`
  and `registry/offline.rs` (in `crates/adapters`).
- `services/proxy/fill.rs`: the resume loop around the upstream stream, with
  its jittered backoff; the hasher and the byte count become fill state;
  open-ended ranged joins, closed ranges waiting for `Verified` (§5.3 L3); a
  held `blob/<oid>` served without a fill, and the fill keyed on the `oid`
  (§5.3 L4).
- `services/integrity.rs`: a `gitsha1-<base64>` token, hashing
  `blob {len}\0` before the body, through a new constructor that takes the
  length (`Hasher::with_len`, fed from `X-Linked-Size`), so every existing
  caller of `Hasher::new` and the bare-hex inference are untouched; the
  new `ChecksumAlgo` label is one more value on the integrity metrics. **A git blob SHA-1 written as bare hex would
  be read as the SHA-1 of the content and fail every small file**
  (`parse_expected_token` infers the algorithm from 40 hex characters); the
  kind emits the SRI form, and a unit test pins that the bare form is never
  produced.
- `entities/policy.rs`: `HuggingfacePolicy { repo_types, gated, private, pickle,
  remote_code }` on `HotConfig`, not on `RegistryPolicy` (per-registry
  config goes on `HotConfig`, which every literal spreads from `Default`).
- `entities/permission.rs`: `Action::HuggingfaceRepoClaim`
  (`huggingface:repo:claim`), beside `DevfileStackClaim`, with its row in
  the verb table and the authorization matrix.
- `services/local_registry/`: unchanged for every other kind. The commit
  enters the gate through `enforce_publish_policy` with a
  `PublishPolicyRequest` (`publish.rs:13,285`), as nix and pypi do; the
  first-sight hold is attached to the commit row by the same call those
  kinds make for a version (§5.6 P3).
- `services/local_registry/eco_huggingface.rs`: repository creation with the
  claim check (§5.7), preupload classification, the upload-token lifecycle,
  commit assembly (parent tree + operations → file list, commit id of §5.6
  P4), branch and tag creation, and the read-side documents synthesised from
  the database (§4.2), the `.gitattributes` of the initial commit, the commit
  transaction and its idempotency key (§5.6 P3), the per-publisher pseudonym
  (§5.6 P4). `LocalRegistryService::get_artifact` serves a hosted file from
  its content key in the registry's local key space through the same
  `validate_coordinate` funnel. Every path of a commit is checked before it
  is hashed into a tree: no NUL, newline, empty segment, leading `/`, `..`
  or `.git` segment.
- `ports/`: `HuggingfaceRepoStore` (repositories, commits, trees, the proxied tree index, refs,
  upload tokens, CAS tokens, pseudonyms, file passes), with in-memory and
  Postgres implementations.
- `services/protocols/huggingface/` (the home devfile, galaxy and helm use):
  `xet.rs`, the Xet read side of §5.4.2 — CAS token scope, the filtered-tree
  and rule-chain check per reconstruction, the reconstruction relay and its
  URL rewrite, the single-flight fetch of a xorb range, the per-range checks
  (I1), the file pass with its persisted checkpoint and verdict, the held
  last term (I2) released by the Xet hash with the `blake3` fold, the
  SHA-256 audit behind it, purge on a mismatch of either. The file pass is a lease like a
  fill's, so one replica runs it per file. `chunk.rs`, the 8-byte chunk
  header and the three schemes, lives here too, because I1 and I2 decode
  chunks and core cannot depend on adapters: `lz4_flex` is a dependency of
  `crates/core` (§8).

### 6.2 `crates/config`

- `schema/registry.rs`: `[registries.huggingface]` (`HuggingfaceConfig`,
  `deny_unknown_fields`, `JsonSchema`); `path_allow` and `[registries.refs]`
  admitted on the kind through `admits_path_allow()` and `speaks_refs()`.
- `schema/mod.rs` (`AppConfig::validate`, `validate_registry_path_allow`):
  the hard errors of §4.3; the S3 part ceiling is a warning, read from the
  effective limit.
- `schema/warnings.rs`: the ten warnings of §4.3.
- The server's config translation (`server/src/hot_config.rs`,
  `grants.rs`) carries `HuggingfacePolicy` onto `HotConfig` and the new verb
  into grants.
- `task docs:config-schema` regenerates the two committed schema files.

### 6.3 `crates/adapters`

- `registry/huggingface/` (feature `registry-huggingface`, in `default`):
  `client.rs` (`RegistryClient` + `ForgeRegistry`), `models.rs` (the
  `revision`, `tree` and `paths-info` DTOs, with every field the instance
  does not interpret kept as `serde_json::Value` so the relay stays
  byte-faithful in everything but the fields it filters), `tests.rs`.
- `PackageMetadata::checksum`: the LFS `oid` as bare hex SHA-256, or
  `gitsha1-…` for a file stored in git.
- Upstream reads: `upstream_auth` on the API and `resolve` requests only;
  the CDN hop through `UpstreamClient` (`registry/http_client.rs`), which
  re-sends every cross-origin hop through `public_only_dns` without the
  credential, not a bare client with `guarded_redirect_policy`, which on its
  own refuses only private IP literals. Every URL taken from upstream JSON
  (`casUrl`, the xorb URLs of a reconstruction) goes through
  `ssrf::ensure_public_url` first; the CAS token goes to `casUrl` only, and
  nothing to a xorb URL.
- `registry/huggingface/xet/`: the upstream half of §5.4.2 — the Hub's
  `xet-read-token`, `v2/reconstructions` with `Range` blocks, the signed
  range `GET` with exactly the signed `Range`, refetching the reconstruction
  on a `403`, `ssrf::ensure_public_url` on `casUrl` and every xorb URL. The
  chunk decoder it feeds is core's `chunk.rs` (§6.1: none, LZ4 frame,
  byte-grouping-4 then LZ4), with a fuzz target (`fuzz_xet_chunk`) because it
  parses bytes from the network.
- `sbom/extractor`: no README extractor case: the kind's README is a file
  of the repository, not of an archive (§6.1), which is what the fifth gate
  checks (`readme_support_matches_the_extractors`).
- `migrations/`: `NNNN_huggingface_repos.sql` with
  - `hf_repositories`;
  - `hf_commits` (parent, root tree sha1, pseudonym, committed_at in
    seconds, message bytes, the idempotency key; §5.6 P3, P4);
  - `hf_trees` (tree sha1, entries: name, mode, blob or tree sha1, sha256,
    size, lfs flag), content-addressed, shared across commits and
    repositories of a registry;
  - `hf_tree_entries` (registry, repository, commit, path, LFS `oid`, size,
    git blob sha1, Xet hash), the per-path index of a proxied commit,
    written page by page by the one walk per commit, with a per-commit
    `complete` marker, cursor, lease and last access (§5.2);
  - `hf_refs` (kind branch or tag, name, commit; tags insert-only);
  - `hf_upload_tokens` (token hash, registry, repository, oid, size,
    publisher, staging key, next expected part, serialised SHA-256 state and
    its format version, part and completion leases, completed flag, last part
    at, issued at, reserved quota bytes);
  - `hf_cas_tokens` (token hash, identity, registry, `(repository, commit)`
    scope, expiry);
  - `hf_file_passes` (registry, file hash, offset, serialised SHA-256 state,
    verdict, lease), and from phase 8 the Xet fold's offset and unfinished
    groups beside the audit's, and the audit's own verdict (§14 q60);
  - `hf_publishers` (pseudonym, principal), the one row an RFC 0036 erasure
    deletes;
  - `hf_xet_terms` (registry, file hash, block, terms), the upstream
    reconstruction's immutable terms (§5.4.2);

  and its `mig!` entry. `hf_tree_entries` and its walk lease ship first, in a
  phase 1 migration of their own; the other tables in phase 5, and
  `hf_cas_tokens`, `hf_file_passes` and `hf_xet_terms` in phase 7, each a
  migration of the phase that reads it. `postgres.rs` implements
  `HuggingfaceRepoStore`.

### 6.4 `crates/web`

- `handlers/proxy/huggingface/`: `read.rs` and `write.rs`, the routes of
  §4.4, `_upload` outside the auth middleware's identity requirement
  (the token is the authority, §5.6 P2), the `href`s built from
  `registry_public_base` (`common.rs:43`) so they survive a path prefix and
  a trusted forwarded origin, registered with
  `%2F` kept encoded in the revision segment until the handler decodes it
  once (§5.1: an early decode turns `refs/pr/1` into a 404), and every name
  through `validate_package_name`, every path through the same traversal
  check the forge raw route uses.
- `handlers/proxy/huggingface/xet.rs`: `/_xet/v2/reconstructions/…` and
  `/_xet/xorbs/…?token=…` under the registry, and `POST /v1/telemetry` at the
  host root (`204`, 64 KiB, the anonymous bucket), the one route this kind
  registers outside `/proxy/{registry}`, because `hf_xet` drops the path
  prefix for it, and only when a `huggingface` registry exists. Tokens ride
  in the query, which the root span (`server_factory.rs:89`) does not log;
  a test captures the span of an upload and a xorb request and asserts no
  token in it.
- `middleware/auth.rs`: a bearer starting with `hf_` is refused with the
  instruction of §4.2 and not counted by the IP ban of rejected credentials.
- `handlers/proxy/common.rs`: `Range` on artifacts, shared, so a later kind
  gets it for free; only this kind turns it on in this RFC (§14 q4,
  [TD-0008](/techdebt/0008-range-on-every-kind)).
- `lib.rs`: route registration, `kind_scope`, the `utoipa` tag.
- `extractors.rs::raw_auth_from_request`: nothing to add. The client sends
  `Authorization: Bearer`, which every `AuthProvider` reads, on every
  request but the part `PUT`s and the completion, which carry the token in
  the query.
- Request body limits: the NDJSON commit is read from `web::Payload`, line
  by line, each line at most 1.5 MiB and at most 100 000 lines (§5.6 P3); a
  part `PUT` is read from `web::Payload` after its `Content-Length` is
  checked to be exactly `chunk_size` (the last part the remainder), chunked
  encoding refused; the LFS batch at most 256 objects; `paths-info` at most
  1 000 paths; completion `parts[]` at most ⌈size / chunk_size⌉; a `tree`
  `cursor` at most 1 KiB. No route of this kind uses a `Bytes` or `Json`
  extractor on a body it does not bound first.
- Tests: `tests/huggingface.rs` and `tests/local_huggingface_registry.rs`
  (new, each with its `mod` line in `tests/main.rs`), the coverage files of
  step 9.

### 6.5 `server`, `cli`, `ui`, `helm`

- `server/src/builders.rs`: the two exhaustive matches; `push_forge_rules`
  behind `speaks_refs()`.
- `cli`: `registry suggest` suggests a `huggingface` registry when
  `transformers` or `huggingface_hub` is a dependency in `pyproject.toml` or
  `requirements*.txt`, with `max_artifact_size_bytes` set (the
  `SuggestedRegistry` field), since the block would not validate without it,
  and prints the two `export` lines; `coverage.rs` row.
- `ui/src/config/registryTypes.ts`: the snippet of §4.5, in the `ai` group
  (new in `REGISTRY_GROUPS`), plus a publish snippet on `local` and `hybrid`
  registries with `HF_HUB_DISABLE_XET=1` on its first line; a Python snippet
  that sets `HF_ENDPOINT` before the first `import huggingface_hub`, which
  reads it once at import (`constants.py`); the Explorer columns are the
  forge ones plus licence, gated and cached size, with their `en.json` and
  `fr.json` keys, and text equivalents for every chip and glyph.
- The registry page and the Setup Guide snippet set
  `HF_HUB_DOWNLOAD_TIMEOUT=60` beside `HF_ENDPOINT`: the default 10 s read
  timeout is shorter than a resume after a takeover (§14 q58).
- `ui`: `MovingRefsPanel.vue` reaches this kind through `speaks_refs()` in
  `explore/refs.rs`.
- `crates/core/src/services/security/scan_worker.rs`: byte-reading scanners
  read at most `[worker] scan_max_bytes`, new, beside `max_concurrent`,
  whose default is today's cap, `[limits].max_artifact_size_bytes` else
  500 MiB (`server/src/main.rs:439-443`), so no instance scans more or less
  than it does now. The skip is decided from the stored size or
  `lfs.size` **before** any stream is opened, never after buffering, and a
  skipped file gets `skipped: too large` on the verdict with no upstream
  fetch; `skipped: too large` follows the registry's `scanner_error` mode,
  so a fail-closed registry keeps the file held and a fail-open one serves
  it, as a scanner error does today (§14 q44, q55). Today the worker fills a `Vec` up to the limit and only
  then fails (`scan_worker.rs:934-944`). For this kind a scan job's
  coordinate is a file path at a commit, and only `.py` files are scanned;
  under `[registries.security]` a weights file is judged by `pickle` and
  `remote_code`.
- `server`: the memory limit read from the cgroup at startup, with
  `[server] memory_limit_bytes` (new) as its override, read by the transfer
  budget and the scan warning.
- `helm/batlehub/values.yaml`: a `# --` note beside `persistence` that a
  `huggingface` registry needs storage in hundreds of GiB, and one beside
  `resources` (as RFC 0056 did for git) with the memory formula of §10.3 and
  1Gi as this kind's minimum. The chart writes no memory value: each pod
  reads its own cgroup limit (§14 q52).

### 6.6 Storage

No new port beyond `fetch_artifact_from`. The S3 backend, the filesystem
backend and the router are unchanged: every key this kind writes is in a key
space they already route, sweep and evict (staging keys, `artifact:` for
Xet ranges, the registry's local key space for hosted objects; §14 q20). The
part-ceiling warning and refusal of §4.3 are the only storage-facing change,
and they protect every kind.

### 6.7 Air gap (RFC 0008-bis)

Bundles are not in this RFC, but a `local` registry inside an air gap works
with no bundle at all: models are published inside with `hf upload` from
whatever media carried them. `air_gap.rs` carries the case that an export
including a `huggingface` registry refuses it by name rather than writing an
empty section, and the kind declares `AirGap::Case` in
`registry_kind_coverage.rs`, which is what
`every_air_gap_claim_matches_the_cases_that_exist` demands of a kind that
has a case (`registry_kind_coverage.rs:495`, §14 q28). The refusal is new
code in the export (`core/services/bundle.rs`). Code pinned to a Hub commit
does not survive a republish inside: a hosted commit has its own id, so
`from_pretrained(revision="<hub sha>")` fails with `RevisionNotFound`; the
registry page says to tag the hosted commit and pin tags across the gap.
§14 q9 holds the bundle for the follow-up.

### 6.8 `tests/heavy/huggingface.sh`

A new script with `config.huggingface.toml`, `task test:huggingface-heavy`
and a `huggingface` row in the `heavy-client` matrix. The client is
`huggingface_hub==2.7.0` **with** `hf_xet` and `transformers==5.27.1` on CPU
`torch`, installed by `uv` into a venv under the run's directory from the
PyPI the suite already proxies; `HF_HOME`, `HF_HUB_CACHE` and `XDG_CACHE_HOME`
point into the run's directory so no two steps share a cache. The upstream is
the real `huggingface.co` for cases 1–10, with small public repositories
(`hf-internal-testing/tiny-random-bert`, `openai-community/gpt2`,
`hf-internal-testing/fixtures_image_utils`); cases 11–13 run against a
`huggingface` protocol in `perf/mock-upstream`, because no CI runner pulls
46 GiB. What it proves, on the wire, through the tap:

1. `hf download hf-internal-testing/tiny-random-bert` with `hf_xet` installed
   exits `0`. The client's side of the tap names one host, the instance; no
   request to `cas-server.xethub.hf.co`, `*.cdn.hf.co` or `huggingface.co`
   leaves the client; no `xet-read-token` request reaches the instance; every
   LFS blob under `HF_HUB_CACHE` hashes to the tree's `lfs.oid`.
2. The same with `--revision main`: the instance answered `X-Repo-Commit`
   equal to `/revision/main`'s `sha` and `X-BatleHub-Ref-Kind: branch`; the
   client's `refs/main` holds that commit.
3. A second `hf download` from an empty client cache issues no upstream
   request for any file (instance's tap) and moves
   `batlehub_artifact_cache_hits_total{registry="hf"}` by the file count.
4. With `openai-community/*` absent from `package_allowlist`,
   `hf_hub_download("openai-community/gpt2", "config.json")` raises
   `HfHubHTTPError` whose text contains *"403 Forbidden: blocked:"*, and the
   instance's tap shows no upstream request for `gpt2` at all.
5. `pickle = "deny"`: `snapshot_download("openai-community/gpt2")` exits `0`
   with `model.safetensors` in the snapshot and no `pytorch_model.bin`, the
   tree the client received does not name it, and a direct
   `hf_hub_download(…, "pytorch_model.bin")` raises with *"is a pickle file"*,
   with no upstream request for that path.
6. `gated = "deny"` with an upstream token: `hf_hub_download` of a gated
   repository's `config.json` raises with the gated refusal text of §4.5 and
   no `resolve` reaches the Hub.
7. A tag in the block list: `HfApi().list_repo_refs(…)` no longer names it,
   and `hf download … --revision <tag>` fails with the refusal.
8. `AutoModel.from_pretrained("hf-internal-testing/tiny-random-bert")` loads;
   then, with the instance's egress to `huggingface.co` cut and a fresh
   client cache, the same call loads again from the instance alone (the
   stale `revision` and the cached files).
9. `hf_hub_download("gpt2", "config.json")` succeeds, the instance records
   `openai-community/gpt2` and an allowlist naming only `openai-community/*`
   admits it.
10. `hf download --repo-type dataset hf-internal-testing/fixtures_image_utils
    README.md` succeeds with `repo_types = ["model", "dataset"]`, and is
    refused with `["model"]`.
11. Mock upstream, a 6 GiB LFS file whose CDN connection is reset at 3 GiB and
    whose signed URL expires after 60 s: one client download succeeds with
    the right SHA-256, the instance's tap shows exactly one
    `Range: bytes=<offset>-` with `If-Range` after a second `HEAD`, and
    `batlehub_upstream_resumes_total` moved by one, and the peak
    `batlehub_memory_allocated_bytes` of the run stays under the baseline
    plus the transfer budget, whatever the file size. The mock speaks the
    `us.aws.cdn.hf.co` shape; a live probe of `Range` and `If-Range` against
    a Xet-bridged file's `cas-bridge` URL, recorded in the run, says whether
    resume holds on the host most large files really come from.
12. Mock upstream, the same file, two clients started 5 s apart: one upstream
    body transfer, both clients complete; the tap between client and
    instance cut once mid-body makes the client retry with `Range` and
    receive `206` (its own log shows no restart from zero). During the fill,
    a `bytes=0-1023` request is answered only after `Verified`, and a
    `bytes=N-` request joins the fill at once (§5.3 L3).
13. Mock upstream, a file one byte over `max_artifact_size_bytes`: the client
    fails, no `blob/` object is promoted, the staging segments are gone.

Xet read side (§5.4.2), same client with `hf_xet` 1.8.2, against the real
Hub with `xet_above_bytes = 1_000_000` so a small public file takes the path
a 500 GB one takes:

20. `hf_hub_download("openai-community/gpt2", "model.safetensors")`
    (548 105 171 B, Xet-backed upstream) exits `0`. The client's side of the
    tap shows `xet-read-token`, `_xet/v2/reconstructions/…` and
    `_xet/xorbs/…?token=…` on the instance only, and nothing to
    `cas-server.xethub.hf.co` or `*.cdn.hf.co`; the instance's side shows
    the upstream token, reconstruction and one ranged `GET` per xorb range;
    the file's SHA-256 equals `lfs.oid` `248dfc39…a707`.
21. The same download from a second empty client cache: no upstream request
    at all, every xorb range from storage.
22. `POST /v1/telemetry` from `hf_xet` is answered `204` at the host root
    and nothing is forwarded.
23. Mock upstream (a `huggingface` CAS in `perf/mock-upstream` serving a
    synthetic 300 MiB Xet file), one byte flipped inside an LZ4 block of the
    last xorb with its lengths intact: the client does **not** finish
    (`hf_hub_download` raises after `hf_xet`'s retries on the held `502`),
    the instance logs the mismatch with the expected and computed Xet
    hash, and a second download after the mock is fixed refetches the
    purged ranges.
24. Mock upstream, a chunk header with scheme `7`: the range is refused at
    I1, never stored, and the client fails with its own malformed-data
    error.
25. A xorb URL replayed with a CAS token issued for another repository
    answers `403`; the client's re-query of the reconstruction is refused
    the same way, and no range is served.
26. Mock upstream, a synthetic 20 GB Xet file, `hf_xet` in its
    high-performance mode (reconstruction blocks of up to 16 GB, so the last
    block is a full one): the download completes, no range answers `503`
    (the 240 s hold deadline, under the client's 300 s read timeout), the
    final block is released within 30 s of the last other range the client
    received, and the
    process's peak `batlehub_memory_allocated_bytes`, which must stay under
    the baseline plus the transfer budget. This is the measurement §5.4.2
    rests on; the run also logs the pass's rate, which must exceed the
    client's (§14 q60).
27. A `pytorch_model.bin` above `xet_above_bytes` under `pickle = "deny"`:
    the reconstruction for its file hash, asked with a CAS token of its
    commit, answers `403` (§14 q32), and no xorb range of it is fetched.

Local and hybrid, same client, `HF_HUB_DISABLE_XET=1` for publishing:

14. `hf upload acme/tiny ./model` (a tiny-random-bert checkout with one
    `safetensors` file over 8 MiB, built by the suite) on a `local` registry
    exits `0`; the tap shows `repos/create`, `preupload`, `lfs/objects/batch`,
    the part `PUT`s **with no `Authorization` header** on
    `/_upload/<n>?token=…`, the completion, `verify`, `commit`; the server's
    log and spans of the run contain no token; then
    `hf download acme/tiny` from an empty client cache returns files whose
    SHA-256 match the local ones, and `X-BatleHub-Origin: local`.
15. A second `hf upload` of the same folder with one JSON file changed: the
    batch answer for the `safetensors` object carries no `actions`, no part is
    `PUT`, the client logs *"already present upstream - skipping upload"*,
    and the new commit's `parentCommit` is the first.
16. `pickle = "deny"`: `hf upload` of a folder holding `pytorch_model.bin`
    fails at `preupload` with the pickle refusal text, and no `PUT` and no
    `commit` request is made.
17. Without `HF_HUB_DISABLE_XET`, `hf upload` with `hf_xet` installed fails;
    the suite records the client's text (whether `hf_xet` relays the
    instance's *"set HF_HUB_DISABLE_XET=1"*), and no commit exists.
18. Hybrid: `create_repo("openai-community/gpt2")` without
    `huggingface:repo:claim` fails with the claim refusal; with it, the
    creation succeeds and `hf download openai-community/gpt2` afterwards
    is served `X-BatleHub-Origin: local` with no upstream request for it.
    With the operator token replaced by a revoked one, `create_repo` of a
    name the Hub does not have answers `503`, not a creation (§14 q30).
19. A part `PUT` replayed with the token after the commit, and one with a
    forged token, answer `404`; a commit naming an `oid` that was never
    uploaded answers `400` and creates nothing.
28. A publisher with no `releases:read` on `acme/tiny` uploads the same
    `safetensors` file to `other/copy`: the batch answer carries `actions`
    (no dedup across a repository it cannot read), `verify` of that `oid`
    before the upload answers `404`, and the commit succeeds only after the
    bytes are uploaded and checked (§14 q22).
29. The commit `POST` of case 14 replayed with the same body answers the same
    `commitOid`, and the repository has one commit, not two (§14 q34).
30. `HF_TOKEN=hf_…` (a syntactically valid Hugging Face token) on any read
    fails with the §4.5 text, and the IP ban's rejected-credential counter
    for the runner's address does not move (§14 q36).
31. `hf download … --revision main` with `mutable_refs = "warn"`: the client's
    stderr carries the `MUTABLE_REF` line of §4.5, from `X-HF-Warning`.
32. Mock upstream, a dataset commit of 1 000 000 files: one `HEAD` of a file
    on a cold commit answers within the client's 10 s; the tree walk runs
    once although eight `HEAD`s started together; the peak
    `batlehub_memory_allocated_bytes` stays flat (within 64 MiB of the
    baseline) through the walk; a commit of 1 000 001 files is refused with
    the §4.5 text.
33. `upload_folder` of 5 000 regular files of 900 KB on a `local` registry
    (about 6 GB of NDJSON in one commit body): the commit succeeds, the peak
    stays flat, and a crafted line of 2 MiB is refused `413` without the
    body being buffered.
34. Mock upstream, LFS files answered `cache-control: no-store` as the real
    CDN does (§5.1): a 6 GiB file is filled and cached like any other, and
    the peak stays under the baseline plus the budget (§14 q43).
35. Mock upstream, a synthetic Xet file whose `xetHash` is right and whose
    `lfs.oid` is not the SHA-256 of its bytes (an uploader's wrong
    digest): the download completes, released by the Xet hash; then
    `batlehub_xet_file_pass_total{outcome="sha256_mismatch"}` moves by 1,
    the server logs both digests, the file's ranges are gone from storage,
    and its reconstruction answers the instance's `502` for good: asked
    again past `MISMATCH_RETRY`, still `502`, and the counter does not
    move again (§14 q60, q62).

Cases 36 and 37, deleting a hosted repository, were added with phase 5
(§16.5) and live in `tests/heavy/huggingface.sh`.

38. In `tests/heavy/hf_explorer.sh` (Chrome, `heavy-browser`), against the
    mock: one whole-file reconstruction of `soak-hf/xet` (4 GiB) starts its
    file pass; while it runs, the commit's row shows `verifying` with a
    progress that grows between two reloads, the catalogue row shows a
    badge, and the `integrity` tab lists the file; the row then shows
    `verified`, and case 35's file, read on a registry of its own, shows
    `sha256 mismatch` in the tab (§14 q61).

The four proofs every kind owes, beside this one:

- **closed world**: `phase_huggingface` in `tests/heavy/closed_world.sh`,
  `hf download` of one small repository, with its `[[registries]]` block and
  CI row;
- **credential boundary**: `live:huggingface` in `authz.sh`
  (`AUTHZ_LIVE_KINDS`, `config.authz-live.toml`) from phase 1, a proxied read
  allowed with its grant and refused without; then, from phase 5, a
  hermetic phase on a `local` registry: a read and a publish allowed with
  their grants, refused without, and the claim refused without its verb;
- **air gap**: the refusal case of §6.7 in `air_gap.rs`, declared
  `AirGap::Case`; no `airgap.sh` phase until the RFC 0008-ter of §14 q9;
- **soak**: a `huggingface` arm in `perf/k6/soak_arms.js` against the mock
  upstream, `HEAD` plus ranged `GET` on a 64 MiB file, and a Xet arm that
  replays reconstruction and xorb range requests at `hf_xet`'s high-performance
  concurrency (124 in flight). Phase 1 lands a minimal arm (`HEAD` and `GET`
  on a small file), so `soak_kind_coverage` is green from the first commit
  of the kind; the ranged and Xet arms come with their phases. The soak
  measures a trend, so it catches leaks and not peaks: a **burst** scenario
  beside it starts 16 cold `snapshot_download` clients of distinct models
  on the mock against one pod at `resources.limits.memory: 512Mi` and
  asserts the peak RSS stays under the limit, with every fill above the
  budget answered `503` and retried, none killed. That is the measure q7
  waited on (§14 q47).

Not proven by this suite, and said so: the Rust `hf-hub` crate that TGI and
TEI use on inference nodes, and the `datasets` library's `load_dataset`
(and its `refs/convert/parquet` branch). Both speak the same routes; a case
for each is added when an estate reports using them through the instance.

**Deliberately untouched**, so reviewers do not go looking:

- `crates/git-serve`, RFC 0056: model repositories are not cloned (§3).
- `rules/license_gate.rs`: the rule does not change; what changes is when
  the licence becomes known (§5.5).
- `path_proxy.rs`: the kind is not a path proxy; it shares no code with
  `generic` beyond `path_allow`'s glob semantics.
- `extractors.rs`: the client already sends `Bearer`.
- RFC 0025's `generic` publish: a single file under a version is the wrong
  shape for a commit of a tree; nothing is shared but the publish gate.
- The scanners of RFC 0018: no new scanner; weights are not sent to them
  (§14 q6).

### 6.9 Docs

- `docs/registries/huggingface.md` (and its French twin): the two variables,
  the instance token in `HF_TOKEN`, why files above 50 GB need `hf_xet` and fail under `HF_HUB_DISABLE_XET=1`, what the client's
  local cache keeps after a block, the hard-coded
  `safetensors-convert.hf.space` that egress has to refuse, and sizing; a
  Hugging Face token is refused and `HF_HUB_DISABLE_IMPLICIT_TOKEN=1` reads
  anonymously; in a notebook `HF_ENDPOINT` must be set before the first
  import; `private` and the fine-grained token; across an air gap, pin tags,
  not Hub commits (§6.7).
- `docs/registries/index.md`, the generated endpoint, listing and README
  tables, the config generator, `docs/internal/authorization-matrix.md`.
- `docs/guide/configuration.md`: `[registries.huggingface]`, the
  `storage.s3-part-ceiling` warning and when it becomes an error.
- `ROADMAP.md`: an entry under *Not yet started*.

---

## 7. Security

### 7.1 Threat model

| # | Threat | Defence |
| --- | --- | --- |
| T1 | A model file that runs code on load (pickle) | `pickle`, `deny` under quarantine; listings omit what is refused (§4.2) |
| T2 | Repository code run under `trust_remote_code` | `remote_code`, same rule; the `.py` files are small and do go to the scanners when `[registries.security]` is on |
| T3 | A publisher rewrites `main` with a poisoned commit | commit pinning, `MUTABLE_REF`, `mutable_refs = "deny"`, the age gate on the commit date |
| T4 | A tag moved to a new commit | `tag_moved = "deny"` (RFC 0019) |
| T5 | The CDN or a man in the middle serves other bytes | SHA-256 of the LFS `oid`, git-blob SHA-1 of a small file, verified in flight; nothing is promoted on a mismatch |
| T6 | The client goes around the instance | §5.4: no `Location`, no Xet hint |
| T7 | The instance's token leaks to the Hub through the client | no redirect to `huggingface.co` ever leaves the instance (§5.1, §5.4) |
| T8 | The operator's Hub token leaks to the CDN | `UpstreamClient`, which re-sends the cross-origin hop through `public_only_dns` with no credential (§6.3); `ssrf::ensure_public_url` on every URL read from upstream JSON |
| T9 | Path traversal through `{path}` or `{rev}` | `validate_package_name`, the forge raw-path check, `validate_coordinate` in `ProxyService::handle`, `ensure_safe_key` in storage |
| T10 | Disk exhaustion by pulling large repositories | read grants, `path_allow`, `[registries.cache]` caps, the per-registry size ceiling; §7.5 |
| T11 | Gated weights redistributed beyond the accepting account | `gated = "deny"` by default |
| T12 | SSRF through a crafted upstream redirect, or a URL in upstream JSON (`casUrl`, xorb URLs) | `UpstreamClient` re-sends every cross-origin hop through `public_only_dns`; `ssrf::ensure_public_url` on every URL read from upstream JSON; unit test: a reconstruction naming `http://169.254.169.254/…` is refused |
| T13 | A publisher pushes a pickle or a poisoned model under a trusted name | `releases:publish` per namespace; the format actions at `preupload` and at the commit; the first-sight hold and the scanners on `.py` under `[security]`; tags immutable, so a released tag cannot be repointed |
| T14 | An upload token is leaked or replayed | 256 random bits, stored hashed, bound to one `oid`, size and repository, its own staging key, six hours idle and 24 h at most, part `PUT`s refused once completed (§5.6 P2); case 19 |
| T15 | A commit refers to bytes it did not upload (another tenant's blob), or `verify` reveals whether a SHA-256 is held | an `oid` counts as held only in a repository the caller can read; otherwise it is uploaded and checked (§5.6 P1, §14 q22); case 28 |
| T16 | A hybrid name shadows the Hub's model | `huggingface:repo:claim`, failing closed (§5.7) |
| T17 | Disk exhaustion by publishing | the quota of the publish gate on new bytes, staged and uncommitted bytes included, at the batch; the batch refuses an object over the size ceiling before any byte; staging lives 24 h at most |
| T18 | Wrong bytes of the right length over Xet, which `hf_xet` writes to disk without a hash check | I1 per range, I2 per file: the last term waits for the Xet hash; the SHA-256 is audited behind and purges on a mismatch (§5.4.2, §14 q60) |
| T19 | A CAS or upload token leaks through a log | in the query string, which the root span does not log (`server_factory.rs:89`), asserted by a span-capture test and case 14; scoped to its `(repository, commit)` pairs, 15 minutes |
| T20 | A crafted chunk from upstream attacks the decoder | header bounds checked before allocation (`MAX_CHUNK_SIZE` 128 KiB), a pure-Rust LZ4 decoder, the fuzz target |
| T21 | The Xet routes bypass file policy (pickle, `path_allow`, gated, a block issued after the token) | the reconstruction checks the hash against the filtered tree and re-runs the rule chain per request (§14 q32); case 27 |
| T22 | One registry plants Xet ranges another serves | ranges keyed under `artifact:{registry}/…`, never shared across registries (§14 q20); unit test |
| T23 | Private repositories the operator's token reads become readable by every read grant | `private = "deny"` by default, a warning on `allow` (§14 q31); integration test |
| T24 | An expired operator token makes every Hub name look free to a hybrid `create` | a `401` is `503` unless `whoami-v2` vouches for the token (§14 q30); case 18 |
| T25 | A client's Hugging Face token reaches the instance and gets its runner banned | the `hf_` prefix refused with the instruction, outside the IP ban (§14 q36); case 30 |
| T26 | A bounded range returns bytes the digest has not covered | closed ranges wait for `Verified` (§5.3 L3), case 12; on Xet, the residual of §5.4.2 and §14 q40 |
| T28 | Memory exhaustion: many cold fills, a huge tree, a huge commit body, a `no-store` answer, a crafted chunk, parallel part `PUT`s | the transfer budget and the per-structure bounds of §7.5; cases 32–34, the burst scenario, the chunk decoder's bomb test and `fuzz_xet_chunk` under `-rss_limit_mb` |
| T27 | The unauthenticated telemetry route is used to load the instance | registered only with a `huggingface` registry, 64 KiB body, the anonymous rate-limit bucket, nothing stored or forwarded |

### 7.2 Authentication and authorisation

Clients authenticate to the instance with an instance token in `HF_TOKEN`;
**a Hugging Face token sent by a client is never forwarded**: one starting
with `hf_` is refused with the instruction (§4.2), any other unknown bearer
is a rejected credential as on every kind. Grants are evaluated on the
canonical repository name (§5.2). The instance reads the
Hub with its own `upstream_auth`, so every user behind it reads with the
operator's identity: what that identity may read (private repositories,
accepted gated models) becomes readable to every holder of a read grant on
the registry. That is why `gated` and `private` default to `deny` and why
`allow` warns on both, and why the docs recommend a fine-grained token
scoped to the repositories meant to be served: accepting a model's terms is a per-person act on
the Hub, and redistributing those files inside a company may or may not be
covered by them. The decision is the operator's, and the docs say so in
those words.

Funnelling every user through one operator identity also means one rate
budget: the anonymous limits were probed (§5.1), the authenticated ones were
not, so motivation 2's "one identity and one budget" is a bet that the
authenticated budget is larger, checked by the first heavy run with a token.
Against a law like the TRACE Act, the instance does not hide who downloads:
its audit log records the identity behind every download (§9), but the Hub
sees only the operator. Whether that satisfies such a law is the operator's
question, and the registry page says so.

Publishing is authenticated on every request that changes state except the
part `PUT` and completion, whose authority is the token the authenticated
batch issued. `releases:publish` is checked at `create`, `preupload`, the
batch, and again at the commit: a grant revoked mid-upload stops the commit.

### 7.3 Input handling and injection

Upstream JSON is parsed into DTOs whose filtered fields are typed and whose
other fields are `Value`, so a malformed document fails the request rather
than being half-relayed. Repository names and paths come from the request
and are validated before they reach a storage key or an upstream URL; the
revision is decoded exactly once. A `tree` page's `Link` is rebuilt by the
instance from the upstream cursor only; the upstream URL is never echoed.
The `cursor` value is forwarded opaque and bounded in length. On the write
side the NDJSON is parsed line by line with a line-length bound; `path` in
every operation goes through the same traversal check as a read; `encoding`
other than `base64` is refused; the YAML front matter of a pushed `README.md`
is parsed with a size bound and an alias limit, and only `license` is read
from it. Every path of a commit is checked before it is hashed into a git
tree (§6.1: no NUL, newline, empty segment, leading `/`, `..` or `.git`).
Every segment of an upstream URL is percent-encoded by the client, and the
kind has its row in `reject_url_delimiters`
(`local_registry/mod.rs:331`), so a path decoding to `?` or `#` cannot move
the upstream query.

### 7.4 Secrets and cryptography

Upload and CAS tokens come from the OS random source and are stored as
SHA-256 hashes, so every replica can check them and a database dump does not
hold a usable one. The commit id's SHA-1 is git's object id, not an integrity check; the
integrity of a hosted file is its SHA-256. The upstream token lives in `upstream_auth`, masked by `config:read`
(PR 446). No new cryptography: SHA-256, SHA-1 over a git blob header and
the Xet hash's keyed BLAKE3 are integrity checks mandated by the protocol (memory: *Protocol-mandated
hashes*), and the SHA-1 is never the only check on a large file (those are
LFS, SHA-256).

### 7.5 Abuse and resource exhaustion

A single read grant can make the instance fetch up to the size ceiling per
request and hold it, which is the point of the kind and the reason grants
gate it. Bounds that hold: one fill per key cluster-wide (the lease), so a
thousand clients asking for one shard cost one transfer; one 8 MiB segment
of memory per fill; three upstream resumes per fill; the size ceiling
checked against `X-Linked-Size` before the first byte. **Memory is one
budget**: every 8 MiB this kind holds in transit (an open fill segment, a
Xet range being staged, an upload part being received) takes a permit of
the process-wide transfer budget, sized from the pod's memory limit, with a
share per identity and a deadline per 8 MiB, and what cannot get one answers
`429` or `503` with a jittered `Retry-After` (§5.3 L5, §14 q47, q51, q53). So
neither many clients nor many distinct files nor `hf_xet`'s 124 ranges can
take the process past its limit through this kind; other kinds' fills stay
outside the budget, as today, and §10.3 counts them. What is not in transit is bounded where it
is held: no tree, `revision` or reconstruction document is held whole or
cloned per request (§5.2, §14 q45, q57, q59); a commit body is read line by
line, 1.5 MiB a line, 100 000 lines, 1 024 bytes a path, 1 GiB of regular
files, gated on its `header` line (§14 q56); a batch names 256 objects at most and
reserves their declared sizes against the quota; a part is read only after
its token and `Content-Length` are checked, one in flight per token; upload
and Xet state lives in database rows, not in process maps (§14 q48); a held
final-block request holds no body, 32 per identity and 256 per file on each
replica, 240 s at most; the chunk
decoder cannot expand past a chunk's declared length. Nothing reads a whole
file back into memory: `no-store` stops at 32 MiB read, the post-fill
introspection at `scan_max_bytes` one at a time, and the scan worker's skip
is decided before any stream opens (§5.3 L7, §14 q42–q44, q54). On the write side, staged bytes count against the
quota at the batch, and staging lives 24 h at most.

### 7.6 Existing defences that still hold

Grants before any fetch, `validate_coordinate`, `ensure_safe_key`, the SSRF
guard, `serve_stale`, the rate limiter, audit records of every download with
the resolved commit, quarantine on the `.py` files.

---

## 8. Supply chain

One new dependency: **`lz4_flex`** (pure Rust, MIT, no `unsafe` in its
`safe-decode` feature; `default-features = false, features = ["std",
"frame", "safe-decode"]`, `frame` being what an LZ4 frame needs), a
dependency of `crates/core`, where the chunk decoder lives (§6.1), to
decompress Xet chunks for the SHA-256 of §5.4.2. It is the decoder the
reference implementation itself uses; its version is the newest at the time
of phase 7, recorded in `Cargo.lock` and in §16 when it lands. It enters through `cargo deny` and the
postmortem gate like any crate. A second, **`blake3`** (the BLAKE3 team's
reference implementation, the hasher xet-core itself uses), computes the
chunk and node hashes of I2's Xet hash (§14 q60, phase 8); its SIMD
back-ends are the one build-script surface it adds, and whether they are
compiled from its C and assembly sources or kept to Rust intrinsics (its
`pure` feature) is recorded in §16 when it lands. It enters through the
same gates. `huggingface_hub`, `hf_xet` and `transformers` are
installed only in the heavy suite, pinned, from the instance's own PyPI
proxy, and their versions are recorded in the suite like every other client.
The kind changes the estate's supply chain in one direction: what was pulled
from a third-party CDN on every run becomes pulled once, verified, and
recorded with its commit.

## 9. Data and privacy

The instance records, per download, the requesting identity, the repository,
the commit and the file, as for every kind (the audit log, its retention and
pseudonymisation of RFC 0036 apply unchanged). Nothing about the user reaches
the Hub: upstream requests carry the operator's token and the instance's
`User-Agent`, not the client's (whose agent string can name its torch
version and an AI agent, `utils/_headers.py:183`). No model content is
inspected beyond the file name, the hash and the README.

A hosted model is data the team chose to put here, often trained on internal
material: its weights, its card and its commit messages, with the
publisher's identity on every commit. It stays on the operator's storage,
under the registry's read grants, and leaves only through a client with
`releases:read`; it is never sent upstream, in `hybrid` included. Deleting
a hosted repository is RFC 0016's delete: the bytes go, the names stay
spent, and the audit record of who published what is kept under RFC 0036's
retention.

The commit id hashes its author line, so whatever that line holds can never
be changed without changing the id. No identifier the instance has is
opaque: `Identity.user_id` is a username, or an OIDC claim that is often an
email (`oidc.rs:280`). The author line therefore holds a random pseudonym
drawn once per publisher and kept in `hf_publishers` beside the principal it
stands for (§5.6 P4, §14 q26). An RFC 0036 erasure deletes that row: every
commit id, and the git object a later RFC rebuilds from it, stays intact,
and the pseudonym names no one once the row is gone. The commit's `summary`
and `description` are hashed too and are just as immutable; the registry
page says that commit messages must not carry personal data, because no
erasure can reach them without rewriting history, which this kind refuses
(§3).

## 10. Operability

### 10.1 Observability

Existing: `batlehub_artifact_cache_hits_total`, `…_misses_total`,
`batlehub_cached_bytes_total`, upstream latency per registry. New:
`batlehub_upstream_resumes_total{registry, outcome}` (`resumed`, `refused`
for a `200` on a resume, `exhausted`), and
`batlehub_proxy_fill_bytes_in_flight{registry}`, a gauge, because a 46 GiB fill is
invisible in a per-request histogram until it ends; for Xet,
`batlehub_xet_ranges_total{registry, source="cache|upstream"}`,
`batlehub_xet_file_pass_total{registry, outcome="verified|mismatch|sha256_mismatch"}` and
`batlehub_xet_held_requests{registry}`, the gauge of requests waiting on I2;
`batlehub_xet_unverified_partial_reads_total{registry}`, the reads of §14
q40's residual. For memory, the signal to alert on already exists:
`batlehub_memory_resident_bytes` against the pod limit (`server/src/allocator.rs`,
documented today for contributors only, here on the registry page with the
alert at 85 %; it is jemalloc's figure and excludes non-heap memory, so the
page also names the container's working set as the alert of record); new
are `batlehub_memory_limit_bytes` (the limit the budget was sized from),
`batlehub_transfer_budget_permits{state="held|waiting"}`,
`batlehub_transfer_budget_refusals_total{class}`,
`batlehub_no_store_refusals_total{registry}` and
`batlehub_introspection_skipped_total{registry}`, and
`batlehub_proxy_fill_active` gains a `registry` label (a change to an
existing series, which the changelog names), so an operator sees a budget
saturating before anything is killed.

### 10.2 Failure modes

| Failure | What the client sees |
| --- | --- |
| Hub unreachable, file cached | served |
| Hub unreachable, branch | last commit, stale header (§4.2) |
| Hub unreachable, nothing cached | `502` with the upstream error; the client falls back to its own cache, then raises |
| Upstream reset mid-file | nothing, up to three resumes; then the body ends in an error and the client retries with `Range` |
| Upstream replaced the object between resumes | the fill fails, nothing promoted, the next request starts a new fill |
| Hub rate limit | `429` relayed with `RateLimit` headers; the client parses them (`utils/_http.py:86`). Not observed yet (§5.1): case 2's run records the first one met |
| Storage full mid-fill | the fill fails, its segments are deleted, the client gets an error |
| The replica running a fill restarts (a rolling deploy) | another replica takes the lease over and fetches the file again from zero; the clients' own retries carry on. The cost is one more transfer per in-flight file, owed as TD-0009 |
| The replica running a Xet file pass restarts | another replica takes the lease and resumes from the persisted checkpoint; the held requests poll the verdict and are answered when it lands |
| Transfer budget full | a new fill, Xet range or part waits up to 5 s, then `429` (download) or `503` (Xet, upload) with a jittered `Retry-After`; `http_get` retries the first, `hf_xet` and `http_backoff` the second; joiners of running fills are unaffected |
| A slow peer trickles a segment or part | cut after 120 s without its 8 MiB; the permit is returned, the fill resumes, the part is retried |
| Upstream stalls mid-file | a 10 s idle read is a reset; the first resume is immediate, inside the client's 10 s read timeout, which the registry page raises to 60 s |
| The process is OOM-killed anyway (`[server] memory_limit_bytes` set above the pod's real limit, or another kind's fills) | every in-flight download through that replica breaks: `hf download` retries with `Range: bytes=N-`, served uncached from that offset because the restarted fill is behind it (§5.3 L3, TD-0009); `from_pretrained` falls back to the local cache or raises. Integrity holds: no last segment or block was released unverified |
| Postgres unreachable | proxied files already cached are served (fills without a lease, RFC 0048-bis R10); every route that checks a token or a commit row (Xet, the write side, hosted reads) answers `503` |
| Xet file pass finds a mismatch | the held final-block requests answer `502`; `hf_xet` retries and fails; ranges purged |
| Hub's CAS unreachable, ranges cached | served from the stored terms (`hf_xet_terms`), which do not expire; only a range not held needs the CAS |
| Storage full mid-upload | the part `PUT` fails with `503` and `Retry-After`, which `http_backoff` retries (it does not retry `507`, `utils/_http.py:615`), then raises; staged parts are swept after 24 h |
| The ingress cuts the completion request (a long promotion on S3) | the client retries the completion with `http_backoff`; completion is idempotent and single-flight, so the retry waits for the same promotion |
| The instance token expires before the commit (a short-lived OIDC token, a multi-hour upload) | `401` at the commit; a rerun within 24 h finds every object promoted and skips its upload; CI uses a long-lived instance token for publishing, which the registry page says |
| The commit `POST` times out at the client after it committed | the client's retry answers the same `commitOid`, no second commit (§5.6 P3) |
| Commit refused by the gate | the client raises with the gate's reason; its objects stay promoted but unreferenced, and a corrected commit within the day re-uses them; after 24 h the unreferenced-content sweep removes them |
| Hub unreachable during a hybrid `create_repo` | `503`, nothing created (§5.7) |
| Two pushes to one branch at once | the second commit's `parentCommit` is stale: `412`; `upload_folder` without `parent_commit` is serialised by a row lock on the ref instead |

### 10.3 Performance and capacity

Disk is the cost. A team that uses four 8B-class models at two commits each
holds about 130 GB before dedup, less when the commits share shards; one DeepSeek-V3-class model is 641 GiB, and
twice that during the last promotion on S3 for the one file being promoted
(46 GiB at most, not the model). A file served over Xet is stored as its
ranges, about its own size, with no assembly peak; each range is read from
storage three times (I1, the file pass, serving), which §6.8's case 26
times.

**Memory** is sized by one formula, which the chart's `resources` note and
the registry page carry: the baseline (258–300 MiB idle,
`docs/contributing/testing.md:714-716`, taken as 320 MiB), plus RFC 0056's
git budget when git is served (256 MiB by default), plus the transfer
budget (what remains, at most 40 % of the limit, every byte this kind holds
in transit), plus `no_store_buffer_bytes` × 4 and one introspection read
(`scan_max_bytes`) for every kind, plus the scan worker's `scan_max_bytes`
× `max_concurrent` when the process runs the worker role (the chart embeds
it unless `worker.enabled`, which §4.3 warns about). Other kinds' fills are
outside the budget, as today, at 8 MiB each. At 1Gi without git the budget
is about 50 permits, six clients cold-pulling at full width; at 512Mi it is
under 4 and the registry is refused at load (§14 q51). Hosted repositories grow with
publishing, bounded by the quota, and are never evicted. Network: one
upstream transfer per file, whatever the number of clients and commits that
share it (§5.3 L4). CPU: SHA-256 at line rate, the same
per byte as every kind; on Xet, BLAKE3 on every core for I2 and one core
of SHA-256 for the audit, which no longer holds a client (§14 q60). The soak arm (§6.8) is the regression signal for
memory under ranged reads.

---

## 11. Alternatives considered

| Alternative | Why rejected |
| --- | --- |
| `generic` with `path_allow` over `/{repo}/resolve/**` (the literal reading of "just proxy the paths") | relays the `302` and the relative `307`, so the bytes leave the site (§5.1); no commit, so no block; no Xet stripping, so `hf_xet` bypasses it entirely |
| Ask users to set `HF_HUB_DISABLE_XET=1` instead of stripping hints | a policy the instance cannot see being followed; one notebook without it goes around the proxy, and the heavy suite could only prove the configured case |
| Refuse files above 50 GB | the Hub allows 500 GB and recommends splitting under 200 GB, so files between 50 and 200 GB are within its own advice; a model team would meet them and have to bypass the instance |
| Let Xet pass through for files above 50 GB (keep the Hub's hints) | the bytes would leave the site to `cas-server.xethub.hf.co`, uncached and unverified, for the largest and most expensive files; only the metadata policy would still apply |
| Xet for every Xet-backed file, at any size | two storage forms for one file whenever a client without `hf_xet` asks too, and the HTTP path's `Range`, resume and fill machinery duplicated in a second transport for files that do not need it; `xet_above_bytes = 0` keeps it available (§14 q16) |
| Rebuild the whole file and serve it over HTTP | `huggingface_hub` refuses any file above 50 GB over HTTP, whoever serves it |
| Check the Xet merkle hashes (BLAKE3) instead of the SHA-256 | catches a bad range earlier, per xorb, but a partial xorb range has no hash to compare with; the SHA-256 the Hub publishes covers every byte the client writes (§14 q17). **Reopened and taken by §14 q60** for the file's hash, not the xorbs': `xetHash` covers every byte too, and hashes in parallel |
| Serve `HEAD` with a redirect to the instance's own `GET` | the client stops at the first answer carrying `X-Linked-Etag` and takes `Location` as the download URL: it works, but a `200` is one hop less and leaves no `Location` that a path prefix can break |
| Mirror repositories with git + LFS (RFC 0056's machinery) | LFS is out of RFC 0056, and the libraries do not use git; it would mirror whole repositories (up to 4.8 TiB among those probed) where the client asks for files |
| Cache under `{repo}/{commit}/{path}` without content addressing | every commit of a model would store its unchanged shards again; the router's `blob/<sha256>` makes dedup free |
| A dedicated model scanner (picklescan, modelscan) in the worker | a scanner of pickle opcodes is a heuristic over an executable format; refusing the format is a rule with no false negatives, and safetensors exists precisely to make that rule practical. A scanner can come later for `warn` estates (§14 q6) |
| A separate RFC for local and hybrid mode | considered and reversed: the read side has to synthesise `revision`, `tree` and `refs` from a database for hosted repositories anyway, and the byte-less publish body and claim rule shape the tables the proxy half creates. Deciding them together avoids a migration that a later RFC would have to rewrite |
| A `PublishBody` enum through `PublishRequest` | about 50 construction sites to rewrap for one kind, and the validator, store and SBOM steps all read the bytes; `enforce_publish_policy` is the entrance the path-addressed publishers already use (§14 q29) |
| Refuse a limit above the S3 part ceiling at load, for every kind | stops an instance that runs today from starting after the upgrade, for a file it may never hold; a warning and a refusal before the first byte protect the same thing (§14 q27) |
| Commit ids that are not git hashes, re-keyed if git ever comes | a re-key costs every client a re-download and orphans the block list and audit rows keyed on the id, while computing git's id now costs only hashing (§14 q11) |
| Accept a push over git (smart HTTP `receive-pack` + LFS) | RFC 0056 serves upload-pack only; a receive-pack and an LFS server are two protocols the libraries never speak, for clients that already have `hf upload` |
| Offer the Hub's `multipart` transfer with S3 presigned URLs | the client would then upload around the instance, to the bucket, and the instance would see neither the bytes nor their digest before the commit |
| Hash-check at `verify` instead of in flight | a second read of up to 50 GB per object; in flight is free because the client sends parts in order |
| Answer refusals with the Hub's codes (`GatedRepo`, `EntryNotFound`) | `EntryNotFound` poisons the client's cache with a `.no_exist` marker; `GatedRepo` tells the user to accept terms on the Hub, which will not help (§4.2) |

## 12. Rollout and compatibility

- **Default behaviour**: nothing changes for an instance without a
  `huggingface` registry. The one change every instance sees is the
  `storage.s3-part-ceiling` warning of §4.3 on a limit above 83.9 GB on S3,
  with a refusal of such a file before its first byte instead of after a
  complete fill. It is a warning, not a load error, so no instance that
  starts today fails to start after the upgrade; it becomes an error one
  release later, which the changelog of both releases announces. Changes
  that reach every kind, each named in the changelog: a `no-store` artifact
  above `[limits] no_store_buffer_bytes` (32 MiB) is refused instead of
  buffered whole, and an operator who needs more raises the setting
  (§14 q43, q54); the post-fill read for SBOM and README extraction stops at
  `[worker] scan_max_bytes`, whose default is today's scan cap, so above it
  neither is extracted (§14 q42, q54); `skipped: too large` is a new verdict
  that follows `scanner_error` (§14 q55); `batlehub_proxy_fill_active` gains
  a `registry` label. The new warning `security.scan-buffer` fires on an
  instance that scans bytes with the worker in a pod too small for it,
  which the default chart is when a byte scanner is configured.
  `[server] memory_limit_bytes`, `[limits] no_store_buffer_bytes` and
  `[worker] scan_max_bytes` are new, and other kinds' fills take no permit.
- **Config migration**: none; `CURRENT_CONFIG_VERSION` does not move.
- **Database migrations**: the ten `hf_*` tables of §6.3, in the phase that reads each (§6.3);
  additive, empty until a `huggingface` registry is used. An older binary
  starts against the newer database (`set_ignore_missing(true)`,
  `db/packages/mod.rs:379`).
- **Operator prerequisites**: storage in hundreds of GiB, a Hub read token
  for gated or private repositories, and egress to `huggingface.co` and
  `*.cdn.hf.co` from the instance only.
- **Rollback**: a `local` or `hybrid` registry's commits are the only copy of
  what was published: removing the registry from the config leaves its rows
  and blobs in place, and re-adding it serves them again. For a proxy
  registry: remove the registry; cached files stay in storage until
  `[registries.cache]` eviction or an admin purge of the registry removes
  them. Clients unset `HF_ENDPOINT` and pull
  from the Hub again. Downgrading the binary needs two steps first, because
  the older binary knows neither name: remove every `type = "huggingface"`
  registry from the config (it would refuse to load), and delete every grant
  carrying `huggingface:repo:claim` (`row_to_grant` would fail on it,
  `db/governance/grants.rs:50`, breaking grant reads).
- **Clients already in use**: a client cache filled from the Hub stays valid
  through the instance, because proxied commit ids and blob etags are the
  Hub's own; a file a user downloaded before it was blocked keeps loading on
  that machine (§4.2).

## 13. Test plan

- **Unit** (`crates/adapters/src/registry/huggingface/tests.rs`, mockito):
  ref resolution from `/revision` and `/refs`; the legacy `307`; tree paging
  with an absolute upstream `Link`; `xetHash` removed from every document;
  the `gitsha1-` token for a git file and bare SHA-256 for an LFS file; the
  CDN hop without `Authorization`, through `UpstreamClient`, to a hostname
  that resolves to a private address refused; resume with `If-Range`, and a
  `200` on a resume failing; a resume through the client chain
  `builders.rs` builds (`CoordinateGuard`, fanout), not only the bare client.
- **Unit** (`services/integrity.rs`): the git-blob SHA-1 over a known blob;
  a bare 40-hex never produced by the kind.
- **Unit** (`services/proxy/fill.rs`): a reset at an arbitrary byte resumes
  and the digest matches; three resets without progress then failure, the
  counter reset by progress; an open-ended ranged join inside the open
  segment and inside a committed one; a closed range during a fill answered
  only after `Verified`, and never if the digest fails; a `bytes=N-` ahead
  of the fill served uncached from `N`; a 10 s idle read resumed at once; a
  held `blob/<oid>` served with no fill.
- **Unit** (memory, every kind): `serve_no_store` stops at the buffer
  setting on a body with and without a declared size; `read_cached_artifact`
  stops at `scan_max_bytes` with and without a stored size; the scan worker
  skips a file above its cap with no stream opened and no upstream fetch,
  and the verdict holds or serves per `scanner_error` mode; all through a
  counting storage double that fails the test past the cap. The transfer
  budget: a fill waits for a permit and is refused after 5 s with its own
  `FillError`; a joiner takes none; an npm fill takes none; a panicking
  fill returns its permit; one identity cannot take more than a quarter; a
  trickling part is cut at 120 s. That the budget is one per process and not
  per actix worker is asserted in a `server` test with two workers.
- **Unit** (`services/protocols/huggingface/chunk.rs`): a frame that
  decompresses past its declared length is refused without the extra bytes
  allocated (the bomb case); the three schemes on
  chunks built by the reference encoder's rules; a header with version 1,
  scheme 7, an oversized length, and the `XETBLOB` prefix, each refused;
  the fuzz target `fuzz_xet_chunk` in `task fuzz:check`, run with
  `-rss_limit_mb=256`.
- **Unit** (`services/protocols/huggingface/xet.rs`): the reconstruction
  rewrite keeps every term and byte range and names only instance URLs, the
  token in the query; a token cannot reach a file hash outside its scope,
  nor one the filtered tree omits, nor one a block issued after the token
  refuses (`403`, never `404`); the final block is held until the file pass
  ends and released or failed by its digest; a file pass stopped mid-file
  resumes from its checkpoint with the same digest; a purge keeps ranges
  another verified file of the same registry uses; a range of one registry
  is never served to another; `casUrl` or a xorb URL naming a private
  address is refused; a signed range above `MAX_XORB_BYTES` is refused
  before the fetch.
- **Unit** (config): every hard error and warning of §4.3; the S3 ceiling on
  a `generic` registry is a warning, read from the effective limit, and an
  existing configuration above it still loads; `[registries.refs]` and
  `path_allow` admitted on `huggingface` and still refused on `npm`.
- **Unit** (`eco_huggingface.rs`): commit assembly from parent + operations
  (add, replace, delete file, delete folder); the commit id is stable for the
  same inputs and equals the id `gix-object` (already in the tree through
  `crates/git-serve`, a dev-dependency here) computes for the same tree,
  `.gitattributes` and LFS pointers included; the initial commit of `create`
  carries a `.gitattributes` covering every LFS path of later commits; a
  path with NUL, a newline, an empty segment or a `.git` segment is
  refused; a stale `parentCommit` is `412`; the same commit twice yields
  one row and one id; a tag cannot be moved; the claim check fails closed
  when the Hub cannot be asked and on a `401` with an unverified token; the
  author line holds the pseudonym, never the username.
- **Integration** (`crates/web/tests/local_huggingface_registry.rs`, new):
  the whole write protocol of §5.6 from recorded client requests; a
  `huggingface_publish_traversal_path_returns_400` (a `path` of
  `../../etc/x` in a commit) beside the npm and NuGet ones; a part `PUT` with
  a wrong size, a forged token, an expired token, a completed token, a
  second part in flight on one token (`503`), a part re-sent below the next
  expected one answered with its ETag and nothing written, a 65th open token
  refused, a commit refused on its `header` line with no file written, a
  1 025-byte path refused, a forged token answered
  without the body read, the SHA-256 state carried across two server
  instances; a batch of 257 objects refused; quota
  on new bytes, staged bytes included; an `oid` held only in a repository
  the caller cannot read gets `actions` and `verify` answers `404`; an
  object above `xet_above_bytes` refused at the batch; no token in a
  captured span of an upload.
- **Integration** (`crates/web/tests/huggingface.rs`, new): every route of
  §4.4 with and without a grant; `HEAD` headers exactly as §4.2; `Range`
  `206`, `416`, multi-range `200`; `refs%2Fpr%2F1` decoded once;
  the write routes refused on a `proxy` registry (`405`); traversal in `{path}`
  and `{rev}` answers `400`; a grant on `gpt2` does not admit
  `openai-community/gpt2`; `private = "deny"` refuses a private repository;
  an `hf_` bearer refused with the instruction and not counted by the ban;
  every warning also in `X-HF-Warning`; `/api/whoami-v2` answers the
  caller's identity and publish namespaces; `create` with no organisation
  answers `400`; a ranged `GET` on an `npm` artifact
  still answers `200` (Range is on for this kind only, q4).
- **Heavy** (`tests/heavy/huggingface.sh`): §6.8.
- **Existing suites** that must pass unchanged: the fill tests of RFC 0048-bis
  (resume is additive behind a default that keeps today's failure), the forge
  ref tests (the resolver is shared), `registry_kind_coverage.rs`,
  `soak_kind_coverage.rs`, `authz_matrix.rs`, `openapi_contract.rs`.

## 14. Decisions and open questions

### Resolved

| # | Question | Decision |
| --- | --- | --- |
| 1 | Strip Xet hints or require `HF_HUB_DISABLE_XET`? | **Strip, server-side.** The instance can enforce what it emits and cannot enforce a client variable; the heavy suite installs `hf_xet` to prove it. |
| 2 | A default size ceiling for the kind, or a required one? | **Required.** Any default is either the 500 MiB that refuses every model or a number that silently commits the operator's disk; RFC 0019's raw ceiling made the same choice. |
| 3 | How is a refusal signalled to the client? | **`403` with `X-Error-Message` and no `X-Error-Code`.** The Hub's codes either poison the client's cache or send the user to the Hub (§4.2). |
| 8 | Local and hybrid mode in this RFC or a later one? | **In this RFC** (author, 2026-12-13), against the draft's own recommendation of a separate document: the hosted read side and the proxied one share every route, and the tables are cheaper to design once. §5.6, §5.7. |
| 12 | Which transfer does the instance offer on the LFS batch? | **`basic` for objects up to 8 MiB, `multipart` with `chunk_size` = 8 MiB above**, because a part is then exactly a fill segment, and a 46 GiB upload resumes per part instead of per file. |
| 16 | Files between 50 and 500 GB? | **The instance serves the Xet read side for them** (author, 2026-12-13): the HTTP path cannot carry them (the client refuses), and passing Xet through would send the largest files around the instance. The threshold is `xet_above_bytes`, 50 GB by default, so files that HTTP carries keep the path whose machinery exists. |
| 13 | Who owns a name on a hybrid registry? | **The side that created it, for the whole repository**, with a claim verb to take a name the Hub has (RFC 0039's rule). |
| 4 | `Range` on every kind, or only this one? | **This kind only** (2026-12-13). The code in `common.rs` is shared, but turning it on changes the answer of every artifact route, and no soak arm has sent a ranged read to the others. The rest is owed as [TD-0008](/techdebt/0008-range-on-every-kind), retired once `soak.sh` has run ranged reads against every arm. |
| 5 | Match pickle by extension or sniff the header? | **Extension** (2026-12-13). A wrong guess refuses a non-pickle `.bin`, the safe direction, and a sniff would cost an upstream read before a refusal that must also apply to listings, which carry no bytes. The gap, a pickle under an unlisted extension, is named in §4.2 with `path_allow` as the strict estate's answer. Sniffing comes if an estate reports a false refusal. |
| 6 | Should `pickle = "warn"` send pickle files to a scanner? | **No, not in this RFC** (2026-12-13). No scanner here reads pickle, and adding one to the worker image is a supply-chain decision of its own (§11). |
| 7 | A cap on concurrent fills for the kind? (superseded by q47) | **No knob before a measure** (2026-12-13). The phase 3 soak arm measures a many-file pull against the global limits; a per-kind cap is added only if it shows one is needed. |
| 9 | The air gap? | **An RFC 0008-ter once a user asks** (2026-12-13). Until then this kind carries a refusal claim in `registry_kind_coverage`, which must satisfy the air-gap gate as written, not bypass it. |
| 10 | Pre-warm by pattern? | **`path_allow` first, per-entry patterns if asked** (2026-12-13). |
| 11 | Git-compatible commit ids? | **Yes, ids now; serving git later** (2026-12-13, reopened once RFC 0056 was implemented). The id of a hosted commit is its git commit hash (§5.6 P4), computed and not written: a proxied id is already a real git hash, so a `hybrid` registry would otherwise mix two kinds of id, and a later re-key would cost every client a re-download (`X-Repo-Commit` names its `snapshots/<commit>` directory) and orphan the block list and audit rows keyed on it. `git clone` of a hosted repository stays a follow-up: `git-serve` takes any `gix_pack::Find` object source and does no I/O of its own, so it needs an object source that rebuilds commit, trees and pointer blobs from `hf_*` rows and reads small blobs from storage, and an `info/refs` route for the kind, and a `.gitattributes` covering every pointer blob (the instance's own upload-mode choice, which `git lfs` must see to smudge them); no pack is written. Trigger: a team that wants to `git clone` a hosted model. |
| 14 | Pull requests? | **Refuse `create_pr=1`** (2026-12-13), with a message that says to push to a branch instead. The hold of RFC 0018 is the review gate meanwhile. |
| 15 | `hf_xet`'s message on the Xet refusal? | **The docs by default** (2026-12-13). Case 17 is the exit criterion: if it shows `hf_xet` drops the instance's text, the token request answers with a token for a CAS endpoint that only returns the instruction. |
| 17 | BLAKE3 checks per xorb? | **SHA-256 now** (2026-12-13); BLAKE3 the first time `batlehub_xet_file_pass_total` records a mismatch. Superseded by q60, for a reason this row did not foresee: one core's rate, not a mismatch. |
| 18 | Uploads above the S3 ceiling? | **Superseded by q24** (2026-12-13, last review): a hosted object above `xet_above_bytes` ≤ 50 GB is refused at the batch, so no upload reaches the 83.9 GB ceiling. |
| 19 | `hf_xet` versions? | **The heavy suite pins 1.8.2**; a second matrix row runs 1.8.0, the oldest `huggingface_hub` 2.7.0 admits, on the Xet cases (20–25) only, so the suite does not double (2026-12-13). |
| 20 | Storage keys? | **Existing key spaces** (2026-12-13, last review): staging at `fill_staging_key(<token id>, …)`, one per upload, part `PUT`s refused once the token is completed; hosted blobs in the registry's non-evicted key space; xorb ranges at `artifact:{registry}/hf-xet/{xorb}/{a}-{b}`, so `storage =`, eviction and the sweep see them and no range is shared across registries. |
| 21 | Bounded ranges before verification? | **Only what is verified is served whole** (2026-12-13, last review): during a fill only `bytes=N-` joins it, a closed range waits for `Verified`; a Xet read not reaching the end waits for the file pass; under `verify_on_serve` a ranged hit answers `200`. | (Its `verify_on_serve` half is superseded by q49.)
| 22 | Dedup across repositories? | **Skip the upload only when the `oid` is held in a repository the publisher can read** (2026-12-13, last review); otherwise the upload and its digest check are required, and `verify` answers on the same rule. Storage dedups underneath. |
| 23 | Refs on a kind that is not a forge? | **A `speaks_refs()` predicate** (2026-12-13, last review) (forges and huggingface), §6.1 listing which of the 13 `is_forge()` call sites move; `is_forge()` unchanged. A separate predicate admits `path_allow`, so `is_path_addressed()` and its side effects (upstream audit, `mise_wire`) stay as they are. |
| 24 | Hosted files above `xet_above_bytes`? | **Refused at the LFS batch on `local` and `hybrid`** (2026-12-13, last review), with the reason in the message: serving them needs the Xet write side, out of scope (§3). |
| 25 | `.gitattributes` and the commit id? | **`create` writes an initial commit with a `.gitattributes`**, as the Hub does, and commit assembly keeps it covering every LFS path (2026-12-13, last review); `hf_commits` stores parent, author, time and message bytes. This also settles the first push to an empty repository. |
| 26 | Who is in the author line? | **A random per-publisher pseudonym** in its own table, its mapping erasable under RFC 0036 (2026-12-13, last review); §9 says commit messages are immutable too. |
| 27 | The S3 ceiling for every kind? | **A warning (`storage.s3-part-ceiling`) and a refusal before the first byte for every kind; an error everywhere a release later** (2026-12-13, last review). The check reads the effective limit (the registry's, else `[limits]`). The draft's "hard error for `huggingface` now" checks nothing: with q24 this kind never stores an object above 50 GB, so it cannot reach the 83.9 GB ceiling (§4.3). |
| 28 | Phase 1 and the kind gates? | **Every gate lands in phase 1** (a minimal soak arm and mock, the authz phase, `profile_routes`, the README extractor); the claim is `AirGap::Case` with the refusal case; until phase 7, validation caps the kind at `xet_above_bytes` (2026-12-13, last review). |
| 29 | The publish gate's entrance? | **`enforce_publish_policy` with the summed new bytes**, as nix and pypi (2026-12-13, last review); no `PublishBody` enum, `PublishRequest` unchanged; §6.1 says how the first-sight hold attaches. |
| 30 | The claim check on a `401`? | **`401` is "cannot tell" (`503`)** unless `/api/whoami-v2`, cached briefly, says the operator token is good (2026-12-13, last review); one refusal text for "exists" and "not visible". |
| 31 | Private repositories? | **`private = "deny"` by default**, a warning on `allow`, the docs recommending a fine-grained token scoped to named repositories (2026-12-13, last review), as `gated`. |
| 32 | Policy on the Xet routes? | **Each reconstruction checks the hash against the filtered tree and re-runs the rule chain** (pickle, `path_allow`, gated, blocks, age gate), as `resolve` does (2026-12-13, last review). |
| 33 | Tokens in the path? | **In the query string** (2026-12-13, last review), which the root span already drops (RFC 0012's `bh_sig`), with a test that no token reaches a span. Both clients keep the query: `huggingface_hub` uses the upload `href` as given (`lfs.py:287`, `utils/_http.py:825-835`), `hf_xet` parses the xorb URL whole (`remote_client.rs:550`, its test at `:1678`). |
| 36 | The client's Hub token and the warnings? | **Refuse an `hf_` token with the instruction, outside the IP ban; emit every warning also as `X-HF-Warning: <topic>; <message>`** (2026-12-13, last review), which `huggingface_hub` 2.7.0 logs once per topic (`utils/_http.py:1022-1043`); both mocked in §4.5, and `HF_HUB_DISABLE_IMPLICIT_TOKEN` documented for anonymous use. |
| 37 | The scan worker on large files? | **Byte scanners skip files above a cap with the reason on the verdict; a warning on an instance limit above a RAM-safe bound** (2026-12-13, last review; amended by q44 and q55). Under `[registries.security]` the quarantine of weights rests on `pickle` and `remote_code`. |
| 34 | The commit's promotion and its retries? | **Promote at upload completion; the commit is a DB transaction, idempotent on (parent, header, operations)** (2026-12-13, last review). A sweep removes promoted hosted content no commit references after 24 h; the staging sweep skips keys an unexpired token names; staged bytes count against the quota at the batch. |
| 35 | Restarts mid-transfer? | **Fills: the cost is stated (§10.2), resume after takeover is owed as [TD-0009](/techdebt/0009-fill-resume-after-takeover); the Xet file pass persists its checkpoint (offset and serialised SHA-256 state), its verdict and the CAS tokens in tables**, and replicas holding a request poll the verdict as fills poll their lease (2026-12-13, last review). |
| 38 | A cold `HEAD` against the client's 10 s? | **A cold `HEAD` asks `paths-info` for its one path**, the recursive tree filling in the background (2026-12-13, last review; the index and its `complete` marker are q57's): `DEFAULT_ETAG_TIMEOUT` is 10 s (`constants.py:37`), and the path filters need only the path. |
| 39 | Upload token expiry? | **Sliding: 6 h of inactivity, renewed on each accepted part, 24 h at most**, aligned with staging (2026-12-13, last review); a fixed 6 h demands ~2.3 MB/s for a 50 GB file. |
| 40 | A partial Xet read of a file not yet verified? | **The residual is accepted** (2026-12-13, last review): the instance cannot tell a partial read from the first block of a whole download (`download_stream_range`), and holding every range of an unverified file would fail every cold Xet download against the 300 s timeout. A partial reader during the first pass gets bytes that passed I1, not yet the SHA-256; the pass still fails and purges the file; `batlehub_xet_unverified_partial_reads_total` counts it, and BLAKE3 per xorb (q17) is taken up if that counter is ever non-zero beside a mismatch. This narrows q21 on Xet. |
| 41 | Publishing with no organisation, and `hf auth whoami`? | **`create` with no organisation is `400` with the instruction; `/api/whoami-v2` answers the instance identity with its publish namespaces as `orgs`** (2026-12-13, last review). No personal namespace is invented that grants do not know. |
| 42 | Whole-file read-back after a fill? | **None for this kind, capped for every kind** (2026-12-13, RAM review): `readme_support()` does not read the archive (the model card is a file), the kind is not in `README_EXTRACTION_TYPES`, SBOM introspection skips it; `read_cached_artifact` skips any artifact above `scan_max_bytes` (`proxy/resolve.rs:458-510` read it whole). |
| 43 | `no-store` buffers the whole file? | **Ignored for this kind, capped for every kind** (2026-12-13, RAM review): the CDN answers LFS files `no-store` (§5.1), and `serve_no_store` collected up to the registry's limit, four at a time (`proxy/cache.rs:22-24,700-728`); the huggingface client never reports it, and every kind refuses a `no-store` body above 32 MiB. |
| 44 | The scan cap and its warning? | **`min(scan_max_bytes, effective limit)`, `scan_max_bytes` = 500 MiB (today's value), the skip decided before any stream opens; the warning on `scan_max_bytes` × `max_concurrent` against `[server] memory_limit_bytes`; for this kind a scan job is a file path at a commit and only `.py` is scanned** (2026-12-13, RAM review). Amends q37. |
| 45 | Commit trees in memory? | **Never whole** (2026-12-13, RAM review): a per-path index (`hf_tree_entries`) filled page by page by one walk per commit under a lease, one-row lookups for `HEAD`, Xet and path filters, `tree` relayed page by page, `revision` through the bounded reader, 1 000 000 entries per commit at most; hosted trees content-addressed in `hf_trees`. |
| 46 | Commit and batch bounds? | **The commit is streamed, 1.5 MiB a line and 100 000 operations; regular files are written as decoded after the quota counts them; a batch names 256 objects and reserves their declared sizes** (2026-12-13, RAM review). The draft's "512 MiB" rested on the preupload chunk, which the commit does not use. |
| 47 | Concurrent transfers? | **One process-wide transfer budget of 8 MiB permits, 40 % of `[server] memory_limit_bytes` (192 MiB when unset), shared by fill segments, Xet staging and upload parts; `503` with `Retry-After` after 5 s** (2026-12-13, RAM review). Supersedes q7 and the per-registry 16-fetch cap: the failure it prevents is an OOM kill, not a slowdown. | (Sizing amended by q51, behaviour by q53.)
| 48 | State between requests? | **In rows and signatures, never in process maps** (2026-12-13, RAM review): the upload's SHA-256 state and next part in `hf_upload_tokens`, one part in flight per token; xorb URLs signed by HMAC (RFC 0012's `bh_sig` manner); the reconstruction cached per file hash and block with a TTL under an hour; held requests capped per token and file. |
| 49 | `verify_on_serve` and `warm_packages`? | **`verify_on_serve` is a validation error on this kind; warming goes through the fill** (key, lease, resume, `blob/<oid>`) (2026-12-13, RAM review). |
| 50 | Memory visible and tested? | **`batlehub_memory_resident_bytes` against the pod limit as the alert, budget gauges, a `registry` label on `batlehub_proxy_fill_active`, an OOM row in §10.2, the chart's `resources` note, and peak assertions: the burst scenario, cases 11, 26, 32–34** (2026-12-13, RAM review). The soak measures a trend and cannot see a peak. |
| 51 | Memory sizing? | **The budget is the limit minus 320 MiB of baseline minus the git budget when git is served, at most 40 %; under 4 permits a `huggingface` registry is a validation error naming the minimum; the chart documents 1Gi** (2026-12-13, RAM panel). The measured idle baseline is 258–300 MiB, not the 160 the draft assumed, and RFC 0056's 256 MiB shares the pod. |
| 52 | Where the limit comes from? | **The cgroup's `memory.max`, read at startup per pod; `[server] memory_limit_bytes` overrides it; the chart writes nothing** (2026-12-13, RAM panel): Helm cannot convert a quantity, cannot reach an external or seeded config, and the worker pod shares the proxy's. |
| 53 | The budget's scope and behaviour? | **This kind only; a fill takes its permit once, before the first byte, and returns it after its last segment (a field of `FillWriter`); joiners first, then the permit, then the lease; a quarter per identity, half for uploads, 64 waiters; 8 MiB within 120 s or cut; `429` with a jittered `Retry-After` on downloads, `503` on Xet and upload** (2026-12-13, RAM panel). `http_get` retries only `408` and `429` (`file_download.py:393-400`), and the server sets no body deadline anywhere. Amends q47. |
| 54 | The every-kind caps? | **`no-store` cut by bytes read at `[limits] no_store_buffer_bytes` (32 MiB), `502` with a counter; the introspection read bounded at `[worker] scan_max_bytes`, one at a time, README extraction skipped above it too; `scan_max_bytes` defaults to today's cap; this kind's README is `MetadataLinked`** (2026-12-13, RAM panel). Amends q42–q44: `FetchedArtifact` carries no size, and a fixed 500 MiB would have narrowed today's scan. |
| 55 | `skipped: too large` and its warning? | **The verdict follows the registry's `scanner_error` mode; `security.scan-buffer` fires only with a byte scanner configured and the worker role in the process** (2026-12-13, RAM panel). |
| 56 | Upload and commit hardening? | **A part below the next expected one gets its ETag and writes nothing; part and completion flags are expiring leases, busy is `503`; 64 open tokens per publisher; the gate runs on the `header` line; paths ≤ 1 024 bytes and ≤ 1 GiB of regular files per commit; the batch reservation is converted at commit and refunded on expiry; the ref row lock covers the branch move only** (2026-12-13, RAM panel). A part re-sent after hashing would otherwise replace hashed bytes under a matching digest. |
| 57 | The tree index's lifecycle? | **A `complete` marker, `paths-info` until it is set, upserts and a persisted cursor, eviction with `idle_days`, 2 walks per process and 1 per identity, rows of a refused commit deleted, `revision` read under 32 MiB and its `siblings` served from the complete index** (2026-12-13, RAM panel). |
| 58 | Client timeouts? | **A 10 s idle read is a reset and the first resume is immediate; a `bytes=N-` ahead of a restarted fill is served uncached from `N`; the docs set `HF_HUB_DOWNLOAD_TIMEOUT=60`** (2026-12-13, RAM panel). |
| 59 | Xet details? | **The xorb HMAC covers (`bh-hf-xorb:v1`, method, registry, token id, xorb, start, end, expiry) with the `[server.signed_urls]` key, required on this kind, and redemption loads the token row; terms in `hf_xet_terms` with no TTL, signed URLs re-asked, one re-ask on an upstream `403`; the file pass fetches what it lacks; holds counted per replica by drop guards, 240 s deadline** (2026-12-13, RAM panel). |
| 60 | I2 bound by one core of SHA-256? | **I2 checks the file's Xet hash against the tree's `xetHash`, hashed on every core; the SHA-256 against `lfs.oid` becomes an audit behind it that holds nothing** (2026-12-16, [TD-0010](/techdebt/0010-xet-pass-bound-by-one-core)). Case 26 in CI held the last term 247 s behind a pass at one core's SHA-256 rate, and the gap grows with the file. `hf_xet` checks no hash on download and the Hub binds `lfs.oid` to `xetHash` on the uploader's word, so holding the client on the SHA-256 adds only the catch of an uploader's wrong digest, which the audit still makes, after the fact (case 35). Supersedes q17. Rejected: storing each range's chunk hashes at I1 so the pass reads no byte (a sidecar object per range and its eviction, for a ceiling the parallel pass already lifts past the link); pacing the client to the pass (it removes the `503`s, not the ceiling). |
| 61 | Show the integrity check in the console? | **Yes, as its own badge on the version and catalogue rows and an `integrity` tab under Security → Scans** (author, 2026-12-16), read from `hf_file_passes` (§4.4, §4.5). Not merged into `ScanBadge`: a security scan and an integrity check fail for different reasons and are acted on by different people, and one badge would hide one behind the other. |
| 62 | Retry a file whose SHA-256 audit failed? | **No: a failed audit is final** (author, 2026-12-17). `MISMATCH_RETRY` forgets only a Xet-hash mismatch. A retried audit failure would re-run the pass, which the Xet hash releases again, so the file would be served for one pass in every minute until the audit failed again. The row is keyed on the Xet hash, so the refusal reaches every repository carrying those bytes, including one whose `lfs.oid` is right; that is accepted. The `integrity` tab lists a failure for 7 days; past that only the model page's badge still shows it. Rejected: the 60 s retry for both verdicts (the intermittent serving above). |
| 63 | Tie a re-staged range of a verified file to its hash? | **Yes: the pass keeps each verified chunk's Xet hash, by (registry, xorb, chunk index), and every range staged later is checked against them chunk by chunk** (author, 2026-12-17, "corrige tout" on the review). A verified file's range that is evicted or purged was staged again with I1 alone, so well-framed wrong bytes were served and cached with no hash tying them to the file; and the pass's 4 GiB blocks and `hf_xet`'s 8–16 GB blocks can cut one xorb into different ranges, so the client's copy was never hashed. Keyed on the chunk, not on the range, both copies are covered, and the pass is no longer the only check. Reopens q60's rejected alternative in a cheaper form: 32 bytes per chunk (about 0.05 % of the file at 64 KiB chunks, some 10 MB for a 20 GB file) in `hf_xet_chunk_hashes`, one row per term, never evicted, a failed file's rows deleted; staging hashes only the chunks that have one. A file verified before this (migration 092) has its Xet verdict reopened, so its next read runs the pass again and holds its last term. |

### Still open

None.

## 15. Implementation phases

| Phase | Content |
| --- | --- |
| 1 | The kind, config and validation (the `storage.s3-part-ceiling` warning and refusal for every kind, useful alone), `speaks_refs()` and `admits_path_allow()`, ref resolution, the API documents, `HEAD`/`GET` on `resolve` through the existing fill (cold `HEAD` through `paths-info`), Xet stripping, `UpstreamClient` and the SSRF checks, the `hf_` token refusal, `X-HF-Warning`, and the security controls at their closed defaults with the listing filter: `gated`, `private`, `pickle`, `remote_code`. Until phase 7, validation caps the kind's `max_artifact_size_bytes` at `xet_above_bytes`, so no file this phase cannot serve is admitted. The memory controls land here too, with the first file served: the transfer budget and its metrics, the cgroup limit, the two every-kind caps (`no_store_buffer_bytes`, the bounded introspection read) and `[worker] scan_max_bytes`, the tree index and its migration, the 10 s idle reset, heavy cases 32 and 34 and the burst scenario. Every kind gate lands here (q28): both `authz_matrix` inventories, `profile_routes.txt`, the `MetadataLinked` README, a minimal soak arm with the mock-upstream protocol, `live:huggingface` in `authz.sh`, the closed-world phase, and the `air_gap.rs` refusal case with `AirGap::Case`. Integration tests; heavy cases 1–6, 9, 30, 31. **Useful alone**: models pulled through the instance with `hf_xet` installed, nothing that runs code served by default. |
| 2 | The rest of policy: `path_allow`, the licence at resolve, blocked refs and tags; heavy case 7. |
| 3 | Large files: upstream resume, `Range` to the client (open-ended joins, closed ranges after `Verified`, uncached service ahead of a restarted fill), fills keyed on the `oid`, the two metrics, the ranged soak arm; heavy cases 11–13. |
| 4 | Datasets, stale serving of branches, `warm_packages`, the docs page, the Setup Guide and the Explorer columns; heavy cases 8 and 10. |
| 5 | `local` mode: its migration, repository creation with its `.gitattributes` commit, preupload, the LFS batch (dedup only across readable repositories, staged bytes in the quota, the `xet_above_bytes` refusal), upload tokens in the query with their sliding expiry and per-token staging, promotion at completion, the commit through `enforce_publish_policy` as one idempotent transaction, the unreferenced-content sweep, git-compatible commit ids with the per-publisher pseudonym, branches and tags, the hosted read side, the upload hardening of q56 (leases, re-sent parts, token cap, header-first gate); heavy cases 14–17, 19, 28, 29 and 33, the `authz.sh` hermetic phase. **Useful alone**: an air-gapped estate can host models with no Hub at all. |
| 6 | `hybrid` mode: per-repository ownership, the claim verb, failing closed on an unreachable Hub and on a `401` the `whoami-v2` check does not vouch for; heavy case 18. |
| 7 | The Xet read side for files above `xet_above_bytes`: CAS tokens (`hf_cas_tokens`), the reconstruction relay with the filtered-tree and rule-chain check, xorb ranges under `artifact:` with their staging, I1 and the staging permits of the transfer budget, the signed xorb URLs, `hf_xet_terms`, the file pass with its persisted checkpoint and I2, the telemetry route, `lz4_flex` and the chunk decoder in core, the fuzz target, the mock CAS, the Xet soak arm; the phase 1 cap lifted; heavy cases 20–27. **Useful alone** on top of phase 1: files of 50 to 500 GB, which phase 1 cannot serve. |
| 8 | I2 on the Xet hash (§14 q60, TD-0010): `blake3` in core, the Merkle fold checked against xet-core's test vectors, the parallel pass and its checkpoint, the SHA-256 audit behind it with `outcome="sha256_mismatch"`; the integrity badge, its catalogue twin and the `integrity` tab (§14 q61), with their API fields in `openapi.json`, the generated client and `en.json`/`fr.json`; heavy cases 23 and 26 again, 35, and 38 (36 and 37 went to deleting a repository, §16.5). **Useful alone** on top of phase 7: lifts the one-core ceiling of the file pass. |

Every phase leaves the tree green: the kind gates are satisfied from
phase 1, and a security control lands in the phase of the surface it
protects, never later (the format and visibility defaults and the memory controls with the
first read, the query-string tokens and the dedup rule with the write side, the
Xet policy check with the Xet routes).

## 16. Implementation notes

Where the build differs from the text above, phase by phase. Sections 4–15
are left as accepted; these notes win where they disagree.

| Phase | State |
| --- | --- |
| 1 | Built 2026-12-14; closed-world `huggingface` and `authz.sh live:huggingface` green against `huggingface.co` |
| 2 | Built 2026-12-14; heavy case 7 in the closed-world `huggingface` phase |
| 3 | Built 2026-12-14; `tests/heavy/huggingface.sh` cases 11–13 green at 1 GiB against the mock Hub |
| 4 | Built 2026-12-14; closed-world `huggingface` green against `huggingface.co` with cases 8 and 10 added |
| 5 | Built 2026-12-15; `tests/heavy/huggingface.sh local` cases 14–17, 19, 28, 29 and 33 (1 100 files in 270 s, allocated peak 146 MiB on a 139 MiB baseline) green with `hf` 2.7.0, `authz.sh huggingface` green |
| 6 | Built 2026-12-15; `tests/heavy/huggingface.sh hybrid` case 18 green with `hf` 2.7.0 against the mock Hub |
| 7 | Built 2026-12-15; `tests/heavy/huggingface.sh xet` cases 20–27 green with `hf_xet` 1.8.2 against the mock Hub's CAS at 300 MiB; the Xet soak arms' pre-flight green |

### 16.1 Phase 1: the kind, the read side, the memory controls

**What a real client found.** The first run of the closed-world phase
against `huggingface.co` failed case 6: a gated repository read without a
token answers `GET /api/models/{repo}/refs` with `401 GatedRepo`, but
`/revision/{rev}` with `200` (probed 2026-12-14, `meta-llama/Llama-3.2-1B`).
The ref resolution used `refs` alone, so the instance answered `502` before
the `gated` policy was ever read. The client now falls back to `revision`
on a `GatedRepo` refusal of `refs`, and reads the ref as a branch (the
mutable, warned reading, since `revision` does not say tag or branch); a
mockito test pins it. `huggingface_hub` 2.7.0 also calls
`GET /api/agent-harnesses` on startup; it answers `404` like every unknown
`/api/` route, and the client carries on.

**Where the build differs.**

- **Fetching a file** is one `GET` on `resolve`, the `307` and the CDN `302`
  followed by `UpstreamClient` (the CDN hop through the public-only resolver,
  without the credential), not a `HEAD` then a `GET`: the size and the etag
  the `HEAD` would give come from `resolve_metadata`.
- **Ref resolution** reads `refs?include_prs=1` once and classifies tag, then
  branch, then `refs/pr/N` (§4.2); the commit's date is the `revision`
  document's `lastModified`. In the proxy funnel the forge ref resolution
  steps aside for this kind: the handler pins the commit and streams by SHA.
- **`Hasher::with_len`** is `StreamingVerifier::with_len` in
  `services/integrity.rs` (there is no `Hasher`); `StreamingVerifier::new`
  returns `None` for a `gitsha1-` token, which every caller already treats as
  an unparseable checksum.
- **`fetchable_by_version()`** is `None` (no `FetchSupport` variant has a path
  as its sub-coordinate) and **`upstream_detail()`** is `ListVersions`, because
  `every_kind_that_answers_for_unheld_versions_can_be_asked_upstream` refuses
  `MetadataLinked` beside `None`; the client's `list_versions` names the
  refs' commits.
- **The listing-synthesis arms** are in `render`, `render_registry`,
  `render_release` and `render_artifact_document`; CLAUDE.md's
  `render_listing` does not exist.
- **More than one upstream** is refused at validation on this kind:
  `FanoutRegistryClient` forwards neither `forge()` nor `huggingface()`, so a
  fan-out would resolve no ref.
- **Validation and the memory limit.** `crates/config` cannot read the
  cgroup, so the server records the limit it read in a set-once value before
  loading the configuration; `validate()` and `warnings()` read it, so start,
  reload, the warnings endpoint and `explain-config` agree. A process that
  never read it (the CLI) skips the checks that need it, except the
  "under 4 permits" error when `[server] memory_limit_bytes` is set.
- **The S3 part ceiling** is enforced when the body crosses it, not before the
  first byte: `FetchedArtifact` carries no size. On an S3-routed registry the
  limit is capped at 83 886 080 000 bytes and the message names S3's ceiling.
  Local uploads are not checked yet (phase 5 owes it for this kind).
- **`skipped: too large`** counts the scanner as done, then follows the
  registry's `scanner_error` mode; without it a fail-open registry held the
  file as pending forever. A file neither cached nor sized is still cut while
  buffering, at `scan_max_bytes`.
- **`[registries.security]` on this kind**: byte scanners do not count for a
  `huggingface` commit (before, YARA answered "unsupported" and the default
  quarantine held every commit forever) and OSV skips the kind. **Not built:**
  scanning each `.py` file on its own, which needs a path in the verdict and
  scan-job keys (a migration).
- **Format and ref warnings** (`PICKLE_WEIGHTS`, `REMOTE_CODE`, `MUTABLE_REF`)
  travel in `X-HF-Warning` only, not on the verdict: no reason code exists for
  the first two, a `HEAD` and a document answer sit outside the verdict path,
  and a `GET` streams at the commit, with no ref facts left to judge. Owed.
- **The `hf_` refusal** applies only when no provider accepted the token and
  the path's registry is typed `huggingface`; it writes no audit row and sets
  no ban mark.
- **Write routes** on a `proxy` registry answer `404` (not registered) until
  phase 5 registers them and `405` takes over. `xet-read-token` answers `404`
  under the phase-1 cap.
- **`path_allow`**: `*` does not cross `/` (RFC 0047).
- **`whoami-v2`**: `orgs` is read from namespace grants only.
- **Shortcuts left in code** (`shortcut:` comments): `siblings` is always read
  from upstream, even once the tree index is complete; the model card is read
  from the Hub's origin only, so a card stored in LFS reads as absent.
- **Tree-index eviction** runs from `EvictionService::run_idle`: there is no
  periodic eviction loop, only the admin endpoint and the opt-in coherence
  sweep.
- **The tree index** is migration `084_huggingface_tree_index.sql`
  (`hf_tree_entries`, `hf_tree_commits`); the port `HuggingfaceRepoStore`
  holds only its methods so far, and the in-memory store lives in core beside
  its port. Every write is fenced on a live lease; a refused commit keeps a
  `refused` marker so it is not walked again.
- **`authz_matrix`** carries the routes as `NoRow`/`NoPackage` with reasons:
  its fixture runs in local mode, which this kind has from phase 5. Real rows
  are owed then.
- **Permits at 1Gi.** The formula gives about 51 permits with or without
  git's default 256 MiB budget, because the 40 % cap binds first (§5.3 L5
  corrected).

**The budget's shares are work-conserving, and a request waits 30 s
(2026-12-15, after case 26 at 20 GB).** As built first, the quarter per
identity and the half for uploads were fixed caps, and a request waited 5 s
before its refusal: a lone `hf_xet` in high-performance mode, alone on the
instance, was answered 1 652 `503`s while three quarters of the permits sat
free, and gave up on a range when its retries ran out. Now the total is the
only hard cap, so memory is bounded by the same §10.3 formula, and the
shares bind only under contention: a request within both its shares takes
any free permit; a request over one of them takes a free permit only while
no queued request is within both of its own, so whoever is under its share
is served first and a lone client takes every permit. A request waits up
to `ACQUIRE_WAIT`, 30 s, in the same queue of at most 64, then is refused
as before: `429` on a download, `503` on Xet and upload routes, with the
jittered `Retry-After`. A waiting request holds nothing but its future, and
leaves the queue when its client goes (a dropped future frees its place and
wakes the others). New: `batlehub_transfer_budget_wait_seconds{class}`, a
histogram of the time a request queued, beside §10.1's gauges and refusal
counter. The 5 s, the quarter and the half of §5.3 L5, §10.2, §13 and §14
q47 and q53 read accordingly.

**Not built in phase 1, owed:** the `server` test that two actix workers
share one budget (`run_actix_server` needs every server dependency, Postgres
included); the `security.scan-buffer` warning reads the role from the file,
not a `--roles` flag.

**Validated by a real client (2026-12-15).** Cases 32 and 34 had no heavy
case until then; both now run in `tests/heavy/huggingface.sh` with `hf`
2.7.0 against the mock Hub.

- **Case 32** (`many` part): `soak-hf/many`, a dataset commit of 1 000 000
  files paged 1 000 at a time behind `Link` cursors, and `soak-hf/many-over`,
  1 000 001. Eight `hf_hub_download`s started together on the cold commit:
  every `HEAD` answered from `paths-info`, the slowest in 100 ms (the
  client's limit is 10 s); the walk ran once (one first page, 1 000 pages)
  and completed 67 s after the first `HEAD`; the allocated peak over both
  walks was 151 MiB on a 149 MiB baseline (bound: 64 MiB above). The
  over-cap commit's next `HEAD` answers `413` with §4.5's text and its rows
  are gone. Two defects, both fixed: the cap was answered `403`
  *"more than this instance indexes"*, a policy refusal for a size limit
  (`a_commit_past_the_tree_cap_is_refused_413_with_the_cap` in
  `crates/web/tests/huggingface.rs`); and under a `memory` `[cache]` — the
  default — the tree index was the process's own map, so the first run held
  the whole tree in memory, 322 MiB more allocated at a million entries.
  The index is now always in Postgres (`server/src/stores.rs`); case 32 is
  its regression test.
- **Case 34** (`large` part): the mock's CDN answers `cache-control:
  no-store` as the Hub's does (checked first, or the case proves nothing);
  case 11's fill of the 1 GiB file is cached whole (`cached_bytes_total` +1
  GiB), a second client is served it with no CDN request, and
  `batlehub_no_store_refusals_total` never moves. Peak: case 11's, 157 MiB
  on a 149 MiB baseline. CI runs it at 6 GiB.

### 16.2 Phase 2: the rest of policy

**Most of it landed in phase 1.** `path_allow` already filtered every
listing and refused on `resolve` (`HuggingfacePolicy::judge_path`), and a
blocked commit already left `refs` and was refused by the rule chain. What
phase 2 added is the two cases phase 1 did not see.

- **A block on a ref's name.** A block whose version is `v1.0`, `main` or
  `refs/pr/1` matched nothing: versions of this kind are commits. The
  `refs` filter now drops a ref whose commit *or* name is blocked, and
  `hf_commit` refuses a blocked name before resolving it (no upstream call),
  with *blocked: ref '&lt;name>' of &lt;repo> is blocked on registry '&lt;reg>'*. A
  block on a name is not a block on the commit it points at: the commit
  still reads by its SHA and under its other refs.
- **The licence at resolve** is not written into the SBOM repository, as
  §5.5 has it. The client puts the model card's `cardData.license` in the
  metadata's `extra.license` (a list joined with ` OR `, which matches no
  single allowed licence), and `license_gate` reads it when nothing is
  recorded. Same effect on the request path, with no SBOM row for a commit
  that has no SBOM; the Explorer's licence column (phase 4) reads the same
  field. The refusal text is the rule's own
  (*blocked: licence 'other' is not on the allow list (mit)*), not §4.5's
  mock, and a card that declares no licence is refused only under
  `allow_unknown = false`, as on every kind; §4.5's mock line saying
  otherwise was wrong.

### 16.3 Phase 3: large files

**What a real client found.** Case 13 as first written passed, and showed
that a file over `max_artifact_size_bytes` was refused only once the fill
had streamed it up to the limit: the client received all but the last MiB,
and each of its retries cost another ranged upstream read. The tree gives the
size before any byte, so `hf_file` now refuses such a file at once, `HEAD`
and `GET` alike, with *&lt;path> of &lt;repo> is &lt;n> bytes, above the &lt;limit>-byte
limit of registry '&lt;reg>'*, and nothing is fetched.

**Where the build differs.**

- **`fetch_artifact_from(pkg, offset)`** takes neither `meta` nor a
  validator. The resume of L2 lives inside the Hub client: its stream holds
  the first answer's strong `ETag` and length, and on a reset, a 10 s idle,
  or a body short of the length, it sends `GET` on `resolve` again (a fresh
  signed URL), not a `HEAD` then a `GET`, with `Range` and `If-Range`. A weak
  or absent `ETag` resumes without `If-Range` and accepts only a `206` at the
  offset; the final SHA-256 is then the only check that the object did not
  change. The core uses `fetch_artifact_from` only for the uncached range of
  L3. `CoordinateGuard`, `FanoutRegistryClient` and `OfflineRegistryClient`
  forward it; the builder's chain has no other wrapper.
- **Fills are not keyed on the `oid`.** Artifact keys stay
  (registry, repository, commit, path), which eviction, purge and the
  Explorer read. Instead `StorageBackend::link_content` maps a new key onto a
  `blob/<sha256>` the router already holds, so an LFS file unchanged between
  two commits is fetched once. Two fills of one `oid` running at the same
  time under two commits still both fetch it. Linking is skipped above the
  registry's own limit, because the blob may be another registry's.
- **`Range` reaches the core through a task-local** around
  `ProxyService::handle`, not a field of `ProxyRequest` (built in about 45
  places), so every check of `handle` stays on the path. "Beyond what the
  fill has written" (q58) is more than one segment past the bytes the fill
  has received; such a `bytes=N-` is served uncached under a permit. A cold
  `bytes=N-` with `N` past the first segment therefore starts the fill and
  also reads the range uncached. A multi-range, suffix or malformed header is
  answered `200` whole; the `416` is decided in the handler after the grants,
  the ref and the rule chain.
- **Metrics**: `batlehub_upstream_resumes_total{registry, outcome}`,
  `batlehub_proxy_fill_bytes_in_flight{registry}` (all kinds, given back on
  every way a fill ends), and the `registry` label on
  `batlehub_proxy_fill_active` (in the changelog).
- **Heavy cases.** Case 12's "the tap cut once mid-body" is `curl -C -`
  through the tap (the tap cannot cut a body), which proves a `206` from a
  mid-file offset and a reassembled file with the right SHA-256. The live
  probe of `Range`/`If-Range` on a `cas-bridge` URL (case 11) is not run.
- **Soak**: three arms on a 64 MiB file of the mock (`HEAD`, closed 1 MiB
  ranges, open ranges in the last MiB); an arm's own check now fails the load
  (`checks{declared:yes}` above 98 %), not only the pre-flight.
- **Shortcuts left in code**: a ranged cache hit opens the stored file twice.

### 16.4 Phase 4: datasets, stale branches, warming, the Explorer

**What a real client found.** Case 8 passed on its first run, and showed
what "only `resolve` survives" costs a real loader. With the registry's
upstream cut, `transformers` 5.27.1 asks for three API documents that are
not cached: the repository's info (`api/models/{repo}`), the chat-template
listing (`tree/main/additional_chat_templates`) and the recursive `tree` of
`main`. Each answered `502`; `huggingface_hub` sent each of the two `tree` reads
six times, and `transformers` then carried on without them. Every file
came from `resolve`, `config.json` at `main` with `X-BatleHub-Ref-Stale:
true` and the rest at the commit it named. The load succeeds because this
loader tolerates those failures, not because the instance serves them; a
client that needs a listing fails while the Hub is down.

**Where the build differs.**

- **Heavy cases 8 and 10** are in the closed-world `huggingface` phase, not
  in `tests/heavy/huggingface.sh`. Case 8 loads with `AutoConfig` and
  `AutoTokenizer`, not `AutoModel`: they read the same documents and files
  without a CPU torch install. The egress is cut by a config reload pointing
  one registry's `upstreams` at a closed port, proven by that registry's info
  document answering `502` before the second load, with `branch_ttl_secs =
  10` so the ref is past its TTL. Case 10's refusal is on that same registry
  (default `repo_types`, no allowlist to refuse first) and is a `404` naming
  `repo_types`, not a `403`.
- **Stale.** The fallback is `huggingface`'s only
  (`forge_refs::resolve_ref_or_stale`); the RFC 0019 forges are unchanged. It
  triggers only on `CoreError::Registry` (transport, `5xx`, `429`) and needs
  `[registries.cache] serve_stale`. A Hub `401`/`403` now maps to
  `AccessDenied` (it was `Registry`), so a refusal is never served stale. A
  ref never resolved answers `502` with *upstream unreachable and nothing
  cached for &lt;repo> at &lt;rev>: &lt;the upstream error>*.
- **API documents served stale (2026-12-15).** The first build fetched the
  documents live, so with the Hub down `revision`, the info, `tree`,
  `paths-info` and `refs` answered `502` and only `resolve` survived. They
  are now kept in the metadata cache (`ProxyService::hf_document`) as the
  Hub sent them, before any filter, keyed by the commit and what was asked
  (path, `recursive`, `expand`, `limit`, cursor; the `paths-info` path
  list), hashed into `hfdoc:<registry>:<repo>:<sha256>`; `refs`, which has
  no commit, by the repository. Upstream is still asked first; on an outage
  (`HfError::is_outage`: transport, `5xx`, `429`) under `serve_stale` the
  copy answers, a branch's through `resolve_ref_or_stale`, flagged
  `X-BatleHub-Ref-Stale`. `hf_filter` runs on every answer, so a policy
  changed since the copy was made applies to it. A Hub `404` is kept too
  (`transformers` lists `additional_chat_templates`, which most commits
  lack, and expects the `404`). Each `tree` page is its own entry, and a
  document above 4 MiB is answered and not kept (§14 q45). *Not synthesised
  from the tree index*: `hf_tree_entries` holds files only, no directories,
  `lastCommit` or the Hub's cursor order, and only once a walk completed;
  serving `tree` from it would need two new listing queries and still
  differ from the Hub's bytes. A legacy one-segment name (`gpt2`) still
  needs the Hub to canonicalise it, so it is not served during an outage.
- **Warming** runs as `Identity::system()`, so the grants apply to it. The
  `WarmCoordinator` per-repository claim is not used: the fill's lease
  deduplicates. A skipped file's reason is logged only, not reported. Warming
  lists the commit's tree from the Hub and does not feed the tree index
  (`shortcut:` in `hf_warm_tree`: the whole listing is held in memory). A
  failed file is reported as `repo/path` at the commit.
- **Explorer, validated in a real browser (2026-12-15).**
  `tests/heavy/hf_explorer.sh` (CI: `heavy-browser`) reads
  `openai-community/gpt2`'s `config.json` through the instance at `main`
  and at `e7da7f2`, builds the console with an empty API base, serves it
  from `static_dir` and reads the package page in Chrome: two rows,
  `607a30d` carrying `main (branch)` and `e7da7f2` none, both `mit · not
  gated` and `1 file, 665 B cached`. Two defects first, both fixed. The
  package's own link, `/packages/{reg}/openai-community%2Fgpt2`, answered
  `400` when opened in a fresh tab: `actix_files` refuses a `%2F` before its
  fallback is asked, so every namespaced package (npm `@scope%2Fname`
  too) failed on paste or reload
  (`a_deep_link_with_an_encoded_slash_serves_the_console`,
  `crates/web/tests/spa_csp.rs`). And `main`'s commit was hidden behind
  "show pre-releases": `607a30d7…` read as PEP 440 is "607 alpha 30"; a
  full commit id is now never a pre-release
  (`version_order::a_commit_id_is_never_a_prerelease`). The page then
  opened on `e7da7f2`, not on `main`'s commit, because two SHAs sort as
  strings; it now opens on the commit `main` resolves to, else the
  newest-resolved branch's, else the newest-resolved ref's, read from the
  refs this instance resolved and put first in the list (2026-12-15,
  `the_explorer_opens_on_mains_commit`).
- **Explorer.** `gated` is per commit (per row), not a package-level fact.
  The "(N GB shared)" figure is not built, and the warned marker on a branch
  is not shown. A file of unknown size counts `0`. The licence and the gated
  flag vanish once the commit's metadata leaves the cache. The detail view
  used to draw one row per file for a multi-file kind (Maven too); rows are
  now merged per version, counts summed and a block kept.

### 16.5 Phase 5: local mode

**What a real client found.** Four defects, each passed by the in-process
suite and each found by `hf` 2.7.0 in `tests/heavy/huggingface.sh local`:

- **`/api/validate-yaml`.** `hf upload` of a folder holding a `README.md`
  POSTs the card to `/api/validate-yaml` before it uploads anything, and a
  `404` there fails the upload. The route is added: it answers `200`
  `{"errors":[],"warnings":[]}`, or `400` naming the YAML error of the front
  matter, and `405` on a proxy registry.
- **`409` without `url`.** `create_repo(exist_ok=True)`, which `hf upload`
  calls every time, reads `url` from the `409` body as from a `200`; the
  second upload into a repository failed with `KeyError: 'url'`. The `409`
  now carries `url`.
- **The registry's size limit.** The publish funnel read
  `[limits] max_artifact_size_bytes` only, so a commit on a registry set to
  2 GB met the 500 MiB instance default (case 33). It now reads the
  registry's own limit first, as the proxy does; this applies to every
  kind's local publish, as `max_artifact_size_bytes` was documented to.
- **A sweep that held a connection.** The hourly sweep's advisory leader
  pinned a pooled connection for the life of the process, and on the
  heavy suite's 5-connection pool the commit transaction timed out. The
  lock is now taken for one pass and released.

Case 17 records that the client does not relay the instance's
`HF_HUB_DISABLE_XET` instruction: with `hf_xet` installed it prints
`HTTP status client error (403 Forbidden)` for `xet-write-token` and
nothing else, so the Setup Guide snippet sets the variable first.

**Where the build differs.**

- **Tables.** `hf_repo_objects(registry, repository, sha256, size)` is
  added (content a commit of a repository references; serves `batch`'s
  held-in-a-readable-repository answer and the sweep). An upload token has
  one lease for its parts and its completion, and `completed_at` rather
  than a flag. `hf_publishers` is instance-wide.
- **Parts.** A part's `ETag` is the first 32 hex of
  SHA-256(`{token}:{part}`), not the part's SHA-256, so a re-sent part is
  answered without reading it. The hash state is kept between parts; a
  part above the next one is `409`, with no out-of-order read pass.
- **Quota.** A batch is one reservation for its sum and also counts one
  package. A commit reserves ¾ of its `Content-Length` (capped at 1 GiB of
  regular files) and refunds what it did not use; `Content-Length` is
  required (`411`), and the registry's size limit judges that bound.
- **Commits.** A regular file is written straight to its content key under
  a completed-upload row, which the commit converts and the sweep refunds.
  The idempotency key is SHA-256 of the head, the message and the
  canonical operations; a retry without `parentCommit` replays onto the
  head's parent. `commitUrl` is the repository's base on this instance,
  because `CommitInfo` parses it against `HF_ENDPOINT`. `create_tag` takes
  the revision in the path and `{tag, message}` in the body; `message` is
  not kept.
- **An `lfsFile` never uploaded** is `403` *"upload it first"*, not `400`:
  the same answer as content held only where the caller cannot read, so it
  tells nothing of other repositories.
- **`.gitattributes`.** A commit that replaces it must keep every filter
  line of the current one, in order, and add only `filter=lfs` lines (else
  `400`); the tree is not read. An equivalent rewrite of the patterns is
  refused too.
- **The model card.** The licence is read from a `README.md` sent as a
  regular file; one sent over LFS is not read.
- **The sweep** can race an upload completing the same object between its
  listing and its delete; a commit checks the object is still there.
- **Case 33** runs 5 000 files of 200 KB, not of 900 KB: q56 caps regular
  files at 1 GiB per commit (5 000 × 900 KB is 4.6 GB), and `create_commit`
  holds the whole body in memory. **Validated by a real client
  (2026-12-15):** `hf upload` of the 5 000 files (1.33 GB of NDJSON in one
  body) committed in 259 s; allocated peak 156 MiB on a 150 MiB baseline,
  server RSS 257 MiB before and 286 MiB at its peak during the commit
  (VmHWM 364 MiB over the whole `local` run); the 2 MiB line answered `413`
  after 4.8 MB of a 207 MB body.
- **`enforce_semver = true`** on a `huggingface` registry is refused at load.
- **Gates.** `preupload` and `paths-info` are read rows of the write
  inventory and are not allowlist-governed; `tree/{rev}/{path}` has no
  matrix row (the seeded repository has no folder); `_upload` is
  token-scoped and has none.
- **Deleting a repository (2026-12-15).** `DELETE api/repos/delete`
  (`HfApi.delete_repo`, `hf repos delete`, body `{name, organization,
  type}`) and the admin bulk delete of `<org>/<name>@*` run the one
  `delete_version` of every kind: `releases:delete`, the namespace and
  ownership checks, the audit row. A repository is deleted whole, so any
  version but `*` is `400`. The RFC 0016 tombstone is written first, at
  `main`'s head, as a `local_packages` row with no published row before it
  (`record_tombstone`); then one transaction drops the repository row
  (commits, refs and object rows by cascade; trees are content-addressed,
  shared and kept), records the name in `hf_deleted_repositories`
  (migration 088) and gives each object a completed upload row with no
  publisher and no reservation, so the unreferenced sweep reclaims what no
  other repository holds. Open upload tokens die, their staging deleted and
  their reservation refunded; the quota committed files used is not. An
  unknown or deleted name is `404 RepoNotFound`, which `missing_ok` reads.
  `create` of a deleted name is `410`, not RFC 0016's `409`:
  `create_repo(exist_ok=True)` reads a `409` as "exists" and its `url`.
  Heavy case 36.

### 16.6 Phase 6: hybrid mode

**What a real client found.** Case 18 passed on its first run, with one
fact the in-process suite could not show, read from `hf_api.py` 2.7.0
and seen on the wire: `create_repo(exist_ok=True)`, which `hf upload`
calls every time, treats a `403` as "may already exist" and asks
`repo_info` before giving up. Against the Hub, whose `repo_info` of a
name it has answers `200` through the proxied path, the client then goes
on to `preupload`; the write refusal there (below) is what stops it, and
it names the claim verb too. The suite drives this against the mock Hub,
whose proxied `repo_info` of `openai-community/gpt2` is a `404`, so the
client re-raised the claim refusal of `create`.

**Validated by a real client against the real Hub (2026-12-15)**, in the
closed-world `huggingface` phase (`hf-hyb`, no upstream token): `hf upload
openai-community/gpt2` without the claim saw `create` `403`, `repo_info`
`200` (the Hub's info, through the proxied side), `preupload` `403` naming
`huggingface:repo:claim`, and no batch, part or commit request. `hf upload`
of a name the Hub does not have, still without the claim: the Hub answers
the anonymous info `401`, `whoami-v2` cannot vouch for an absent token, and
`create` is `503` naming `whoami-v2` — fail-closed, nothing past it. The
closed world has no Hub token, so the vouched-`401` creation is proven only
against the mock (case 18). The claim holder then created the same name,
committed, and `hf download` read it back `X-BatleHub-Origin: local`.

**Where the build differs.**

- **Routing** reads the hosted store once per request on a `hybrid`
  registry: a repository row is "created here", whatever the caller may
  read; each side then runs its own grants. A store that cannot answer
  routes to the hosted side (whose own read fails `503`), never to the Hub.
- **Writes into a Hub repository** (`preupload`, the LFS batch, `verify`,
  `commit`, branch, tag) are `403` with the reason, after the
  `releases:publish` grant, so a caller with no grant learns nothing about
  which names are hosted.
- **The proxy path** refuses a hosted name on a hybrid registry in its
  grant step (`hf_authorize`), so a legacy alias (`gpt2`), a warm or the
  Explorer cannot reach the Hub's copy; `HotConfig::huggingface_hybrid`
  names the hybrid registries, so a `proxy` registry pays no store read.
- **The claim check** reads the info document (`model_info`), never
  `revision`: `200`, `403` and `401 GatedRepo` are "present" (one refusal
  text), `404` is "absent", a `401` without a code is "absent" only while
  `whoami-v2` vouches for the token, cached five minutes in the metadata
  cache store, anything else `503`. A claim holder is not checked against
  the Hub at all, as RFC 0039's devfile claim; an existing hosted
  repository answers `409` before the Hub is asked.
- **No upstream token** means a new name the Hub answers `401` for cannot
  be created without the claim; the `huggingface.anonymous-upstream`
  warning says so on a hybrid registry. `upstreams` defaults to the Hub
  in `hybrid` as in `proxy` (2026-12-15; at first `hybrid` needed it
  written, as every other kind still does).
- **A deleted repository (2026-12-15).** Deleted as on a `local` registry
  (§16.5). The name stays this registry's: routing and the proxy path's
  grant step read `owns_name` (a hosted or deleted repository), so a read
  is `404` and the Hub is never asked; `create` is `410`, the claim
  included. Deleting a name the Hub owns is `403` after the
  `releases:delete` grant. Heavy case 37.
- **`huggingface.publish-without-quota`** is raised for `local` and
  `hybrid` with no quota on the registry or any of its namespaces.

### 16.7 Phase 7: the Xet read side

**What a real client found.** `hf_xet` 1.8.2, driven by `huggingface_hub`
2.7.0 in `tests/heavy/huggingface.sh xet`, found two defects the
in-process suite passed, two in case 24 and one in case 23, and one
contradiction in this RFC, in case 23:

- **A malformed range held its file's readers for four minutes.** The
  client asks the whole file as one block, so every range it fetches is a
  final-block range and waits for the file pass (I2). A chunk of scheme 7
  failed I1 inside the pass, which treated it as a transient error: it
  checkpointed, stopped, and was started again every 15 s by the held
  requests, each time failing the same way, until every hold answered
  `503` at 240 s and the client retried into the same wait. An I1 failure
  in the pass now ends it `mismatch`, purges the file's ranges and answers
  the held requests `502` at once (`a_malformed_final_block_range_fails_the_pass_and_is_not_held`).
- **A request that followed a failed fill was told the range was held.**
  A request that found another holder's fill lease on its range waited for
  the lease to end and then carried on whatever the end was, so it went on
  to wait (I2) or to read a range nobody stored. It now returns the
  leader's refusal.
- **Ranges of a failed file outlived its purge.** `hf_xet` holds dozens of
  final-block URLs at once and keeps retrying them; one fetched after the
  pass purged the file was staged from upstream again, and when its hold
  then ended on the per-identity cap rather than on the verdict, it stayed
  in the cache (two ranges left in case 23). A final-block URL of a file
  whose pass ended `mismatch` is now refused before any upstream fetch, and
  a range staged meanwhile is deleted whatever ended its hold.
- **A mismatch verdict cannot be both final and retried.** §5.4.2 says a
  file that does not match is refused for good; case 23 says a download
  after the upstream is fixed fetches the purged ranges again. The build
  takes case 23's side with a bound: a `mismatch` verdict refuses the file
  for `MISMATCH_RETRY` (60 s), after which the next reconstruction forgets
  it and runs a new pass against upstream. A CDN that served one bad byte
  is not the file's last word, and the cost of a persistently bad upstream
  is one full read of the file per minute while clients keep asking: in
  case 23 the client retried its `502`s for minutes, and one to three
  passes ended `mismatch` depending on the run.

What the run measured, on the wire and in the mock's counters:

| Case | Evidence |
| --- | --- |
| 20 | `HEAD …/resolve/main/model.safetensors`, `xet-read-token`, `_xet/v2/reconstructions/{hash}` (`Range: bytes=0-314572799`, one block) and 75 `_xet/xorbs/…?token=…` `206`s through the tap; the mock's xorb host asked 75 ranges for the 75 the instance recorded, token and reconstruction twice (client and pass); `batlehub_xet_file_pass_total{outcome="verified"}` +1; `batlehub_xet_held_requests` back to 0; SHA-256 = `lfs.oid` |
| 21 | second empty client cache: the mock's CAS and xorb host asked nothing |
| 22 | one `POST /v1/telemetry` at the host root, `204` |
| 25 | a xorb URL with another repository's CAS token `403`, the reconstruction with it `403`, no xorb fetched upstream |
| 26 | `HF_XET_HIGH_PERFORMANCE=1`: 75 final-block ranges, the longest held 36.6 s; allocated peak 167 MiB on a 147 MiB baseline, budget 408 MiB |
| 27 | `pytorch_model.bin`'s reconstruction `403` naming the pickle rule; the mock's CAS asked nothing |
| 24 | the scheme-7 range `502`, never recorded; the pass ends `mismatch`; the client fails with `502 Bad Gateway` from the instance, not a malformed-data error of its own (the instance refuses first) |
| 23 | the client fails on `502`s; the server logs the mismatch with `expected` and `computed`; no range left recorded; once fixed and 60 s on, a new download refetches and is verified |

Sizes are scaled: §6.8 asks 548 MB from the real Hub for 20–22 and 20 GB
for 26; the suite serves one 300 MiB Xet file from the mock
(`HEAVY_HF_XET_BYTES`), because the mock is what lets every upstream
request be counted and a runner keeps two copies of the file (the
instance's ranges and the client's). Case 26 at 20 GB (2026-12-15, a debug
server, 51 permits): **fails**. After the URL fix below, `hf_xet` asked one
16 GB block, the transfer budget answered 1 652 xorb requests `503`
(*"retry shortly"*, RFC 0048-bis's refusal past 5 s or 64 waiters) beside
2 967 served, and the client gave up on one range after its retries. At
300 MiB the same client asks 75 ranges and passes. Whether one identity in
high-performance mode should be queued rather than refused is a decision
about the budget, owed; CI runs case 26 at 20 GB and will be red on it
until then. *Decided the same day* (§16.1: work-conserving shares, a 30 s
wait). Rerun with it (debug server, 1 534 s): it still fails, now on the
I2 hold cap and not on the budget. Every one of the 331 `503`s was a
final-block range (`&file=`), and none of the ~4 350 other ranges was
refused; most answered in under 1 s after staging, which is the
32-per-identity hold cap, and eight after ~30 s. Lifting that cap for a lone
identity (a second run, 1 667 s, reverted) moved the failure to the
database: every held request reads its verdict every 250 ms, and ~124 of
them on the suite's 5-connection pool logged 16 074 slow acquires before
`hf_xet` failed on a connection error. What is owed is one verdict read per
file per replica shared by its holds; only then can the hold cap follow the
budget's rule.

**Validated by a real client against the real Hub (2026-12-15).** The
closed-world `huggingface` phase reads
`hf-internal-testing/tiny-random-gpt2`'s `model.safetensors` (453 864 B, a
Xet file on huggingface.co) through `hf-xet`, a registry whose
`xet_above_bytes` is 100 000, with `hf_xet` and telemetry left on: the
wire shows `xet-read-token` `200`, one `_xet/v2/reconstructions` `200`, one
`_xet/xorbs` range `206` and `POST /v1/telemetry` `204`, all on the
instance; the closed world refused nothing; the file's SHA-256 is its
`lfs.oid` (`8111d5af…`) and `batlehub_xet_file_pass_total{outcome="verified"}`
moved by one. Not provoked against the Hub: its `403` on an expired xorb
URL (its URLs outlive a test run). It was met against the mock, by
accident: case 26's first 20 GB run signed xorb URLs for the CDN's
shortened 60 s, the client asked one 16 GB block, and 217 xorb ranges found
their upstream URL expired. The instance answered each `403` *"the upstream
URL of this range expired; ask the reconstruction again"*, `hf_xet` asked
the reconstruction again nine times and got fresh URLs each time, and still
lost the race against 60 s. The mock now signs Xet URLs for the Hub's hour
(`--hf-xet-url-ttl-secs`).

**What case 26 at 20 GB found (2026-12-15).** The instance signed every
xorb URL with its CAS token's expiry, 15 min; the Hub's token lives 900 s
too, but its xorb URLs 3 599 s (both measured that day). A 16 GB block in
high-performance mode outlived the token: the first range asked after it
was refused `403` in 2 ms and `hf_xet` failed the download, where the Hub
would have served it. A xorb URL now lives `XORB_URL_TTL` (50 min, the
upstream URL's own keep) from its reconstruction, and redeeming it accepts
the token's row up to that long past the token's expiry; the token itself
still dies at 15 min for reconstructions, so a revoked grant still stops
the next block (§14 q32), but a block already handed out runs to its end,
as on the Hub. `a_xorb_url_is_served_after_its_cas_token_expired`
(`crates/web/tests/huggingface_xet.rs`) is its regression test.

**Where the build differs.**

- **No BLAKE3.** Chunk, xorb and file hashes are not checked: the
  instance checks the file's SHA-256 against `lfs.oid` (I2), as §8 and
  §14 q17 allow until a mismatch is ever recorded. `lz4_flex` is 0.14.2,
  `default-features = false` with `std`, `frame`, `safe-decode`,
  `safe-encode` and `checked-decode` (no `unsafe` compiled; a malformed
  block is an error, never a panic), one transitive crate (`twox-hash`).
- **Upstream xorb URLs** are kept for 50 minutes in the metadata cache
  store, keyed per registry, xorb and byte range, beside the terms of
  `hf_xet_terms` (stored without URLs, insert-only). A reconstruction is
  answered from the stored terms only when every range they name is held;
  otherwise upstream is asked again, which refreshes the URLs (§14 q48,
  q59). An upstream `403` on a fill drops the URL record and answers the
  client `403`, so the client's own re-ask fetches a fresh one.
- **The xorb URL** carries the CAS token and its own expiry, 50 min from
  the reconstruction (`XORB_URL_TTL`), not the token's 15; the HMAC
  (`bh-hf-xorb:v1`, per-registry subkey, previous secrets accepted) covers
  method, registry, token id, xorb, byte range, expiry and, on a final
  block, the file hash (`&file=`), which is what marks a request to hold.
- **Holds** are 32 per identity and 256 per file on each replica, counted
  by guards released on drop, polled every 250 ms; every 15 s a held
  request makes sure a pass runs; `503` after 240 s.
- **The pass** asks upstream in 4 GiB blocks, checkpoints every 256 MiB or
  30 s and on any error (a term that fails half-way hashes into a copy, so
  the checkpoint is always at a term boundary), and holds a 10-minute lease
  named for the replica, so a restarted replica takes its own lease back at
  once. Its verdict is keyed on (registry, Xet hash), not per repository.
- **A mismatch purges** every range named by the file's stored terms,
  including a range another, verified file shares; that range is fetched
  again on its next read (a recorded `shortcut:`).
- **`[server.signed_urls]` is required** of `proxy` and `hybrid` registries
  only: a `local` one serves no Xet (§4.3 says any).
- **Telemetry** is answered at the host root and under
  `/proxy/{registry}/v1/telemetry` (a host-routed registry); the route is
  always registered and answers `404` when no `huggingface` registry is
  configured at request time. Its anonymous bucket is a process-wide
  120 per minute per IP in the handler, since the route has no registry
  whose rate limit could apply. `hf_xet` sends the CAS token on it, which
  the auth middleware does not read.
- **Eviction (L6).** Each stored xorb range has a cache row
  (`artifact_cache_meta`) under the package `xet:{xorb}`, a name no
  repository can carry, so the size cap, `idle_days` and the coherence
  sweep count and remove ranges like any file, a cache hit touches its row,
  and the Explorer's per-commit cached size never counts one. A range
  evicted while a request or the pass needs it is staged again once.
  `keep_latest_n` groups rows by package, so it keeps the newest N ranges
  of each xorb.
- **Audit (§7.6).** A file read through Xet is one allowed `download`
  event (repository, commit and path), recorded when its first block
  (`Range` from 0, or none) is reconstructed, once per CAS token and file:
  a re-ask of that block under the same token records nothing.
- **Soak.** `perf-hf-xet` (`xet_above_bytes` = 1 MB over the mock's
  9 MB `soak-hf/xet`) carries three arms, `hf_xet_token`,
  `hf_xet_reconstruction` and `hf_xet_xorb`, each with a `verify`, so the
  load's `checks{declared:yes}` holds them; each VU keeps one CAS token
  and the file's reconstruction for 10 minutes.
- **Host-routed `_xet/`.** Host routing rewrites the URI before the auth
  middleware, so the CAS token is never read as a credential there either
  (`a_host_routed_xet_route_does_not_reject_its_cas_token`).
- **I2 holds the last term, not the last block** (case 26 in CI,
  2026-12-16). Every range of the block reaching the end of the file was
  held. In high-performance mode that block is up to 16 GB, so its first
  ranges waited for the pass to hash nearly all of it: the 20 GB download
  completed in 605 s, but one final-block range waited 250 s, the 240 s
  deadline and a retry, against the 120 s bound. The client cannot finish
  without the last term either, so only the ranges holding one of its
  chunks are held now; the rest of the block is §14 q40's residual, like
  any earlier block (`only_the_last_term_of_a_final_block_is_held`).
- **The pass folds the fill's chunk hashes** (case 26 in CI,
  2026-12-18). Moving the pass off the actix worker left the final block
  released 152 s after the last other range: the pass was already one term
  per core, and the runner's four cores were the limit, since the server
  decoded every byte twice, once to check a range as it was staged (I1)
  and once in the pass. The fill now keeps the hash and length of every
  chunk it checked, per replica and bounded (32 MiB, oldest first), and the
  pass folds those for a range whose cache row still records the SHA-256
  the fill computed; any other range is decoded again as before. Case 26
  logs the cores, the machine's busy share and the server's CPU time.
- **A released last-term range is checked against the pass's chunk
  hashes** (security review, 2026-12-18). The client's range can be cut
  from the xorb at other bounds than the pass's, and staged before the pass
  recorded any chunk hash, so q63's check at staging saw nothing and a CDN
  answering differently by `Range` could have its bytes released on the
  pass's verdict. Once the hold ends, the range's chunks are hashed (the
  fill's own leaves when this replica staged it) and must agree with every
  recorded hash they overlap, at least one; otherwise the range is purged
  and refused like an I1 failure. The guarantee of §5.4.2 still assumes
  the CAS names the same terms to every block request of a file: the Hub
  is trusted for that, as for the `lfs.oid` binding (q60).
- **A refusal does not say what the Hub holds** (security review,
  2026-12-18). The legacy-name `307` is asked before the grant, so a
  caller with no grant told a Hub `404` from a `403` on the canonical
  name, which the refusal also named. A caller refused on the name it
  asked now gets that refusal either way. `verify` answers only for this
  repository and the caller's own upload: the batch gives an object held
  elsewhere no `verify` to ask, so answering for every readable repository
  only made the endpoint a probe.

## 17. References and sources

- Issue #489, *Support Hugging Face Hub as a proxied/cached registry*,
  opened by Sn0wAlice.
- `huggingface_hub` 2.7.0 (PyPI wheel, sha256 `25ba0343…f8ad6`):
  `file_download.py`, `_snapshot_download.py`, `utils/_http.py`,
  `utils/_xet.py`, `utils/_auth.py`, `utils/_headers.py`, `constants.py`,
  `_commit_api.py`, `lfs.py`, `cli/upload.py`, `hf_api.py` (`create_repo`,
  `create_commit`, `create_branch`, `create_tag`).
- `transformers` 5.27.1 (PyPI): `utils/hub.py`, `safetensors_conversion.py`.
- `hf_xet` 1.8.2, sdist read and never built, tag `v1.8.2` at commit
  `3ff166d5`: `xet_client/src/cas_client/remote_client.rs` (reconstruction
  v2/v1 and the fallback, xorb URL parsing, ranged downloads),
  `retrieval_urls.rs`, `client.rs` (the 300 s read timeout),
  `xet_config.rs` (high-performance concurrency), `xorb_chunk_format.rs`,
  `hub_client/types.rs`, `telemetry/mod.rs`,
  `xet_data/src/processing/file_download_session.rs`
  (`download_stream_range`).
- `hf_xet` 1.8.2 `Cargo.toml:82`: `lz4_flex = "0.13"`, the decoder the reference client uses; `xet_config.rs:177`: high-performance mode raises `max_reconstruction_fetch_size` to 16 GB; `groups/reconstruction.rs:21`: the default `8gb`, decimal. Read 2026-12-13.
- The 320 MiB baseline allowance (above the measured 258–300 MiB), the 1Gi minimum, the 5 s permit wait, the quarter and half shares, the 64 waiters and 64 open tokens, the 120 s per-8 MiB deadline, the 10 s idle reset, the 2–10 s jitter, the 32 MiB `no-store` and `revision` bounds, the 1 024-byte path and 1 GiB commit caps, the 240 s hold deadline, the 85 % alert, the 120 s final-block margin, the 40 % transfer budget, the 1 000 000-entry tree cap, the 100 000-operation commit cap and the 32/256 held-request caps are chosen numbers, not measured ones; cases 26 and 32–34 and the burst scenario are what measure them.
- Probes of `huggingface.co`, `us.aws.cdn.hf.co` and
  `cas-server.xethub.hf.co`, anonymous, 2026-12-13 (`curl -sI` and
  `curl -s` on the routes of §5.1 and §5.4.2; the authenticated limits and a
  private repository were not probed, §5.1).
- Hugging Face Hub documentation, *Storage limits*,
  `https://huggingface.co/docs/hub/storage-limits`, read 2026-12-13 (500 GB
  per file, 200 GB recommended).
- Amazon S3 documentation, *Amazon S3 multipart upload limits*
  (10 000 parts per upload), read 2026-12-13; RustFS, the S3 backend of the
  test suites, is held to the same limit by `assemble_segments`, which
  copies one part per segment whatever the server accepts.
- H.R. 11301, the TRACE Act, as introduced 2026-12-09 (Congress.gov), the
  bill text cited by issue #489.
- BatleHub source at the base of this RFC's branch:
  `crates/adapters/src/storage/{s3/backend.rs,router/,filesystem.rs}`,
  `crates/core/src/ports/storage/backend.rs`,
  `crates/core/src/services/proxy/fill.rs`,
  `crates/adapters/src/registry/http_client.rs`,
  `crates/core/src/entities/registry_kind.rs`,
  `crates/web/tests/registry_kind_coverage.rs`, and the files the last
  review of 2026-12-13 quoted (§14 q20–q39).
- RFC 0039 (claiming a name upstream has), RFC 0016 (tombstones),
  RFC 0055 (one gate for every entrance), RFC 0019 (refs, raw policy), RFC 0048 and 0048-bis (the fill), RFC 0047
  (`path_allow` globs), RFC 0051 (allowlist), RFC 0018 (quarantine),
  RFC 0008-bis (listings across the gap), RFC 0056 (git, and why not).
- **Phase 8, the integrity display (§14 q61).** The `integrity` object of
  a version entry is `hub.integrity`, beside the commit's other Hugging Face
  columns, rather than a field of every kind's version row. The tab's rows
  carry `hashed_bytes` and `size`, not a rate: the console derives the rate
  from two reads 5 s apart, so the server keeps no timing per stage. A pass
  keeps the repository, commit, path and size of the latest read that took
  it (migration 090), which the tab lists; a commit's badge reads its own
  files through the tree index instead, so a Xet file shared by two
  commits shows on both.
- **Case 26 bounds the release, not the wait (2026-12-17).** `hf_xet` asks
  the final block about two thirds into the file, so the longest
  final-block wait measured the download still left: 82, 144 and 166 s
  for downloads of 376, 460 and 512 s on three CI runs, while the pass
  ended with the client's last other range. The case now fails when the
  final block is released more than 30 s after that range, or when any
  range answers `503`; the wait is still logged. The 120 s margin of the
  text above is retired with it.
- **The read path's review fixes (2026-12-18).** A huggingface proxy
  carries the ref gate but not RFC 0019's raw gate: a file under `raw/` is
  an ordinary file there. A ref is compared bare (`refs/heads/main` is
  `main`, `refs/tags/v1.0` is `v1.0`) by the block list, the stored
  resolution and `tag_moved`, and `refs/convert/*` resolves. The upstream
  audit asks the Hub about each held commit by SHA, since `refs` lists only
  the tips, and skips the Xet ranges. A `401 Invalid credentials in
  Authorization header` is the registry's token refused: `502`, an outage
  for `serve_stale`, never `RepoNotFound`. A Hub `429` is relayed with its
  `Retry-After` and `RateLimit` headers (§10.2). The `tree` next link
  percent-encodes the directory and is never cut. Cached Hub documents are
  keyed on sorted, deduplicated `paths-info` paths and a `limit` clamped to
  1 000, and held under 256 MiB and 50 000 entries per process. A ranged read beyond the fill returns its permit when its
  client reads less than 8 MiB in 120 s; one identity holds at most a
  quarter of the 64 waiters; and the introspection turn is held until README
  and SBOM extraction let go of the buffer.
- **A failed audit is final (§14 q62).** The earlier note's
  `MISMATCH_RETRY` now forgets only a Xet-hash mismatch: the store refuses
  to forget a row whose audit verdict is `mismatch`, and case 35 asks again
  past the 60 s to see the `502` hold and no new pass run.
- **Owners, `private`, one spelling (2026-12-17).** A hosted repository's
  creator is registered as its owner, as a first publish is: a commit, an
  upload, a branch or tag, a second `create` and a delete run the namespace
  gate and `can_publish`, so another user's write is `403` (an
  administrator passes, as on a delete). `private=true` is enforced: a
  private repository is read by an administrator, an owner, or a grant
  written on the repository itself, never by an inherited read, and the
  Explorer's refs endpoint runs the package page's gates (visibility, seal)
  before it answers. A repository id is lower-cased where a request names
  it and after the Hub's canonicalisation, because the Hub resolves an id
  whatever its case: grants, namespaces, seals, blocks, owners and the
  hosted name read one spelling (`canonical_package_name` lower-cases the
  kind, so stored grants, claims and blocks are canonical too), and a
  hosted name is created in lower case only. A rename the Hub answers with
  a `307` is still judged under the asked name: following it would cost a
  Hub request before every grant. `_xet` is reserved as an owner, and the
  auth middleware leaves only a huggingface registry's exact CAS routes to
  the CAS token. A tree's rows are its repository's own (migration 091): a
  git tree id does not fix its files' SHA-256, size or LFS flag. A cache
  fill links onto held content only under a key of the same registry and
  at the recorded size, and a part is written only after its lease is
  renewed, so a request that lost its lease cannot overwrite a recorded
  part.
- **The pass's work and its checks (2026-12-17).** The pass runs where its
  first request spawned it, an actix worker whose runtime has one thread,
  so its decoding and hashing now run on the blocking pool, 8 MiB at a
  time, still `available_parallelism()` terms at once. Each verified
  chunk's hash is kept for the ranges staged later (§14 q63). A range that
  fails I1 during the SHA-256 audit no longer fails the file: the audit
  checkpoints, deletes the range and resumes on the next read; only a
  whole-file SHA-256 other than `lfs.oid` is `mismatch`. A file read over
  Xet is not held to S3's part ceiling: it is stored as xorb ranges, never
  assembled, so `storage.s3-part-ceiling` no longer warns for a proxy
  registry of this kind, while the plain HTTP fill keeps the ceiling.
  `hf_xet_terms` keeps at most 256 blocks per file, the client's `Range`
  being its key. A xorb range's fill lease is renewed while it waits for
  its permit, and a follower that sees the lease lapse takes the fill over;
  a Xet lookup walks a tree inline only within the walks' caps, and a tree
  whose cursor cycles ends its walk. Every non-LFS file (a `gitsha1-`
  checksum) is verified against its size; an LZ4 payload must be exactly
  one modern frame.
- **The write path's reservations and commits (2026-12-17).** One
  lifecycle for every quota reservation: recorded at its begin as an upload
  row, settled exactly once by whoever deletes that row, refunded by the
  sweep when it expires. A commit's header reservation (¾ of the body, one
  package) is such a row, an open token with no `oid`: the finish keeps
  the bytes its regular files used and the package when the commit is
  made and refunds the rest, any other outcome (refused, replayed, aborted)
  refunds it whole, and a request dropped mid-body leaves the row to expire
  (6 h) and the sweep to refund. Regular files reserve nothing of their
  own. A batch reserves bytes and no package, so `max_packages_per_user`
  counts commits; a refund honours a namespace or package quota as the
  record did. A commit converts one upload of each object of the
  committer's only; another publisher's upload of it is refunded by the
  sweep, which leaves an upload for a later pass while another upload of
  its `oid` is open, so no content outlives every row. A batch answers
  "held" for an object the caller already uploaded to the repository, so a
  run again after a failed commit is not charged twice (§10.2). The cap of
  64 counts uploads holding staged bytes or a part in flight, since
  `huggingface_hub` asks for every batch (up to 256 objects each) before its
  first part. The idempotency key holds the branch, and a commit already
  made on another branch moves the branch it was sent to; a commit with no
  `parentCommit` whose branch moved meanwhile is built again over the new
  head instead of answering `412`. A commit with no operation, a
  `.gitattributes` below the root or sent over LFS is `400`; a
  `deletedFolder` takes its trailing `/`, and a file deleted then files put
  under its path make it a directory. A commit naming more than 100 000
  directories is `413`. `.gitattributes` quoting follows git's
  `unquote_c_style`. `validate-yaml` reads up to the 1 MiB card bound, and a
  `basic` upload's PUT sent again after it completed answers its `200`.
- **The CAS token's holder, the console's counts (2026-12-18).** The auth
  middleware resolves a Xet route's CAS token to the identity it was issued
  to, so the user block and the rate limit see that user and not an
  anonymous caller: a blocked user's reconstructions and xorb URLs are
  refused at once (`403`, failing closed as a signed URL does) instead of
  for the token's 15 min and the URLs' 50 min. The `/v1/telemetry`
  throttle counts an IPv6 client by its /64 and tracks at most 100 000
  clients. The explorer lists 500 commits however many files each holds,
  and a commit's download count is the commit's, not summed per file. The
  `integrity` tab's rate spans the two reads between which a stage's
  progress moved, since a pass checkpoints less often than the page reads.
