---
sourcePath: registries/index.md
reference: true
sourceHash: 02ff4f1030865b52
---

# Registres

BatleHub sert par proxy, met en cache et héberge en privé **29 types de
registres** — des gestionnaires de paquets par langage aux dépôts de paquets
système, en passant par les places de marché d'extensions d'éditeur et les
miroirs de fichiers génériques.

<SectionGrid section="registries" />

Chaque type de registre tourne dans l'un de trois **modes**, réglé registre par
registre dans la configuration :

- **proxy** — un pur cache en lecture devant un amont. La première requête est
  récupérée en amont et stockée ; toutes les suivantes sont servies depuis le
  cache.
- **local** — un registre entièrement privé. Rien n'est récupéré en amont : vous
  publiez et servez vos propres artefacts.
- **hybrid** — les artefacts locaux l'emportent, et tout ce qui n'est pas publié
  localement se rabat sur le proxy amont.

Cinq types sont en **proxy seul** (pas de modèle de publication privée) :
**GitHub**, **Forgejo**, **GitLab** (ils hébergent les sources et les releases en
amont), ainsi que les archives d'IDE **JetBrains** et les miroirs de fichiers
**generic** (caches par chemin uniquement).

## Les registres

### Hébergement de code source

| Registre | `type` | Ce dont il fait proxy | Modes | Publication | Amont par défaut |
|----------|--------|-----------------|-------|:-------:|------------------|
| [GitHub](./github) | `github` | Releases, assets, tarballs, fichiers bruts | proxy seul | non | `api.github.com` |
| [Forgejo / Gitea](./forgejo) | `forgejo` | Releases, assets, archives, brut (`/api/v1`) | proxy seul | non | `codeberg.org` |
| [GitLab](./gitlab) | `gitlab` | Releases, assets de liens, archives (`/api/v4`) | proxy seul | non | `gitlab.com` |

### Gestionnaires de paquets par langage

| Registre | `type` | Ce dont il fait proxy | Modes | Publication | Amont par défaut |
|----------|--------|-----------------|-------|:-------:|------------------|
| [npm](./npm) | `npm` | Packument et tarballs | proxy · local · hybrid | oui | `registry.npmjs.org` |
| [Cargo](./cargo) | `cargo` | Index sparse et `.crate` | proxy · local · hybrid | oui | `crates.io` |
| [Modules Go](./goproxy) | `goproxy` | GOPROXY (`.info`/`.mod`/`.zip`) | proxy · local · hybrid | oui | `proxy.golang.org` |
| [Maven](./maven) | `maven` | XML de métadonnées, JAR et POM | proxy · local · hybrid | oui | `repo1.maven.org` |
| [PyPI](./pypi) | `pypi` | API Simple (PEP 503/691) et wheels | proxy · local · hybrid | oui | `pypi.org` |
| [Conda](./conda) | `conda` | `repodata.json` et `.conda`/`.tar.bz2` | proxy · local · hybrid | oui | `conda.anaconda.org` |
| [Composer (PHP)](./composer) | `composer` | Packagist v2 (métadonnées p2 et dist) | proxy · local · hybrid | oui | `repo.packagist.org` |
| [RubyGems](./rubygems) | `rubygems` | Gems, versions et API d'information | proxy · local · hybrid | oui | `rubygems.org` |
| [NuGet (.NET)](./nuget) | `nuget` | Index v3, index plat et `.nupkg` | proxy · local · hybrid | oui | `api.nuget.org` |
| [Terraform](./terraform) | `terraform` | Providers et modules (API v1) | proxy · local · hybrid | oui | `registry.terraform.io` |
| [Ansible Galaxy](./galaxy) | `galaxy` | API collections v3 (liste des versions, document de version, tarball) et les lectures v1 des rôles | proxy · local · hybrid | oui | `galaxy.ansible.com/api/` |

### Extensions d'éditeur

