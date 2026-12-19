# Hugging Face Hub

Proxy and cache models and datasets from `huggingface.co` for `hf`, `huggingface_hub` and `transformers` (RFC 0058). A repository is a package and a commit is a version: a branch or a tag is resolved to its commit before anything is served, so what a client downloads is always named by a commit, and a branch is warned (`MUTABLE_REF`) because it may name another commit tomorrow.

## At a glance

| Property | Value |
|---|---|
| **Config type** | `huggingface` |
| **Default upstream** | `huggingface.co` (the Hub root, never a path under it) |
| **Modes** | `proxy`, `local` and `hybrid` |
| **Addressing** | one package per repository (`org/name`, or `datasets/org/name` for a dataset), one version per commit, one file per path in the commit's tree |
| **Private publish** | `hf upload` to a `local` or `hybrid` registry (see [Publishing](#publishing)) |
| **Client switch** | `HF_ENDPOINT` |

## Proxy setup

`HF_ENDPOINT` is the one switch every Hugging Face client reads. Export it with this instance's token, and give the client a longer read timeout: the first download of a file is fetched upstream while the client waits. Replace `<registry>` with your configured registry name:

```sh
export HF_ENDPOINT="https://batlehub.example.com/proxy/<registry>"
export HF_TOKEN="$(batlehub-cli auth token)"   # this instance's, never an hf_ token
# A first download is fetched upstream while the client waits for it.
export HF_HUB_DOWNLOAD_TIMEOUT=60

hf download Qwen/Qwen3-8B --revision <commit>   # pin what you ship
```

Files above 50 GB come through `hf_xet`, which is installed by default; with `HF_HUB_DISABLE_XET=1` the client refuses them before it asks for the bytes. A Hugging Face token (`hf_…`) is refused with a `401` that says so, outside the IP ban: use this instance's. `huggingface_hub` sends any token it holds, the one `hf auth login` stored included, so to read anonymously set `HF_HUB_DISABLE_IMPLICIT_TOKEN=1`.

### Datasets

A dataset is served when the registry's `repo_types` names it (`["model"]` by default). The client says which type it asks for, and the package is named `datasets/org/name`:

```sh
hf download --repo-type dataset hf-internal-testing/fixtures_image_utils README.md
```

On a registry without `dataset` in `repo_types`, the same command is answered `404`, with `repo_types` in the message.

### Python

`huggingface_hub` reads `HF_ENDPOINT` once, when it is first imported. A program that sets it itself has to do so before that import, `transformers` included:

```python
import os
# Before the first huggingface_hub import: it reads the endpoint once, at import.
os.environ["HF_ENDPOINT"] = "https://batlehub.example.com/proxy/<registry>"
os.environ["HF_HUB_DOWNLOAD_TIMEOUT"] = "60"

from transformers import AutoModel

model = AutoModel.from_pretrained("Qwen/Qwen3-8B", revision="<commit>")
```

`HF_TOKEN` is read from the environment, as in the shell example. `transformers` posts its safetensors auto-conversion to a hard-coded `https://safetensors-convert.hf.space`, which `HF_ENDPOINT` does not move: the site's egress rule has to refuse that host.

## Server config

```toml
[server.signed_urls]                   # signs the Xet URLs of files above 50 GB
secret = "${SIGNED_URLS_SECRET}"       # at least 32 bytes

[[registries]]
name = "<registry>"
type = "huggingface"
mode = "proxy"                         # upstream defaults to https://huggingface.co
max_artifact_size_bytes = 50000000000  # one file; the Hub's largest

[registries.cache]
max_size_bytes = 2000000000000

[registries.huggingface]
gated = "deny"                         # the default; "allow" serves gated repositories
pickle = "deny"                        # .bin, .pt, .ckpt…; prefer .safetensors
```

A registry that reads the Hub (`proxy` or `hybrid`) needs `[server.signed_urls]`: without it the configuration is refused at load, because the Xet read side below signs every URL it hands out with that key.

Sizing: a cold file streams to the client while it is cached, through a process-wide transfer budget taken from `[server] memory_limit_bytes`; a limit too small to give that budget four permits is a config error that names the minimum, and 1 GiB is enough.

`batlehub-cli registry suggest`, run in a project that depends on `transformers` or `huggingface_hub`, generates this block.

`[registries.huggingface]` decides what is served of the Hub:

| Key | Default | Meaning |
|---|---|---|
| `repo_types` | `["model"]` | the repository types served: `model`, `dataset` |
| `gated` | `deny` | serve repositories the Hub reports gated |
| `private` | `deny` | serve private repositories the upstream token can read, to every read grant; with `allow`, give `upstream_auth` a fine-grained token scoped to the repositories meant to be served |
| `pickle` | `deny` with `[registries.security]`, `warn` without | pickle weights (`.bin`, `.pt`, `.pth`, `.pkl`, `.pickle`, `.ckpt`, `.joblib`): `deny`, `warn` or `ignore` |
| `remote_code` | as `pickle` | a repository's `.py` files, which `trust_remote_code` runs |
| `xet_above_bytes` | `50000000000` | files above this are served over Xet; at most the default, the size above which the client refuses HTTP |

The registry's `package_allowlist` reads `org/*` prefixes, and a legacy name (`gpt2`) is matched as the name it canonicalises to (`openai-community/gpt2`). `path_allow` narrows the files served in every repository. `[registries.refs] mutable_refs = "deny"` serves only a commit or a tag. A `license_gate` rule reads the licence the model card declares (`license:` in its front matter) from the first request on. Blocking a version blocks a commit, or a branch or tag by its name, whichever spelling the block or the request uses (`main` and `refs/heads/main`, `v1.0` and `refs/tags/v1.0` are one ref): a blocked tag leaves `list_repo_refs` and is refused on download, while its commit still reads by SHA.

## Publishing

A `local` registry hosts repositories of its own, with no Hub behind it, and `hf upload` publishes to it; a `hybrid` registry hosts its own repositories over a proxied Hub (see [Hybrid: who owns a name](#hybrid-who-owns-a-name)).

```toml
[[registries]]
type = "huggingface"
name = "models"
mode = "local"
```

```sh
export HF_HUB_DISABLE_XET=1   # first: this instance takes no Xet upload
export HF_ENDPOINT=https://batlehub.example.com/proxy/models
export HF_TOKEN=<this instance's token>

hf upload <org>/<name> ./my-model        # creates the repository if needed
hf repos tag create <org>/<name> v1.0    # pin the tag, never the commit, across an air gap
```

`HF_HUB_DISABLE_XET=1` comes first: with `hf_xet` installed, which `huggingface_hub` installs by default, the client uploads large files over Xet, which this instance does not accept, and the upload fails on `xet-write-token` with `this registry does not accept Xet uploads; set HF_HUB_DISABLE_XET=1`. Without Xet the client uses the LFS protocol: files above 1 MiB go through the LFS batch, in 8 MiB parts above 8 MiB, the rest inside the commit.

`hf upload` creates the repository when it does not exist (`create_repo` does the same from Python), with an initial commit holding the Hub's default `.gitattributes`. Branches and tags are created from the CLI or with `HfApi().create_branch` and `create_tag`:

```sh
hf repos branch create <org>/<name> dev
hf repos tag create <org>/<name> v1.0 --revision main
```

The user who creates a repository owns it: only its owners (and an administrator) commit to it, upload into it or create its branches and tags; anyone else is refused with `403`. A repository created private (`hf upload --private`, `create_repo(private=True)`) is read only by an administrator, its owners, or a grant written on the repository itself. A repository id is matched whatever its case, as on the Hub, and stored in lower case: `Acme/Model` and `acme/model` are one repository, and the grants, namespaces, blocks and owners written for either name apply to both.

A tag never moves, a name is a branch or a tag but not both, and nothing here deletes a branch, a tag or a commit: history is kept, and `super_squash_history` and pull requests (`create_pr=True`) are refused.

A whole repository is deleted with the client's own verb, or by an administrator through the same deletion as every other kind's (`batlehub-cli package delete <registry>/<org>/<name>@*`; a repository is deleted whole, so the version is `*`):

```sh
hf repos delete <org>/<name> -y          # HfApi().delete_repo("<org>/<name>")
```

It needs `releases:delete` on the name and, unless the caller is an administrator, ownership of it. The name stays spent (RFC 0016): a download of it answers `404 RepoNotFound`, and `create_repo` refuses it with `410` for good, which `hf upload` reports as is. Its commits, branches and tags go at once; its files go with the next unreferenced-content sweep, except content another repository of the registry still holds. Uploads left open into it are cancelled and their reserved quota given back; the quota its committed files used is not.

Publishing needs `releases:publish` on the name, which every user holds on a `local` or `hybrid` registry unless a namespace withholds it. What is refused, and where:

| Refusal | Where | What the client prints |
|---|---|---|
| no organisation (`hf upload tiny-bert`) | `repos/create`, `400` | `name an organisation: hf upload <org>/<name>` |
| a pickle file under `pickle = "deny"` | `preupload`, `403`, before any byte is sent | the `PICKLE_WEIGHTS` refusal |
| the storage quota | the LFS batch or the commit, `403` | `quota exceeded: …`, with the bytes it would reserve |
| Xet left on | `xet-write-token`, `403` | `set HF_HUB_DISABLE_XET=1` |
| a file the caller uploaded nowhere it can read, named by its SHA-256 | the commit, `403` | `upload it first` |
| a `.gitattributes` that drops a `filter=lfs` line | the commit, `400` | the lines it must keep |
| a `.gitattributes` below the root, or sent over LFS | the commit, `400` | `one .gitattributes, at its root` |

A commit id is a git commit id, the one `git` computes for the same tree, `.gitattributes` and LFS pointers, so a repository can be checked against a clone. Its author and committer are a pseudonym of the publisher (`hf-` and 16 hex digits), never the username, so the id does not carry a person's name. The same commit sent again, as `upload_large_folder` does after a lost answer, answers the commit it already made and is not charged again; a commit made while another moved the branch, with no `parentCommit`, is made on top of it rather than refused. A commit's quota is reserved when its header arrives and settled when its body ends; a request cut off mid-body has its reservation given back by the unreferenced-content sweep within a few hours. An upload run again after a failed commit does not upload, nor reserve, the files it uploaded the first time.

### Hybrid: who owns a name

A `hybrid` registry decides per repository, once, at creation: a repository created here is answered from here, its refs, trees and files, and the Hub is never asked about it; every other name is proxied from the Hub. One repository is never a mix of the two, so a reader never gets a `main` from one side and a tag from the other.

```toml
[[registries]]
type = "huggingface"
name = "models"
mode = "hybrid"
# upstreams defaults to https://huggingface.co, as in proxy mode
max_artifact_size_bytes = 50000000000

[registries.upstream_auth]               # needed to create a name the Hub hides
type = "bearer"
token = "${HF_TOKEN}"

[[registries.namespaces]]
match = "meta-llama"
[registries.namespaces.grants]
"group:ml-platform" = ["huggingface:repo:claim"]
```

- **Creating a name the Hub has needs `huggingface:repo:claim`** on that name, beside `releases:publish`: the created repository replaces the Hub's for every user of the registry. Without it, `create_repo` answers `403` with `'<name>' exists on the upstream of registry '<registry>'; creating it here replaces it for every user and needs huggingface:repo:claim`. The text is the same for a repository the Hub serves and one it holds behind a gate, so the refusal tells nothing more about the Hub.
- **The check fails closed.** When the Hub cannot be asked (down, a `5xx`, a timeout), the creation answers `503` rather than guessing the name is free. The Hub answers a name it does not have `401`, the same as a token it refuses, so a `401` counts as "absent" only while `/api/whoami-v2` accepts the registry's own token, an answer believed for five minutes; otherwise it is a `503` too. A registry with no `upstream_auth` therefore cannot create a new name unless the creator holds the claim. A claim holder is not checked against the Hub at all.
- **Writing into a repository the Hub owns is refused**: `preupload`, the LFS batch, a commit, a branch or a tag on a name not created here answers `403` naming the claim verb. `hf upload` of a name the Hub has fails there, or at `create_repo`.
- **A created repository never falls through.** Once a name is created here, its earlier proxied copy stays in storage until evicted and is not served, by name, by a legacy alias such as `gpt2`, by a warm or in the Explorer.
- **A deleted repository stays this registry's.** Deleting a repository created here does not hand its name back to the Hub: it answers `404` and is never created again. Deleting a name the Hub owns answers `403`: it is not this registry's to delete.

A model republished inside an air gap gets new commit ids, so code pinned to a Hub commit fails there with `RevisionNotFound`. Tag the hosted commit and pin the tag (`revision="v1.0"`), which survives the move: see [Air gap](#air-gap).

### Files above 50 GB: Xet

`huggingface_hub` downloads a file above 50 GB only through `hf_xet`, which it installs by default. For a file above `xet_above_bytes` this instance is the client's Xet storage: the `resolve` answer names the file's Xet hash, the client asks `xet-read-token` with the user's token, and fetches the file's pieces from `<registry base>/_xet`, each piece fetched from the Hub once and kept in the cache under the registry. Raise `max_artifact_size_bytes` above `xet_above_bytes`, up to 500000000000, to serve them; the `huggingface.xet-only-above-ceiling` warning says that a client with `HF_HUB_DISABLE_XET=1` cannot download those files.

`hf_xet` checks no hash of what it downloads, so the instance does: the first download of a file starts a pass that rebuilds the file and computes its Xet hash, and the last pieces of the file are sent only once that hash equals the one the repository publishes. Behind it, the pass checks the file's SHA-256 against the repository's `lfs.oid`. A file whose Xet hash does not match is purged and its downloads answer `502` for a minute; the next download after that fetches it from the Hub again and checks it again. A file whose SHA-256 does not match is purged and refused for good. The pass keeps the hash of every piece it checked, so a piece fetched again later, after an eviction, is checked against it before it is kept. A read of part of a file that stops before its end, made while that first pass runs, gets pieces checked for their structure but not yet for the file's hash; `batlehub_xet_unverified_partial_reads_total` counts those reads, and `batlehub_xet_file_pass_total{outcome}` the passes. `hf_xet` posts transfer telemetry to `/v1/telemetry` at the host root; it is answered `204` and forwarded nowhere.

Each file read through Xet is one download in the audit log and the package's download count, as a `resolve` is, however many pieces it takes. The pieces count toward `[registries.cache] max_size_bytes` and `idle_days` like any cached file, and are evicted the same way; one evicted while a download needs it is fetched again. Plan the cache for every large file once: the pieces of a file add up to its size.

## What is refused, and how the client says it

Every refusal is a `403` whose text `huggingface_hub` prints after `403 Forbidden:`; a warning reaches the client in `X-HF-Warning`, which it logs once per topic.

| State | What the client prints |
|---|---|
| a name outside the allowlist | `package allowlist: '<name>' is not listed for registry '<registry>'` |
| a gated or private repository | the repository, and the `gated` or `private` setting that refuses it |
| a pickle file under `pickle = "deny"` | `PICKLE_WEIGHTS: '<file>' may hold pickle weights, which run code when loaded; this registry refuses it (prefer .safetensors)` |
| a branch | warned: `MUTABLE_REF`, with the commit it resolved to |
| a commit not yet scanned, with `[registries.security]` | held: `SCAN_PENDING` until the scan worker has judged it |
| a dataset on a registry whose `repo_types` is `["model"]` | `404`: the registry `does not serve dataset repositories (repo_types)` |

None of these refusals uses the Hub's own error codes: `EntryNotFound` would leave a `.no_exist` marker in the client's cache that outlives the policy, so a file refused today is asked for again once it is unblocked. What the client already downloaded before a block stays in its own cache; the block stops the next download, not that copy.

## When the Hub is down

A branch whose resolution has expired (`[registries.refs] branch_ttl_secs`, 60 s by default) is asked about again; when the Hub cannot be reached (a transport error, a `5xx` or a `429`) and `[registries.cache] serve_stale` is on (the default), the branch is served at the last commit it resolved to, and every response carries `X-BatleHub-Ref-Stale: true`. A refusal from the Hub (`401`, `403`, `404`) is never masked that way, except a `401 Invalid credentials in Authorization header`: that is the Hub refusing the registry's own token, an upstream failure answered `502` (*the Hub refused this registry's upstream token*) and served stale like an outage, never a missing repository. A `429` from the Hub is relayed as `429` with its `Retry-After` and `RateLimit` headers when nothing kept can answer. A ref this instance has never resolved answers `502`, the Hub's error at the end of the message.

The API documents (the repository's info, `revision`, `tree` page by page, `paths-info`, `refs`) are cached as the Hub sent them, by the commit they describe, each time the Hub answers. While it cannot be reached they are answered from that copy, a branch's at its last commit and flagged the same way, and still filtered by the policy in force: a path refused since the copy was made is absent from it. A directory the commit lacks keeps the Hub's `404`. A document never asked before the outage answers `502`, so a client that lists a repository (`snapshot_download`) works through an outage only for what was read before it; a document above 4 MiB is answered but not kept.

## Warming

`warm_packages` in `[registries.cache]` names repositories to fetch ahead of the first client, at startup and through the admin warm endpoint. An entry is `repo@rev`, a bare name meaning `@main`, and a dataset is written `datasets/org/name`:

```toml
[registries.cache]
warm_packages = ["hf-internal-testing/tiny-random-bert", "Qwen/Qwen3-8B@v1.0", "datasets/org/name@main"]
```

Warming reads every file of the commit through the same checks as a client read, run as the system identity: the allowlist, the grants, `repo_types`, `gated`, `private`, `pickle`, `path_allow`, the blocks and the size limit. A refused file is skipped and logged, and a file that fails is reported as `repo/path` at the commit. Without `path_allow` every file of the commit is warmed, which on a large repository is every set of weights it carries; the run logs the `huggingface.unbounded-warm` warning with the file count and the bytes.

## In the Explorer

A repository's detail page lists one row per commit, never per file: the short SHA (the full one on hover), the branches and tags that resolved to it, whether the Hub reported the repository gated when the commit was read, and how many of its files this instance holds and their size. The gated flag and the licence disappear once the commit's metadata has left the cache; a file whose size is unknown counts as zero.

## Security scanning

With `[registries.security]`, a commit is the unit a verdict is kept for: its first request is held `SCAN_PENDING` until the worker has run. The scanners that read an artifact's bytes (YARA, ClamAV, GuardDog) do not judge a commit, which is a tree of files rather than one artifact, and the OSV scanner has no ecosystem for a model; the weights themselves are judged by `pickle` and `remote_code` at each file request.

## Air gap

A bundle does not carry a `huggingface` registry yet: an export or an import that names one refuses it by name. Inside the gap, publish the models to a local `huggingface` registry with `hf upload` ([Publishing](#publishing)). A commit republished inside the gap has its own id, so code pinned to a Hub commit fails there with `RevisionNotFound`: tag the hosted commit and pin tags across the gap.
