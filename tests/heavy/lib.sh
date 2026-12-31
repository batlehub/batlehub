# Shared harness for the heavy client integration tests. Sourced, not executed.
#
# Every heavy test has the same skeleton: start a real BatleHub against a real
# Postgres, put a transparent tap in front of it, drive a real package manager
# at the tap, and assert on the wire transcript. What differs between them is
# only the client and the claims. This file is the skeleton, so the seven
# ecosystem scripts do not each re-derive the parts that are subtle:
#
#   - the server must be SIGTERMed as a *process group*, or `cargo` keeps the
#     binary alive and cargo-llvm-cov never flushes its profiles;
#   - the tap must not touch `Host`, or the server hands the client absolute
#     URLs pointing past the tap and the transcript goes quiet (RFC 0009 §12.10);
#   - the port knobs must not be called `PORT`, which dev containers and PaaS
#     runtimes export for their own service — one inherited value pointed a
#     health check at an unrelated process that never became healthy (§13.24);
#   - the registry name must be fresh per run, because the database persists and
#     what a previous run left behind changes what the client sees.
#
# `bundler.sh` and `marketplace.sh` predate this file and still carry their own
# copies of the server/tap machinery. They are left alone deliberately: both are
# green, CI-verified suites whose subtleties are documented in RFC 0009, and
# porting them would mean re-verifying two clients (a real `bundle install`, two
# IDEs) to remove duplication and nothing else. New suites use this file.
#
# Usage, from a script in this directory:
#
#     source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
#     heavy_init npm 8082 8092          # suite name, server port, tap port
#     export HEAVY_REGISTRY="npm-$HEAVY_RUN"
#     heavy_start_server tests/heavy/config.npm.toml
#     heavy_start_tap
#     ... drive the client at $HEAVY_TAP_BASE ...
#     heavy_wire "GET /proxy/$HEAVY_REGISTRY/-/ping -> 200"
#     heavy_done NPM-HEAVY-OK
#
# Environment knobs shared by every suite:
#   DATABASE_URL    (required)  Postgres for the server
#   HEAVY_PORT      the server's own port          (per-suite default)
#   HEAVY_TAP_PORT  what the client is pointed at  (per-suite default)
#   ADMIN_TOKEN     publish credential, matching the suite's config
#   COVERAGE=1      run the server under `cargo llvm-cov run --no-report`
#   HEAVY_SERVER_FEATURES  extra cargo features for the server build (backends.sh: storage-s3)
#   HEAVY_CACHE     cacheable client downloads (default ~/.cache/batlehub-heavy)
#   HEAVY_FORGE_TOKEN    a GitHub token the forge suites authenticate
#                   api.github.com with; unset, they stay anonymous
#   HEAVY_FORGEJO_TOKEN  the same, for forgejo registries
#   HEAVY_GITLAB_TOKEN   the same, for gitlab registries
#                   One variable per forge: `upstream_auth` is sent to that
#                   registry's upstream, so one token spread across kinds would
#                   hand a GitHub token to codeberg.org (see
#                   `heavy_forge_auth_config`)

set -euo pipefail

HEAVY_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$HEAVY_ROOT"

HEAVY_SUITE=""
HEAVY_WORK=""
HEAVY_SERVER_PID=""
HEAVY_TAP_PID=""
HEAVY_EXTRA_PIDS=()
HEAVY_SERVER2_PID=""
HEAVY_BASE2=""
HEAVY_CONFIG=""

heavy_log() { printf '\n==> %s\n' "$*"; }

# heavy_galaxy_down <what> — true, with a CI warning, while galaxy.ansible.com
# is unreachable: it has answered 503 since 2026-12-28, after a security
# incident. A step that reads it returns early on this; a local one still runs.
# shortcut: skipped until HEAVY_GALAXY_DOWN_UNTIL, past it every step runs
# again and fails loud; move the date, or drop this, once Galaxy is back.
HEAVY_GALAXY_DOWN_UNTIL="${HEAVY_GALAXY_DOWN_UNTIL:-2027-01-31}"
heavy_galaxy_down() {
  [[ "$(date -u +%F)" < "$HEAVY_GALAXY_DOWN_UNTIL" ]] || return 1
  echo "::warning::$1 skipped: galaxy.ansible.com is unreachable since 2026-12-28 (until $HEAVY_GALAXY_DOWN_UNTIL)"
}

# heavy_client_said <file> <ere> [count] — quote to stderr what the client said,
# for whoever reads the log.
#
# **A report, never an assertion.** Under `set -o pipefail` a
# `grep … | head -3 >&2` that matches nothing exits 1 and takes the whole suite
# with it — a run killed by the line that was only trying to quote it, because
# a client changed its wording. Measured on pathproxy: dnf's refusal contained
# neither "error" nor "fail", and the suite died three phases from the end with
# every assertion already passed.
#
# When nothing matches, the tail is printed instead. The reason to read this
# line is to find out what the client actually said, and "it said nothing
# matching my guess" is the least useful possible answer.
heavy_client_said() {
  local file="$1" ere="$2" count="${3:-3}" matched
  if [[ ! -s "$file" ]]; then
    echo "  (the client printed nothing)" >&2
    return 0
  fi
  matched="$(grep -iE "$ere" "$file" 2>/dev/null | head -"$count" || true)"
  if [[ -n "$matched" ]]; then
    printf '%s\n' "$matched" >&2
  else
    echo "  (nothing matching /$ere/ — last $count line(s):)" >&2
    tail -n "$count" "$file" >&2
  fi
  return 0
}

