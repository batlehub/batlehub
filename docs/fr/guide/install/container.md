---
sourcePath: guide/install/container.md
sourceHash: 07b87bd4192b378b
---

# Image de conteneur

L'image que publient les releases, pour un orchestrateur ou une machine qui a
déjà une base. Sur Kubernetes, le [chart Helm](/fr/guide/install/helm) enveloppe
la même image avec sa configuration, son stockage et son ingress.

Une image multi-architecture (`linux/amd64` + `linux/arm64`) est poussée sur le
GitHub Container Registry :

```sh
docker pull ghcr.io/batlehub/batlehub:<version>

# Ou toujours la dernière version taguée (pas :latest — en production, figez une version)
docker pull ghcr.io/batlehub/batlehub:1.7.0
```

`next` est la tête de `main`, reconstruite à chaque merge, et `next-<sha>`
fige l'un de ces builds. Seuls les dix `next-<sha>` les plus récents sont
gardés. Ils sont signés comme une release, par `pr-image.yaml` sur
`refs/heads/main`, mais n'en sont pas : ils servent à essayer un changement
avant sa sortie, jamais en production.

```sh
cosign verify ghcr.io/batlehub/batlehub:next \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity https://github.com/batlehub/batlehub/.github/workflows/pr-image.yaml@refs/heads/main
```

Pour la lancer :

```sh
docker run -p 8080:8080 \
  -v /path/to/config.toml:/etc/batlehub/config.toml:ro \
  -v /path/to/cache:/var/cache/batlehub \
  ghcr.io/batlehub/batlehub:<version>
```

Les [piles Compose](/fr/guide/install/compose) de `deploy/compose/` lancent
cette image avec une base, et en option Dex, Valkey et S3, déjà câblés.

---

Toutes les méthodes exigent une base **PostgreSQL 14+**, et se terminent de la
même façon : [Première mise en route](/fr/guide/installation#premiere-mise-en-route).
