---
sourcePath: registries/caffeine.md
sourceHash: 945ccff0f18bb616
---

# Packs caffeine

Les packs de pipelines de [caffeine](https://github.com/getcaffeine/caffeine) — des dossiers de pipelines, de prompts, de contrôles et de compétences — sont hébergés comme des versions immuables d'un `.tar.zst` chacune. Le registre est le hub d'équipe vers lequel pointe `packs.hub` de caffeine : il sert les métadonnées de chaque version, si bien que le client résout tout un arbre de dépendances avant qu'une seule archive ne circule, une recherche sur le nom, la description et les mots-clés, les archives elles-mêmes, et une politique qui indique aux clients s'ils peuvent encore installer des packs directement depuis git.

Un registre caffeine n'a pas d'amont : les packs sont publiés ici et nulle part ailleurs, il est donc `local` uniquement.

## En un coup d'œil

| Propriété | Valeur |
|---|---|
| **Type de configuration** | `caffeine` |
| **Amont par défaut** | aucun — `local` uniquement |
| **Modes** | local |
| **Adressage** | un paquet par pack, une version par version semver, une archive `{name}-{version}.tar.zst` par version |
| **Publication privée** | oui — `caffeine pack publish`, un `PUT` de l'archive |
| **Bascule côté client** | `packs.hub` dans le `config.yaml` de caffeine |

## Configuration

Le bloc de registre de votre administrateur :

```toml
[[registries]]
name = "<registry>"
type = "caffeine"
mode = "local"                    # obligatoire : proxy et hybrid sont refusés

[registries.rbac]
anonymous = ["releases:read", "releases:list"]   # ou rien, et des jetons
user      = ["releases:read", "releases:list", "releases:publish"]
admin     = ["*"]

[registries.caffeine]             # facultatif : la politique git et les imports ci-dessous
direct_git        = "allow"       # "allow" (par défaut) ou "deny"
allowed_git_hosts = []            # avec "allow" : les hôtes autorisés aux clients ; vide = tous
import_from       = ["github"]    # registres de forge que les imports peuvent lire ; vide : pas d'import
import_repos      = ["acme/*"]    # dépôts de ces forges que les imports peuvent lire ; vide : pas d'import
```

L'instance refuse de démarrer quand un registre `caffeine` a un autre mode, une clé `upstreams` ou `path_allow`, `allowed_git_hosts` avec `direct_git = "deny"`, ou une entrée de `import_from` qui n'est pas un registre `github`, `gitlab` ou `forgejo`. Sans `[registries.security]`, elle avertit `caffeine.no-security` à chaque démarrage : les packs publiés sont alors servis sans rétention à la première vue.

Pointez caffeine vers le registre :

```yaml
# caffeine's config.yaml
packs:
  hub: https://batlehub.example.com/proxy/<registry>/caffeine
```

caffeine lit son jeton dans `CAFFEINE_HUB_TOKEN` ; sans lui, ses lectures sont anonymes. Un jeton s'obtient avec `batlehub-cli auth token`.

```sh
caffeine pack add hub:notify@2.1.0
```

## Publication

```sh
export CAFFEINE_HUB_TOKEN=<token>
caffeine pack publish
```

`caffeine pack publish` empaquette le dossier et l'envoie par `PUT` à `{name}/{version}/{name}-{version}.tar.zst` ; `curl -T` fait de même avec une archive construite ailleurs :

```sh
curl -T notify-2.1.0.tar.zst -H "Authorization: Bearer <token>" \
  https://batlehub.example.com/proxy/<registry>/caffeine/notify/2.1.0/notify-2.1.0.tar.zst
```

La publication demande `releases:publish` sur le nom, et l'archive n'est lue qu'une fois ce droit et le quota passés. Une nouvelle version répond `201` avec ses métadonnées.

### Ce qu'un pack doit être

Le serveur valide l'archive au sein de la publication, et la refuse en entier, sans rien stocker :

| Condition | Réponse |
|---|---|
| pas un tar compressé en zstd | `400` |
| une entrée qui n'est ni un fichier ordinaire ni un répertoire, un chemin absolu, un segment `..`, une barre oblique inverse, un chemin en double ou deux chemins égaux à la casse près | `400` |
| au-delà de 16 Mio compressés, 64 Mio décompressés ou 5 000 entrées | `413` |
| pas de `pack.yaml` à la racine, un au-delà de 64 Kio, ou un qui ne s'analyse pas | `400` |
| `name` ou `version` de `pack.yaml` différent de ceux de l'URL | `400` |
| pas de dossier `pipelines/` contenant au moins un `.yaml` ou `.yml` | `400` |
| une entrée `requires` qui n'est pas `{ hub, version }` — une source git, un chemin | `400`, en les listant |
| une entrée `requires` dont le `hub@version` n'est pas détenu ici ou ne vous est pas visible | `400`, en les listant |

Le nom est un seul segment de chemin et jamais `-` ; la version est semver. Une trame zstd produite avec `--long` ou `--ultra -22` demande une fenêtre au-delà de 16 Mio et est refusée. Le corps d'erreur est `{"error": "<la raison>"}`, que caffeine affiche tel quel.

`requires` n'est vérifié qu'à la publication : une dépendance retirée (*yank*) ensuite s'installe toujours, et une dépendance supprimée ensuite fait échouer l'installation de ses dépendants par un `404`.

### Immuabilité

Une version publiée n'est jamais remplacée :

- les mêmes octets à nouveau répondent `200` avec les métadonnées stockées, sans rien écrire, si bien qu'une tâche de CI relancée n'est pas une erreur ;
- d'autres octets sous une version détenue répondent `409` : publiez une nouvelle version ;
- une version supprimée par un administrateur est brûlée — sa coordonnée répond `409` pour de bon, si bien qu'un verrou qui l'épinglait ne peut jamais installer d'autres octets ;
- une version dont une publication antérieure est encore en cours répond `409` avec « a publish of this version is in progress » : réessayez plus tard.

## Importer depuis une forge

Un pack qui vit dans un dépôt de forge s'importe par son tag ou sa branche, au travers d'un registre de forge que l'instance relaie déjà :

```sh
batlehub-cli caffeine import <registry> --from github acme/notify --ref v2.1.0
batlehub-cli caffeine import <registry> --from github acme/tools --ref main --subdir packs/notify --name notify
```

```text
imported notify 2.1.0 from https://github.com/acme/notify @ 9d01b7c4 (sha256 9b1d04c2…)
  held: SCAN_PENDING
hint: batlehub-cli wait <registry>/notify@2.1.0
```

`--name` vaut par défaut le dernier segment du dépôt et doit être égal au `name` du `pack.yaml` empaqueté ; la version est le `version` de ce fichier. La route est `POST /api/v1/admin/registries/{registry}/caffeine/import` avec `{ "from", "repo", "ref", "subdir", "name" }`.

Avant que la forge ne soit interrogée, l'import vérifie, dans cet ordre, et répond avec la raison et « nothing was fetched » :

1. `from` figure dans `import_from` et `repo` correspond à `import_repos` (chaque `*` couvre un seul segment de chemin, si bien que `acme/*` n'atteint jamais `acme/sub/project`) ; sinon `404`. `repo` est exactement `owner/repo` (GitLab : le chemin du projet), et `ref` et `subdir` sont de simples chemins relatifs ; sinon `400`.
2. `ref` est un tag ou une branche : un SHA de commit est refusé (`400`), parce que GitHub sert le commit d'un fork sous le nom de n'importe quel dépôt.
3. Vous détenez `releases:publish` sur le nom ici, et en êtes propriétaire dès qu'il en a un (`403`).
4. Vous détenez `source:read` sur le dépôt **dans le registre de forge**, et sa liste d'autorisation de paquets l'admet (`403`). L'identifiant du registre de forge n'est jamais dépensé pour un appelant qui ne pourrait pas lire le dépôt au travers de ce registre.

Ensuite, la référence est résolue en un commit et enregistrée comme le registre de forge enregistre chaque résolution ; un nom à la fois tag et branche est refusé (`400`). L'archive source de **ce commit** est récupérée par le client du registre de forge lui-même — son identifiant, ses origines de confiance, et la garde qui réémet sans l'identifiant une redirection qui les quitte (`codeload.github.com` chez GitHub). Elle est plafonnée à 64 Mio, et la forge dispose de 2 minutes (`504`, rien n'est stocké). Le dossier `subdir` est réempaqueté de façon déterministe, si bien que le même commit donne toujours le même sha256, et le résultat suit exactement la publication ci-dessus, en votre nom : la même validation, le même quota, la même rétention. Ses métadonnées indiquent d'où il vient :

```json
"provenance": { "kind": "import", "from": "github", "url": "https://github.com/acme/notify",
                "ref": "v2.1.0", "commit": "9d01b7c4…", "subdir": null }
```

| Issue | Réponse | Code de sortie du CLI |
|---|---|---|
| importé | `201` | 0 |
| le même commit à nouveau | `200`, « already held with the same sha256 » | 0 |
| le tag a bougé vers d'autres octets | `409` : les versions sont immuables, publiez-en une nouvelle | 6 |
| aucun tag ni branche de ce nom | `404` | 5 |
| une entrée `requires` absente d'ici | `400`, en les listant ; importez-les d'abord | 1 |
| la forge a échoué | `502`, rien n'est stocké | 1 |
| ce réplica exécute déjà 4 imports | `429` avec `Retry-After` | 1 |

Un tag déplacé ne change jamais une version détenue : la version garde le commit depuis lequel elle a été importée. Chaque import est compté dans `batlehub_caffeine_imports_total{registry, outcome}` (`ok`, `same`, `refused`, `forge_error`, `timeout`), et chaque refus est journalisé avec sa raison.

Ce n'est pas `batlehub-cli import --tag` (RFC 0021) : celui-ci exécute les imports d'éléments de release qu'un opérateur a configurés sous `[[release_imports]]`, selon un calendrier, avec `cache:warm`. Un import caffeine prend un dossier de pack à un commit, délibérément, au nom de la personne qui le demande, avec les droits de cette personne des deux côtés.

## Retrait, masquage, suppression

Les commandes de cycle de vie sont celles de tous les types ; un retrait peut dire pourquoi, et les métadonnées l'affichent dans `yank_reason` :

```sh
batlehub-cli package yank <registry>/<name>@<version> --reason "posts to the wrong channel, use 2.1.1"
batlehub-cli package unlist <registry>/<name>@<version>
batlehub-cli package delete <registry>/<name>@<version>
```

| État | Liste des versions (`-/packs/{name}`) | Métadonnées et archive par coordonnée | `latest` et recherche |
|---|---|---|---|
| retirée (*yanked*) | listée, `yanked: true` | servies, avec `yank_reason` | jamais |
| masquée (*unlisted*) | absente | servies | jamais |
| bloquée | absente | `403` | jamais |
| retenue par un verdict de sécurité | absente | métadonnées avec `quarantine` ; l'archive est refusée | jamais |
| supprimée | absente | `404` | jamais |
| masquée à l'appelant (visibilité du paquet) | absente | `404`, la réponse d'un nom jamais publié | jamais |

Une version retirée continue de s'installer depuis un verrou qui l'épingle. `latest` est la version la plus récente qui n'est dans aucun des états ci-dessus, une pré-version seulement quand aucune version stable ne convient, et `null` quand aucune ne convient.

## Rétentions

Avec `[registries.security]`, une publication fraîche est retenue jusqu'à ce que `min_age_secs` soit écoulé (une heure au moins : un pack publié ici est daté de sa publication) et que sa première analyse ait répondu. Tant qu'elle est retenue, la liste des versions et la recherche l'omettent, ses métadonnées portent `"quarantine": { "reason": … }`, et son archive est refusée en `403` avec la raison (`MIN_AGE_NOT_MET`, `SCAN_PENDING`) dans `X-BatleHub-Reason`. caffeine lit la `quarantine` avant tout téléchargement et refuse la version en indiquant qu'elle est retenue : il faut réessayer une fois qu'elle est libérée. Un magasin de verdicts illisible masque toutes les versions de la liste et de la recherche plutôt que d'en montrer une que personne n'a jugée.

Aucun scanner ne lit les prompts ni les scripts : Trivy, OSV et postmortem n'ont rien à dire d'un pack, et les règles YARA ne s'appliquent que si vous les écrivez. La rétention à la première vue, les droits de publication et le retrait sont les contrôles ; relire ce qu'un pack fait faire à un agent est le travail d'un humain.

## Recherche

`-/search?q=<mots>&limit=<n>` renvoie les packs dont la `latest` correspond à **chacun** des mots, sans tenir compte de la casse, comme partie du nom, de la description ou d'un mot-clé. Le nom exact vient en premier, puis le reste par nom ; chaque ligne vaut `{ name, description, latest, publisher }`.

- `limit` va de 1 à 50, 50 en son absence ; au plus 10 mots d'au plus 64 caractères chacun. Tout le reste répond `400`.
- Aucun mot répond `[]`.
- Seules les versions que vous pouvez lister sont cherchées : un pack que vous ne voyez pas, et une version retirée, masquée, bloquée ou retenue, n'apparaissent jamais.
- Une recherche lit au plus 2 000 noms de packs, par ordre de nom avec le nom exact en premier ; sur un registre plus grand, un pack au-delà des 2 000 premiers n'est trouvé que par son nom exact.
- Un magasin illisible répond `503`, jamais une liste vide.

## La politique git

`-/policy` répond ce que dit le `[registries.caffeine]` du registre, relu à chaque requête, si bien qu'un rechargement s'applique dès la suivante :

```json
{"direct_git": "deny", "allowed_git_hosts": []}
```

C'est **un conseil au client, pas un contrôle** : caffeine la lit avant de toucher une source git et refuse la source quand la politique le dit, mais rien ici ne peut arrêter un client qui l'ignore, et la politique ne peut que retirer des sources, jamais en ajouter. Elle demande le même droit que la liste des versions, `releases:list`.

### Passer les clients à `direct_git = "deny"`

caffeine applique `deny` aussi aux entrées git des fichiers de verrou existants, l'ordre compte donc :

1. Importez (ou publiez) dans ce registre chaque pack git qu'utilise l'équipe.
2. Faites ré-ajouter à chacun ces packs comme source `hub:`, et faites valider leurs nouveaux fichiers de verrou.
3. Ensuite seulement, positionnez `direct_git = "deny"`.

Dans l'autre ordre, chaque tâche de CI dont le verrou nomme encore une source git passe au rouge.

### Référence des points d'accès

::: details Afficher tous les points d'accès

<!-- BEGIN endpoints: proxy/caffeine -->
| Méthode | Chemin | Description |
|--------|------|-------------|
| `GET` | `/proxy/{registry}/caffeine/-/packs/{name}` | A pack's versions, newest first, and its `latest`. |
| `GET` | `/proxy/{registry}/caffeine/-/packs/{name}/{version}` | One version's metadata, yanked and unlisted versions included. |
| `GET` | `/proxy/{registry}/caffeine/-/policy` | The registry's git policy, from its config only. |
| `GET` | `/proxy/{registry}/caffeine/-/search` | Packs whose latest version matches every word of the query. |
| `GET` | `/proxy/{registry}/caffeine/{name}/{version}/{file}` | The pack archive, byte-exact; a yanked version's too. |
| `PUT` | `/proxy/{registry}/caffeine/{name}/{version}/{file}` | Publish a pack version, validated against RFC 0055 §4.4. |
<!-- END endpoints -->

:::

## Environnements isolés

Un registre caffeine n'a pas d'amont, la publication et les lectures fonctionnent donc sans réseau ; l'import a besoin que le registre de forge atteigne sa forge, et répond `502` sinon. Pour faire passer des packs, publiez-les sur une instance à l'extérieur, transportez les archives `.tar.zst`, et envoyez chacune par `PUT` à l'intérieur, les dépendances d'abord.

## Voir aussi

- [RFC 0055](/rfc/0055-caffeine-pack-registry) — le protocole, la validation et le modèle de menace