# heavy_client_must_say <file> <ere> <explanation> — the client's output **must**
# contain a line matching `ere`, or the suite fails, quoting what it did say.
#
# The assertion `heavy_client_said` is not. That one reports and always returns
# `0`; its third parameter is a line *count*, not an explanation — so
# `heavy_client_said "$out" "was installed successfully" "the install failed"`
# reads exactly like an assertion, passes whatever the client printed, and asks
# for `"the install failed"` lines of context. RFC 0031 §13 found eight of those
# inside a heavy suite: the "green for the wrong reason" failure these suites
# exist to prevent, committed in the file meant to prevent it.
#
# Two suites (`cargo.sh`, `go.sh`) use `heavy_client_said` correctly, as a
# reporter, so it stays. This is the one to reach for when the client's own
# words are the evidence.
heavy_client_must_say() {
  local file="$1" ere="$2" explanation="$3"
  grep -qiE -- "$ere" "$file" 2>/dev/null && return 0
  echo "--- the client's output ---" >&2
  tail -n 40 "$file" >&2
  heavy_fail "$explanation (nothing matching /$ere/ in $(basename "$file"))"
}

# Every failure dumps the transcript: the sequence is the evidence, and a bare
# "assertion failed" from a heavy test is unactionable without it.
heavy_fail() {
  echo "ERROR: $*" >&2
  if [[ -n "${HEAVY_LOG:-}" && -s "${HEAVY_LOG:-/dev/null}" ]]; then
    echo "── wire transcript ──" >&2
    cat "$HEAVY_LOG" >&2
  fi
  if [[ -n "${HEAVY_WORK:-}" && -s "$HEAVY_WORK/server.log" ]]; then
    echo "── server log (tail) ──" >&2
    tail -60 "$HEAVY_WORK/server.log" >&2
  fi
  if [[ -n "${HEAVY_WORK:-}" && -s "$HEAVY_WORK/server2.log" ]]; then
    echo "── second server log (tail) ──" >&2
    tail -40 "$HEAVY_WORK/server2.log" >&2
  fi
  exit 1
}

heavy_stop_server() {
  if [[ -n "$HEAVY_SERVER_PID" ]]; then
    # SIGTERM the whole process group: $HEAVY_SERVER_PID is the `cargo` wrapper
    # and the server binary is a grandchild. cargo does not forward signals, so
    # signalling the wrapper alone strands the server — no graceful shutdown, no
    # llvm profile flush. `setsid` at launch made it the process-group id.
    kill -TERM -- "-$HEAVY_SERVER_PID" 2>/dev/null \
      || kill -TERM "$HEAVY_SERVER_PID" 2>/dev/null || true
    wait "$HEAVY_SERVER_PID" 2>/dev/null || true
    for _ in $(seq 1 60); do
      pgrep -g "$HEAVY_SERVER_PID" >/dev/null 2>&1 || break
      sleep 1
    done
    if pgrep -g "$HEAVY_SERVER_PID" >/dev/null 2>&1; then
      echo "WARNING: server process group $HEAVY_SERVER_PID still alive after 60s;" \
        "llvm coverage profiles may be incomplete" >&2
    fi
  fi
  HEAVY_SERVER_PID=""
}

# heavy_start_second_server <config> <port> [storage-dir]
#
# A second BatleHub, beside the first, on its own port and its own storage.
# One suite needs it — RFC 0008's air gap, where the whole claim is that a
# *disconnected* instance serves what a *connected* one exported, and one
# process cannot be both.
#
# The two share the database, because the suites have one `DATABASE_URL`. What
# that does and does not cost is worth stating: the metadata cache is
# in-process and the storage directory is separate, so the second instance
# holds no *bytes* until something is imported into it — the refusal and the
# serve are both real. But the storage router's inventory is a table in that
# shared database, so the second instance can *see* rows for keys it does not
# hold, and any assertion about what it reports holding is meaningless here.
# A real pair shares nothing.
heavy_start_second_server() {
  local config="$1" port="$2" storage="${3:-$HEAVY_WORK/storage2}"
  mkdir -p "$storage"
  HEAVY_BASE2="http://127.0.0.1:$port"
  # A server already answering here is not the one about to start.
  ! curl -s -o /dev/null "$HEAVY_BASE2/healthz" \
    || heavy_fail "port $port already answers: a server from an earlier run is still up"
  heavy_log "Starting the second BatleHub (config=$config, port=$port)"
  # Its own port and path, through the loader's env-override path so the
  # config file stays valid TOML. Exported for this launch only: the parent
  # shell keeps the first instance's values.
  # The first server's features too: a build without them would replace its
  # binary with one that cannot read the shared config (backends.sh's S3).
  local -a features=()
  [[ -n "${HEAVY_SERVER_FEATURES:-}" ]] && features=(--features "$HEAVY_SERVER_FEATURES")
  (
    export PROXY_CACHE__SERVER__PORT="$port"
    export PROXY_CACHE__STORAGE__PATH="$storage"
    # The first server's build too: under COVERAGE=1 a plain `cargo run` is a
    # second, uninstrumented build from scratch, which outlasts the wait below.
    local -a run=(cargo run)
    [[ "$COVERAGE" == "1" ]] && run=(cargo llvm-cov run --no-report)
    setsid "${run[@]}" -p batlehub-server "${features[@]}" -- \
      --config "$config" >"$HEAVY_WORK/server2.log" 2>&1 &
    echo $! > "$HEAVY_WORK/server2.pid"
  )
  HEAVY_SERVER2_PID="$(cat "$HEAVY_WORK/server2.pid")"
  for i in $(seq 1 120); do
    if curl -sf "$HEAVY_BASE2/healthz" >/dev/null 2>&1; then
      heavy_log "Second server healthy at $HEAVY_BASE2"
      return 0
    fi
    if ! kill -0 "$HEAVY_SERVER2_PID" 2>/dev/null; then
      tail -40 "$HEAVY_WORK/server2.log" >&2
      HEAVY_SERVER2_PID=""
      heavy_fail "the second server exited before becoming healthy"
    fi
    sleep 2
    [[ "$i" == 120 ]] && heavy_fail "the second server did not become healthy within 4 minutes"
  done
}

