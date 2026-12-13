---
title: Cloner avec git
sourcePath: use/git.md
sourceHash: 481c5e06f5cfb6c4
---

# Cloner à travers BatleHub

Un registre `github`, `gitlab` ou `forgejo` dont `[git]` est activé sert
`git clone`, `git fetch` et `git ls-remote` pour les dépôts que son
administrateur a listés, depuis un miroir qu'il garde dans son propre stockage.
git, cargo (libgit2) et mise (gix) clonent à travers lui sans le savoir : une
règle de votre configuration git envoie l'URL de la forge vers l'instance. La
façon dont un administrateur l'active est décrite dans
[Configuration § Miroirs git](/fr/guide/configuration#git-mirrors).

## Faire pointer git vers l'instance {#setup}

`batlehub-cli setup apply` écrit les règles de chaque dépôt que vous pouvez
cloner dans un bloc balisé de `~/.gitconfig` :

```bash
batlehub-cli setup apply --only git          # imprime le bloc
batlehub-cli setup apply --only git --yes    # l'écrit
batlehub-cli setup status --only git
batlehub-cli setup remove --only git --yes   # retire le bloc
```

Le bloc contient un `insteadOf` par entrée de `repos` du registre, et à côté de
chacun un `pushInsteadOf` identité, que git applique en premier, de sorte
qu'un push part toujours vers la forge :

```ini
[url "https://hub.example/proxy/github/rbenv/ruby-build"]
	insteadOf = https://github.com/rbenv/ruby-build
[url "https://github.com/rbenv/ruby-build"]
	pushInsteadOf = https://github.com/rbenv/ruby-build
```

Une entrée `owner/*` reçoit le préfixe du propriétaire
(`https://github.com/asdf-vm/`), et seule `*/*` reçoit une règle pour toute la
forge. Le guide d'installation de la console imprime les mêmes lignes sous
forme de commandes `git config --global`. Seules les entrées que vos droits
vous permettent de cloner vous sont listées.

Ces règles ont des limites à connaître :

- La règle exacte de `rbenv/ruby-build` réécrit aussi
  `rbenv/ruby-build-extras`, qui se heurte alors au refus de la liste
  d'autorisation ci-dessous.
- Une entrée qui commence par un motif (`*/ruby-build`) ne peut pas s'écrire
  comme un préfixe et ne reçoit aucune règle.
- git compare la règle en respectant la casse : `https://github.com/RBenv/…`
  n'est pas réécrit et part vers la forge.
- Les remotes SSH (`git@github.com:o/r`) ne sont jamais réécrits.

### En CI {#ci}

Une image de CI prend les mêmes règles dans l'environnement plutôt que dans un
fichier :

```bash
eval "$(batlehub-cli setup env --only git)"
```

La commande imprime des paires `GIT_CONFIG_KEY_n` / `GIT_CONFIG_VALUE_n` et le
`GIT_CONFIG_COUNT`, numérotées après tout compte déjà défini, et, quand la CLI
détient un jeton, l'identifiant sous la forme
`http.<URL de l'instance>/.extraHeader`. Cette forme est demandée au serveur à
chaque exécution et n'est jamais écrite dans `env.sh`.

cargo clone les dépendances `git =` avec libgit2, qui lit `~/.gitconfig` mais
pas la forme par environnement : avec `setup env` seul, définissez
`CARGO_NET_GIT_FETCH_WITH_CLI=true`, et cargo passe par git, qui la lit.

## Identifiants {#credentials}

Un registre que les appelants anonymes peuvent lire n'en demande aucun. Sinon,
git les demande après le défi `401` de l'instance. Le nom d'utilisateur est
littéralement `token` et le mot de passe votre jeton BatleHub ; enregistrez-le
une fois avec un assistant :

```bash
git config --global credential."https://hub.example".helper store
printf 'protocol=https\nhost=hub.example\nusername=token\npassword=%s\n\n' "$BATLEHUB_TOKEN" \
  | git credential approve
```

Avec `GIT_TERMINAL_PROMPT=0` et sans assistant, git sort avec le code 128 et
`could not read Username`.

## À quoi ressemble un refus {#refusals}

L'instance répond à un refus qu'elle peut expliquer par un `ERR` git, que git
affiche sous la forme `fatal: remote error: …` avant de sortir avec le code
128 :

| git affiche | Signification |
| --- | --- |
| `repository allowlist: 'o/r' is not listed for registry '…'` | Le dépôt n'est pas dans `[git] repos` |
| `upstream unreachable and no mirror of o/r is held` | La forge n'a pas répondu et rien n'a encore été mis en miroir |
| `o/r exceeds max_repo_bytes for registry '…'` | Le dépôt est plus gros que ce que le registre autorise |
| `upstream redirected the mirror fetch of o/r; …` | Le dépôt a probablement été renommé sur la forge |
| `server busy, retry` | Le budget mémoire de l'instance pour les packs est épuisé |
| `<registry>/o/r@<commit> is quarantined (…)`, ou `is denied` | Le commit porte un [verdict de sécurité](/fr/guide/security-gates) retenu ; `batlehub-cli why` en donne la raison |

cargo présente un `ERR` comme une *spurious network error* et réessaie trois
fois avant d'abandonner ; le texte qui suit est celui de l'instance.

Un appelant sans `read` sur le dépôt reçoit un simple `403`
(`The requested URL returned error: 403`), sans raison, pour que la liste
d'autorisation ne soit pas montrée à qui ne peut pas la lire ;
`batlehub-cli why` donne la raison. Un tag que la politique du registre bloque
n'est pas annoncé du tout, si bien que git le signale comme
`Remote branch … not found in upstream origin` ; voir
[Téléchargements refusés § Forges Git](/fr/use/refused-downloads#forge).

Sur un registre doté de `[registries.security]`, un commit dont le verdict est
en quarantaine ou refusé, celui que reçoit son `tarball/{commit}`, est retenu
pour git aussi, avec son historique : chaque branche et chaque tag dont
l'historique le contient quitte l'annonce, et un clone ou un fetch dont le
pack le transporterait, qu'il demande ce commit ou l'un de ses descendants,
s'arrête sur l'`ERR` ci-dessus. Un fetch `--depth` qui s'arrête au-dessus du
commit retenu est servi. git lit le verdict et ne met aucune analyse en file.

## Limites {#limits}

- **Clone partiel.** `--filter=blob:none` n'est pas servi : git avertit que le
  serveur ne reconnaît pas le filtrage et fait un clone complet.
- **Shallow.** `--depth N` est servi ; `--shallow-since` et `--shallow-exclude`
  sont refusés.
- **Push.** L'instance est un miroir en lecture seule. Un push qui l'atteint
  est refusé avec `remote: pushing is not served by this instance` et un `403`.
- **Fraîcheur.** Un miroir est rafraîchi quand un clone le trouve plus ancien
  que le `branch_ttl_secs` du registre. Si la forge est injoignable, le dernier
  instantané est servi quand le registre autorise les lectures périmées.

## Remplir les miroirs à l'avance {#warm}

Un premier clone d'un gros dépôt attend le fetch que l'instance fait elle-même
depuis la forge. Un administrateur peut remplir les miroirs avant que
quiconque ne clone :

```bash
batlehub-cli git warm github
batlehub-cli git warm github rbenv/ruby-build
```

La commande rafraîchit chaque entrée exacte de `repos`, saute les motifs
(nommez plutôt les dépôts) et sort avec le code 1 si un rafraîchissement a
échoué ou a été jugé trop gros. Un warm atteint toujours la forge : il n'est
retenu ni par l'attente qu'un clone en échec impose au suivant, ni par la
limite horaire de nouveaux miroirs, c'est donc la façon de réessayer juste
après avoir corrigé la cause.
Le transport des miroirs à travers un air gap est décrit dans
[Air gap § Miroirs git](/fr/operations/air-gap#git-mirrors).
