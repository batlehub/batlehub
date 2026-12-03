#!/usr/bin/env bash
# BatleHub's own build, fetched through a BatleHub proxy, once per gate level.
#
# For each level (perf/scripts/gate_levels.py says what each one turns on) a
# fresh server, database and storage proxy the real crates.io and npmjs, then:
#   cold  a client with empty caches fetches every crate of Cargo.lock
#         (`cargo fetch --locked`) and every package of ui/pnpm-lock.yaml
#         (`pnpm install --frozen-lockfile`): the proxy fetches from upstream;
#   warm  a second empty client fetches the same: the proxy serves its cache.
# The build itself (`cargo build --release` of the server, ui's `pnpm build`)
# runs offline from a fetched client: it does not touch the proxy, so it runs
# once (BUILD_COMPILE=once) unless asked per level (each) or not at all (never).
# Then the load phase: BUILD_PARALLEL cold clients at once against one fresh
# server at BUILD_LOAD_LEVEL.
#
# A refused fetch is retried every BUILD_RETRY_SECS until BUILD_HOLD_TIMEOUT:
# the `block` level holds every version until osv has answered, and the time
# that takes is what it measures. With BUILD_PREFETCH=1 (the default) every
# cold fetch is preceded by `batlehub-cli check --queue-scans` on Cargo.lock and
# ui/pnpm-lock.yaml, so the scans of every pin are queued up front: `cargo
# fetch` stops at its first refusal and otherwise meets the holds 2–3 crates
# per attempt. Its time is the `prefetch` row of runs.jsonl; BUILD_PREFETCH=0
# measures the hold without it.
#
#   DATABASE_URL=postgresql://… bash perf/scripts/build_through.sh
#
# Knobs: BUILD_LEVELS (none min medium high max block block-pm; "" for the load only), BUILD_PARALLEL (4),
# BUILD_LOAD_LEVEL (max), BUILD_COMPILE (once), BUILD_HOLD_TIMEOUT (3600),
# BUILD_RETRY_SECS (15), BUILD_PREFETCH (1), BUILD_OUT (perf/results/build-through), BUILD_POSTMORTEM
# (block-pm's binary; default the one on PATH, through mise when it is a shim).
# block-pm needs bwrap able to create a user namespace, as the worker does.
# Per run, packages.json: every version's downloads, verdict and findings, read
# by build_through_packages.py into which packages did not come down and why.
# Needs psql, cargo and pnpm on PATH; reaches crates.io, npmjs and api.osv.dev.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

[[ -n "${DATABASE_URL:-}" ]] || { echo "ERROR: DATABASE_URL is required" >&2; exit 1; }
for tool in psql cargo pnpm; do
  command -v "$tool" >/dev/null || { echo "ERROR: $tool is not on PATH" >&2; exit 1; }
done

OUT="${BUILD_OUT:-perf/results/build-through}"
LEVELS="${BUILD_LEVELS-none min medium high max block block-pm}"
PARALLEL="${BUILD_PARALLEL:-4}"
LOAD_LEVEL="${BUILD_LOAD_LEVEL:-max}"
COMPILE="${BUILD_COMPILE:-once}"
HOLD_TIMEOUT="${BUILD_HOLD_TIMEOUT:-3600}"
RETRY_SECS="${BUILD_RETRY_SECS:-15}"
PREFETCH="${BUILD_PREFETCH:-1}"
PORT=8190
BASE="http://127.0.0.1:$PORT"
CONFIG=perf/config.build-through.toml
CLK_TCK="$(getconf CLK_TCK)"
WORK="$(mktemp -d)"
RUNS="$OUT/runs.jsonl"
SERVER_PID=""
DATABASES=()
if [[ " $LEVELS " == *" block-pm "* ]]; then
  BUILD_POSTMORTEM="${BUILD_POSTMORTEM:-$(mise which postmortem 2>/dev/null || command -v postmortem || true)}"
  [[ -x "$BUILD_POSTMORTEM" ]] || { echo "ERROR: block-pm needs postmortem (BUILD_POSTMORTEM)" >&2; exit 1; }
  export BUILD_POSTMORTEM
fi

log() { printf '\n==> %s\n' "$*"; }
now() { echo "$EPOCHREALTIME"; }
since() {
  local start="$1"
  python3 -I -c 'import sys; print(f"{float(sys.argv[2]) - float(sys.argv[1]):.1f}")' "$start" "$(now)"
}

