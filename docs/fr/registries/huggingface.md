---
sourcePath: registries/huggingface.md
sourceHash: 5a74d3767745071d
---

# Hugging Face Hub

Les modèles de `huggingface.co` sont mandatés et mis en cache pour `hf`, `huggingface_hub` et `transformers` (RFC 0058). Un dépôt est un paquet et un commit est une version : une branche ou une étiquette est résolue en son commit avant que quoi que ce soit ne soit servi, de sorte que ce qu'un client télécharge est toujours nommé par un commit ; une branche est signalée (`MUTABLE_REF`), car elle peut nommer un autre commit demain.

## En un coup d'œil

| Propriété | Valeur |
|---|---|
| **Type de configuration** | `huggingface` |
| **Amont par défaut** | `huggingface.co` (la racine du Hub, jamais un chemin en dessous) |
| **Modes** | proxy seul (local et hybride arrivent avec la phase 5 de la RFC 0058) |
| **Adressage** | un paquet par dépôt (`org/nom`), une version par commit, un fichier par chemin de l'arbre du commit |
| **Publication privée** | proxy seul |
| **Variable client** | `HF_ENDPOINT` |

## Configuration du proxy

`HF_ENDPOINT` est la seule variable que lisent tous les clients Hugging Face. Exportez-la avec le jeton de cette instance, et donnez au client un délai de lecture plus long : le premier téléchargement d'un fichier est récupéré en amont pendant que le client attend. Remplacez `<registry>` par le nom du registre configuré :

```sh
export HF_ENDPOINT="https://batlehub.example.com/proxy/<registry>"
export HF_TOKEN="$(batlehub-cli auth token)"   # this instance's, never an hf_ token
# A first download is fetched upstream while the client waits for it.
export HF_HUB_DOWNLOAD_TIMEOUT=60

hf download Qwen/Qwen3-8B --revision <commit>   # pin what you ship
```

Les fichiers de plus de 50 Go passent par `hf_xet`, installé par défaut ; avec `HF_HUB_DISABLE_XET=1`, le client les refuse avant de demander les octets. Un jeton Hugging Face (`hf_…`) est refusé par un `401` qui le dit, sans compter pour le bannissement d'adresse IP : utilisez celui de cette instance.

### Python

`huggingface_hub` lit `HF_ENDPOINT` une seule fois, à son premier import. Un programme qui la définit lui-même doit le faire avant cet import, `transformers` compris :

```python
import os
# Before the first huggingface_hub import: it reads the endpoint once, at import.
os.environ["HF_ENDPOINT"] = "https://batlehub.example.com/proxy/<registry>"
os.environ["HF_HUB_DOWNLOAD_TIMEOUT"] = "60"

from transformers import AutoModel

model = AutoModel.from_pretrained("Qwen/Qwen3-8B", revision="<commit>")
```

`HF_TOKEN` est lu dans l'environnement, comme dans l'exemple shell.

## Configuration du serveur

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

`batlehub-cli registry suggest`, lancé dans un projet qui dépend de `transformers` ou de `huggingface_hub`, génère ce bloc.

`[registries.huggingface]` décide de ce qui est servi du Hub :

| Clé | Défaut | Sens |
|---|---|---|
| `repo_types` | `["model"]` | les types de dépôt servis : `model`, `dataset` |
| `gated` | `deny` | servir les dépôts que le Hub signale à accès restreint |
| `private` | `deny` | servir les dépôts privés que le jeton amont peut lire, à toute autorisation de lecture |
| `pickle` | `deny` avec `[registries.security]`, `warn` sans | les poids pickle (`.bin`, `.pt`, `.pth`, `.pkl`, `.pickle`, `.ckpt`, `.joblib`) : `deny`, `warn` ou `ignore` |
| `remote_code` | comme `pickle` | les fichiers `.py` d'un dépôt, qu'exécute `trust_remote_code` |
| `xet_above_bytes` | `50000000000` | au-delà, les fichiers sont servis par Xet ; au plus la valeur par défaut, taille au-delà de laquelle le client refuse HTTP |

Le `package_allowlist` du registre accepte des préfixes `org/*`, et un nom historique (`gpt2`) est comparé sous le nom canonique qu'il prend (`openai-community/gpt2`). `path_allow` restreint les fichiers servis dans chaque dépôt. `[registries.refs] mutable_refs = "deny"` ne sert qu'un commit ou une étiquette. Une règle `license_gate` lit la licence que déclare la fiche du modèle (`license:` dans son en-tête) dès la première requête. Bloquer une version bloque un commit, ou une branche ou une étiquette par son nom : une étiquette bloquée disparaît de `list_repo_refs` et son téléchargement est refusé, tandis que son commit reste lisible par son SHA.

## Ce qui est refusé, et comment le client le dit

Chaque refus est un `403` dont `huggingface_hub` affiche le texte après `403 Forbidden:` ; un avertissement parvient au client dans `X-HF-Warning`, qu'il journalise une fois par sujet.

| État | Ce qu'affiche le client |
|---|---|
| un nom hors de la liste autorisée | `package allowlist: '<name>' is not listed for registry '<registry>'` |
| un dépôt à accès restreint ou privé | le dépôt, et le réglage `gated` ou `private` qui le refuse |
| un fichier pickle sous `pickle = "deny"` | `PICKLE_WEIGHTS: '<file>' may hold pickle weights, which run code when loaded; this registry refuses it (prefer .safetensors)` |
| une branche | signalée : `MUTABLE_REF`, avec le commit obtenu |
| un commit pas encore analysé, avec `[registries.security]` | retenu : `SCAN_PENDING` jusqu'à ce que le worker d'analyse l'ait jugé |

## Analyse de sécurité

Avec `[registries.security]`, le commit est l'unité pour laquelle un verdict est conservé : sa première requête est retenue `SCAN_PENDING` jusqu'au passage du worker. Les analyseurs qui lisent les octets d'un artefact (YARA, ClamAV, GuardDog) ne jugent pas un commit, qui est un arbre de fichiers et non un artefact, et l'analyseur OSV n'a pas d'écosystème pour un modèle ; les poids eux-mêmes sont jugés par `pickle` et `remote_code` à chaque requête de fichier.

## Air gap

Un bundle ne transporte pas encore de registre `huggingface` : un export ou un import qui en nomme un le refuse nommément. Dans la zone isolée, publiez les modèles dans un registre `huggingface` local avec `hf upload` une fois la phase 5 de la RFC 0058 livrée.