heavy_stop_second_server() {
  if [[ -n "${HEAVY_SERVER2_PID:-}" ]]; then
    kill -TERM -- "-$HEAVY_SERVER2_PID" 2>/dev/null \
      || kill -TERM "$HEAVY_SERVER2_PID" 2>/dev/null || true
    wait "$HEAVY_SERVER2_PID" 2>/dev/null || true
    # Not our child (a subshell started it), so `wait` returns at once: wait
    # for the group to go, or a server left behind answers the next run's
    # health check on this port with the previous run's registries.
    for _ in $(seq 1 30); do
      pgrep -g "$HEAVY_SERVER2_PID" >/dev/null 2>&1 || break
      sleep 1
    done
    pkill -KILL -g "$HEAVY_SERVER2_PID" 2>/dev/null || true
  fi
  HEAVY_SERVER2_PID=""
}

heavy_cleanup() {
  # `|| true`: under `set -e` a failed `kill` ending an `&&` list ends the
  # trap here, and every server after it is left running.
  [[ -n "$HEAVY_TAP_PID" ]] && { kill "$HEAVY_TAP_PID" 2>/dev/null || true; }
  # A suite that starts a second tap (or anything else) registers its pid
  # here, so a failure mid-way leaves no listener behind on the port the
  # next run needs.
  for pid in "${HEAVY_EXTRA_PIDS[@]:-}"; do
    [[ -n "$pid" ]] && { kill "$pid" 2>/dev/null || true; }
  done
  heavy_stop_second_server
  heavy_stop_server
  # `HEAVY_KEEP_WORK=1` leaves the work directory behind. A phase captures its
  # client's output into a file under it and prints that file on failure — but
  # a client run with `--quiet` can fail having printed nothing at all, and then
  # the only record of what happened is the transcript, the logs, and whatever
  # the client left in its own state directory. Which this deletes.
  if [[ "${HEAVY_KEEP_WORK:-0}" == "1" ]]; then
    heavy_log "keeping the work directory: $HEAVY_WORK"
  else
    [[ -n "$HEAVY_WORK" ]] && rm -rf "$HEAVY_WORK"
  fi
  return 0
}

# heavy_init <suite> <default-server-port> <default-tap-port>
heavy_init() {
  local suite="$1" default_port="$2" default_tap_port="$3"
  HEAVY_SUITE="$suite"
  HEAVY_PORT="${HEAVY_PORT:-$default_port}"
  HEAVY_TAP_PORT="${HEAVY_TAP_PORT:-$default_tap_port}"
  ADMIN_TOKEN="${ADMIN_TOKEN:-heavy-admin-token}"
  COVERAGE="${COVERAGE:-0}"
  HEAVY_CACHE="${HEAVY_CACHE:-$HOME/.cache/batlehub-heavy}"
  # Create it here, once: on a CI cache miss the directory does not exist,
  # and `docker cp` and `cp -r` refuse to create a missing parent.
  mkdir -p "$HEAVY_CACHE"

  : "${DATABASE_URL:?DATABASE_URL must point at a reachable Postgres}"

  HEAVY_WORK="$(mktemp -d)"
  # `date` rather than a counter: the suffix only has to differ from whatever
  # the *database* already holds, and the database outlives this process.
  HEAVY_RUN="$(date +%H%M%S)"
  HEAVY_BASE="http://127.0.0.1:$HEAVY_PORT"
  HEAVY_TAP_BASE="http://127.0.0.1:$HEAVY_TAP_PORT"
  HEAVY_LOG="$HEAVY_WORK/tap.log"
  : > "$HEAVY_LOG"
  # The tap's status-rewrite rules (RFC 0018 §4.4); see `heavy_tap_rewrite`.
  export TAP_REWRITE_FILE="$HEAVY_WORK/tap.rewrite"

  # `${HEAVY_RUN}` is read by the suite configs through the loader's `${VAR}`
  # expansion, which happens on the raw text; the port and storage path go
  # through the loader's env-override path instead, so the config files stay
  # valid TOML that an editor or `taplo` can parse (a `${…}` placeholder in a
  # scalar position does not).
  export HEAVY_PORT HEAVY_RUN
  export HEAVY_STORAGE="$HEAVY_WORK/storage"
  export PROXY_CACHE__SERVER__PORT="$HEAVY_PORT"
  export PROXY_CACHE__STORAGE__PATH="$HEAVY_STORAGE"
  mkdir -p "$HEAVY_STORAGE"

  trap heavy_cleanup EXIT
  # `set -e` ends a suite on the first failing command it does not test,
  # and does so silently: the transcript is never printed and the run
  # reads as "stopped". Name the line and the command, so a bug in the
  # suite is told apart from a finding about the server.
  trap 'echo "ERROR: $HEAVY_SUITE died at line $LINENO of ${BASH_SOURCE[0]}: $BASH_COMMAND (exit $?)" >&2' ERR
  heavy_log "[$HEAVY_SUITE] work dir $HEAVY_WORK, run id $HEAVY_RUN"
}