cleanup() {
  [[ -n "$SERVER_PID" ]] && kill "$SERVER_PID" 2>/dev/null || true
  for db in "${DATABASES[@]}"; do
    psql -q "$DATABASE_URL" -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" >/dev/null 2>&1 || true
  done
  rm -rf "$WORK"
  return 0
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# fresh_db <name> — a new, empty database; its URL in DB_URL. Not called in
# `$(…)`: the subshell would keep the DATABASES entry cleanup reads.
fresh_db() {
  local db="bt_${1//-/_}_$$" # a level name may carry a dash; an identifier may not
  DATABASES+=("$db")
  psql -q "$DATABASE_URL" -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" -c "CREATE DATABASE $db" >/dev/null
  DB_URL="$(python3 -I -c 'import sys, urllib.parse as u; p = u.urlsplit(sys.argv[1]); print(u.urlunsplit(p._replace(path="/" + sys.argv[2])))' \
    "$DATABASE_URL" "$db")"
}

# server_cpu — the server's user+system CPU so far, in seconds.
server_cpu() {
  awk -v t="$CLK_TCK" '{ printf "%.1f", ($14 + $15) / t }' "/proc/$SERVER_PID/stat"
}

# server_rss_peak — the server's peak resident set so far, in MiB.
server_rss_peak() {
  awk '/^VmHWM/ { printf "%.0f", $2 / 1024 }' "/proc/$SERVER_PID/status"
}

# start_server <run> <level>
start_server() {
  local run="$1" level="$2"
  python3 -I perf/scripts/gate_levels.py layer "$level" "$CONFIG" >"$OUT/$run/layer.toml"
  rm -rf "$WORK/storage-$run"
  mkdir -p "$WORK/storage-$run"
  fresh_db "$run"
  DATABASE_URL="$DB_URL" PROXY_CACHE__SERVER__PORT="$PORT" \
    PROXY_CACHE__STORAGE__PATH="$WORK/storage-$run" \
    "$WORK/batlehub" --config "$CONFIG" --config "$OUT/$run/layer.toml" \
    >"$OUT/$run/server.log" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 120); do
    curl -sf -o /dev/null "$BASE/healthz" && return 0
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 0.5
  done
  tail -40 "$OUT/$run/server.log" >&2
  echo "ERROR: the server did not come up for $run" >&2
  exit 1
}

stop_server() {
  local run="$1"
  curl -sf "$BASE/metrics" >"$OUT/$run/metrics.txt" || true
  kill "$SERVER_PID"
  wait "$SERVER_PID" 2>/dev/null || true
  SERVER_PID=""
}

# dump_packages <run> <split-epoch> <phase-before> <phase-after> — what the
# run's database says about every version: each download allowed or refused
# (and why), per phase; the verdicts, their findings, what was cached. Read
# after stop_server: the shutdown flushes the buffered access events.
dump_packages() {
  local run="$1" split="$2" before="$3" after="$4"
  psql -qAt "$DB_URL" >"$OUT/$run/packages.json" <<SQL
SELECT json_build_object(
  'access', (SELECT coalesce(json_agg(a), '[]') FROM (
    SELECT registry, package_name AS name, package_version AS version, outcome, reason_code,
           CASE WHEN created_at < to_timestamp($split) THEN '$before' ELSE '$after' END AS phase,
           count(*) AS n, min(created_at) AS first_at, max(created_at) AS last_at
    FROM access_events WHERE action = 'download' GROUP BY 1, 2, 3, 4, 5, 6) a),
  'verdicts', (SELECT coalesce(json_agg(v), '[]') FROM (
    SELECT registry, package_name AS name, version, state, reason_codes, evaluated_at
    FROM artifact_verdicts) v),
  'findings', (SELECT coalesce(json_agg(f), '[]') FROM (
    SELECT registry, package_name AS name, version, scanner, code, severity, summary
    FROM artifact_findings) f),
  'cached', (SELECT coalesce(json_agg(c), '[]') FROM (
    SELECT registry, package_name AS name, version FROM artifact_cache_meta) c));
SQL
}

# new_client <dir> — empty cargo and pnpm caches pointed at the proxy, and a
# copy of ui/ as committed.
new_client() {
  local dir="$1"
  mkdir -p "$dir/cargo" "$dir/pnpm"
  cat >"$dir/cargo/config.toml" <<EOF
[source.crates-io]
replace-with = "batlehub"

[source.batlehub]
registry = "sparse+$BASE/proxy/crates/registry/"
EOF
  printf 'registry=%s/proxy/npm/\n' "$BASE" >"$dir/npmrc"
  git archive HEAD ui | tar -x -C "$dir"
}

