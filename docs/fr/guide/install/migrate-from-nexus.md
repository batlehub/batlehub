---
sourcePath: guide/install/migrate-from-nexus.md
sourceHash: a1e35021222743cc
---

# Migrer depuis Nexus Repository

Cette page fait passer une installation Sonatype Nexus Repository 3 sur
BatleHub, un dépôt à la fois, sans jour où tous les builds cassent en même temps.

BatleHub ne sait pas encore importer le *contenu* d'une instance Nexus en une
commande — c'est à la [feuille de route](/guide/roadmap) (« Seed a registry from
an incumbent »). La migration ci-dessous s'en passe : les dépôts proxy sont
recréés sur leurs amonts d'origine, les dépôts hébergés sont recopiés avec le
client de publication de chaque écosystème, et Nexus continue de servir jusqu'à
ce que le dernier client soit passé.

## Les concepts en regard

| Nexus | BatleHub | Notes |
|-------|----------|-------|
| Dépôt `/repository/<nom>/` | Registre `/proxy/<nom>/…` | Un bloc `[[registries]]` par dépôt. Le chemin après `<nom>` dépend du type — voir chaque [page de registre](/fr/registries/). |
| Dépôt *proxy* | `mode = "proxy"` | Cache en lecture traversante ; le mode par défaut. |
| Dépôt *hosted* | `mode = "local"` | BatleHub fait autorité ; les clients y publient. |
| Dépôt *group* | `mode = "hybrid"`, ou plusieurs `upstreams` | Voir [Groupes](#groups). |
| Blob store | Backend `[storage]` | Système de fichiers ou S3 ; un registre choisit un backend nommé avec `storage = "…"`. Voir [Configuration § `[storage]`](/fr/guide/configuration#_3-4-storage). |
| Cleanup policy | Éviction `[registries.cache]` | `artifact_ttl_secs`, `idle_days`, `max_size_bytes`, `keep_latest_n` — voir [Mise en cache](/fr/guide/caching). |
| Authentification distante | `[registries.upstream_auth]` | `basic`, `bearer` ou `header` — voir [Amonts privés](/fr/guide/private-upstreams). |
| Utilisateurs, rôles, realms LDAP/SAML | Fournisseurs `[[auth]]` (token, OIDC, Kubernetes, Actions OIDC) | Les groupes viennent du fournisseur d'identité. |
| Privilèges, content selectors | Grants sur l'instance, le registre, l'espace de noms, le paquet ou la version | Voir [Contrôle d'accès](/fr/guide/access-control). |
| User token | Token d'accès personnel | Voir [Obtenir un token](/fr/use/#getting-a-token). |

## Formats

| Format Nexus | `type` BatleHub | Équivalent hébergé |
|--------------|-----------------|:------------------:|
| `maven2` | [`maven`](/fr/registries/maven) | oui |
| `npm` | [`npm`](/fr/registries/npm) | oui |
| `pypi` | [`pypi`](/fr/registries/pypi) | oui |
| `nuget` | [`nuget`](/fr/registries/nuget) (protocole v3) | oui |
| `rubygems` | [`rubygems`](/fr/registries/rubygems) | oui |
| `go` | [`goproxy`](/fr/registries/goproxy) | oui |
| `apt` | [`deb`](/fr/registries/deb) | oui |
| `yum` | [`rpm`](/fr/registries/rpm) | oui |
| `conda` | [`conda`](/fr/registries/conda) | oui |
| `cargo` | [`cargo`](/fr/registries/cargo) | oui |
| `composer` | [`composer`](/fr/registries/composer) | oui |
| `raw` | [`generic`](/fr/registries/generic) | proxy seulement |
| `docker`, `helm`, `r`, `conan`, `cocoapods`, `p2`, `bower`, `gitlfs` | — | — |

La dernière ligne n'est **pas encore prise en charge**. Certains de ces
formats figurent à la [feuille de route](/guide/roadmap), et la liste des types
pris en charge s'allonge à chaque version :

- `helm` — un dépôt de charts (`index.yaml` + `.tgz`) est prévu par la
  [RFC 0029](/rfc/0029-helm-charts) (Draft). Les charts OCI restent hors
  périmètre.
- `docker` — non prévu : la feuille de route oriente vers un registre OCI
  dédié comme [Harbor](https://goharbor.io).
- `r`, `conan`, `cocoapods`, `p2`, `bower`, `gitlfs` — absents de la feuille de
  route à ce jour ; ouvrez une issue si vous en avez besoin.

En attendant, gardez ces dépôts dans Nexus, ou déplacez-les vers un outil
dédié, avant de prévoir l'arrêt de Nexus.

Un dépôt `raw` *hébergé* n'a pas de place non plus : `generic` ne fait que
refléter une arborescence de fichiers amont.

## 1. Faire l'inventaire

L'API REST de Nexus liste chaque dépôt avec son format, son type et son URL
distante :

```bash
curl -su admin "https://nexus.example.com/service/rest/v1/repositories" \
  | jq -r '.[] | [.name, .format, .type, (.attributes.proxy.remoteUrl // "")] | @tsv'
```

Répartissez le résultat en trois piles — proxy, hosted, group — et rayez les
formats de la dernière ligne du tableau ci-dessus. Chaque pile a son étape
ci-dessous.

## 2. Dépôts proxy

Faites pointer le registre BatleHub vers l'amont **d'origine**, pas vers Nexus :

```toml
[[registries]]
type      = "maven"
name      = "maven-central"
upstreams = ["https://repo1.maven.org/maven2"]
```

Le cache démarre vide et se remplit à la première demande de chaque artefact.
Pour éviter un premier build lent, préchauffez les paquets dont vous savez avoir
besoin :

```toml
[registries.cache]
warm_packages = ["lodash", "react", "typescript@5.4.5"]
warm_latest_n = 3
```

Quand l'amont demande des identifiants que Nexus détenait (le flux privé d'un
éditeur), déplacez-les dans `[registries.upstream_auth]` — voir
[Amonts privés](/fr/guide/private-upstreams).

## 3. Dépôts hébergés

Un dépôt hébergé détient la seule copie de ce que vos équipes ont publié. Son
historique est recopié dans un registre `local` **avant** que quiconque publie
sur BatleHub.

::: warning Pas de pont en `hybrid` avec Nexus comme amont
Un registre `hybrid` répond à la liste des versions d'un paquet à partir de ses
seules versions locales dès qu'il en a une, et ne consulte plus l'amont pour ce
nom. Publiez `foo@1.0.1` dans un registre hybride dont l'amont est le dépôt
Nexus qui détient `foo@1.0.0`, et les clients npm, Maven, pip, NuGet, cargo et
Go ne voient plus `1.0.0`. Ce n'est pas le comportement d'un groupe Nexus, qui
fusionne les versions d'un paquet entre ses membres.
:::

### Créer le registre local

```toml
[[registries]]
type = "npm"
name = "npm-internal"
mode = "local"

[registries.grants]
"role:user"        = ["releases:read", "releases:list"]
"group:*:engineer" = ["releases:publish"]
```

### Recopier l'historique

`batlehub-cli import nexus` recopie un dépôt Nexus hébergé dans un registre
`local` ou `hybrid`, en votre nom :

```bash
export NEXUS_PASSWORD=…        # lu par le CLI seul, jamais envoyé à BatleHub
batlehub-cli import nexus --from https://nexus.example.com \
  --repository npm-hosted --nexus-user batlehub-reader --registry npm-internal
```

La commande parcourt le dépôt avec l'API components de Nexus. Elle télécharge
chaque asset avec l'identifiant Nexus, le vérifie contre le `sha256` (ou le
`sha1`) que Nexus annonce, puis le publie par la route de publication ordinaire
du registre avec votre jeton BatleHub. Le mot de passe vient de
`NEXUS_PASSWORD`, ou à défaut de l'entrée `~/.netrc` de l'hôte Nexus. Il n'est
envoyé qu'à l'origine de `--from`, et une redirection ailleurs (vers un
stockage de blobs) est suivie sans lui. Les dépôts Maven, npm, PyPI, NuGet et
RubyGems peuvent être recopiés.

```
$ batlehub-cli import nexus --from https://nexus.example.com --repository npm-hosted --registry npm-internal --nexus-user batlehub-reader
Nexus import of npm-hosted into npm-internal: imported 412, skipped 0, errors 1
  @acme/ui@2.0.0-beta.1  @acme/ui/-/ui-2.0.0-beta.1.tgz: sha256 mismatch (…)
```

- **Relancez-la pour le delta.** Une version que le registre détient déjà est
  comptée `skipped` : relancer l'import juste avant la bascule recopie ce qui a
  été publié entre-temps. Planifiez-la avec votre propre cron ou job de CI.
- **Les versions passent de la plus basse à la plus haute**, dans l'ordre de
  version propre à chaque format, si bien qu'un registre avec
  `versioning.monotonic = true` accepte tout l'historique. Une version plus
  basse qu'une version déjà détenue reste refusée, et apparaît comme un échec.
- **Reprenez avec `--since`.** Une version en échec affiche le
  `continuationToken` de sa page, et une exécution interrompue affiche celui où
  elle s'est arrêtée. `--since <jeton>` reprend la liste à cet endroit.
  `--dry-run` liste ce qui serait recopié, et `--json` affiche le rapport en
  JSON.

Chaque copie est une publication ordinaire : quotas, propriété, analyses et
signature s'appliquent, et la piste d'audit vous enregistre comme éditeur.

### Basculer

1. Passez le dépôt Nexus en lecture seule, pour que plus rien n'y soit publié.
2. Recopiez les versions publiées depuis la première copie.
3. Déplacez les publieurs (jobs de CI, `distributionManagement`,
   `publishConfig`) et les consommateurs vers BatleHub — voir
   [Migrer les clients](#_4-migrer-les-clients).

## Groupes {#groups}

Un groupe Nexus n'a pas d'équivalent terme à terme. Choisissez la forme qui
correspond à son contenu :

- **Un dépôt hébergé et un dépôt proxy** (le classique `maven-public`) : un seul
  registre `hybrid`, dans lequel l'historique hébergé est recopié comme à
  l'étape 3, avec l'amont public dans `upstreams`. Un nom publié localement est
  servi à partir de ses seules versions locales ; tout autre nom retombe sur
  l'amont.
- **Plusieurs dépôts proxy** : un seul registre `proxy` avec plusieurs
  `upstreams`. Ils sont essayés dans l'ordre, et le suivant prend le relais sur
  un `404`.
- **Un amont authentifié et un amont public** : `upstream_auth` est envoyé à
  *chaque* amont d'un registre, séparez-les donc — voir
  [Amonts privés](/fr/guide/private-upstreams), section « Mêler un amont privé
  et un repli public ».

## 4. Migrer les clients

### Garder les URL Nexus {#nexus-urls}

Pour chaque format du tableau ci-dessous, BatleHub sait répondre aux URL que
les clients portent déjà : seul l'hôte change, ou rien du tout si le nom DNS de
Nexus passe à BatleHub. Activez la couche et donnez à chaque registre les noms
de dépôts Nexus qu'il remplace :

```toml
[compat.nexus]
enabled = true          # /repository/ sur l'hôte principal appartient désormais à cette couche

[[registries]]
type = "npm"
name = "npm-internal"
mode = "hybrid"
upstreams = ["https://registry.npmjs.org"]

[registries.compat]
nexus = ["npm-group", "npm-hosted"]
```

`https://nexus.example.com/repository/npm-group/` atteint alors `npm-internal`
avec les mêmes droits, limites de débit et journal d'audit que son URL
`/proxy/npm-internal/`. Les packuments, pages simple et index de service NuGet
qu'il sert annoncent des URL sous `/repository/npm-group/`, si bien qu'un
identifiant limité à ce préfixe continue d'être envoyé. Un dépôt hébergé Nexus
et son groupe deviennent en général un seul registre, d'où la liste `nexus`.

| Type | URL Nexus conservée | Remarques |
|------|---------------------|-----------|
| `maven` | `…/repository/maven-public/` | `mvn deploy` vers `…/repository/maven-releases/` |
| `npm` | `…/repository/npm-group/` | `npm publish` vers le nom hébergé |
| `pypi` | `…/repository/pypi-group/simple` | `twine upload` vers `…/repository/pypi-hosted/` |
| `nuget` | `…/repository/nuget-group/index.json` | `dotnet nuget push` vers `…/repository/nuget-hosted/` ; les URL NuGet v2 sont refusées avec un renvoi vers `index.json` |
| `rubygems` | `…/repository/rubygems-group/` | |
| `goproxy` | `GOPROXY=…/repository/go-proxy/` | |
| `deb` | `deb …/repository/apt-proxy noble main` | |
| `rpm` | `baseurl=…/repository/yum-proxy/` | |
| `conda` | `…/repository/conda-proxy/main` | le segment du canal est retiré : un registre conda est un seul canal |
| `cargo` | `sparse+…/repository/cargo-proxy/` | |
| `composer` | `…/repository/composer-proxy` | |
| `generic` | `…/repository/raw-proxy/<chemin>` | un proxy `raw` Nexus ; `raw` hébergé n'est pas servi |

Un nom est comparé exactement, comme le fait Nexus, et appartient à un seul
registre. Les URL Nexus ne sont servies que sur l'hôte principal, jamais sur un
hôte de registre. Un registre en `path_routing = false` ne peut pas déclarer de
nom Nexus, pas plus qu'un format absent du tableau : migrez ces clients comme
ci-dessous.

### Garder les appels REST Nexus {#nexus-rest}

Avec le même `[compat.nexus]`, l'API REST de Nexus répond sur l'hôte
principal, pour les dépôts qui déclarent un nom Nexus :

| Appel | Réponse |
| --- | --- |
| `GET /service/rest/v1/status`, `/status/writable` | `200` ; `writable` répond `503` tant que la base ne répond pas |
| `GET /service/rest/v1/repositories`, `/repositories/<nom>` | les noms Nexus que l'appelant peut parcourir, avec leur format et leur type (`hosted`, `proxy`, `group` pour un registre `local`, `proxy`, `hybrid`) |
| `GET /service/rest/v1/components?repository=<nom>`, `/assets?repository=<nom>`, et chacun par id | les versions publiées ici, cent par page |
| `GET /service/rest/v1/search`, `/search/assets` | les mêmes, filtrées par `group`, `name`, `version` (avec `*`), `maven.*` et `q`, triées par `sort` |
| `GET /service/rest/v1/search/assets/download` | une `302` vers l'unique fichier trouvé ; `400` si plusieurs correspondent sans `sort` pour dire lequel passe en premier |
| `POST /service/rest/v1/components?repository=<nom>` | un envoi, avec les champs de formulaire de Nexus (`maven2.*`, `npm.asset`, `pypi.asset`, `nuget.asset`, `rubygems.asset`), publié comme le publierait le client du format ; `204` |
| `DELETE /service/rest/v1/components/<id>` | la version supprimée, avec ses fichiers ; `204` |

L'appel habituel « récupérer la dernière version » continue donc de fonctionner :

```bash
curl -fL -H "Authorization: Bearer $TOKEN" \
  "https://batlehub.example.com/service/rest/v1/search/assets/download?repository=maven-releases&maven.groupId=org.acme&maven.artifactId=app&maven.extension=jar&sort=version"
```

Un composant est une version publiée sur BatleHub : un registre proxy n'en liste
donc aucun, pas plus que `deb` et `rpm`. Chaque réponse ne contient que ce que
l'appelant peut lire, exactement comme les listings natifs ; un dépôt que
l'appelant ne peut pas parcourir répond `404`. Les empreintes sont le `sha256`
enregistré par BatleHub, jamais MD5, et une version Maven liste son POM et son
fichier empaqueté, ce dernier sans empreinte.

Un envoi passe par les mêmes contrôles qu'une publication depuis le client du
format : l'appelant doit avoir `releases:publish`, et le dépôt doit être
`local` ou `hybrid`. Un envoi Maven prend ses coordonnées dans
`maven2.groupId`, `maven2.artifactId` et `maven2.version`, ou à défaut dans le
POM joint. BatleHub écrit un POM minimal si aucun n'est envoyé ou si
`maven2.generate-pom=true`. Un envoi PyPI prend son nom et sa version dans le
nom du fichier. Une suppression demande `releases:delete` :

```bash
curl -fsS -H "Authorization: Bearer $TOKEN" \
  -F maven2.groupId=org.acme -F maven2.artifactId=app -F maven2.version=1.4.0 \
  -F maven2.asset1=@app-1.4.0.jar -F maven2.asset1.extension=jar \
  "https://batlehub.example.com/service/rest/v1/components?repository=maven-releases"
```

### Passer aux URL natives

Remplacez l'URL et l'identifiant Nexus dans la configuration de chaque client.
La forme de l'URL par type est sur les [pages de registre](/fr/registries/) ;
quelques exemples :

| Type | Nexus | BatleHub |
|------|-------|----------|
| `maven` | `https://nexus.example.com/repository/maven-public/` | `https://batlehub.example.com/proxy/<registry>/maven2/` |
| `npm` | `https://nexus.example.com/repository/npm-group/` | `https://batlehub.example.com/proxy/<registry>/` |
| `pypi` | `https://nexus.example.com/repository/pypi-group/simple/` | `https://batlehub.example.com/proxy/<registry>/simple/` |
| `nuget` | `https://nexus.example.com/repository/nuget-group/index.json` | `https://batlehub.example.com/proxy/<registry>/nuget/v3/index.json` |

L'identifiant devient un token d'accès personnel BatleHub. Les clients qui
envoient un nom d'utilisateur et un mot de passe (Maven, pip, NuGet) continuent
de le faire, avec le token comme mot de passe — le nom d'utilisateur attendu
par chacun est sur sa page de registre.

`batlehub-cli registry suggest --client-env` lit les manifestes d'un projet et
affiche les registres et les réglages client correspondants — voir la
[référence de la CLI](/fr/use/cli#registry-suggest).

## 5. Arrêter Nexus

Nexus peut partir une fois que :

- aucun registre BatleHub ne cite d'URL Nexus dans `upstreams` ;
- le journal des requêtes de Nexus ne montre aucun client autre que BatleHub ;
- chaque dépôt hébergé a été recopié, ou délibérément laissé de côté.

Gardez un Nexus en lecture seule, ou une sauvegarde de ses blob stores, aussi
longtemps que votre politique de rétention le demande.