# heavy_forge_auth_config <config-path> — set `HEAVY_CONFIG` to the config to
# actually start: the one given, with its forge registries authenticated when
# this run has a token, and the given path itself when it does not.
#
# The forge configs are anonymous on purpose: a suite has to run on a fork and
# on a developer's machine, neither of which has a secret. What anonymous costs
# is that GitHub's 60 API requests an hour are counted *per source IP*, and a
# hosted runner's IP is shared with every other job on that machine, so the
# budget is regularly spent before this suite makes its first call. The proxy
# then refuses the next one below its 10 % reserve (RFC 0019 §5.2) and answers
# 502 — which airgap.sh reads as "a planned path the server does not answer",
# naming the seed rather than the budget.
#
# So: `HEAVY_FORGE_TOKEN` set (`${{ github.token }}` in CI — 1 000 requests an
# hour, per repository rather than per IP) writes a copy of the config with
# `[registries.upstream_auth]` on the **github** registries it declares. Unset,
# `HEAVY_CONFIG` is the path given and nothing changes, so an anonymous run
# behaves exactly as before.
#
# **One token per forge, and never one forge's token on another's registry.**
# `upstream_auth` is sent to that registry's upstream, so a single variable
# spread across every forge kind would hand a GitHub Actions token to
# codeberg.org and gitlab.com the moment a config declared registries for them
# — a credential sent to a third party, for no benefit, because it would not
# authenticate there anyway. The map below is therefore by kind:
#
#   github   → HEAVY_FORGE_TOKEN     (the historical name; unchanged)
#   forgejo  → HEAVY_FORGEJO_TOKEN
#   gitlab   → HEAVY_GITLAB_TOKEN
#
# A kind whose variable is unset stays anonymous, which is the state every
# suite ran in before its registry existed.
#
# A variable rather than a printed path, as `heavy_runner_for` sets
# `HEAVY_RUNNER`: `heavy_fail` inside a `$(…)` ends the subshell only, and the
# suite would carry on and start a server with an empty `--config`.
#
# The token is never written to the file: the copy carries the placeholder and
# the server expands it from its own environment, the way it does `${DATABASE_URL}`.
heavy_forge_auth_config() {
  local src="$1"
  HEAVY_CONFIG="$src"
  # Nothing set for any forge: the config is used as it is, exactly as before.
  [[ -n "${HEAVY_FORGE_TOKEN:-}" || -n "${HEAVY_FORGEJO_TOKEN:-}" || -n "${HEAVY_GITLAB_TOKEN:-}" ]] \
    || return 0
  # Exported so the *server* expands each placeholder from its own environment;
  # no token is ever written into the file.
  [[ -z "${HEAVY_FORGE_TOKEN:-}" ]] || export HEAVY_FORGE_TOKEN
  [[ -z "${HEAVY_FORGEJO_TOKEN:-}" ]] || export HEAVY_FORGEJO_TOKEN
  [[ -z "${HEAVY_GITLAB_TOKEN:-}" ]] || export HEAVY_GITLAB_TOKEN
  local dst="$HEAVY_WORK/$(basename "$src")"
  python3 - "$src" "$dst" <<'PY' || heavy_fail "could not authenticate the forge registries in $src"
import os
import sys

src, dst = sys.argv[1], sys.argv[2]
lines = open(src).read().splitlines(True)

# kind -> the variable whose token authenticates *that* forge and no other.
TOKEN_VAR = {
    '"github"': "HEAVY_FORGE_TOKEN",
    '"forgejo"': "HEAVY_FORGEJO_TOKEN",
    '"gitlab"': "HEAVY_GITLAB_TOKEN",
}
starts = [i for i, l in enumerate(lines) if l.strip() == "[[registries]]"]
bounds = [(s, starts[k + 1] if k + 1 < len(starts) else len(lines)) for k, s in enumerate(starts)]


def kind_of(start, end):
    """The `type = "..."` of one registry block, quoted, or None."""
    for l in lines[start:end]:
        t = l.strip()
        if t.startswith("type") and "=" in t:
            return t.split("=", 1)[1].strip()
    return None


def loopback(start, end):
    """A forge fixture the suite serves itself: no forge's token goes there."""
    return any(l.strip().startswith("upstreams") and "127.0.0.1" in l for l in lines[start:end])


forges = [(s, e, kind_of(s, e)) for s, e in bounds]
forges = [(s, e, k) for s, e, k in forges if k in TOKEN_VAR and not loopback(s, e)]
if not forges:
    sys.exit(f"{src} declares no github/gitlab/forgejo registry to authenticate")

# Only the kinds this run actually holds a token for; the rest stay anonymous.
authenticated = [(s, e, k) for s, e, k in forges if os.environ.get(TOKEN_VAR[k])]
if not authenticated:
    kinds = ", ".join(sorted({k.strip('"') for _, _, k in forges}))
    sys.exit(f"{src} declares only {kinds} registries and none of their tokens is set")

out, prev = [], 0
for start, end, kind in authenticated:
    # Before the trailing blanks and the comment block that introduces the
    # *next* registry: a subtable after those is still this registry's, but it
    # reads as if it belonged to the one the comment describes.
    at = end
    while at > start and (lines[at - 1].strip() == "" or lines[at - 1].lstrip().startswith("#")):
        at -= 1
    out.extend(lines[prev:at])
    out.append(
        '\n[registries.upstream_auth]\ntype = "bearer"\n'
        'token = "${%s}"\n' % TOKEN_VAR[kind]
    )
    prev = at
out.extend(lines[prev:])
open(dst, "w").write("".join(out))
print(" ".join(sorted({k.strip('"') for _, _, k in authenticated})))
PY
  HEAVY_CONFIG="$dst"
  heavy_log "forge registries in $src: authenticated, one token per forge kind"
}

