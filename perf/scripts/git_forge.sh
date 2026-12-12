# shellcheck shell=bash
# The git forge of the perf scripts (RFC 0056 §15 phase 5): the upstream the
# `perf-git` registry of `perf/config.soak.toml` mirrors, for the soak's git
# arms.
#
# Not a module of the mock upstream: `[registries.git] remote` is https-only
# (the mirror fetch carries the forge credential), and the mock speaks plain
# HTTP. It is `tests/heavy/git_fixtures.py forge` — `git http-backend` behind
# TLS, the heavy git suite's own forge — over three small repositories built
# here with fixed dates, so their commits are the same on every run.
#
# The workload stays stationary: three repositories, nothing ever pushed, so a
# refresh past `branch_ttl_secs` finds nothing new and writes no generation.
#
# Sourced, never run. Every script that starts `perf/config.soak.toml` needs it,
# because that config reads `${SOAK_GIT_CA}` and `${SOAK_GIT_FORGE_PORT}`:
#
#   git_forge_start              after `SOAK_UPSTREAM_URL` is exported; exports
#                                SOAK_GIT_CA, SOAK_GIT_FORGE_PORT and
#                                BATLEHUB_SOAK_GIT_COMMITS (each repository's
#                                `main`, comma-separated, read by the arms)
#   git_forge_stop               from the caller's EXIT trap
#   git_forge_clone <base> <token>  a real `git clone` through the instance
#
# Needs git (with `http-backend`), openssl and python3.

GIT_FORGE_DIR=""
GIT_FORGE_PID=""
GIT_FORGE_REPOS=(git0 git1 git2)

# git with nothing of the user's configuration (no signing, no helper, no
# prompt), and the dates fixed so a commit's id is the same on every run.
_git_forge_git() {
  env -u GIT_ASKPASS -u SSH_ASKPASS \
    GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 \
    GIT_AUTHOR_DATE="2020-01-01T00:00:00Z" GIT_COMMITTER_DATE="2020-01-01T00:00:00Z" \
    git -c user.name=soak -c user.email=soak@example.test -c init.defaultBranch=main "$@"
}

git_forge_start() {
  local tool
  for tool in git openssl python3; do
    command -v "$tool" >/dev/null || { echo "ERROR: the git forge needs $tool" >&2; return 1; }
  done
  local upstream_port="${SOAK_UPSTREAM_URL##*:}"
  SOAK_GIT_FORGE_PORT="${SOAK_GIT_FORGE_PORT:-$(( upstream_port + 2 ))}"
  GIT_FORGE_DIR="$(mktemp -d)"
  local d="$GIT_FORGE_DIR" repo work commits=""
  mkdir -p "$d/forge/soak"
  for repo in "${GIT_FORGE_REPOS[@]}"; do
    work="$d/src-$repo"
    _git_forge_git init -q "$work"
    # 256 KiB of seeded noise: a pack that costs something to read and copy,
    # the same bytes every run.
    python3 -c "import random,sys; random.seed('$repo'); sys.stdout.buffer.write(random.randbytes(262144))" \
      > "$work/data.bin"
    echo "soak repository $repo" > "$work/README"
    _git_forge_git -C "$work" add -A
    _git_forge_git -C "$work" commit -q -m "$repo"
    _git_forge_git -C "$work" tag v1.0.0
    _git_forge_git clone -q --bare "$work" "$d/forge/soak/$repo.git"
    commits+="${commits:+,}$(_git_forge_git -C "$work" rev-parse HEAD)"
  done

  local pki="$d/pki"
  mkdir -p "$pki"
  { openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 2 -subj "/CN=soak git CA" \
      -keyout "$pki/ca.key" -out "$pki/ca.pem" \
      -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign" \
    && openssl req -newkey rsa:2048 -nodes -sha256 -subj "/CN=localhost" \
      -keyout "$pki/leaf.key" -out "$pki/leaf.csr" \
    && printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' \
      > "$pki/leaf.ext" \
    && openssl x509 -req -sha256 -days 2 -in "$pki/leaf.csr" -CA "$pki/ca.pem" -CAkey "$pki/ca.key" \
      -CAcreateserial -extfile "$pki/leaf.ext" -out "$pki/leaf.pem"; } >"$d/openssl.log" 2>&1 \
    || { cat "$d/openssl.log" >&2; echo "ERROR: could not make the git forge's certificate" >&2; return 1; }

  python3 tests/heavy/git_fixtures.py forge "$d/forge.log" "$SOAK_GIT_FORGE_PORT" \
    "$pki/leaf.pem" "$pki/leaf.key" "$d/forge" >"$d/forge.err" 2>&1 &
  GIT_FORGE_PID=$!
  local _
  for _ in $(seq 1 30); do
    curl -s -o /dev/null --cacert "$pki/ca.pem" "https://localhost:$SOAK_GIT_FORGE_PORT/" && break
    sleep 0.5
  done
  curl -s -o /dev/null --cacert "$pki/ca.pem" "https://localhost:$SOAK_GIT_FORGE_PORT/" \
    || { cat "$d/forge.err" >&2; echo "ERROR: the git forge never came up" >&2; return 1; }
  export SOAK_GIT_FORGE_PORT
  export SOAK_GIT_CA="$pki/ca.pem"
  export BATLEHUB_SOAK_GIT_COMMITS="$commits"
}

git_forge_stop() {
  if [[ -n "$GIT_FORGE_PID" ]]; then kill "$GIT_FORGE_PID" 2>/dev/null || true; fi
  if [[ -n "$GIT_FORGE_DIR" ]]; then rm -rf "$GIT_FORGE_DIR"; fi
  return 0
}

# git_forge_clone <base> <token> — the pre-flight's real client. The arms'
# own check is a status and a byte pattern; this is git itself cloning every
# repository through the instance (protocol v2) and finding the forge's commit
# at HEAD, with an object graph `fsck` accepts.
git_forge_clone() {
  local base="$1" token="$2" repo i=0 got want
  local -a commits
  IFS=, read -r -a commits <<< "$BATLEHUB_SOAK_GIT_COMMITS"
  for repo in "${GIT_FORGE_REPOS[@]}"; do
    want="${commits[$i]}"
    i=$(( i + 1 ))
    rm -rf "$GIT_FORGE_DIR/clone-$repo"
    _git_forge_git -c http.extraHeader="Authorization: Bearer $token" \
      clone -q "$base/soak/$repo" "$GIT_FORGE_DIR/clone-$repo" 2>"$GIT_FORGE_DIR/clone-$repo.err" \
      || { cat "$GIT_FORGE_DIR/clone-$repo.err" >&2; echo "ERROR: git clone of soak/$repo through the instance failed" >&2; return 1; }
    got="$(_git_forge_git -C "$GIT_FORGE_DIR/clone-$repo" rev-parse HEAD)"
    [[ "$got" == "$want" ]] \
      || { echo "ERROR: the clone of soak/$repo is at $got, the forge's main is $want" >&2; return 1; }
    _git_forge_git -C "$GIT_FORGE_DIR/clone-$repo" fsck --strict >"$GIT_FORGE_DIR/fsck-$repo.log" 2>&1 \
      || { cat "$GIT_FORGE_DIR/fsck-$repo.log" >&2; echo "ERROR: git fsck of the soak/$repo clone failed" >&2; return 1; }
  done
}
