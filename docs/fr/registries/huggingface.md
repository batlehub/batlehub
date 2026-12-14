---
sourcePath: registries/huggingface.md
sourceHash: 0cd11437fad49c8f
---

# Hugging Face Hub

Les modèles et les jeux de données de `huggingface.co` sont mandatés et mis en cache pour `hf`, `huggingface_hub` et `transformers` (RFC 0058). Un dépôt est un paquet et un commit est une version : une branche ou une étiquette est résolue en son commit avant que quoi que ce soit ne soit servi, de sorte que ce qu'un client télécharge est toujours nommé par un commit ; une branche est signalée (`MUTABLE_REF`), car elle peut nommer un autre commit demain.

## En un coup d'œil

| Propriété | Valeur |
|---|---|
| **Type de configuration** | `huggingface` |
| **Amont par défaut** | `huggingface.co` (la racine du Hub, jamais un chemin en dessous) |
| **Modes** | proxy seul (local et hybride arrivent avec la phase 5 de la RFC 0058) |
| **Adressage** | un paquet par dépôt (`org/nom`, ou `datasets/org/nom` pour un jeu de données), une version par commit, un fichier par chemin de l'arbre du commit |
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

Les fichiers de plus de 50 Go passent par `hf_xet`, installé par défaut ; avec `HF_HUB_DISABLE_XET=1`, le client les refuse avant de demander les octets. Un jeton Hugging Face (`hf_…`) est refusé par un `401` qui le dit, sans compter pour le bannissement d'adresse IP : utilisez celui de cette instance. `huggingface_hub` envoie tout jeton qu'il détient, y compris celui qu'a enregistré `hf auth login` ; pour lire anonymement, définissez `HF_HUB_DISABLE_IMPLICIT_TOKEN=1`.

### Jeux de données

Un jeu de données est servi quand le `repo_types` du registre le nomme (`["model"]` par défaut). Le client indique le type qu'il demande, et le paquet s'appelle `datasets/org/nom` :

```sh
hf download --repo-type dataset hf-internal-testing/fixtures_image_utils README.md
```

Sur un registre dont `repo_types` ne contient pas `dataset`, la même commande reçoit un `404` dont le message cite `repo_types`.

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

`HF_TOKEN` est lu dans l'environnement, comme dans l'exemple shell. `transformers` envoie sa conversion automatique en safetensors à une adresse codée en dur, `https://safetensors-convert.hf.space`, que `HF_ENDPOINT` ne déplace pas : la règle de sortie du site doit refuser cet hôte.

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

Dimensionnement : un fichier froid est transmis au client pendant sa mise en cache, dans un budget de transfert commun au processus, pris sur `[server] memory_limit_bytes` ; une limite trop basse pour donner quatre permis à ce budget est une erreur de configuration qui nomme le minimum, et 1 Gio suffit.

`batlehub-cli registry suggest`, lancé dans un projet qui dépend de `transformers` ou de `huggingface_hub`, génère ce bloc.

`[registries.huggingface]` décide de ce qui est servi du Hub :

| Clé | Défaut | Sens |
|---|---|---|
| `repo_types` | `["model"]` | les types de dépôt servis : `model`, `dataset` |
| `gated` | `deny` | servir les dépôts que le Hub signale à accès restreint |
| `private` | `deny` | servir les dépôts privés que le jeton amont peut lire, à toute autorisation de lecture ; avec `allow`, donnez à `upstream_auth` un jeton à granularité fine limité aux dépôts à servir |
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
| un jeu de données sur un registre dont `repo_types` vaut `["model"]` | `404` : le registre `does not serve dataset repositories (repo_types)` |

Aucun de ces refus ne porte les codes d'erreur du Hub : `EntryNotFound` laisserait dans le cache du client un marqueur `.no_exist` qui survit à la politique ; un fichier refusé aujourd'hui est donc redemandé une fois débloqué. Ce que le client a téléchargé avant un blocage reste dans son propre cache : le blocage arrête le téléchargement suivant, pas cette copie.

## Quand le Hub est indisponible

Une branche dont la résolution a expiré (`[registries.refs] branch_ttl_secs`, 60 s par défaut) est redemandée au Hub ; quand le Hub est injoignable (erreur de transport, `5xx` ou `429`) et que `[registries.cache] serve_stale` est actif (par défaut), la branche est servie au dernier commit vers lequel elle a été résolue, et chaque réponse porte `X-BatleHub-Ref-Stale: true`. Un refus du Hub (`401`, `403`, `404`) n'est jamais masqué ainsi. Une référence que cette instance n'a jamais résolue reçoit un `502`, l'erreur du Hub en fin de message.

Seuls les téléchargements de fichiers (`resolve`) survivent à une panne : les documents de l'API (`revision`, `tree`, `paths-info`, `refs`, les informations du dépôt) ne sont pas mis en cache et répondent `502` tant que le Hub est indisponible ; un client qui liste un dépôt échoue donc là où un client qui télécharge des fichiers nommés réussit.

## Préchauffage

`warm_packages`, dans `[registries.cache]`, nomme les dépôts à récupérer avant le premier client, au démarrage et par l'endpoint de préchauffage. Une entrée s'écrit `depot@rev`, un nom seul valant `@main`, et un jeu de données s'écrit `datasets/org/nom` :

```toml
[registries.cache]
warm_packages = ["hf-internal-testing/tiny-random-bert", "Qwen/Qwen3-8B@v1.0", "datasets/org/name@main"]
```

Le préchauffage lit chaque fichier du commit à travers les mêmes contrôles qu'une lecture client, sous l'identité système : la liste autorisée, les autorisations, `repo_types`, `gated`, `private`, `pickle`, `path_allow`, les blocages et la limite de taille. Un fichier refusé est ignoré et journalisé, et un fichier en échec est signalé comme `depot/chemin` au commit. Sans `path_allow`, tous les fichiers du commit sont préchauffés, ce qui, sur un gros dépôt, veut dire tous les jeux de poids qu'il contient ; l'exécution journalise l'avertissement `huggingface.unbounded-warm` avec le nombre de fichiers et d'octets.

## Dans l'Explorateur

La page de détail d'un dépôt affiche une ligne par commit, jamais par fichier : le SHA court (le complet au survol), les branches et étiquettes résolues vers lui, si le Hub signalait le dépôt à accès restreint quand le commit a été lu, et combien de ses fichiers cette instance détient, avec leur taille. L'indicateur d'accès restreint et la licence disparaissent quand les métadonnées du commit ont quitté le cache ; un fichier de taille inconnue compte pour zéro.

## Analyse de sécurité

Avec `[registries.security]`, le commit est l'unité pour laquelle un verdict est conservé : sa première requête est retenue `SCAN_PENDING` jusqu'au passage du worker. Les analyseurs qui lisent les octets d'un artefact (YARA, ClamAV, GuardDog) ne jugent pas un commit, qui est un arbre de fichiers et non un artefact, et l'analyseur OSV n'a pas d'écosystème pour un modèle ; les poids eux-mêmes sont jugés par `pickle` et `remote_code` à chaque requête de fichier.

## Air gap

Un bundle ne transporte pas encore de registre `huggingface` : un export ou un import qui en nomme un le refuse nommément. Dans la zone isolée, publiez les modèles dans un registre `huggingface` local avec `hf upload` une fois la phase 5 de la RFC 0058 livrée. Un commit republié dans la zone isolée a son propre identifiant : un code épinglé sur un commit du Hub y échoue avec `RevisionNotFound`. Étiquetez le commit hébergé et épinglez des étiquettes de part et d'autre de l'isolement.