| Registre | `type` | Ce dont il fait proxy | Modes | Publication | Amont par défaut |
|----------|--------|-----------------|-------|:-------:|------------------|
| [OpenVSX](./openvsx) | `openvsx` | VSIX d'extensions | proxy · local · hybrid | oui | `open-vsx.org` |
| [Place de marché VS Code](./vscode-marketplace) | `vscode-marketplace` | VSIX d'extensions (Gallery MS) | proxy · local · hybrid | oui | `marketplace.visualstudio.com` |
| [Place de marché JetBrains](./jetbrains-marketplace) | `jetbrains-marketplace` | API de plugins et téléchargements | proxy · local · hybrid | oui | `plugins.jetbrains.com` |

### Paquets système <Badge type="tip" text="adressé par chemin" />

| Registre | `type` | Ce dont il fait proxy | Modes | Publication | Amont par défaut |
|----------|--------|-----------------|-------|:-------:|------------------|
| [Debian / APT](./deb) | `deb` | `Packages`/`Release` et `.deb` | proxy · local · hybrid | oui | aucun — déclarez `upstreams` |
| [RPM / YUM / DNF](./rpm) | `rpm` | `repodata/` et `.rpm` | proxy · local · hybrid | oui | aucun — déclarez `upstreams` |
| [Pacman / Arch](./pacman) | `pacman` | `<repo>.db` et `.pkg.tar.zst` | proxy · local · hybrid | oui | aucun — déclarez `upstreams` |
| [Alpine / apk](./apk) | `apk` | `APKINDEX.tar.gz` et `.apk` | proxy · local · hybrid | oui | aucun — déclarez `upstreams` |

### Binaires et miroirs <Badge type="tip" text="adressé par chemin" />

| Registre | `type` | Ce dont il fait proxy | Modes | Publication | Amont par défaut |
|----------|--------|-----------------|-------|:-------:|------------------|
| [IDE JetBrains](./jetbrains) | `jetbrains` | Archives d'installation d'IDE | proxy seul | non | `download.jetbrains.com` |
| [Miroir générique](./generic) | `generic` | N'importe quelle arborescence HTTP | proxy seul | non | aucun — déclarez `upstreams` et `path_allow` |

### Caches de compilation <Badge type="tip" text="RFC 0028" />

| Registre | `type` | Ce qu'il relaie | Modes | Publication | Amont par défaut |
|----------|--------|-----------------|-------|:-----------:|------------------|
| [Cache binaire Nix](./nix) | `nix` | `nix-cache-info`, un `{hash}.narinfo` par chemin du store (relayé avec la seule `URL:` réécrite, de sorte que chaque `Sig:` reste vérifiable) et les NAR | proxy · local · hybride | oui | `cache.nixos.org` |

### Chaînes d'outils <Badge type="tip" text="RFC 0010" />

Typés, de sorte qu'une publication puisse être *bloquée* et pas seulement mise en
cache — l'identité que le miroir générique ne sait pas donner aux mêmes octets.