# heavy_start_server <config-path>
heavy_start_server() {
  local config="$1"

  # Compile before the health clock starts. The launch below is `cargo run`,
  # which builds first — and under COVERAGE=1 that is an *instrumented* build of
  # the whole dependency graph, minutes of it on a cold target directory. The
  # wait loop would then be timing the compiler and reporting "the server did
  # not become healthy", which names the wrong thing and is indistinguishable
  # from a server that starts and hangs. `--help` exits 0 without reading the
  # config or binding a port, so this builds and returns.
  # `HEAVY_SERVER_FEATURES` names cargo features the suite's config needs and
  # the default build does not carry — `storage-s3` for backends.sh. An
  # array, so an unset variable expands to no argument under `set -u`.
  local -a features=()
  [[ -n "${HEAVY_SERVER_FEATURES:-}" ]] && features=(--features "$HEAVY_SERVER_FEATURES")

  heavy_log "Building BatleHub (coverage=$COVERAGE${HEAVY_SERVER_FEATURES:+, features=$HEAVY_SERVER_FEATURES})"
  if [[ "$COVERAGE" == "1" ]]; then
    cargo llvm-cov run --no-report -p batlehub-server "${features[@]}" -- --help >/dev/null 2>&1 \
      || heavy_fail "the instrumented server did not build — run 'cargo llvm-cov run --no-report -p batlehub-server ${features[*]} -- --help' to see why"
  else
    cargo build -p batlehub-server "${features[@]}" >"$HEAVY_WORK/build.log" 2>&1 \
      || { cat "$HEAVY_WORK/build.log" >&2; heavy_fail "the server did not build"; }
  fi

  heavy_log "Starting BatleHub (coverage=$COVERAGE, config=$config)"
  if [[ "$COVERAGE" == "1" ]]; then
    setsid cargo llvm-cov run --no-report -p batlehub-server "${features[@]}" -- \
      --config "$config" >"$HEAVY_WORK/server.log" 2>&1 &
  else
    setsid cargo run -p batlehub-server "${features[@]}" -- \
      --config "$config" >"$HEAVY_WORK/server.log" 2>&1 &
  fi
  HEAVY_SERVER_PID=$!

  for i in $(seq 1 180); do
    if curl -sf "$HEAVY_BASE/healthz" >/dev/null 2>&1; then
      heavy_log "Server healthy at $HEAVY_BASE"
      return 0
    fi
    if ! kill -0 "$HEAVY_SERVER_PID" 2>/dev/null; then
      HEAVY_SERVER_PID=""
      heavy_fail "server exited before becoming healthy"
    fi
    sleep 2
    [[ "$i" == 180 ]] && heavy_fail "server did not become healthy within 6 minutes"
  done
}

# heavy_start_tap [cert key] — the logging proxy the client is actually pointed
# at. With a certificate it terminates TLS, for the clients that refuse a
# plain-http registry (Terraform has no opt-out; NuGet and Composer have one).
heavy_start_tap() {
  local cert="${1:-}" key="${2:-}"
  python3 tests/heavy/http_tap.py "$HEAVY_LOG" "$HEAVY_TAP_PORT" "$HEAVY_PORT" \
    ${cert:+"$cert" "$key"} >"$HEAVY_WORK/tap.err" 2>&1 &
  HEAVY_TAP_PID=$!
  # `-f` is deliberately absent: readiness here means "the tap answers", and on
  # a host bound to one registry *every* path is that registry's — `/healthz`
  # included, which is then a 404 from the registry rather than the health
  # endpoint. A probe that required 2xx would wait out its whole timeout
  # against a tap that was up from the first second.
  local probe=(curl -s -o /dev/null)
  if [[ -n "$cert" ]]; then
    HEAVY_TAP_BASE="https://${HEAVY_TAP_HOST:-localhost}:$HEAVY_TAP_PORT"
    probe+=(--cacert "$cert")
  fi
  for _ in $(seq 1 30); do
    "${probe[@]}" "$HEAVY_TAP_BASE/healthz" && break
    sleep 1
  done
  "${probe[@]}" "$HEAVY_TAP_BASE/healthz" || {
    cat "$HEAVY_WORK/tap.err" >&2
    heavy_fail "the logging tap never came up on $HEAVY_TAP_PORT"
  }
  heavy_log "Tap listening on $HEAVY_TAP_PORT -> $HEAVY_PORT ($HEAVY_TAP_BASE)"
}