# retrying <log> <cmd...> — run until it succeeds or HOLD_TIMEOUT passes;
# prints the attempt count, returns the last status.
retrying() {
  local logf="$1" start attempts=0
  shift
  start="$(now)"
  while :; do
    attempts=$((attempts + 1))
    if "$@" >>"$logf" 2>&1; then
      echo "$attempts"
      return 0
    fi
    if python3 -I -c 'import sys; sys.exit(float(sys.argv[1]) - float(sys.argv[2]) < float(sys.argv[3]))' \
      "$(now)" "$start" "$HOLD_TIMEOUT"; then
      echo "$attempts"
      return 1
    fi
    sleep "$RETRY_SECS"
  done
}

cargo_fetch() {
  CARGO_HOME="$1/cargo" CARGO_TERM_COLOR=never CARGO_NET_RETRY=2 \
    cargo fetch --locked --manifest-path "$SRC/Cargo.toml"
}

pnpm_install() {
  local dir="$1"
  (cd "$dir/ui" && npm_config_userconfig="$dir/npmrc" pnpm install --frozen-lockfile \
    --ignore-scripts --store-dir "$dir/pnpm/store" --config.cache-dir="$dir/pnpm/cache")
}

# prefetch <run> <level> — queue the scans of every pin of both lockfiles
# (anonymous may read both registries; the admin token lists them for the
# CLI), appended to runs.jsonl. Its exit is the check's: recorded, not fatal.
prefetch() {
  [[ "$PREFETCH" == 1 ]] || return 0
  local run="$1" level="$2" t code=0
  t="$(now)"
  (cd "$SRC" && BATLEHUB_SERVER="$BASE" BATLEHUB_TOKEN=perf-admin-token \
    "$WORK/batlehub-cli" check --queue-scans --lock Cargo.lock --lock ui/pnpm-lock.yaml) \
    >>"$OUT/$run/prefetch.log" 2>&1 || code=$?
  printf '{"run":"%s","level":"%s","phase":"prefetch","prefetch_s":%s,"exit":%s}\n' \
    "$run" "$level" "$(since "$t")" "$code" >>"$RUNS"
}

# fetch <run> <level> <phase> <client-dir> — one client's cargo then pnpm
# fetch, appended to runs.jsonl.
fetch() {
  local run="$1" level="$2" phase="$3" dir="$4" t ca pa cs ps status=ok logf
  logf="$OUT/$run/$phase-${dir##*/}.log"
  t="$(now)"
  ca="$(retrying "$logf" cargo_fetch "$dir")" || status=cargo-failed
  cs="$(since "$t")"
  t="$(now)"
  pa="$(retrying "$logf" pnpm_install "$dir")" || { [[ "$status" == ok ]] && status=pnpm-failed || status=cargo+pnpm-failed; }
  ps="$(since "$t")"
  printf '{"run":"%s","level":"%s","phase":"%s","client":"%s","status":"%s","cargo_s":%s,"cargo_attempts":%s,"pnpm_s":%s,"pnpm_attempts":%s,"cargo_mib":%s,"pnpm_mib":%s}\n' \
    "$run" "$level" "$phase" "$(basename "$dir")" "$status" "$cs" "$ca" "$ps" "$pa" \
    "$(du -sm "$dir/cargo" | cut -f1)" "$(du -sm "$dir/pnpm" | cut -f1)" >>"$RUNS"
  [[ "$status" == ok ]]
}

# server_row <run> <level> <phase> <cpu-before> <wall-start>
server_row() {
  local run="$1" level="$2" phase="$3" cpu_before="$4" wall_start="$5"
  printf '{"run":"%s","level":"%s","phase":"%s","server_cpu_s":%s,"server_rss_peak_mib":%s,"wall_s":%s}\n' \
    "$run" "$level" "$phase" \
    "$(python3 -I -c 'import sys; print(round(float(sys.argv[2]) - float(sys.argv[1]), 1))' "$cpu_before" "$(server_cpu)")" \
    "$(server_rss_peak)" "$(since "$wall_start")" >>"$RUNS"
}

