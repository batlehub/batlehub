#!/usr/bin/env bash
# Database statements per request on the critical paths, against a budget.
#
# A real server on a real Postgres, with sqlx logging every statement it runs
# (`sqlx::query=debug`); db_calls.py drives one request at a time and counts
# what landed in the log in between. The budget (db_calls.budget.json) is what
# the last `--update` measured, so a change that adds a query to a hot path
# fails here with the statement named, and one that removes a query says so.
#
#   DATABASE_URL=… bash tests/heavy/db_calls.sh            # check the budget
#   DATABASE_URL=… bash tests/heavy/db_calls.sh --update   # rewrite it
#
# uv provides psycopg, which mints the PAT the token-auth scenarios present.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
heavy_init db-calls 8122 8132

export DB_CALLS_MOCK_PORT="${DB_CALLS_MOCK_PORT:-8142}"
python3 tests/heavy/db_calls.py mock "$DB_CALLS_MOCK_PORT" &
HEAVY_EXTRA_PIDS+=($!)

# RFC 0056: the git arm's forge, one repository with 20 tagged commits, so a
# per-tag query on the advertisement shows up as 20 statements, not one.
export DB_CALLS_GIT_PORT="${DB_CALLS_GIT_PORT:-8162}"
fgit() {  # <dir> <args...> — git with nothing of the user's configuration (no signing)
  local dir="$1"
  shift
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
    git -C "$dir" -c user.name=heavy -c user.email=heavy@example.test "$@"
}
GW="$HEAVY_WORK/git"
mkdir -p "$GW/forge/acme"
fgit . init -q --bare -b main "$GW/forge/acme/widget.git"
fgit . init -q -b main "$GW/src"
for i in $(seq 1 20); do
  echo "$i" > "$GW/src/n"
  fgit "$GW/src" add -A && fgit "$GW/src" commit -q -m "c$i" && fgit "$GW/src" tag -a "v1.0.$i" -m "v1.0.$i"
done
fgit "$GW/src" push -q --follow-tags "$GW/forge/acme/widget.git" main
export DB_CALLS_GIT_HEAD="$(fgit "$GW/src" rev-parse HEAD)"
heavy_self_signed localhost >/dev/null
export DB_CALLS_GIT_CA="$HEAVY_WORK/tls-pki/ca.pem"
python3 tests/heavy/git_fixtures.py forge "$HEAVY_LOG" "$DB_CALLS_GIT_PORT" \
  "$HEAVY_WORK/tls-cert.pem" "$HEAVY_WORK/tls-key.pem" "$GW/forge" >"$GW/forge.err" 2>&1 &
HEAVY_EXTRA_PIDS+=($!)

# Every statement, and nothing else at debug: the count is read from this log.
# The request span is INFO: without it enabled, no statement carries its
# request_id and a handler's own queries cannot be told from the workers'.
export RUST_LOG="warn,sqlx::query=debug,batlehub::server_factory=info" NO_COLOR=1
heavy_start_server tests/heavy/config.db-calls.toml

uv run --quiet --with "psycopg[binary]" python3 tests/heavy/db_calls.py run \
  "$HEAVY_BASE" "$HEAVY_WORK/server.log" tests/heavy/db_calls.budget.json "$@"
# The scan worker's idle cost: the same server with the worker embedded and no
# traffic at all. Measured on its own because the requests above run without
# it — its polls would land in their windows.
heavy_stop_server
# The restart truncates server.log; keep the requests' half for HEAVY_KEEP_WORK.
mv "$HEAVY_WORK/server.log" "$HEAVY_WORK/server.requests.log"
sed 's/^roles = \["proxy"\]$/roles = ["proxy", "worker"]/' \
  tests/heavy/config.db-calls.toml > "$HEAVY_WORK/config.worker.toml"
grep -q '"worker"' "$HEAVY_WORK/config.worker.toml" \
  || heavy_fail "config.db-calls.toml no longer has the roles line this rewrites"
heavy_start_server "$HEAVY_WORK/config.worker.toml"
python3 tests/heavy/db_calls.py idle "$HEAVY_WORK/server.log"
heavy_log DB-CALLS-OK
