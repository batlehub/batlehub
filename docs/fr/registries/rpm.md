---
sourcePath: registries/rpm.md
sourceHash: ac906c40e029c249
---

# RPM / YUM (DNF)

Fait proxy d'un dépôt YUM ou DNF et, en mode `local` ou `hybrid`, héberge le
vôtre : publiez des paquets `.rpm` et BatleHub régénère `repodata/`, en signant
`repomd.xml.asc` avec une clé OpenPGP Ed25519 quand
`[registries.repo_signing]` est configuré.

## En un coup d'œil

| Propriété | Valeur |
|---|---|
| **Type de configuration** | `rpm` |
| **Amont par défaut** | aucun — déclarez `upstreams` explicitement pour proxy et hybrid |
| **Modes** | proxy · local · hybrid |
| **Adressage** | par chemin |
| **Publication privée** | oui — `curl -X PUT … /rpm/upload` |
| **Coupure réseau** | pas d'index composé hors ligne : un `repomd.xml` signé ne peut pas être re-signé ici ; un fichier détenu est servi par chemin |

## Mise en place du proxy

Ajoutez un fichier `.repo` sous `/etc/yum.repos.d/`. Remplacez `<registry>` par
le nom de registre que vous avez configuré :

```ini
# /etc/yum.repos.d/<registry>.repo
[<registry>]
name=<registry>
baseurl=https://batlehub.example.com/proxy/<registry>/rpm
enabled=1
repo_gpgcheck=1
gpgcheck=0
gpgkey=https://batlehub.example.com/proxy/<registry>/rpm/repodata/repomd.xml.key
```

```bash
sudo dnf makecache && sudo dnf install hello
```

Pour un dépôt **local** non signé (pas de clé `[registries.repo_signing]`),
mettez `repo_gpgcheck=0` et omettez `gpgkey`.

Le **mode proxy** n'a pas de clé BatleHub — `repodata/repomd.xml.key` n'est servi
que pour les registres `local` et `hybrid` dotés d'une clé `repo_signing`. En
mode proxy, BatleHub relaie le `repodata` **amont** (y compris un éventuel
`repomd.xml.asc`) : faites donc pointer `gpgkey` vers la clé du **projet amont**
avec `repo_gpgcheck=1`, ou mettez `repo_gpgcheck=0` si vous faites confiance au
canal.

## Publication (local / hybrid) {#publishing-local-hybrid}

Envoyez un `.rpm` par un `PUT` ; BatleHub régénère `repodata/` et re-signe
`repomd.xml.asc` quand une clé de signature est configurée :

```bash
curl -X PUT \
  -H "Authorization: Bearer $BATLEHUB_TOKEN" \
  --data-binary @hello-1.0-1.x86_64.rpm \
  https://batlehub.example.com/proxy/<registry>/rpm/upload
```

La signature exige une clé OpenPGP Ed25519 sous `[registries.repo_signing]`. Les
consommateurs la vérifient contre `…/rpm/repodata/repomd.xml.key` avec
`repo_gpgcheck=1`.

### Paquets avec une epoch

Un paquet dont l'`Epoch:` n'est pas nulle est stocké dans son propre
répertoire, `packages/<epoch>/<nom>-<version>-<release>.<arch>.rpm` ; un
paquet d'epoch 0 garde `packages/<nom>-<version>-<release>.<arch>.rpm`. Ainsi
`ds-base` en epoch 389 et le paquet Fedora `389-ds-base` en epoch 0 sont deux
fichiers, et les deux se publient
([RFC 0054](/rfc/0054-rpm-epoch-storage-path)).

Avant cette disposition, un paquet avec une epoch était stocké sous
`packages/<epoch>-<nom>-….rpm`. Après une mise à jour, le serveur déplace ces
objets en arrière-plan, au démarrage puis toutes les 15 minutes, et journalise
`rpm epoch migration: <registre>: done, moved <n>` une fois qu'il ne reste
rien à déplacer pour un registre. D'ici là :

- publier le paquet d'epoch 0 qui partage l'ancien nom de fichier répond
  `409 … still holds … at its old path; it moves within 15 minutes of the
  upgrade, retry then` : réessayez après la ligne `done` ;
- l'ancien chemin sert encore le paquet déplacé pendant une version, pour les
  clients dont les métadonnées précèdent le déplacement ;
- un client dont les métadonnées en cache désignent l'ancien chemin d'un
  paquet que le nom d'epoch 0 occupe désormais échoue sur la somme de
  contrôle et n'installe rien. Lancez `dnf clean metadata && dnf makecache`,
  et resynchronisez un miroir (`reposync`).

La jauge `batlehub_rpm_epoch_legacy_objects{registry}` compte les objets
encore à l'ancienne disposition ; vérifiez qu'elle vaut 0 avant de passer à la
version qui ne sert plus l'ancien chemin. Trois avertissements demandent un
opérateur :

| Ligne de journal (après `rpm epoch migration: <registre>:`) | Remède |
| --- | --- |
| `<sidecar> fails check_coordinate (…); left in place` | un nom stocké avant la v1.7.0 : supprimez la version du paquet par l'API et publiez-la de nouveau |
| `<nevra> is held at both paths with different checksums (…); the new path is kept` | une publication d'un ancien réplica pendant une mise à jour progressive : comparez les deux à la somme de contrôle du build, et supprimez l'ancienne paire si la nouvelle est la bonne |
| `<sidecar> has no blob; left in place` | un fichier perdu hors de la migration : publiez de nouveau la version |

## Authentification

DNF et YUM lisent `username` et `password` directement dans le fichier `.repo` :

```ini
[<registry>]
name=<registry>
baseurl=https://batlehub.example.com/proxy/<registry>/rpm
enabled=1
repo_gpgcheck=0
gpgcheck=0
username=<your-username>
password=<your-token>
```

Vous pouvez aussi employer `~/.netrc` (DNF et libcurl l'honorent pour
l'authentification HTTP Basic) :

```text
machine batlehub.example.com
login <your-username>
password <your-token>
```

## Notes

- `repo_gpgcheck` contrôle la vérification de la signature des **métadonnées du
  dépôt** (`repomd.xml.asc`) ; `gpgcheck` contrôle les signatures RPM de chaque
  paquet — BatleHub signe les métadonnées, pas les paquets individuels, donc
  `gpgcheck=0` est attendu.
- Publier exige que le registre soit en mode `local` ou `hybrid` — demandez à
  votre administrateur.

## Voir aussi

- [Utiliser BatleHub](/fr/use/) — tokens, prérequis de publication, la CLI
- [Vue d'ensemble des registres](/fr/registries/) · [Mise en cache](/fr/guide/caching) · [Contrôle d'accès](/fr/guide/access-control)