# stamp — prefix each line with the seconds since it started: a step that
# prints nothing shows as the gap before the next line.
stamp() {
  local t0="${EPOCHREALTIME/./}" d line
  while IFS= read -r line; do
    d=$((${EPOCHREALTIME/./} - t0))
    printf '%5d.%d %s\n' $((d / 1000000)) $((d / 100000 % 10)) "$line"
  done
}

# compile <run> <client-dir> — the offline build, from a fetched client.
compile() {
  local run="$1" dir="$2" t
  t="$(now)"
  (cd "$SRC" && CARGO_HOME="$dir/cargo" CARGO_TARGET_DIR="$WORK/target" \
    cargo build --release --locked --offline -p batlehub-server) >"$OUT/$run/compile.log" 2>&1 || return 1
  local cargo_s ui_s
  cargo_s="$(since "$t")"
  t="$(now)"
  (cd "$dir/ui" && pnpm run generate && pnpm run build) 2>&1 | stamp >>"$OUT/$run/compile.log" || return 1
  ui_s="$(since "$t")"
  printf '{"run":"%s","phase":"compile","cargo_build_s":%s,"ui_build_s":%s}\n' "$run" "$cargo_s" "$ui_s" >>"$RUNS"
}

rm -rf "$OUT"
mkdir -p "$OUT"
log "Building the server under test and its CLI (release)"
cargo build --release -p batlehub-server -p batlehub-cli >"$OUT/server-build.log" 2>&1 \
  || { tail -40 "$OUT/server-build.log" >&2; echo "ERROR: the server did not build" >&2; exit 1; }
# A copy: a disk cleanup of target/ during a multi-hour run took the load phase.
cp target/release/batlehub target/release/batlehub-cli "$WORK/"
SRC="$WORK/src"
mkdir -p "$SRC"
git archive HEAD | tar -x -C "$SRC"

failed=0
compiled=no
for level in $LEVELS; do
  run="$level"
  mkdir -p "$OUT/$run"
  log "gate level $level"
  start_server "$run" "$level"
  for phase in cold warm; do
    new_client "$WORK/$run-$phase"
    cpu="$(server_cpu)"
    t="$(now)"
    [[ "$phase" == cold ]] && prefetch "$run" "$level"
    [[ "$phase" == warm ]] && warm_at="$t"
    fetch "$run" "$level" "$phase" "$WORK/$run-$phase" || failed=1
    server_row "$run" "$level" "$phase" "$cpu" "$t"
  done
  stop_server "$run"
  dump_packages "$run" "$warm_at" cold warm
  # Served is not scanned: an Unsupported answer releases a version too, and
  # only the duration histogram's outcome="ok" counts a scan that ran.
  if [[ "$level" == block-pm ]]; then
    pm_ok="$(awk '/^batlehub_scan_job_duration_seconds_count\{/ && /scanner="postmortem"/ && /outcome="ok"/ {n += $NF} END {print n + 0}' "$OUT/$run/metrics.txt")"
    log "postmortem: $pm_ok scans completed"
    (( pm_ok > 0 )) || { echo "ERROR: $run: postmortem completed no scan" >&2; failed=1; }
  fi
  if [[ "$COMPILE" == each || ("$COMPILE" == once && "$compiled" == no) ]]; then
    log "offline build from the $level warm client"
    compile "$run" "$WORK/$run-warm" || failed=1
    compiled=yes
  fi
  rm -rf "$WORK/$run-cold" "$WORK/$run-warm" "$WORK/storage-$run"
done

if (( PARALLEL > 1 )); then
  run="load"
  mkdir -p "$OUT/$run"
  log "load: $PARALLEL cold clients at once, gate level $LOAD_LEVEL"
  start_server "$run" "$LOAD_LEVEL"
  cpu="$(server_cpu)"
  t="$(now)"
  prefetch "$run" "$LOAD_LEVEL"
  pids=()
  for i in $(seq 1 "$PARALLEL"); do
    new_client "$WORK/load-$i"
    fetch "$run" "$LOAD_LEVEL" load "$WORK/load-$i" &
    pids+=($!)
  done
  for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
  server_row "$run" "$LOAD_LEVEL" load "$cpu" "$t"
  stop_server "$run"
  dump_packages "$run" 0 load load
fi

{
  python3 -I perf/scripts/build_through_report.py "$RUNS"
  python3 -I perf/scripts/build_through_packages.py "$OUT" Cargo.lock ui/pnpm-lock.yaml
} | tee "$OUT/build-through.md"
exit "$failed"
