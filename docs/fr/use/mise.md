---
title: mise
sourcePath: use/mise.md
sourceHash: 79419d96b843a1b6
---

# Faire pointer mise vers BatleHub

[mise](https://mise.jdx.dev) installe des outils depuis l'endroit où chaque
backend les publie : releases GitHub, npm, crates.io, `nodejs.org/dist`, l'hôte
d'un éditeur. Chacun de ces cas est un téléchargement direct, et aucun ne passe
par un gestionnaire de paquets qu'un seul réglage suffirait à faire pointer vers
un proxy. `[settings.url_replacements]` est la façon de dire à mise de router
tout cela ici.

Cette page est le seul endroit qui en parle, en réseau ouvert comme en réseau
coupé.

## 1. Le cas connecté

Demandez à la CLI ce dont votre projet a besoin, elle imprime le bloc :

```bash
batlehub-cli registry suggest --mise
```

Elle lit d'abord `mise.lock` — le verrou enregistre l'URL exacte de chaque outil,
plateforme par plateforme, de sorte que la réponse est dérivée de ce que le projet
télécharge réellement plutôt que devinée à partir de noms d'outils. Ajoutez
`--mise-commented` pour obtenir un bloc que vous pouvez versionner dans un
`mise.toml` partagé sans l'activer pour tout le monde d'un coup.

L'ordre compte, et le générateur s'en occupe : mise applique les règles dans
l'ordre de déclaration, la première qui correspond gagne, et la comparaison
**s'arrête au premier succès**. Il n'y a pas de repli — la règle qui a
correspondu est la seule URL essayée.

::: tip Identifiants
Pour un registre qui exige une authentification, ajoutez une entrée `~/.netrc`
pour l'hôte du proxy plutôt que d'embarquer un token dans l'URL. mise la lit, et
le token reste hors de l'historique du shell, des logs de CI et de la sortie de
`mise doctor`.
:::

::: warning Une seule table l'emporte, en entier
mise prend tout `url_replacements` dans la seule source de plus haute
priorité : `MISE_URL_REPLACEMENTS` passe avant tout fichier, un `mise.toml` de
projet avant la configuration globale, la configuration globale avant
`/etc/mise`. Les règles ne sont jamais fusionnées entre elles. Une plateforme
qui a besoin d'une règle avant l'installation de `batlehub-cli` la place dans
`/etc/mise/conf.d/`, où le fichier de `setup apply` la remplace, jamais dans la
variable, qui masquerait toutes les règles que `setup` écrit
([Workspace platforms](/use/workspaces#mise-bootstrap)).
:::

### 1.1 L'hôte de versions

Pour un outil dont le backend est celui du registre par défaut — `jq`, `node`,
`terraform` — mise demande la liste des versions à `mise-versions.jdx.dev`
avant de la demander au backend, et après chaque installation il y signale
l'outil, la version, l'OS et l'architecture. Un registre
[`mise-versions`](/fr/registries/mise-versions) fait passer les deux par cette
instance : la liste est filtrée par la liste de blocage (et par un garde-fou
d'âge, si le registre en a un), donc `latest` ne tombe jamais sur une version
que l'instance refuserait, et le signalement est répondu ici et envoyé nulle
part. Le générateur écrit sa règle en premier quand l'instance a un tel
registre. Coupée du réseau, la liste répond `404` aussitôt, et mise se replie
sur la liste du backend — celle que le §2 compose à partir de ce que le bundle
détenait.

### 1.2 Auto-wire : une règle pour tous les hôtes {#auto-wire}

Les règles ci-dessus vont par hôte et par forme d'URL, et elles vieillissent
dès que l'instance met un nouvel hôte en miroir. Avec l'auto-wire
([RFC 0045](/rfc/0045-mise-auto-wire)), le client porte **une seule** règle qui
envoie chaque hôte en miroir vers l'instance, et le serveur décide où va chaque
requête. Elle s'active sur le registre `mise-versions` :

```toml
[[registries]]
name = "mise-versions"
type = "mise-versions"
  [registries.auto_wire]
  enabled = true      # false par défaut
  overlay = false     # true pour servir vos propres outils par nom court (plus bas)
```

Affichez ensuite le bloc de votre compte et placez-le dans **un seul** fichier
de configuration mise :

```bash
batlehub-cli registry suggest --mise --auto-wire                    # connecté
batlehub-cli registry suggest --mise --auto-wire --mise-catch-all   # coupé du réseau
```

mise ne fusionne pas `url_replacements` d'un fichier à l'autre : un
`mise.toml` de projet qui porte encore les règles classiques remplace ce bloc
en entier. Retirez le bloc classique de chaque `mise.toml` versionné
(`grep -rl url_replacements`) avant de compter sur l'auto-wire, et gardez une
règle `mise-versions.jdx.dev` dans tout bloc qui reste, pour que les listes
d'outils passent toujours par l'instance.

**Vos propres outils par nom court.** Avec `overlay = true`, chaque entrée
`[[registries.auto_wire.tools]]` (une `source` sur un registre `github` ou
`forgejo` de cette instance, ou des `backends` explicites) est ajoutée à
l'archive de registre que mise fait flotter, et le bloc active
`registry_floating`. Un nom qui existe aussi en amont est retiré des deux côtés
par défaut (`on_collision = "drop"`) et listé sur la page de configuration.
`registry_floating` fait aussi télécharger à mise le registre aqua courant,
depuis `api.github.com/repos/aquaproj/aqua-registry/contents/registry.yaml`. Le
type `github` n'a pas de route `contents/` : cette requête répond `404`, mise
avertit une fois (`failed to load floating aqua registry`) et garde le registre
aqua embarqué dans sa version, celui avec lequel cette version a été testée. Un
paquet aqua plus récent que votre mise reste introuvable tant que vous ne mettez
pas mise à jour. Un
binaire sans forge derrière lui peut déjà être servi comme backend `http:`
dont l'`url` pointe vers un registre `generic` ; il n'a ni publication ni liste
de blocage par version.

**Quand une installation échoue.** mise affiche l'URL demandée. Interrogez-la
avec `curl` et votre jeton pour lire la raison :

```bash
curl -s -H "Authorization: Bearer $BATLEHUB_TOKEN" '<l URL de l erreur>'
```

- `404` avec `"code":"not_wired"` : l'hôte ou le chemin n'est pas en miroir
  pour vous — régénérez le bloc, ou demandez l'accès en lecture au registre
  qui le sert.
- un nom de l'overlay que mise ne trouve pas : vérifiez `mise --version`
  (2026.8.0 ou plus récent), `ls ~/.cache/mise/mise-registry/` (l'archive a
  bien été récupérée), et la liste des collisions sur la page de
  configuration. Sur un cache vide, la première commande qui nomme un outil de
  l'overlay échoue ainsi même quand tout est en ordre : mise lit le nom de
  l'outil avant de récupérer l'archive. Relancez-la, ou exécutez d'abord
  `mise registry`.

**Le désactiver.** Couper `overlay` laisse la route de l'archive branchée :
les clients reprennent le registre public à leur prochain rafraîchissement.
Les noms que vous cessez de servir vont dans `retired`, qui continue d'y
répondre ici ; un client abandonne son archive en cache avec
`rm -rf ~/.cache/mise/mise-registry`.

### 1.3 Canaux conda et outils `dotnet:` {#conda-and-dotnet}

**`conda:`.** Le backend conda de mise fait passer chaque requête de
repodata et de paquet par `url_replacements`, et un
[registre conda](/fr/registries/conda) sert un seul canal. Chaque registre
reçoit la règle du canal que nomme son amont ; deux registres de deux canaux
reçoivent donc deux règles :

```toml
[settings.url_replacements]
"regex:^https://conda\\.anaconda\\.org/conda-forge/(.+)" = "https://hub.example.com/proxy/conda/$1"
"regex:^https://conda\\.anaconda\\.org/bioconda/(.+)" = "https://hub.example.com/proxy/conda-bio/$1"
```

Un outil lit le canal de sa propre option `channel`, sinon `conda.channel`
(par défaut `conda-forge`). Un registre laissé sur l'amont par défaut du
serveur, l'hôte nu `https://conda.anaconda.org`, ne nomme aucun canal et ne
reçoit aucune règle : elle prendrait tous les canaux de l'hôte. Deux
registres d'un même canal laisseraient la seconde règle sans effet ; `setup`
refuse donc le fichier mise tant que `--pick conda=<nom>` ne désigne pas
l'un des deux.

**`dotnet:`.** mise lit lui-même la liste des versions, depuis
`dotnet.registry_url`, et installe par `dotnet tool install`, un
sous-processus qui lit NuGet.config et ne voit jamais `url_replacements`.
Un [registre nuget](/fr/registries/nuget) se traduit donc par deux réglages,
pas par une règle :

```toml
[settings.dotnet]
registry_url = "https://hub.example.com/proxy/nuget/nuget/v3/index.json"
```

et par la source NuGet.config qu'écrit
`batlehub-cli setup apply --only nuget`. `setup` écrit le premier dans le
fichier mise et rappelle le second quand il ne configure pas NuGet dans le
même passage ; sans lui, la liste passe par BatleHub et le paquet non, si
bien qu'une version bloquée s'installe quand même. La réponse de recherche
liste la seule version que nomme chaque résultat : `mise ls-remote dotnet:…`
via BatleHub montre cette version, pas tout l'historique ; une version exacte
(`dotnet:tool@4.6.4`) n'est pas listée du tout, et s'installe depuis le
flux.

### 1.4 Attestations d'artefact GitHub {#github-attestations}

Par défaut, mise vérifie les attestations d'artefact GitHub d'un outil
`github:` ou `aqua:`, par un appel à `api.github.com` distinct du
téléchargement. Un registre `github` répond à cet appel (RFC 0052) :
`setup apply` écrit une règle de plus,

```toml
"regex:^https://api\\.github\\.com/?$" = "https://hub.example.com/proxy/github"
```

ancrée sur la base nue de l'API, parce que mise réécrit l'URL de base puis y
ajoute `/repos/{repo}/attestations/{digest}`. Elle n'est écrite que pour un
registre que le serveur annonce avec `attestations: true` dans `GET
/api/v1/registries` : un registre `github` doté de `[registries.upstream_auth]`
qui laisse les appelants anonymes lire les releases, puisque mise n'envoie
aucun identifiant sur cet appel. Pour tout autre registre, `setup` avertit que
mise ira chercher les attestations sur `api.github.com`, et
`github_attestations` continue de fonctionner comme avant.

mise vérifie chaque bundle contre les racines Sigstore qu'il embarque ;
BatleHub ne fait que les relayer. Une fois la règle en place, retirez les
contournements `MISE_GITHUB_ATTESTATIONS=false`,
`MISE_GITHUB_GITHUB_ATTESTATIONS=false` et `MISE_AQUA_GITHUB_ATTESTATIONS=false`
dès que `mise install github:cli/cli` affiche `✓ GitHub artifact attestations
verified`.

- **Le dépôt TUF de Sigstore a lui aussi besoin d'un registre.** Avant de
  vérifier, mise met à jour sa racine de confiance depuis
  `tuf-repo-cdn.sigstore.dev`, et ne l'atteint par BatleHub qu'avec un
  registre `generic` de cet hôte :

  ```toml
  [[registries]]
  type = "generic"
  name = "sigstore-tuf"
  mode = "proxy"
  upstreams = ["https://tuf-repo-cdn.sigstore.dev"]
  path_allow = ["*.json", "targets/**"]
  revalidate = ["timestamp.json"]
  ```

  `setup apply` écrit alors une règle ancrée sur l'URL de base du dépôt (mise
  réécrit la base puis ajoute le chemin de chaque fichier, donc la règle
  `/(.+)` du registre generic seule ne s'applique jamais), et
  `registry suggest` propose ce registre chaque fois qu'il propose un registre
  `github`. Les métadonnées TUF sont signées et mise démarre depuis la racine
  qu'il embarque : un miroir peut retenir une mise à jour, jamais en forger
  une. Sans lui, `setup` avertit, et la requête d'attestations aboutit avant
  que la vérification échoue sur la mise à jour de la racine.
- **Après un retour à une version antérieure du serveur, relancez `setup
  apply`.** Un serveur plus ancien que la route répond son propre `404` de
  route introuvable, que mise lit comme « aucune attestation » : il saute la
  vérification. Enregistrer la provenance dans `mise.lock` en fait une erreur
  bloquante (« downgrade attack »).
- **`provenance_api_failures_fatal`** (`true` par défaut) est ce qui fait
  échouer l'installation sur un `502` du registre ; le passer à `false`
  désactive la vérification, cela ne corrige rien.
- **Coupure réseau :** aucun bundle n'est transporté, donc
  `github_attestations` reste désactivé du côté déconnecté
  ([§5](#_5-ce-qui-ne-fonctionnera-pas)).

## 2. Ce qu'exige une coupure réseau

Un hôte sans route vers l'extérieur ne peut installer que ce dont mise a déjà été
informé, et l'échec qu'il vous donne aujourd'hui est un délai de connexion
dépassé, sans nom attaché. Trois choses changent cela
([RFC 0008](/rfc/0008-mise-in-an-air-gapped-estate)) :

1. **Le verrou devient un plan.** `mise.lock` nomme déjà chaque téléchargement ;
   `mise plan` résout chacun d'eux sur le chemin qu'il emprunte à travers ce
   serveur, et signale les deux choses que vous ne pouvez pas connaître
   aujourd'hui — les outils qui ne fonctionneront pas du tout, et les hôtes que
   rien ne réplique.
2. **Le serveur refuse de composer vers l'extérieur.** Avec `[air_gap]` actif, un
   défaut est un `503` immédiat qui nomme la coordonnée, pas un délai dépassé, et
   il est enregistré — de sorte que la liste de ce dont le prochain lot a besoin
   est produite par le parc plutôt que devinée.
3. **La vérification passe du côté connecté.** Les contrôles cosign et
   d'attestation de mise ne peuvent pas tourner hors ligne ; ils tournent donc
   une fois là où ils le peuvent, et ce qu'ils ont trouvé voyage avec le contenu.

### 2.1 Planifier

```bash
batlehub-cli mise plan --lock mise.lock --platform linux-x64 -o mise-plan.json
```

```text
28 tool(s) · 41 download(s) · 6 registries · 3 host(s) with no mirror configured
  no mirror: binaries.sonarsource.com
  unsupported: asdf:mise-plugins/mise-postgres: a git-fetched plugin backend; mise clones it, and there is no HTTP path through BatleHub
```

La planification est hors ligne : elle lit le verrou et la liste des registres du
serveur, et ne résout rien par le réseau.

`--platform` vaut par défaut **la plateforme de la machine sur laquelle vous
lancez la commande**, ce qui est le cas courant et garde un lot à la taille du
parc qui l'a demandé. Nommez-en plusieurs, séparées par des virgules, pour un
parc hétérogène, ou `--platform all` pour toutes les plateformes que le verrou
enregistre. Si le verrou n'a rien pour cet hôte, la commande le dit et planifie
tout, plutôt que d'écrire un lot vide.

Un verrou enregistre deux adresses pour l'asset d'une release de forge — l'URL de
téléchargement et celle de l'API — et les deux sont planifiées. C'est un même
artefact atteint de deux manières, elles partagent une empreinte, et le lot n'en
porte qu'une copie : la seconde adresse coûte une ligne de manifeste et rien
d'autre. Ce n'est pas optionnel, parce que les backends `aqua:` et `github:` vont
d'ordinaire chercher celle de l'API.

Sur une **Forgejo**, l'adresse d'API est `{forge}/attachments/{uuid}`, et le
backend `forgejo:` n'utilise que celle-là — il construit l'URL à partir de la
racine de forge qu'il a en configuration et ne lit jamais l'URL de
téléchargement qu'on lui a servie. Ce sont donc deux règles, et non une, qui
l'acheminent ; BatleHub répond à la forme par uuid sur
`/proxy/<registre>/attachments/<uuid>` (voir
[Forgejo](/fr/registries/forgejo#assets-par-uuid-de-piece-jointe)), et
`registry suggest --mise` écrit les deux.

Ajoutez `--include-mise` pour embarquer mise lui-même : le lot contient alors
toujours le binaire qui lira le prochain plan. La version est celle du mise
présent dans votre PATH, sauf indication contraire par `--mise-version`.

**Lisez `no mirror` avant tout le reste.** C'est la réponse à « ma table de
réécriture est-elle complète ? », et il est moins coûteux d'y répondre maintenant
qu'au moment de l'installation, sur une machine sans réseau.

### 2.2 Amorcer

```bash
batlehub-cli mise seed --plan mise-plan.json --verify
```

Chaque entrée planifiée est récupérée *à travers* BatleHub — récupérer, c'est
préchauffer — et l'empreinte de ce que le serveur a servi est comparée à celle du
verrou. Le code de sortie est non nul si une entrée manque ou si une empreinte
diverge : c'est donc utilisable comme porte de CI du côté connecté.

`--verify` signale en plus ce que la couche de chaîne d'approvisionnement
([RFC 0018](/rfc/0018-supply-chain-quarantine-and-verdicts)) a dit de chaque
entrée, et fait échouer l'exécution sur un verdict de refus. Le niveau
d'exigence, c'est le `[registries.security]` du registre, pas un drapeau ici : un
registre qui exige la provenance refuse un artefact non signé, quel que soit le
demandeur.

### 2.3 Exporter, transporter, importer

```bash
# côté connecté
batlehub-cli mise export --plan mise-plan.json --sign-key ./estate.key -o estate.bhub

# côté coupé du réseau
batlehub-cli mise import estate.bhub
```

Un lot est une archive tar de trois choses :

```text
manifest.json     le plan, plus ce qui a été vérifié de chaque entrée
blobs/<sha256>    adressé par le contenu, donc des octets identiques ne partent qu'une fois
manifest.sig      une signature ed25519 détachée sur manifest.json
```

Les blobs sont nommés par leur propre empreinte : un blob dont le hachage ne
correspond pas à son nom est donc rejeté à l'entrée sans référence à aucune
signature — et la signature est vérifiée **avant qu'un seul blob ne soit lu**.
Une importation est idempotente par identifiant de lot : transporter deux fois le
même lot n'écrit qu'une fois.

Ed25519 parce que c'est la seule signature que BatleHub vérifie dans son propre
processus. Les signatures cosign sont de l'ECDSA sur une identité x509, que ce
serveur ne sait pas contrôler : il enregistre donc le **verdict** plutôt que la
signature, et l'étiquette comme une preuve d'un contrôle passé — jamais comme un
contrôle en direct.

**Les noms de l'overlay de l'autre côté de la coupure.** Ajoutez
`--include-mise-registry` à l'export quand l'instance coupée du réseau sert ses
propres outils par nom court (`overlay = true`, §1). Le lot transporte alors
l'archive de registre de mise de chaque registre `mise-versions` doté
d'`auto_wire`, **brute** : l'archive publique telle que l'instance connectée
l'a récupérée et contrôlée, sans son overlay. L'instance coupée du réseau la
contrôle de nouveau, y fusionne **son propre** overlay et la sert tant que rien
de plus récent n'est en cache : `mise install acme-deploy` fonctionne alors
sans aucune sortie réseau. Le bloc que `registry suggest --mise --auto-wire
--mise-catch-all` affiche active `registry_floating` quand l'overlay est actif.
Sans archive transportée, ou avec une archive qui échoue au contrôle, la route
de l'archive répond `503` et mise garde le registre qu'il possède. Pour
rafraîchir l'archive, exportez de nouveau le même plan : sans `--bundle-id`,
les empreintes des archives transportées entrent dans l'identifiant du lot, si
bien qu'une archive plus récente forme un nouveau lot que l'import n'écarte pas
comme déjà vu.

## 3. Activer la coupure réseau

```toml
[air_gap]
enabled             = true
bundle_trusted_keys = ["3b1f…"]   # clés publiques ed25519 en hexadécimal acceptées à l'import
record_misses       = true
miss_retention_days = 90
```

Voir [configuration](/fr/guide/configuration#air-gap) pour la référence
complète. Deux refus au chargement méritent d'être connus avant d'essayer : un
proxy sortant à côté de `enabled = true` est une contradiction, et
`enabled = true` sans clé de confiance accepterait n'importe quel lot.

### 3.1 La règle attrape-tout

```bash
batlehub-cli registry suggest --mise --mise-catch-all
```

ajoute une dernière règle qui envoie tout ce qu'aucune autre règle n'a attrapé
vers `/_air-gap/unmirrored/{host}/…`. Cette route **ne récupère rien** : elle
répond `501`, nomme l'hôte et l'enregistre. Un hôte non répliqué devient une
ligne dans la console au lieu d'un délai de connexion dépassé sur un poste de
travail.

Elle doit être en dernier, ce pourquoi le générateur l'ajoute lui-même plutôt que
de vous le demander — et elle est précédée d'une règle d'identité pour l'hôte de
ce serveur, parce que l'attrape-tout correspond à *toutes* les URL https et
enverrait sinon dans le puits `501` un backend que vous aviez déjà fait pointer
vers BatleHub.

## 4. Lire ce qui manque

```bash
batlehub-cli air-gap missing
batlehub-cli bundle list
```

ou la page **Coupure réseau** de la console, sous Exploitation. Le journal des
défauts a une ligne par `(registre, clé)` avec un compteur — mise réessaie, et le
journal ne doit pas grossir avec les tentatives — trié du plus demandé au moins
demandé, ce qui est l'ordre dans lequel construire le prochain plan. Deux
colonnes disent ce que la ligne signifie pour ce plan : **Demandée**, la version
demandée par le client quand sa requête en nommait une (c'est le cas de la
release par tag de mise, donc `mise install gh@2.61.0` contre une instance qui
détient 2.60.0 se lit *demandée v2.61.0, détenue v2.60.0*), et **Détenue**, ce
que l'instance avait de cet outil.

Une coordonnée qu'un administrateur a **bloquée** n'y apparaît jamais. Un paquet
bloqué n'est pas un trou dans le miroir, et le proposer pour le prochain lot
reviendrait à défaire le blocage par accident.

## 5. Ce qui ne fonctionnera pas

- **Les plugins `asdf:`.** mise les récupère par git, et il n'y a pas de
  chemin HTTP à travers un proxy. `mise plan` les liste sous `unsupported`,
  en nommant le backend.
- **Un plugin `vfox:` que mise clone.** Les plugins intégrés à mise
  téléchargent en HTTP : les règles de réécriture les couvrent dès que
  `mise lock` a enregistré l'URL ; sans verrou, `mise plan` affiche une
  `note:` qui en demande un. Un plugin désigné par URL, ou que mise n'intègre
  pas, est cloné par git et ne peut pas passer.
- **Les sous-processus de quelques plugins vfox.** Trois plugins intégrés
  lancent un programme dont les téléchargements ne voient jamais
  `url_replacements` : connectés, ils partent en direct ; coupés, ils
  échouent. `mise plan` et `registry suggest` les signalent par une note.

  | Plugin | Sous-processus |
  | --- | --- |
  | `php` | `configure`, `make` |
  | `poetry` | le script d'installation, lancé par python |
  | `pipenv` | `pip` |

  La liste est remesurée à chaque montée de version de mise ; un plugin qui
  en manque perd l'avertissement, pas une route.
- **`packslip:` sur son propre hôte.** `packslip:{owner}/{repo}` et
  `packslip:github.com/…` passent par le type `github` ; un outil
  `packslip:{host}` lit `https://{host}/.well-known/packslip.json`, qu'aucun
  registre ne met en miroir, et le plan le dit.
- **Un outil `dotnet:` avec le seul bloc mise.** L'installation est un
  `dotnet tool install` qui lit NuGet.config, pas mise
  ([§1.3](#conda-and-dotnet)) : lancez aussi
  `batlehub-cli setup apply --only nuget`, sinon le paquet part en direct.
- **`core:dotnet`.** mise lance le `dotnet-install.sh` de Microsoft, dont le
  flux de téléchargement est codé en dur et ne se règle que par
  `--azure-feed`, que mise ne passe pas. Aucune règle de réécriture ne
  l'atteint : `registry suggest` le liste sous *Not routable through
  BatleHub* et `mise plan` sous `unsupported`.
- **Les installations `core:` compilées.** `python.compile`, `ruby.compile`,
  `node.compile` et l'Erlang construit par kerl clonent leurs outils de
  construction par git et les lancent en sous-processus. Une entrée de
  verrou `core:node`, `core:python`, `core:ruby` ou `core:erlang` sans URL
  est lue comme telle, et `mise plan` la liste sous `unsupported` ; lancez
  `mise lock` si l'installation est en réalité précompilée.
- **Un mise plus ancien.** Une version qui ne connaît pas un réglage se
  contente d'avertir et laisse l'outil partir en direct. Le plancher de
  chaque règle est la plus ancienne version dans laquelle son câblage a été
  lu, et `setup` l'affiche à côté de la règle :

  | Règle | mise ≥ |
  | --- | --- |
  | `conda:` (le middleware `url_replacements` de rattler) | 2026.9.5 |
  | `dotnet.registry_url` | 2026.9.5 |
  | toutes les autres règles de cette page | 2026.11.3 |

  2026.11.3 est la version qu'épinglent les suites heavy ; rien d'antérieur
  à 2026.9.5 n'a été lu, si bien que les deux premiers planchers sont ce qui
  a été vérifié, pas la première version qui offrait la fonction.
- **Un hôte pour lequel vous n'avez pas de registre.** Le plan le dit ; ajoutez
  un registre ou renoncez à l'outil.
- **La vérification de signature en direct du côté coupé.** Elle ne peut pas y
  tourner : `github_attestations`, `github.slsa`, `aqua.cosign`, `aqua.slsa` et
  `aqua.minisign` atteignent chacun Sigstore ou la forge avant d'installer, et un
  journal de transparence n'est pas cachable. Désactivez les cinq ; la
  [procédure](/fr/operations/air-gap) donne le bloc. La somme de contrôle de
  `mise.lock` est toujours vérifiée localement — elle n'a besoin que des octets —
  et ce qui remplace la signature, c'est le verdict de BatleHub, enregistré quand
  il pouvait l'être et transporté avec eux.
- **Une version que le lot ne portait pas.** Un lot porte des artefacts et
  l'entrée qui les trouve, pas les documents propres à la forge. Depuis la
  [RFC 0008-bis](/rfc/0008-bis-listings-across-the-gap), l'instance coupée
  *compose* le document de release à partir des assets qu'elle détient : ainsi
  `mise install some-tool@1.2.3` fonctionne sans verrou quand l'asset de 1.2.3
  était dans le lot — mise lit la release par tag, trouve l'asset, installe. Pour
  une version absente du lot, la release est un `503`, enregistré sous le type
  `document` avec le tag en **Demandée**, et le repli de mise sur la liste des
  releases ne trouve que les versions détenues. Le verrou reste la nomenclature :
  une installation **depuis `mise.lock`** tente exactement une URL, l'asset que
  le verrou nomme, et `mise plan` lit le verrou plutôt que la configuration
  parce que c'est cette liste-là que le lot doit porter. Gardez
  `lockfile = true` et versionnez le verrou.

### 5.1 Les chaînes d'outils du cœur {#core-toolchains}

Chacune des treize chaînes d'outils `core:` de mise a une seule route, et
`registry suggest --mise`, `mise plan` et `setup` s'accordent sur elle
([RFC 0048](/rfc/0048-mise-core-toolchains)) :

| Outil | Route |
| --- | --- |
| node | le type [`nodedist`](/fr/registries/nodedist) ; le bloc règle aussi `node.mirror_url` |
| rust | le type [`rustup`](/fr/registries/rustup), par `RUSTUP_DIST_SERVER` et `RUSTUP_UPDATE_ROOT` sous `[env]` : rustup est un sous-processus et ne lit aucune règle de réécriture |
| go | le type [`godist`](/fr/registries/godist) |
| python, bun, ruby | le type `github`, d'après les URL que le verrou enregistre |
| deno | le préréglage `generic` `deno-dl` (`dl.deno.land`) |
| zig | le préréglage `generic` `zig-dl` (`ziglang.org`), avec `zig.use_community_mirrors = false` |
| elixir, erlang | le préréglage `generic` `hex-builds` (`builds.hex.pm`) ; erlang sous macOS vient de `erlef/otp_builds` sur GitHub |
| swift | les préréglages `generic` `swift-dl` (`download.swift.org`, avec son propre `max_artifact_size_bytes`) et `swift-api` (l'index des versions) |
| PyPy | le préréglage `generic` `pypy-dl` (`downloads.python.org/pypy`) |
| java | le type `mise-java` : une règle pour `mise-java.jdx.dev` et une par hôte de fournisseur, écrites **avant** les règles `github`, afin qu'un JDK de `github.com/adoptium/` atteigne le type qui peut le bloquer |
| dotnet | non routable, voir plus haut |

Node et Rust recevaient auparavant des préréglages `generic` (`node-dist`,
`rust-dist`) ; un miroir qu'un parc a déjà déclaré ainsi continue de
fonctionner, et `mise plan` planifie toujours à travers lui, mais un blocage
sur une version de Node ou une chaîne d'outils Rust ne tient que par le type
dédié.

Zig a besoin de son réglage : mise essaie dix-sept miroirs communautaires
avant `ziglang.org`, si bien qu'une règle sur `ziglang.org` n'est atteinte
qu'après l'échec de chacun d'eux. Le bloc généré porte toujours
`zig.use_community_mirrors = false` ; un bloc écrit à la main n'est vérifié
par rien, aussi `mise plan` affiche une `note:` pour chaque zig verrouillé.

## Voir aussi

- [Vue d'ensemble des registres](/fr/registries/) · [Configuration](/fr/guide/configuration#air-gap)
- [Hôte de versions de mise](/fr/registries/mise-versions) — les listes de versions que mise lit en premier
- [La procédure de coupure réseau](/fr/operations/air-gap) — construire, transporter, importer, réconcilier
- [RFC 0008](/rfc/0008-mise-in-an-air-gapped-estate) — pourquoi c'est fait ainsi