| Registre | `type` | Ce dont il fait proxy | Modes | Publication | Amont par défaut |
|----------|--------|-----------------|-------|:-------:|------------------|
| [Hôte de versions de mise](./mise-versions) | `mise-versions` | Les listes de versions que mise lit avant tout backend (`data/<tool>.toml`, filtrées par la liste de blocage et le garde-fou d'âge) ; la balise d'installation répondue sur place | proxy seul | non | `mise-versions.jdx.dev` |
| [Distributions Node](./nodedist) | `nodedist` | `index.tab`/`index.json`, archives de publication, `SHASUMS256.txt` octet pour octet (nvm, fnm, n, mise) | proxy seul | non | `nodejs.org/dist` |
| [Chaîne d'outils Go](./godist) | `godist` | Archives de la chaîne d'outils Go et leur `.sha256`, chacune contrôlée contre le document de publication de `go.dev` et vérifiée avant mise en cache (mise) | proxy seul | non | `dl.google.com/go` et `go.dev/dl` |
| [Java](./mise-java) | `mise-java` | JDK et JRE de dix-neuf fournisseurs par le catalogue de JVM de mise : chaque document filtré par hôte de fournisseur, liste de blocage et délai d'âge, chaque archive récupérée chez son fournisseur et vérifiée contre sa ligne (mise) | proxy seul | non | `mise-java.jdx.dev` et les hôtes des fournisseurs |
| [SDKMAN](./sdkman) | `sdkman` | API des candidats et courtier de téléchargement (le JDK, Gradle, Maven, Kotlin, …) ; le 302 du courtier est suivi côté serveur | proxy seul | non | `api.sdkman.io/2` et `broker.sdkman.io` |
| [Chaîne d'outils Rust](./rustup) | `rustup` | Manifestes de canal (la liste filtrée), archives de composants par cible et leur `.sha256` ; le `.asc` est relayé octet pour octet | proxy seul | non | `static.rust-lang.org` |

### Environnements de développement <Badge type="tip" text="RFC 0035" />

| Registre | `type` | Ce qu'il mandate | Modes | Publication | Amont par défaut |
|----------|--------|------------------|-------|:-----------:|------------------|
| [Registre devfile](./devfile) | `devfile` | Les index de piles (filtrés), le devfile, le manifeste OCI et les couches de chaque version de pile (vérifiés, octet pour octet) et les projets de démarrage — pour Eclipse Che et `registry-library`/`odo` ; demande un hôte dédié | proxy seul | non | `registry.devfile.io` |
### Kubernetes <Badge type="tip" text="RFC 0029" />

| Registre | `type` | Ce qu'il mandate | Modes | Publication | Amont par défaut |
|----------|--------|------------------|-------|:-----------:|------------------|
| [Helm](./helm) | `helm` | Un dépôt de charts classique : `index.yaml` (filtré, chaque URL de chart réécrite vers cette instance) + `.tgz`/`.prov` (octet pour octet) | proxy · local · hybrid | oui | aucun — un dépôt nommé par registre |

### Packs de pipelines <Badge type="tip" text="RFC 0055" />

| Registre | `type` | Ce qu'il sert | Modes | Publication | Amont par défaut |
|----------|--------|------------------|-------|:-----------:|------------------|
| [Packs caffeine](./caffeine) | `caffeine` | Le hub de packs de caffeine : les métadonnées de chaque version, la recherche, les archives `.tar.zst` et une politique git pour les clients ; chaque publication validée côté serveur | local | oui | aucun — les packs sont publiés ici |

### Modèles d'IA <Badge type="tip" text="RFC 0058" />

| Registre | `type` | Ce qu'il mandate | Modes | Publication | Amont par défaut |
|----------|--------|-----------------|-------|:-------:|------------------|
| [Hugging Face Hub](./huggingface) | `huggingface` | Les dépôts de modèles pour `hf`, `huggingface_hub` et `transformers` : les documents `revision` et `tree` (filtrés), chaque fichier à un commit ; une branche est résolue et signalée, les dépôts à accès restreint ou privés et les fichiers pickle refusés par défaut | proxy seul | non | `huggingface.co` |

## Matrice des fonctionnalités

Chaque registre, et la façon dont ses capacités se projettent sur les
fonctionnalités de BatleHub. Les types **adressés par chemin** (Deb, RPM, Pacman,
IDE JetBrains, Generic) n'ont pas de modèle de version par paquet : les axes
structurels (liste de versions, archive de sources, binaire, garde-fou d'âge,
préchauffage, recherche) affichent donc `—`. Ils bénéficient tout de même du RBAC
au niveau du registre et de la diffusion vers plusieurs amonts, et Deb, RPM et
Pacman gèrent l'hébergement privé signé. **Forgejo** et **GitLab** reproduisent
le comportement de **GitHub**.

Légende : **Ver.** liste de versions · **Src** archive de sources · **Bin** asset
binaire ou d'extension · **Pub** publication privée · **Fan** diffusion vers
plusieurs amonts · **Âge** garde-fou d'âge de publication · **Préch.**
préchauffage du cache (énumération des versions) · **Rech.** recherche amont de
l'explorateur de paquets. ✓ pris en charge · `—` sans objet · ⚠ partiel.

| Registre | Ver. | Src | Bin | Pub | Fan | Âge | RBAC | Préch. | Rech. |
|----------|:----:|:---:|:---:|:---:|:---:|:---:|:----:|:----:|:------:|
| GitHub | ✓ | ✓ | ✓ | — | ✓ | ✓ | ✓ | ✓ | — |
| Forgejo / Gitea | ✓ | ✓ | ✓ | — | ✓ | ✓ | ✓ | ✓ | — |
| GitLab | ✓ | ✓ | ✓ | — | ✓ | ✓ | ✓ | ✓ | — |
| npm | ✓ | ✓ | — | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Cargo | ✓ | ✓ | — | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Modules Go | ✓ | ✓ | — | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Maven | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | — | ✓ |
| PyPI | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Conda | ✓ ¹ | ✓ | ✓ | ✓ | ✓ | ⚠ ² | ✓ | ✓ ¹ | — |
| Composer | ✓ | ✓ | — | ✓ | ✓ | ✓ | ✓ | — | ✓ |
| RubyGems | ✓ | ✓ | — | ✓ | ✓ | ✓ | ✓ | — | ✓ |
| NuGet | ✓ | — | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Terraform | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | — | ✓ |
| Ansible Galaxy | ✓ ⁶ | ✓ | — | ✓ | ✓ | ✓ ⁷ | ✓ | ✓ | — |
| OpenVSX | ✓ | — | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Place de marché VS Code | ✓ | — | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | — |
| Place de marché JetBrains | ✓ | — | ✓ | ✓ | ✓ | ✓ | ✓ | — | ✓ |
| Debian / APT ³ | — | — | — | ✓ | ✓ | — | ✓ | — | — |
| RPM / YUM / DNF ³ | — | — | — | ✓ | ✓ | — | ✓ | — | — |
| Pacman / Arch ³ | — | — | — | ✓ | ✓ | — | ✓ | — | — |
| IDE JetBrains ³ | — | — | — | — | ✓ | — | ✓ | — | — |
| Generic ³ | — | — | — | — | ✓ | — | ✓ | — | — |
| Distributions Node | ✓ | ✓ | ✓ | — | ✓ | ✓ ⁴ | ✓ | ✓ ⁵ | — |
| SDKMAN | ✓ | — | ✓ | — | ✓ | ⚠ ⁴ | ✓ | ✓ ⁵ | — |
| Registre devfile | ✓ | — | ✓ | — | — | ⚠ ⁴ | ✓ | ✓ | — |
| Helm | ✓ | ✓ | — | ✓ | — | ✓ | ✓ | ✓ | — |
| Packs caffeine | ✓ | — | ✓ | ✓ | — | ✓ | ✓ | — | — |

> ¹ Conda n'a pas d'API dédiée de liste de versions par paquet. BatleHub en
> synthétise une en parcourant `repodata.json` sur `noarch`, `linux-64`,
> `osx-64`, `osx-arm64` et `win-64` ; le résultat est l'union des versions
> trouvées sur toutes les plateformes disponibles.
>
> ² Les horodatages conda viennent du champ `timestamp` de `repodata.json` (en
> millisecondes depuis l'époque). La plupart des paquets le portent ; ceux qui ne
> l'ont pas sautent le garde-fou, sauf si vous mettez
> `deny_missing_timestamp = true` sur la règle.
>
> ³ Type **adressé par chemin** : les artefacts sont récupérés par chemin de
> fichier, sans modèle de version par paquet, d'où les `—` sur les axes
> structurels. Ces types n'énumèrent pas de versions mais savent préchauffer des
> fichiers précis par `cache.warm_paths`, et sont encadrés par une liste
> d'autorisation `path_allow` obligatoire. Deb, RPM et Pacman gèrent en plus
> l'hébergement privé signé (`local` / `hybrid`) ; les archives d'IDE JetBrains
> et Generic sont en proxy seul.
>
> ⁴ **Garde-fous d'âge des chaînes d'outils** (RFC 0010 §6.7) : `nodedist` lit la
> date de publication dans `index.tab`, donc les publications courantes sont
> filtrées et une publication retirée du listing atteint le garde-fou sans date ;
> `sdkman` ne publie aucune date, donc le garde-fou est entièrement décidé par
> `deny_missing_timestamp` ; `devfile` ne date rien non plus, car le
> `lastModified` de l'amont est l'heure de la dernière reconstruction du registre
> entier (RFC 0035 §6.7). Sur ces trois types, ce champ est **obligatoire** sur
> une règle `release_age_gate`.
>
> ⁵ **Préchauffage par plateforme** : une publication Node et une version SDKMAN
> sont une archive *par plateforme*, donc `warm_packages` préchauffe les
> plateformes de `cache.warm_platforms`, avec pour défaut celle du serveur. Le
> bouton de récupération par version de la console est refusé pour la même
> raison.
>
> ⁶ **Une seule page, toujours** (RFC 0031 §4.4) : `ansible-galaxy` résout un
> lien de pagination par rapport à la racine d'API configurée, et les liens de
> l'amont sont des *chemins* absolus qui remplacent tout le chemin — aucune
> continuation émise par BatleHub ne pourrait donc être suivie jusqu'à lui.
> Chaque listing qu'il sert porte donc un `next` nul, et l'adaptateur parcourt
> lui-même les pages de l'amont.
>
> ⁷ **Garde-fous d'âge Galaxy** : chaque version amont d'une collection porte
> `created_at`, donc le garde-fou est entièrement décidé en mode proxy. Une
> collection publiée localement et un listing hors ligne peuvent n'en porter
> aucune : `deny_missing_timestamp` est donc **obligatoire** sur une règle
> `release_age_gate` ici, comme sur les types de chaînes d'outils.
>
> Recherche amont de l'explorateur de paquets (« Pas encore passé par le
> proxy ») : Go passe par pkg.go.dev ; PyPI est une recherche par nom exact ;
> Terraform combine la recherche de modules avec une recherche de provider par
> namespace ou par paire exacte. Les proxys de releases (GitHub, Forgejo,
> GitLab), la place de marché VS Code, Conda et les types adressés par chemin
> n'ont pas d'API de recherche amont — voir le
> [guide de l'explorateur de paquets](/fr/use/package-explorer-search#upstream-search).

## READMEs

Ce qu'un paquet dit de lui-même, version par version. Qu'un registre en ait un du
tout est une propriété de son *protocole*, pas une préférence : le texte voyage
soit dans un document que le proxy récupère déjà pour résoudre une version, soit
à l'intérieur de l'artefact — et c'est ce qui décide si la page du paquet peut
l'afficher pour une version dont cette instance ne détient aucun octet.

**Détenu nulle part ici** est la colonne à lire avant de chercher un manque :
**versions + README** signifie que la page du paquet répond entièrement pour un
paquet que rien ici n'a jamais récupéré ; **versions seulement** signifie qu'elle
liste les versions et annonce que le README arrivera au premier téléchargement ;
**ni l'un ni l'autre** signifie que la page répond à partir de ce que cette
instance détient, et de rien d'autre.

**Récupérable** dit si la page propose un bouton *Récupérer cette version* sur
ces lignes purement amont, et si le catalogue en propose un sur un résultat de
recherche amont. `no` n'est pas une limite du bouton mais de la coordonnée : une
version Maven est un ensemble de fichiers, un provider Terraform s'adresse par
système et architecture en plus de la version, une version PyPI est une sdist
plus une wheel par interpréteur et par plateforme, et un artefact conda porte une
plateforme de canal et une chaîne de build — « récupérer cette version » n'a donc
de sens unique pour aucun d'eux. La page dit lequel, plutôt que d'afficher un
bouton désactivé — voir
[récupérer depuis la console](/fr/guide/admin-config#console-fetch).

<!-- BEGIN readme-coverage: generated by `task docs:readme-coverage`. Do not edit by hand. -->
| Registry | README source | Per version | Held nowhere here | Fetchable |
| --- | --- | --- | --- | --- |
| github | the README is one of the repository files this proxy already serves by path, under `raw/{ref}/`, so a second URL for it would be a second answer to a solved question | — | neither | no |
| forgejo | the README is one of the repository files this proxy already serves by path, under `raw/{ref}/`, so a second URL for it would be a second answer to a solved question | — | neither | no |
| gitlab | the README is one of the repository files this proxy already serves by path, under `raw/{ref}/`, so a second URL for it would be a second answer to a solved question | — | neither | no |
| cargo | a file inside the artifact | yes | versions only | yes |
| npm | the metadata document, else the artifact | yes | versions + README | yes |
| openvsx | a URL in the metadata, read separately | yes | versions + README | yes |
| goproxy | a file inside the artifact | yes | versions only | yes |
| pypi | the metadata document, else the artifact | yes | versions + README | no |
| conda | a file inside the artifact | yes | versions only | no |
| composer | a file inside the artifact | yes | versions only | yes |
| vscode-marketplace | a URL in the metadata, read separately | yes | versions + README | yes |
| maven | the POM carries `<description>`, which is a sentence rather than a document; putting one where a reader expects the other makes every package look thinly documented | — | versions only | no |
| terraform | a file inside the artifact | yes | versions only | no |
| rubygems | a file inside the artifact | yes | versions only | yes |
| nuget | a file inside the artifact | yes | versions only | yes |
| deb | path-addressed: there is no package identity to hang a README on | — | neither | no |
| rpm | path-addressed: there is no package identity to hang a README on | — | neither | no |
| pacman | path-addressed: there is no package identity to hang a README on | — | neither | no |
| apk | an `.apk` carries `pkgdesc`, one sentence in `.PKGINFO`; putting a sentence where a reader expects a document makes every package look thinly documented | — | neither | no |
| jetbrains | path-addressed: there is no package identity to hang a README on | — | neither | no |
| jetbrains-marketplace | the metadata document, already fetched | yes | versions + README | yes |
| generic | path-addressed: there is no package identity to hang a README on | — | neither | no |
| nodedist | a Node release is a set of tarballs and a checksum file; the dist tree carries no prose | — | versions only | no |
| godist | a Go release is a set of archives and their checksums; the release document carries no prose | — | versions only | no |
| mise-java | a JVM build is an archive named by a metadata row; neither carries prose | — | versions only | no |
| sdkman | SDKMAN describes a distribution, not a package: no document in the protocol carries prose about a candidate | — | versions only | no |
| rustup | a toolchain release is a manifest and a set of tarballs; the dist tree carries no prose | — | versions only | no |
| galaxy | a file inside the artifact | yes | versions only | yes |
| nix | a store path is a NAR and its narinfo; the protocol carries no prose, and the NAR is a filesystem image rather than a package with a manifest | — | neither | no |
| devfile | a devfile has no readme; its description is a field of the stack index | — | versions only | yes |
| helm | a file inside the artifact | yes | versions only | yes |
| mise-versions | a version list carries no prose about a tool, and the tool's own documents are served by the registry that serves its bytes | — | versions only | no |
| caffeine | a file inside the artifact | yes | neither | no |
| huggingface | a URL in the metadata, read separately | yes | versions + README | no |
<!-- END readme-coverage -->

La table ci-dessus est générée depuis le code Rust et reste en anglais : ses
cellules sont de la prose que `RegistryKind::readme_support()` possède, et la
traduire créerait une seconde source de vérité pour une phrase que le code écrit.

Cela se configure registre par registre avec
[`[registries.readme]`](/fr/guide/admin-config#readme-capture) et
[`[registries.upstream_detail]`](/fr/guide/admin-config#the-console-s-discovery-read).
Les deux sont **actifs par défaut**, et le second émet une requête sortante la
première fois que quelqu'un ouvre la page d'un paquet dont cette instance ne
détient rien — voir
[ce qui sort de cette instance](/fr/operations/egress#the-console-s-discovery-read).

Deux réglages façonnent ce que la page sait faire de plus :
`remote_images = "proxy"` rend les images d'un README à travers ce serveur
plutôt que de les laisser partir ailleurs, et `console_fetch` (actif par défaut)
est le bouton *Récupérer cette version*, sur la page du paquet comme sur les
lignes amont du catalogue. La recherche dans la prose des README stockés vaut
pour toute l'instance et est désactivée par défaut —
[`[search] readmes`](/fr/guide/admin-config#search-readmes).

## Voir aussi

- [Guide utilisateur](/fr/use/) — les parcours pas à pas des registres les plus courants.
- [Administration → Configuration](/fr/guide/admin-config#configuration) — comment déclarer des registres dans `config.toml`.
- [Mise en cache](/fr/guide/caching) · [Contrôle d'accès](/fr/guide/access-control) · [Feuille de route (en)](/guide/roadmap#new-registry-types).