# heavy_self_signed <hostname> [extra-dns…] — write a certificate/key pair for <hostname>
# into the work dir and echo the certificate path. The file is a leaf *and* the
# CA that signed it, so one path serves both ends: the tap presents the chain,
# and a client handed it through SSL_CERT_FILE or --cacert trusts the CA in it.
# Not a single self-signed certificate: rustls (batlehub-cli) refuses one as a
# server's own certificate (`CaUsedAsEndEntity`), where Go, curl and Python
# accept it.
heavy_self_signed() {
  local host="$1" san="" extra
  shift
  for extra in "$@"; do san+=",DNS:$extra"; done
  local cert="$HEAVY_WORK/tls-cert.pem" key="$HEAVY_WORK/tls-key.pem" pki="$HEAVY_WORK/tls-pki"
  heavy_need openssl "openssl"
  mkdir -p "$pki"
  { openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 2 -subj "/CN=heavy test CA" \
      -keyout "$pki/ca.key" -out "$pki/ca.pem" \
      -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign" \
    && openssl req -newkey rsa:2048 -nodes -sha256 -subj "/CN=$host" -keyout "$key" -out "$pki/leaf.csr" \
    && printf 'subjectAltName=DNS:%s,DNS:localhost,IP:127.0.0.1%s\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' \
         "$host" "$san" > "$pki/leaf.ext" \
    && openssl x509 -req -sha256 -days 2 -in "$pki/leaf.csr" -CA "$pki/ca.pem" -CAkey "$pki/ca.key" \
         -CAcreateserial -extfile "$pki/leaf.ext" -out "$pki/leaf.pem" \
    && cat "$pki/leaf.pem" "$pki/ca.pem" > "$cert"; } >"$HEAVY_WORK/openssl.log" 2>&1 \
    || { cat "$HEAVY_WORK/openssl.log" >&2; heavy_fail "could not generate a certificate for $host"; }
  echo "$cert"
}

# A mark in the transcript, so an assertion can be scoped to one phase of the
# run rather than to everything the client has ever asked for.
heavy_mark() { echo "### $*" >> "$HEAVY_LOG"; }

# heavy_tap_rewrite <METHOD> <path-prefix> <from> <to> [Header: value]... —
# from now on the tap answers <to> where the server answered <from> on that
# path, with the headers added. This is the instrument of RFC 0018 §4.4: the
# server does not emit a quarantine's `403` + `Retry-After` yet (phase 2), and
# what each client *does* with one is the measurement. The transcript shows
# `-> 200=>202` for a rewritten line, so the assertion can tell the two apart.
# Rules accumulate until `heavy_tap_rewrite_clear`.
heavy_tap_rewrite() {
  local method="$1" prefix="$2" from="$3" to="$4"
  shift 4
  local headers=""
  local h
  for h in "$@"; do headers="${headers:+$headers ;; }$h"; done
  echo "$method $prefix $from $to${headers:+ $headers}" >> "$TAP_REWRITE_FILE"
}
heavy_tap_rewrite_clear() { rm -f "$TAP_REWRITE_FILE"; }

# heavy_block <registry> <name> <version> [artifact] — block one coordinate
# through the admin API; `heavy_unblock` lifts it. The path-proxy kinds have
# one package (`repo`, version `_`) and address a file by its artifact path.
heavy_block() {
  local registry="$1" name="$2" version="$3" artifact="${4:-}"
  local body
  body=$(printf '{"registry":"%s","name":"%s","version":"%s",%s"reason":"heavy: administratively blocked"}' \
    "$registry" "$name" "$version" "${artifact:+\"artifact\":\"$artifact\",}")
  curl -fsS -X POST "$HEAVY_BASE/api/v1/admin/packages/block" \
    -H "Authorization: Bearer $ADMIN_TOKEN" -H "Content-Type: application/json" \
    -d "$body" >"$HEAVY_WORK/block.json" \
    || { cat "$HEAVY_WORK/block.json" >&2; heavy_fail "the block request failed"; }
}
heavy_unblock() {
  local registry="$1" name="$2" version="$3" artifact="${4:-}"
  local body
  body=$(printf '{"registry":"%s","name":"%s","version":"%s"%s}' \
    "$registry" "$name" "$version" "${artifact:+,\"artifact\":\"$artifact\"}")
  curl -fsS -X POST "$HEAVY_BASE/api/v1/admin/packages/unblock" \
    -H "Authorization: Bearer $ADMIN_TOKEN" -H "Content-Type: application/json" \
    -d "$body" >"$HEAVY_WORK/unblock.json" \
    || { cat "$HEAVY_WORK/unblock.json" >&2; heavy_fail "the unblock request failed"; }
}

# heavy_wire <fixed-string> [explanation] — the line must be in the transcript.
heavy_wire() {
  local needle="$1" explanation="${2:-}"
  grep -qF -- "$needle" "$HEAVY_LOG" \
    || heavy_fail "${explanation:-no request matching \"$needle\" was observed}"
}

# heavy_wire_not <fixed-string> [explanation]
heavy_wire_not() {
  local needle="$1" explanation="${2:-}"
  grep -qF -- "$needle" "$HEAVY_LOG" \
    && heavy_fail "${explanation:-unexpected request \"$needle\" was observed}"
  return 0
}

# heavy_wire_seen_after <mark> <fixed-string> — the predicate
# `heavy_wire_after` is built on: true when the line appears after a
# `heavy_mark`. Call it directly when the failure needs more than a message —
# dumping the client's own log alongside it, say.
heavy_wire_seen_after() {
  local label="$1" needle="$2"
  awk -v mark="### $label" -v needle="$needle" '
    index($0, mark) == 1 { seen = 1; next }
    seen && index($0, needle) { found = 1 }
    END { exit found ? 0 : 1 }' "$HEAVY_LOG"
}

# heavy_wire_after <mark> <fixed-string> [explanation] — the line must appear
# after a `heavy_mark`. The transcript accumulates across the whole run, so an
# unscoped assertion can be satisfied by an earlier phase's request; that is the
# "green for the wrong reason" failure this suite exists to avoid.
#
# It waits: the tap writes a line once it has relayed the whole body
# (`http_tap.py`, in a `finally`), and a client holding the full
# `Content-Length` can return before that — a 17 MB helm archive lost the race
# on CI with the line in the transcript a moment later. A positive assertion
# polls for up to `HEAVY_WIRE_WAIT` seconds (default 5); the predicate itself
# and `heavy_wire_not` stay immediate.
heavy_wire_after() {
  local label="$1" needle="$2" explanation="${3:-}"
  heavy_wire_wait heavy_wire_seen_after "$label" "$needle" \
    || heavy_fail "${explanation:-no request matching \"$needle\" after mark \"$label\"}"
}

# heavy_wire_wait <command...> — run the predicate until it holds or
# `HEAVY_WIRE_WAIT` seconds pass; its status is the last run's.
heavy_wire_wait() {
  local tries=$(( ${HEAVY_WIRE_WAIT:-5} * 10 ))
  while (( tries-- > 0 )); do
    "$@" && return 0
    sleep 0.1
  done
  "$@"
}

heavy_wire_re_seen_after() {
  local label="$1" re="$2"
  awk -v mark="### $label" -v re="$re" '
    index($0, mark) == 1 { seen = 1; next }
    seen && $0 ~ re { found = 1 }
    END { exit found ? 0 : 1 }' "$HEAVY_LOG"
}

# heavy_wire_re_after <mark> <regex> [explanation] — like heavy_wire_after
# with a regex, for the lines that carry headers after the status: the
# assertion is about the verdict on the answer, not only the status. The
# tarball path is the one this server writes into the packument
# (`{name}/{version}/tarball`), not npm's own `{name}/-/{name}-{v}.tgz`.
#
# **Write a literal metacharacter as a character class, never as `\x`.** The
# regex reaches awk through `-v`, which runs its own escape processing before
# the ERE engine ever sees it: gawk turns `\?` into a bare `?` (warning:
# "escape sequence `\?' treated as plain `?'") and the ERE then reads it as a
# quantifier, so the assertion matches nothing and passes for the wrong reason
# on the negative arms. mawk leaves `\?` alone — which is exactly why this
# reads as green on a developer's machine and fails only on CI. `[?]` survives
# both layers unchanged. Measured on the airgap suite's `releases?per_page=100`.
heavy_wire_re_after() {
  local label="$1" re="$2" explanation="${3:-}"
  heavy_wire_wait heavy_wire_re_seen_after "$label" "$re" \
    || heavy_fail "${explanation:-no request matching /$re/ after mark \"$label\"}"
}
heavy_wire_count_after() {  # mark, regex → count on stdout
  local label="$1" re="$2"
  awk -v mark="### $label" -v re="$re" '
    index($0, mark) == 1 { seen = 1; next }
    seen && $0 ~ re { n++ }
    END { print n + 0 }' "$HEAVY_LOG"
}

# heavy_done <banner> — stop the server first, so the coverage profiles are
# flushed before the caller runs `cargo llvm-cov report`, then print the
# transcript and the banner CI greps for.
heavy_done() {
  local banner="$1"
  heavy_log "Stopping the server"
  heavy_stop_server
  heavy_log "Wire transcript"
  cat "$HEAVY_LOG"
  heavy_log "$banner"
}

# heavy_container_engine — set CW_ENGINE to the container engine's argv prefix.
#
# podman first, because that is what this repository's other container-using
# tasks call (`task coverage`, `task test:pg-*`); docker second, because that is
# what a GitHub runner is certain to have. Either works: the callers use only
# `pull` and `run --rm --network host -e`, which both spell identically.
#
# Here rather than in one suite because two now need it: `closed_world.sh` runs
# dnf and pacman in their own distribution's image, and `authz.sh`'s `live:rpm`
# target runs dnf in the same one.
#
# `info` rather than `--version`: a docker CLI with no reachable daemon is on
# PATH and answers a version, and the failure would then land three lines later
# as an unreadable pull error.
heavy_container_engine() {
  local candidate
  CW_ENGINE=()
  for candidate in podman docker; do
    if command -v "$candidate" >/dev/null 2>&1 && "$candidate" info >/dev/null 2>&1; then
      CW_ENGINE=("$candidate")
      heavy_log "container engine: $candidate"
      return 0
    fi
  done
  heavy_fail "no working podman or docker — this phase's client only exists inside its own distribution's image"
}

# heavy_need <binary> <what-provides-it> — a missing client is a failed run, not
# a skipped one. A heavy test that skips itself when its client is absent
# reports success for having done nothing, which is the one outcome worse than
# red (see `REAL_PROXY_REQUIRE` in Taskfile.yml).
heavy_need() {
  local bin="$1" provided_by="$2"
  command -v "$bin" >/dev/null 2>&1 \
    || heavy_fail "$bin not found on PATH — install it ($provided_by) before running this suite"
}

# heavy_retry <attempts> <what> <command…> — run the command, retrying with a
# linear backoff, and return its last status.
#
# **For a third party's transient failure, and nothing else.** An upstream 5xx
# or a rate limit is not what any suite in this tree is measuring, and it is not
# a defect in this server — but it fails a phase in the same red as one, and
# then somebody reads a wire transcript for an hour. Measured on 2026-09-17,
# two of three consecutive requests to open-vsx.org answered `503` and the third
# answered `200`; Central answered `429` to the CI runner's shared IP on the
# same afternoon.
#
# **Never wrap an assertion about this server in it.** A retry there does not
# remove a flake, it removes the bug the suite exists to find: the second run
# passes and nobody looks at the first. If a claim about this server is not
# reproducible, the claim or the server is wrong.
heavy_retry() {
  local attempts="$1" what="$2"
  shift 2
  local n
  for (( n = 1; n <= attempts; n++ )); do
    "$@" && return 0
    [[ $n -lt $attempts ]] || break
    heavy_log "$what failed (attempt $n/$attempts) — retrying in $((n * 10))s"
    sleep $((n * 10))
  done
  return 1
}

# heavy_runner_for <binary> <mise-spec>... — set HEAVY_RUNNER to the prefix
# that runs <binary>: empty when it works on PATH, `mise x <spec>... --` when
# only a directory-scoped mise toolchain has it. Several specs when the tool
# needs a second one to run at all (Maven needs a JDK).
#
# `command -v` is not the test. mise installs shims: the binary is on PATH and
# exits non-zero with "No version is set for shim" because no version is pinned
# for this directory. Probe by *running* it.
heavy_runner_for() {
  local bin="$1"
  shift
  HEAVY_RUNNER=()
  if "$bin" --version >/dev/null 2>&1; then
    return 0
  fi
  if command -v mise >/dev/null 2>&1 && mise x "$@" -- "$bin" --version >/dev/null 2>&1; then
    HEAVY_RUNNER=(mise x "$@" --)
    return 0
  fi
  heavy_fail "no working $bin (and no mise toolchain for $*)"
}

# heavy_cached_dir <name> <url> [format] — download and unpack once into
# HEAVY_CACHE, echo the directory. `format` (tar.gz | tar.bz2 | zip) overrides
# the guess from the URL, which several of these downloads need: the URL that
# serves micromamba names a version, not an extension.
heavy_cached_dir() {
  local name="$1" url="$2" format="${3:-}"
  local dest="$HEAVY_CACHE/$name"
  if [[ -z "$format" ]]; then
    case "$url" in
      *.tar.gz|*.tgz) format="tar.gz" ;;
      *.tar.bz2)      format="tar.bz2" ;;
      *.zip)          format="zip" ;;
      *) heavy_fail "heavy_cached_dir: cannot guess the format of $url — pass one" ;;
    esac
  fi
  if [[ ! -d "$dest" ]]; then
    heavy_log "Downloading $name" >&2
    rm -rf "$dest.tmp" "$dest.archive"
    mkdir -p "$dest.tmp"
    # To a file, not `curl | tar`: the pipe reported tar's status, and a 503
    # from micro.mamba.pm left an empty directory cached under the final name,
    # failing every later run on that cache too.
    heavy_retry 3 "the $name download" curl -fsSL "$url" -o "$dest.archive" >&2 \
      || heavy_fail "heavy_cached_dir: could not download $url"
    case "$format" in
      tar.gz)  tar -xzf "$dest.archive" -C "$dest.tmp" ;;
      tar.bz2) tar -xjf "$dest.archive" -C "$dest.tmp" ;;
      zip)     unzip -q "$dest.archive" -d "$dest.tmp" ;;
      *)       heavy_fail "heavy_cached_dir: unknown format '$format'" ;;
    esac || heavy_fail "heavy_cached_dir: could not unpack $name from $url"
    rm -f "$dest.archive"
    mv "$dest.tmp" "$dest"
  fi
  echo "$dest"
}

