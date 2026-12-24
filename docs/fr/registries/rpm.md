---
sourcePath: registries/rpm.md
sourceHash: a21d60c8be7edfd0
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

### Paquets avec une epoch {#epoch-bearing-packages}

Un paquet dont l'`Epoch:` n'est pas nulle est stocké dans son propre
répertoire, `packages/<epoch>/<nom>-<version>-<release>.<arch>.rpm` ; un
paquet d'epoch 0 garde `packages/<nom>-<version>-<release>.<arch>.rpm`. Ainsi
`ds-base` en epoch 389 et le paquet Fedora `389-ds-base` en epoch 0 sont deux
fichiers, et les deux se publient
([RFC 0054](/rfc/0054-rpm-epoch-storage-path)).

Avant cette disposition, un paquet avec une epoch était stocké sous
`packages/<epoch>-<nom>-….rpm`. Après une mise à jour, les proxies déplacent
ces objets en arrière-plan, au démarrage puis toutes les 15 minutes, et
journalisent `rpm epoch migration: <registre>: done, moved <n>` dès qu'il ne
reste rien à déplacer pour un registre. D'ici là :

- publier le paquet d'epoch 0 qui partage l'ancien nom de fichier répond
  `409 … still holds … at its old path; it moves within 15 minutes of the
  upgrade, retry then` : réessayez après la ligne `done` ;
- quand la migration a mis cet objet de côté (tableau ci-dessous), le `409`
  dit `the migration cannot move it; an operator must remove it`, et aucun
  nouvel essai n'y change rien ;
- l'ancien chemin sert encore le paquet déplacé pendant une version, pour les
  clients dont les métadonnées précèdent le déplacement ; dans un registre
  `hybrid`, cette réponse passe avant l'amont : un amont qui sert le même
  chemin `packages/<chiffres>-<nom>….rpm` n'est pas consulté pour lui tant que
  le paquet local existe ;
- un client dont les métadonnées en cache désignent l'ancien chemin d'un
  paquet que le nom d'epoch 0 occupe désormais échoue sur la somme de
  contrôle et n'installe rien. Lancez `dnf clean metadata && dnf makecache`,
  et resynchronisez un miroir (`reposync`).

La jauge `batlehub_rpm_epoch_legacy_objects{registry,state}` compte les objets
encore à l'ancienne disposition : `state="pending"` pour ceux qu'un passage
suivant déplacera, `state="held"` pour ceux mis de côté. Vérifiez que les deux
valent 0 avant de passer à la version qui ne sert plus l'ancien chemin.

Un objet mis de côté est une paire de clés de stockage sous le préfixe local
du registre (`local:<registre>/`) : le fichier `packages/<epoch>-<nevra>.rpm`
et son enregistrement `_index/rpm/<epoch>-<nevra>.json`. Ne les supprimez
pas dans le bucket : le routeur de stockage les garde comme lignes de base de
données au-dessus de blobs adressés par leur contenu, que d'autres clés
peuvent partager. Retirez une paire avec
`batlehub-cli rpm-set-aside delete <id> -r <registre>`
(`DELETE /api/v1/admin/registries/{registry}/rpm/set-aside/{id}`,
`releases:delete` au niveau de l'instance), où `<id>` est le chemin de
l'enregistrement sous `_index/rpm/`, sans `.json` : la commande supprime le
fichier, puis l'enregistrement, puis régénère `repodata/`, et refuse un paquet
que le registre sert ou que la migration déplacera encore. Quand le remède ci-dessous est
une nouvelle publication, publiez le même NEVRA sur un registre qui autorise
l'écrasement ; le passage suivant le déplace. Avertissements, après
`rpm epoch migration: <registre>:` :

| Ligne de journal | Remède |
| --- | --- |
| `<record> fails check_coordinate (…); left in place` | un nom stocké avant la v1.7.0, que le serveur refuse désormais : publiez le paquet sous un nom sans `/`, puis retirez la paire |
| `<record> is unreadable (…); left in place` | un enregistrement qui n'est pas du JSON, abîmé ou écrit à la main : retirez la paire |
| `the file of <nevra> hashes to <sha>, its record says <sha>; left in place` | un fichier écrasé sans son enregistrement (un écrasement échoué avant la mise à jour) : publiez de nouveau la version |
| `<record> records <nevra> (epoch <n>), not the package its path names; left in place` | un enregistrement modifié ou copié à la main : publiez de nouveau le paquet, puis retirez la paire |
| `<nevra> is held at both paths with different checksums (…); the new path is kept` | une publication d'un ancien réplica pendant une mise à jour progressive : comparez les deux à la somme de contrôle du build ; si l'ancienne est la bonne, publiez-la de nouveau ; sinon retirez l'ancienne paire |
| `the new path of <nevra> (epoch <n>) holds <other>; left in place` | un enregistrement modifié à la main au nouveau chemin : retirez la mauvaise paire |
| `<record> has no blob; left in place` | un fichier perdu hors de la migration : publiez de nouveau la version, le passage suivant la déplace |
| `<record>: <error>; retried next pass` | une erreur de stockage sur cet objet (droits, classe d'archivage, espace) ; les autres se déplacent quand même. Réparez le stockage, rien d'autre à faire |
| `<record>: the copy took longer than 3600s; retried next pass` | une copie bloquée hors de sa lecture ; une lecture sans octet pendant 60 s échoue d'elle-même ; les autres objets se déplacent quand même |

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
