---
sourcePath: use/organisations.md
sourceHash: 4b9df5358d07491b
---

# Organisations

Une **organisation** possède des préfixes de nom — des *namespaces* — sur les
registres locaux et hybrides, a des membres qui ont chacun un rôle, et a une
page à l'adresse `/orgs/<slug>`. Un paquet publié sous l'un de ses namespaces
appartient à l'organisation, et non à qui l'a publié en premier : chaque
mainteneur de l'organisation peut en publier la version suivante.

Cette page s'adresse à ceux qui utilisent et dirigent une organisation. Ce que
décide l'opérateur — qui peut en créer une, les scellés, le plancher de
visibilité, la mise à niveau — se trouve dans
[Contrôle d'accès § Organisations](/fr/guide/access-control#organisations).

## Les rôles {#roles}

| Rôle | Sur chaque namespace de l'organisation | Sur l'organisation |
| --- | --- | --- |
| `member` | télécharger, lister et parcourir les paquets, lire leurs sources | voir sa page et ses membres |
| `maintainer` | ce qui précède, plus publier, retirer (*yank*) et lire les propriétaires des paquets | — |
| `owner` | ce qui précède, plus supprimer une version et changer les propriétaires des paquets | la modifier, gérer les membres, rattacher et détacher des namespaces, régler la visibilité par défaut |

Un membre est un utilisateur (`user:<fournisseur>:<id>`, par exemple
`user:oidc:alice`) ou un groupe du fournisseur d'identité
(`group:<fournisseur>:<nom>`). Qui est membre de plusieurs façons —
directement et par un groupe — détient le plus fort des rôles. Un groupe
s'apparie en ignorant ses espaces, donc `group:oidc:Platform Team` et
`group:oidc:PlatformTeam` sont le même membre ; un utilisateur s'apparie
exactement.

Sous un namespace rattaché, **seuls un mainteneur ou un propriétaire
écrivent** : publication, retrait, suppression, dépréciation, délistage,
affectation de canal et épinglage de rétention sont refusés à tous les autres,
y compris à qui le registre laisse publier par ailleurs. Font exception les
administrateurs et les sujets que l'opérateur nomme pour ce verbe sur le
namespace lui-même, comme un robot de publication. Une publication refusée en
donne la raison, que npm affiche après son `403` :

```text
'@acme' belongs to an organisation you cannot publish to; ask one of its owners
```

Remplacer les octets d'une version, exempter une version d'un garde-fou et
bloquer un paquet ne font partie d'aucun rôle : ce sont des autorisations qui
restent à l'opérateur.

## Trouver une organisation {#finding}

**Mon compte → Organisations** (`/me/orgs`) liste les organisations dont vous
êtes membre, avec votre rôle et leur nombre de paquets.
`batlehub-cli me orgs` affiche la même chose.

La page d'une organisation s'ouvre pour ses membres, et pour quiconque —
anonymes compris, là où l'instance autorise la lecture anonyme — peut lire au
moins un de ses paquets. Tous les autres obtiennent le même *Organisation
introuvable* que pour un slug qui n'existe pas : l'existence d'une équipe
privée n'est pas révélée. La page d'un paquet nomme l'organisation dans son
en-tête quand vous pouvez voir cette page.

## En créer une {#create}

Créer une organisation demande la permission `orgs:create`, que seuls les
administrateurs détiennent sauf si l'opérateur l'a ouverte. Quand vous la
détenez, **Créer une organisation** apparaît sur `/me/orgs` :

```bash
batlehub-cli org create acme --name "Acme" --description "Équipe front-end"
```

Vous en devenez le premier propriétaire. Le slug est fait de lettres
minuscules, de chiffres et de tirets, commence par une lettre ou un chiffre et
compte au plus 39 caractères ; c'est l'adresse de la page, et il **n'est jamais
réutilisé**, même après la suppression de l'organisation. Un nom compte au plus
100 caractères, une description 1 000, et une même personne peut créer au plus
20 organisations.

## Les membres {#members}

L'onglet **Membres** est montré aux membres et aux administrateurs ; les
propriétaires le gèrent.

- **Ajouter un membre** prend un utilisateur ou un groupe, et un rôle. Un
  utilisateur doit être connu de ce serveur — il s'est déjà connecté, possède un
  token d'accès personnel ou est déclaré par un token statique — sinon la
  réponse est un `422` *no user by that name is known here*. Le champ utilisateur
  propose des correspondances à partir de trois caractères.
- Un groupe est accepté tel qu'il est écrit, parce qu'une connexion
  n'enregistre aucun groupe. Tant qu'aucun token d'accès personnel ne l'a porté,
  la ligne est marquée **pas encore vu** : vérifiez l'orthographe auprès de
  votre fournisseur d'identité.
- Changez un rôle avec le sélecteur de la ligne ; **Retirer** sort un membre.
  Tout membre peut se retirer lui-même. Quand un token actif de l'utilisateur
  porte un groupe qui est lui-même membre, la confirmation nomme ce groupe :
  l'accès qu'il donne reste.
- Le dernier propriétaire ne peut être ni retiré ni rétrogradé (`409`), sauf
  par un administrateur. Une organisation compte au plus 500 membres.

```bash
batlehub-cli org member list   acme
batlehub-cli org member add    acme user:oidc:carol --role maintainer
batlehub-cli org member add    acme group:oidc:acme-dev --role member
batlehub-cli org member remove acme user:oidc:carol
```

La boîte de dialogue de la console propose `maintainer` ; `org member add` sans
`--role` ajoute un `member`.

## Les namespaces {#namespaces}

Un propriétaire rattache un namespace depuis l'onglet **Namespaces**
(**Rattacher un namespace**). Rattacher demande aussi la permission
`namespaces:claim` sur ce registre — aux seuls administrateurs, sauf si
l'opérateur l'a ouverte — et est refusé dans ces cas :

| Refus | Pourquoi |
| --- | --- |
| `422`, un registre proxy | une organisation possède ce qui est publié ici, donc le registre doit être `local` ou `hybrid` |
| `409`, chevauche une autre organisation | une autre organisation possède ce préfixe, ou un préfixe qui le contient ou qu'il contient, aux limites de segment de l'écosystème (`@acme` et `@acme/tools` se chevauchent, `@acme` et `@acmex` non) ; la réponse ne nomme l'autre organisation que si vous pouvez voir sa page |
| `409`, paquets possédés hors de l'organisation | un paquet déjà présent sous le préfixe a un propriétaire qui n'est pas membre ; la réponse nomme les paquets, et seul un administrateur peut rattacher par-dessus |
| `409`, scellé | l'opérateur a scellé ce namespace |

Le rattachement supprime les propriétaires par paquet sous le préfixe — tous
sont alors membres — et l'organisation devient la propriétaire :
`cargo owner --add` et `--remove` répondent `409` avec l'adresse de la page de
l'organisation.

**Détacher** abandonne le préfixe. Un propriétaire peut détacher un namespace
qui ne contient aucun paquet ; dès qu'il en contient un, seul un administrateur
le peut, parce qu'un paquet détaché n'a plus de propriétaire et que quiconque
peut publier dans le registre pourrait alors en publier la version suivante. Les
paquets restent ; les rôles de l'organisation cessent de s'y appliquer.

Un namespace marqué **scellé par l'opérateur** ou **rôles désactivés par
l'opérateur** reste à l'organisation, et seuls ses mainteneurs et propriétaires
y écrivent encore, mais les rôles n'y accordent rien : ce que chacun peut y
faire vient de la seule configuration. **Configuration** affiche l'extrait de
configuration du client pour le registre.

```bash
batlehub-cli org namespace list   acme
batlehub-cli org namespace attach acme npm-local @acme
batlehub-cli org namespace detach acme npm-local @acme
```

Une organisation détient au plus 100 namespaces.

## Paquets et visibilité {#visibility}

L'onglet **Paquets** liste les paquets sous les namespaces de l'organisation que
vous pouvez voir, filtrés par registre. Un mainteneur ou un propriétaire y
trouve **Téléverser**, qui publie un fichier depuis le navigateur vers un
registre local ou hybride :

| Type de registre | Fichier | Vous fournissez aussi |
| --- | --- | --- |
| RubyGems | `.gem` | — |
| Composer | `.zip` | — (lu dans son `composer.json`) |
| OpenVSX / VS Code Marketplace | `.vsix` | l'identifiant de l'extension (`publisher.name`) et la version |
| Modules Go | `.zip` au format de `go mod zip` (`{module}@{version}/…`) | le chemin du module et la version |
| deb | `.deb` | la distribution et le composant (`main` par défaut) |
| rpm | `.rpm` | — |

Les autres types affichent à la place les commandes de leur client ; voir
[Publier des paquets](/fr/use/publishing).

La visibilité d'un paquet prend l'une de quatre valeurs, de la plus large à la
plus étroite :

| Valeur | Affichée | Qui peut télécharger |
| --- | --- | --- |
| `public` | Public | tout le monde, anonymes compris |
| `internal` | Interne | toute personne connectée |
| `team` | Organisation | les membres de l'organisation qui possède le namespace, quel que soit leur rôle |
| `private` | Privé | seules les autorisations écrites sur le paquet lui-même |

Un non-membre qui demande un paquet `Organisation` reçoit un `403`. Hors de tout
namespace rattaché, `team` n'atteindrait que les administrateurs : la régler là
est donc refusé avec un `422`.

**Paramètres → Visibilité par défaut des nouveaux paquets** est écrite sur un
paquet à la publication de sa première version ; la changer ensuite laisse les
paquets existants tels quels. L'opérateur peut n'autoriser qu'une partie des
quatre valeurs sur un namespace : les plus larges sont désactivées dans le
sélecteur, et une valeur plus large envoyée par l'API est un `422` qui nomme la
limite. Quand les deux en fixent une, la plus étroite de celle de l'opérateur et
de celle de l'organisation s'applique. **Appliquer aux paquets existants**
réécrit ensuite les paquets sous les namespaces de l'organisation avec la valeur
par défaut enregistrée, sans jamais élargir un paquet déjà plus étroit.

Dans l'onglet Paquets, un propriétaire change la visibilité d'un paquet depuis
sa ligne ; une valeur plus large que ce que l'opérateur autorise est refusée et
la ligne garde l'ancienne. Les autres membres ne font que la voir. La CLI fait
de même :

```bash
batlehub-cli org edit acme --default-visibility internal   # public, internal, org, private ou none
batlehub-cli visibility set npm-local/@acme/ui team
```

## Paramètres et suppression {#settings}

**Paramètres** (propriétaires et administrateurs) modifie le nom, la description
et la visibilité par défaut, et montre ce que l'opérateur a fixé sur chaque
namespace. **Supprimer l'organisation** est proposé une fois tous les
namespaces détachés ; son slug reste pris.

```bash
batlehub-cli org edit   acme --name "Acme Front-end"
batlehub-cli org delete acme
```

## Après la mise à niveau : les attributions de namespace migrées {#migrated}

Avant les organisations, un administrateur *attribuait* un préfixe à un groupe
du fournisseur d'identité. La mise à niveau a transformé chaque attribution en
organisation :

- une organisation par groupe, ses attributions comme namespaces, marquée
  **migrée** ;
- le groupe comme `maintainer`, marqué **migré, rôle non confirmé** ;
- **aucun propriétaire** : la mise à niveau ne peut pas savoir qui dirige
  l'équipe.

Tant que son rôle n'est pas confirmé, le groupe garde exactement ce que
l'attribution lui donnait : ses membres passent la vérification d'écriture de
l'organisation et publient partout où une autorisation le leur permettait déjà,
et ils peuvent lire les paquets `Organisation`, mais le rôle `maintainer` ne
leur accorde aucune de ses propres permissions. Un propriétaire ou un
administrateur le confirme avec **Confirmer le rôle** dans l'onglet Membres, ou
en réglant de nouveau le rôle — le même ou un autre :

```bash
batlehub-cli org member add acme group:oidc:acme-dev --role maintainer
```

Les paquets sous une attribution migrée gardent aussi leurs propriétaires par
paquet jusqu'à ce que quelqu'un les confie à l'organisation. Les administrateurs
font les deux depuis **Administration → Organisations**
(`/admin/access/organisations`), qui liste toutes les organisations et indique
combien n'ont pas de propriétaire : **Ajouter un propriétaire** ouvre l'onglet
Membres, et **Confier à l'organisation** supprime les propriétaires de paquet
restés sous ses namespaces. Un propriétaire peut aussi confier les paquets, avec
`batlehub-cli org handover acme`, quand chaque propriétaire de paquet restant
est membre ; sinon la réponse est un `409`. `batlehub-cli org list --all` donne
la même liste de travail, avec `owners` à `0`. Un administrateur peut aussi
renommer une fois le slug d'une organisation migrée, tant qu'elle n'a pas de
propriétaire (`batlehub-cli org edit <slug> --rename <nouveau-slug>`).

L'ancienne page **Namespace d'équipe** (`/my-namespace`, `/me/namespace`) ouvre
désormais `/me/orgs`. `batlehub-cli me namespaces` et
`namespace list|claim|remove` répondent encore une version mineure, affichent un
avertissement de dépréciation et agissent sur les organisations.

## Référence des commandes {#cli}

Chaque commande `org`, avec ses options, se trouve dans la
[référence de la CLI](/fr/use/cli#organisations).