# heavy_cli <token> <args...> — `batlehub-cli` built from this tree, against the
# tap, as <token>, with a HOME of its own so no profile or config of the
# machine's leaks in (RFC 0040 §6.P: the CLI is a client under test). Output
# goes to HEAVY_CLI_OUT and the exit code to HEAVY_CLI_CODE; a non-zero code is
# a result, not a failure, since several cases assert one.
heavy_cli() {
  local token="$1"
  shift
  if [[ -z "${HEAVY_CLI:-}" ]]; then
    heavy_log "Building batlehub-cli" >&2
    cargo build -p batlehub-cli >"$HEAVY_WORK/cli-build.log" 2>&1 \
      || { cat "$HEAVY_WORK/cli-build.log" >&2; heavy_fail "batlehub-cli did not build"; }
    HEAVY_CLI="$HEAVY_ROOT/target/debug/batlehub-cli"
  fi
  HEAVY_CLI_OUT="$HEAVY_WORK/cli.out"
  mkdir -p "$HEAVY_WORK/cli-home"
  HEAVY_CLI_CODE=0
  HOME="$HEAVY_WORK/cli-home" XDG_CONFIG_HOME="$HEAVY_WORK/cli-home/.config" \
    BATLEHUB_SERVER="${HEAVY_CLI_SERVER:-$HEAVY_TAP_BASE}" BATLEHUB_TOKEN="$token" \
    "$HEAVY_CLI" "$@" >"$HEAVY_CLI_OUT" 2>&1 </dev/null || HEAVY_CLI_CODE=$?
}

