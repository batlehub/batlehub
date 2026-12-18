---
sourcePath: registries/huggingface.md
sourceHash: 4961e0202e582be9
---

# Hugging Face Hub

Les modèles et les jeux de données de `huggingface.co` sont mandatés et mis en cache pour `hf`, `huggingface_hub` et `transformers` (RFC 0058). Un dépôt est un paquet et un commit est une version : une branche ou une étiquette est résolue en son commit avant que quoi que ce soit ne soit servi, de sorte que ce qu'un client télécharge est toujours nommé par un commit ; une branche est signalée (`MUTABLE_REF`), car elle peut nommer un autre commit demain.

## En un coup d'œil

| Propriété | Valeur |
|---|---|
| **Type de configuration** | `huggingface` |
| **Amont par défaut** | `huggingface.co` (la racine du Hub, jamais un chemin en dessous) |
| **Modes** | `proxy`, `local` et `hybrid` |
| **Adressage** | un paquet par dépôt (`org/nom`, ou `datasets/org/nom` pour un jeu de données), une version par commit, un fichier par chemin de l'arbre du commit |
| **Publication privée** | `hf upload` vers un registre `local` ou `hybrid` (voir [Publication](#publication)) |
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

Un registre qui lit le Hub (`proxy` ou `hybrid`) demande `[server.signed_urls]` : sans lui la configuration est refusée au chargement, parce que le côté lecture Xet décrit plus bas signe chaque URL qu'il remet avec cette clé.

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

Le `package_allowlist` du registre accepte des préfixes `org/*`, et un nom historique (`gpt2`) est comparé sous le nom canonique qu'il prend (`openai-community/gpt2`). `path_allow` restreint les fichiers servis dans chaque dépôt. `[registries.refs] mutable_refs = "deny"` ne sert qu'un commit ou une étiquette. Une règle `license_gate` lit la licence que déclare la fiche du modèle (`license:` dans son en-tête) dès la première requête. Bloquer une version bloque un commit, ou une branche ou une étiquette par son nom, quelle que soit l'écriture qu'emploient le blocage ou la requête (`main` et `refs/heads/main`, `v1.0` et `refs/tags/v1.0` sont une seule référence) : une étiquette bloquée disparaît de `list_repo_refs` et son téléchargement est refusé, tandis que son commit reste lisible par son SHA.

## Publication

Un registre `local` héberge ses propres dépôts, sans Hub derrière lui, et `hf upload` y publie ; un registre `hybrid` héberge ses propres dépôts devant un Hub mandaté (voir [Hybride : à qui appartient un nom](#hybride-a-qui-appartient-un-nom)).

```toml
[[registries]]
type = "huggingface"
name = "models"
mode = "local"
```

```sh
export HF_HUB_DISABLE_XET=1   # first: this instance takes no Xet upload
export HF_ENDPOINT=https://batlehub.example.com/proxy/models
export HF_TOKEN=<le jeton de cette instance>

hf upload <org>/<name> ./my-model        # creates the repository if needed
hf repos tag create <org>/<name> v1.0    # pin the tag, never the commit, across an air gap
```

`HF_HUB_DISABLE_XET=1` vient en premier : avec `hf_xet` installé, ce que `huggingface_hub` fait par défaut, le client envoie les gros fichiers par Xet, que cette instance n'accepte pas, et l'envoi échoue sur `xet-write-token` avec `this registry does not accept Xet uploads; set HF_HUB_DISABLE_XET=1`. Sans Xet, le client emprunte le protocole LFS : les fichiers de plus de 1 Mio passent par le lot LFS, en parties de 8 Mio au-delà de 8 Mio, les autres dans le commit lui-même.

`hf upload` crée le dépôt s'il n'existe pas (`create_repo` fait de même depuis Python), avec un commit initial qui contient le `.gitattributes` par défaut du Hub. Les branches et les étiquettes se créent depuis la CLI, ou avec `HfApi().create_branch` et `create_tag` :

```sh
hf repos branch create <org>/<name> dev
hf repos tag create <org>/<name> v1.0 --revision main
```

L'utilisateur qui crée un dépôt en est le propriétaire : seuls ses propriétaires (et un administrateur) y font des commits, y téléversent ou y créent des branches et des étiquettes ; tout autre reçoit un `403`. Un dépôt créé privé (`hf upload --private`, `create_repo(private=True)`) n'est lu que par un administrateur, ses propriétaires ou un droit écrit sur le dépôt lui-même. Un identifiant de dépôt est reconnu quelle que soit sa casse, comme sur le Hub, et stocké en minuscules : `Acme/Model` et `acme/model` sont un seul dépôt, et les droits, espaces de noms, blocages et propriétaires écrits pour l'un des deux noms valent pour les deux.

Une étiquette ne bouge jamais, un nom est une branche ou une étiquette mais pas les deux, et rien ici ne supprime une branche, une étiquette ou un commit : l'historique est conservé, et `super_squash_history` comme les pull requests (`create_pr=True`) sont refusés.

Un dépôt entier se supprime avec le verbe du client lui-même, ou par un administrateur à travers la même suppression que pour toute autre sorte (`batlehub-cli package delete <registre>/<org>/<nom>@*` ; un dépôt se supprime en entier, la version est donc `*`) :

```sh
hf repos delete <org>/<nom> -y           # HfApi().delete_repo("<org>/<nom>")
```

Il faut `releases:delete` sur le nom et, sauf pour un administrateur, en être propriétaire. Le nom reste consommé (RFC 0016) : un téléchargement répond `404 RepoNotFound`, et `create_repo` le refuse en `410` pour toujours, ce que `hf upload` affiche tel quel. Ses commits, branches et étiquettes disparaissent aussitôt ; ses fichiers au prochain balayage du contenu non référencé, sauf ce qu'un autre dépôt du registre détient encore. Les envois restés ouverts vers lui sont annulés et leur quota réservé rendu ; le quota de ses fichiers déjà commités ne l'est pas.

Publier demande `releases:publish` sur le nom, que tout utilisateur détient sur un registre `local` ou `hybrid` sauf si un espace de noms le retire. Ce qui est refusé, et où :

| Refus | Où | Ce que le client affiche |
|---|---|---|
| pas d'organisation (`hf upload tiny-bert`) | `repos/create`, `400` | `name an organisation: hf upload <org>/<name>` |
| un fichier pickle sous `pickle = "deny"` | `preupload`, `403`, avant l'envoi du moindre octet | le refus `PICKLE_WEIGHTS` |
| le quota de stockage | le lot LFS ou le commit, `403` | `quota exceeded: …`, avec les octets qu'il réserverait |
| Xet laissé actif | `xet-write-token`, `403` | `set HF_HUB_DISABLE_XET=1` |
| un fichier que l'appelant n'a envoyé nulle part où il peut lire, nommé par son SHA-256 | le commit, `403` | `upload it first` |
| un `.gitattributes` qui retire une ligne `filter=lfs` | le commit, `400` | les lignes qu'il doit garder |
| un `.gitattributes` sous la racine, ou envoyé par LFS | le commit, `400` | `one .gitattributes, at its root` |

Un identifiant de commit est un identifiant de commit git, celui que `git` calcule pour le même arbre, le même `.gitattributes` et les mêmes pointeurs LFS : un dépôt se vérifie donc contre un clone. Son auteur et son committer sont un pseudonyme de l'éditeur (`hf-` suivi de 16 chiffres hexadécimaux), jamais le nom d'utilisateur, si bien que l'identifiant ne porte le nom de personne. Le même commit envoyé une seconde fois, comme le fait `upload_large_folder` après une réponse perdue, renvoie le commit déjà créé et n'est pas compté une seconde fois ; un commit fait pendant qu'un autre a déplacé la branche, sans `parentCommit`, est posé par-dessus au lieu d'être refusé. Le quota d'un commit est réservé à l'arrivée de son en-tête et réglé à la fin de son corps ; la réservation d'une requête coupée en cours de corps est rendue par le balayage du contenu non référencé en quelques heures. Un téléversement relancé après un commit en échec ne téléverse ni ne réserve de nouveau les fichiers qu'il avait téléversés la première fois.

### Hybride : à qui appartient un nom {#hybride-a-qui-appartient-un-nom}

Un registre `hybrid` tranche dépôt par dépôt, une fois, à la création : un dépôt créé ici est servi d'ici, ses refs, ses arbres et ses fichiers, et le Hub n'est jamais interrogé à son sujet ; tout autre nom est mandaté depuis le Hub. Un dépôt n'est jamais un mélange des deux : un lecteur n'obtient jamais un `main` d'un côté et une étiquette de l'autre.

```toml
[[registries]]
type = "huggingface"
name = "models"
mode = "hybrid"
# upstreams vaut https://huggingface.co par défaut, comme en mode proxy
max_artifact_size_bytes = 50000000000

[registries.upstream_auth]               # nécessaire pour créer un nom que le Hub masque
type = "bearer"
token = "${HF_TOKEN}"

[[registries.namespaces]]
match = "meta-llama"
[registries.namespaces.grants]
"group:ml-platform" = ["huggingface:repo:claim"]
```

- **Créer un nom que le Hub possède demande `huggingface:repo:claim`** sur ce nom, en plus de `releases:publish` : le dépôt créé remplace celui du Hub pour chaque utilisateur du registre. Sans ce verbe, `create_repo` répond `403` avec `'<nom>' exists on the upstream of registry '<registre>'; creating it here replaces it for every user and needs huggingface:repo:claim`. Le texte est le même pour un dépôt que le Hub sert et pour un dépôt qu'il garde derrière un accès restreint : le refus n'apprend rien de plus sur le Hub.
- **La vérification échoue fermée.** Quand le Hub ne peut pas être interrogé (indisponible, un `5xx`, un délai dépassé), la création répond `503` plutôt que de supposer le nom libre. Le Hub répond `401` pour un nom qu'il n'a pas, comme pour un jeton qu'il refuse : un `401` ne vaut « absent » que si `/api/whoami-v2` accepte le jeton du registre, réponse tenue pour vraie cinq minutes ; sinon c'est aussi un `503`. Un registre sans `upstream_auth` ne peut donc créer un nouveau nom que si le créateur détient la revendication. Le Hub n'est pas interrogé pour qui la détient.
- **Écrire dans un dépôt qui appartient au Hub est refusé** : `preupload`, le lot LFS, un commit, une branche ou une étiquette sur un nom qui n'a pas été créé ici répond `403` en nommant le verbe de revendication. `hf upload` d'un nom que le Hub possède échoue là, ou dès `create_repo`.
- **Un dépôt créé ne retombe jamais sur le Hub.** Une fois un nom créé ici, sa copie mandatée antérieure reste en stockage jusqu'à son éviction et n'est plus servie : ni par son nom, ni par un nom historique comme `gpt2`, ni par un préchauffage, ni dans l'Explorateur.
- **Un dépôt supprimé reste celui du registre.** Supprimer un dépôt créé ici ne rend pas son nom au Hub : il répond `404` et n'est plus jamais recréé. Supprimer un nom que le Hub possède répond `403` : ce n'est pas au registre de le supprimer.

Un modèle republié dans une zone isolée reçoit de nouveaux identifiants de commit : un code épinglé sur un commit du Hub y échoue avec `RevisionNotFound`. Étiquetez le commit hébergé et épinglez l'étiquette (`revision="v1.0"`), qui survit au passage : voir [Air gap](#air-gap).

### Fichiers de plus de 50 Go : Xet

`huggingface_hub` ne télécharge un fichier de plus de 50 Go que par `hf_xet`, qu'il installe par défaut. Pour un fichier au-delà de `xet_above_bytes`, cette instance est le stockage Xet du client : la réponse de `resolve` nomme le hash Xet du fichier, le client demande `xet-read-token` avec le jeton de l'utilisateur, puis récupère les morceaux du fichier sous `<base du registre>/_xet`, chacun récupéré une fois auprès du Hub et gardé en cache sous le registre. Montez `max_artifact_size_bytes` au-dessus de `xet_above_bytes`, jusqu'à 500000000000, pour les servir ; l'avertissement `huggingface.xet-only-above-ceiling` rappelle qu'un client avec `HF_HUB_DISABLE_XET=1` ne peut pas télécharger ces fichiers.

`hf_xet` ne vérifie aucun hash de ce qu'il télécharge, l'instance le fait : le premier téléchargement d'un fichier lance une passe qui le reconstitue et calcule son hash Xet, et les derniers morceaux du fichier ne partent qu'une fois ce hash égal à celui que publie le dépôt. Derrière elle, la passe vérifie le SHA-256 du fichier contre le `lfs.oid` du dépôt. Un fichier dont le hash Xet ne correspond pas est purgé et ses téléchargements répondent `502` pendant une minute ; le téléchargement suivant le récupère de nouveau auprès du Hub et le vérifie de nouveau. Un fichier dont le SHA-256 ne correspond pas est purgé et refusé pour de bon. La passe garde le hash de chaque morceau vérifié, si bien qu'un morceau récupéré de nouveau plus tard, après une éviction, est vérifié contre lui avant d'être conservé. Une lecture d'une partie du fichier qui s'arrête avant sa fin, faite pendant cette première passe, reçoit des morceaux vérifiés dans leur structure mais pas encore contre le hash du fichier ; `batlehub_xet_unverified_partial_reads_total` compte ces lectures, et `batlehub_xet_file_pass_total{outcome}` les passes. `hf_xet` envoie sa télémétrie de transfert à `/v1/telemetry` à la racine de l'hôte ; elle reçoit `204` et n'est transmise nulle part.

Chaque fichier lu par Xet compte pour un téléchargement dans le journal d'audit et dans le compteur de téléchargements du paquet, comme un `resolve`, quel que soit le nombre de morceaux. Les morceaux comptent dans `[registries.cache] max_size_bytes` et `idle_days` comme tout fichier en cache, et sont évincés de la même façon ; un morceau évincé pendant qu'un téléchargement en a besoin est récupéré de nouveau. Prévoyez le cache pour chaque gros fichier une fois : ses morceaux font sa taille.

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

Une branche dont la résolution a expiré (`[registries.refs] branch_ttl_secs`, 60 s par défaut) est redemandée au Hub ; quand le Hub est injoignable (erreur de transport, `5xx` ou `429`) et que `[registries.cache] serve_stale` est actif (par défaut), la branche est servie au dernier commit vers lequel elle a été résolue, et chaque réponse porte `X-BatleHub-Ref-Stale: true`. Un refus du Hub (`401`, `403`, `404`) n'est jamais masqué ainsi, sauf un `401 Invalid credentials in Authorization header` : c'est le Hub qui refuse le jeton du registre lui-même, une panne en amont qui reçoit un `502` (*the Hub refused this registry's upstream token*) et est servie périmée comme une indisponibilité, jamais un dépôt absent. Un `429` du Hub est relayé en `429` avec ses en-têtes `Retry-After` et `RateLimit` quand rien de conservé ne peut répondre. Une référence que cette instance n'a jamais résolue reçoit un `502`, l'erreur du Hub en fin de message.

Les documents de l'API (les informations du dépôt, `revision`, `tree` page par page, `paths-info`, `refs`) sont mis en cache tels que le Hub les a envoyés, par le commit qu'ils décrivent, chaque fois que le Hub répond. Tant qu'il est injoignable, ils sont servis depuis cette copie, ceux d'une branche à son dernier commit et signalés de la même façon, et toujours filtrés par la politique en vigueur : un chemin refusé depuis la copie en est absent. Un répertoire absent du commit garde le `404` du Hub. Un document jamais demandé avant la panne reçoit un `502` ; un client qui liste un dépôt (`snapshot_download`) traverse donc une panne seulement pour ce qui a été lu avant elle. Un document de plus de 4 Mio est servi mais pas conservé.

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

Un bundle ne transporte pas encore de registre `huggingface` : un export ou un import qui en nomme un le refuse nommément. Dans la zone isolée, publiez les modèles dans un registre `huggingface` local avec `hf upload` ([Publication](#publication)). Un commit republié dans la zone isolée a son propre identifiant : un code épinglé sur un commit du Hub y échoue avec `RevisionNotFound`. Étiquetez le commit hébergé et épinglez des étiquettes de part et d'autre de l'isolement.
