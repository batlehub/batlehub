# Hugging Face Hub

Proxy and cache models from `huggingface.co` for `hf`, `huggingface_hub` and `transformers` (RFC 0058). A repository is a package and a commit is a version: a branch or a tag is resolved to its commit before anything is served, so what a client downloads is always named by a commit, and a branch is warned (`MUTABLE_REF`) because it may name another commit tomorrow.

## At a glance

| Property | Value |
|---|---|
| **Config type** | `huggingface` |
| **Default upstream** | `huggingface.co` (the Hub root, never a path under it) |
| **Modes** | proxy-only (local and hybrid arrive with RFC 0058 phase 5) |
| **Addressing** | one package per repository (`org/name`), one version per commit, one file per path in the commit's tree |
| **Private publish** | proxy-only |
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

Files above 50 GB come through `hf_xet`, which is installed by default; with `HF_HUB_DISABLE_XET=1` the client refuses them before it asks for the bytes. A Hugging Face token (`hf_…`) is refused with a `401` that says so, outside the IP ban: use this instance's.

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

`HF_TOKEN` is read from the environment, as in the shell example.

## Server config

```toml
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

`batlehub-cli registry suggest`, run in a project that depends on `transformers` or `huggingface_hub`, generates this block.

`[registries.huggingface]` decides what is served of the Hub:

| Key | Default | Meaning |
|---|---|---|
| `repo_types` | `["model"]` | the repository types served: `model`, `dataset` |
| `gated` | `deny` | serve repositories the Hub reports gated |
| `private` | `deny` | serve private repositories the upstream token can read, to every read grant |
| `pickle` | `deny` with `[registries.security]`, `warn` without | pickle weights (`.bin`, `.pt`, `.pth`, `.pkl`, `.pickle`, `.ckpt`, `.joblib`): `deny`, `warn` or `ignore` |
| `remote_code` | as `pickle` | a repository's `.py` files, which `trust_remote_code` runs |
| `xet_above_bytes` | `50000000000` | files above this are served over Xet; at most the default, the size above which the client refuses HTTP |

The registry's `package_allowlist` reads `org/*` prefixes, and a legacy name (`gpt2`) is matched as the name it canonicalises to (`openai-community/gpt2`). `path_allow` narrows the files served in every repository. `[registries.refs] mutable_refs = "deny"` serves only a commit or a tag. A `license_gate` rule reads the licence the model card declares (`license:` in its front matter) from the first request on. Blocking a version blocks a commit, or a branch or tag by its name: a blocked tag leaves `list_repo_refs` and is refused on download, while its commit still reads by SHA.

## What is refused, and how the client says it

Every refusal is a `403` whose text `huggingface_hub` prints after `403 Forbidden:`; a warning reaches the client in `X-HF-Warning`, which it logs once per topic.

| State | What the client prints |
|---|---|
| a name outside the allowlist | `package allowlist: '<name>' is not listed for registry '<registry>'` |
| a gated or private repository | the repository, and the `gated` or `private` setting that refuses it |
| a pickle file under `pickle = "deny"` | `PICKLE_WEIGHTS: '<file>' may hold pickle weights, which run code when loaded; this registry refuses it (prefer .safetensors)` |
| a branch | warned: `MUTABLE_REF`, with the commit it resolved to |
| a commit not yet scanned, with `[registries.security]` | held: `SCAN_PENDING` until the scan worker has judged it |

## Security scanning

With `[registries.security]`, a commit is the unit a verdict is kept for: its first request is held `SCAN_PENDING` until the worker has run. The scanners that read an artifact's bytes (YARA, ClamAV, GuardDog) do not judge a commit, which is a tree of files rather than one artifact, and the OSV scanner has no ecosystem for a model; the weights themselves are judged by `pickle` and `remote_code` at each file request.

## Air gap

A bundle does not carry a `huggingface` registry yet: an export or an import that names one refuses it by name. Inside the gap, publish the models to a local `huggingface` registry with `hf upload` once RFC 0058 phase 5 ships.