# heavy_devfile_client — set HEAVY_DEVFILE_CLIENT to the `registry-library`
# CLI (the library `odo` and the IDE plugins embed), built once per commit into
# HEAVY_CACHE. Here because two suites drive it: `devfile.sh` and
# `closed_world.sh`'s devfile phase (RFC 0035 §6.9).
#
# Not `go install …@commit`: the module carries a `replace` to a sibling
# directory of the same repository, which `go install` refuses. So the whole
# repository tarball is unpacked, and built where the replace resolves.
#
# A variable rather than a printed path, for `heavy_runner_for`'s reason:
# `heavy_fail` inside a `$(…)` ends the subshell only.
heavy_devfile_client() {
  local commit="${HEAVY_DEVFILE_CLIENT_COMMIT:-f299e1e13e9eb6f1e18cf199c31ee797284336dc}" src
  heavy_need go "the Go toolchain (mise)"
  HEAVY_DEVFILE_CLIENT="$HEAVY_CACHE/registry-library-$commit"
  [[ -x "$HEAVY_DEVFILE_CLIENT" ]] && return 0
  src="$(heavy_cached_dir "registry-support-$commit" \
    "https://codeload.github.com/devfile/registry-support/tar.gz/$commit" tar.gz)"
  heavy_log "Building registry-library at $commit"
  (cd "$src"/registry-support-*/registry-library \
    && GOFLAGS=-mod=mod go build -o "$HEAVY_DEVFILE_CLIENT.tmp" .) \
    || heavy_fail "registry-library did not build at $commit"
  mv "$HEAVY_DEVFILE_CLIENT.tmp" "$HEAVY_DEVFILE_CLIENT"
}

# ── The [[flag_sources]] push credential (RFC 0002 §4.3) ─────────────────────
#
# A SOC signs `X-Hub-Signature-256: sha256=<hex>` with the source's secret,
# over `"{timestamp}.{X}"`, and sends the timestamp (unix seconds) as
# `X-BatleHub-Timestamp`; the server refuses one more than 300 s from its clock,
# so a captured push or revoke cannot be replayed. X is the raw body for a
# `POST`; a `DELETE` has none, so X is the canonical string below instead — which binds the proof to the one flag it lifts, where
# signing the empty string made any observed revoke signature a standing key to
# lift every flag the source had ever pushed, a `hard_block` on live malware
# included.
#
# These live here, and not in the one suite that uses them, because the server
# and this file are two implementations of one wire contract and the endpoint
# cannot tell you when they disagree: an unknown source and a bad signature
# both answer `404 unknown flag source`, deliberately, so a revoke signed the
# old way reads as a source that is missing from a config it is plainly in.
# `crates/web/tests/flag_revoke_canonical.rs` holds these two definitions to
# `revoke_canonical` in `crates/web/src/handlers/flags.rs`, in `cargo test`,
# where a heavy suite would not have said so until CI ran it.

# heavy_flag_revoke_canonical <source> <external_id> — the bytes a DELETE signs.
heavy_flag_revoke_canonical() {
  local source="$1" external_id="$2"
  printf 'DELETE\n/api/v1/flags/%s/%s' "$source" "$external_id"
}

# heavy_flag_sign <secret> <timestamp> <body> — the signature header value for
# a request sent with `X-BatleHub-Timestamp: <timestamp>`.
heavy_flag_sign() {
  local secret="$1" timestamp="$2" body="$3"
  python3 -c 'import hashlib, hmac, sys; print("sha256=" + hmac.new(sys.argv[1].encode(), (sys.argv[2] + "." + sys.argv[3]).encode(), hashlib.sha256).hexdigest())' "$secret" "$timestamp" "$body"
}

# heavy_flag_sign_revoke <secret> <timestamp> <source> <external_id> — the
# signature header value for a revoke of that one flag.
heavy_flag_sign_revoke() {
  local secret="$1" timestamp="$2" source="$3" external_id="$4"
  heavy_flag_sign "$secret" "$timestamp" "$(heavy_flag_revoke_canonical "$source" "$external_id")"
}
