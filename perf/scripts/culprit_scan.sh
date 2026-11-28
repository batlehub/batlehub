#!/usr/bin/env bash
# culprit_scan.sh — after a soak, what culprit-sql finds in the database the
# load just exercised: the scan's findings, `lint-sql` on the migrations this
# branch changes, and the comment section rendered from both.
#
# Report-only (docs/contributing/security-scanning.md § The scale): it always
# exits 0 and writes perf/results/culprit.md. A step that could not run says so
# in that section, so a scan that never happened never reads as a clean one.
#
# Why after the soak and not on every pull request: `lint-sql`'s blocking-DDL
# checks are weighed against the snapshot's table sizes and recorded workload,
# and on an empty CI schema they report nothing (measured 2026-11-28: a plain
# CREATE INDEX on local_packages passed, only a DROP COLUMN was caught).
#
# Requires: DATABASE_URL (the soak's), CULPRIT_LOGIN_URL (a pg_monitor login,
# password in CULPRIT_PGPASSWORD), CULPRIT_VERSION, CULPRIT_SHA256, git, curl,
# python3. Optional: CULPRIT_BASE (the ref the changed migrations are diffed
# against; default origin/main).
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="$ROOT/perf/results"
mkdir -p "$OUT"
FINDINGS="$OUT/culprit-findings.json"
TOP="$OUT/culprit-top.json"
LINT="$OUT/culprit-lint.json"
BIN="$(mktemp -d)/culprit"
# culprit keeps its connections and reports under $HOME: a throwaway one, so
# nothing it writes outlives the run or lands in the workspace.
HOME="$(mktemp -d)"
export HOME

log() { printf '\n==> culprit: %s\n' "$*"; }
render() {
  local lint_args=()
  [[ -n "${1:-}" ]] && lint_args=(--lint "$1")
  python3 -I "$ROOT/.github/scripts/culprit_report.py" \
    --findings "$FINDINGS" --baseline "$ROOT/perf/culprit-baseline.txt" \
    --top "$TOP" "${lint_args[@]}" > "$OUT/culprit.md"
  cat "$OUT/culprit.md"
  [[ -n "${GITHUB_STEP_SUMMARY:-}" ]] && cat "$OUT/culprit.md" >> "$GITHUB_STEP_SUMMARY"
  exit 0
}

# Pinned and checked, like k6: the release is a binary from a young project
# (first release 2026-10), so a digest, not a tag, decides what runs.
url="https://github.com/culpritsql/culprit-sql-studio/releases/download/v${CULPRIT_VERSION}/culprit-cli-linux-x86_64"
if ! curl -fsSL --proto '=https' --proto-redir '=https' -o "$BIN" "$url"; then
  log "download failed: $url"; render
fi
if ! echo "${CULPRIT_SHA256}  $BIN" | sha256sum -c --quiet -; then
  log "checksum mismatch for v${CULPRIT_VERSION}; not running it"; rm -f "$BIN"; render
fi
chmod +x "$BIN"
"$BIN" --version

# Read-only by construction: the login holds pg_monitor and nothing else, so
# whatever culprit decides to run, it cannot write.
"$BIN" conn add soak --env local --url "$CULPRIT_LOGIN_URL" \
  --password-env CULPRIT_PGPASSWORD --format text || { log "connection refused"; render; }
"$BIN" doctor soak --format text || true
"$BIN" scan soak --format text || log "scan exited non-zero"
"$BIN" findings soak --json > "$FINDINGS" || log "no findings document"
# Findings name a statement by id only; `top` carries its SQL.
"$BIN" top soak --json > "$TOP" || log "no top-statements document"

# The migrations this branch adds or edits, against the post-soak snapshot.
base="${CULPRIT_BASE:-origin/main}"
if ! git -C "$ROOT" rev-parse --verify --quiet "$base^{commit}" >/dev/null; then
  log "base $base is not in this checkout; changed migrations not linted"; render /dev/null
fi
mapfile -t changed < <(git -C "$ROOT" diff --name-only --diff-filter=AM "$base" HEAD \
  -- 'crates/adapters/migrations/*.sql' 2>/dev/null)
if (( ${#changed[@]} == 0 )); then
  log "no migration changed against $base"; render
fi
files=()
for f in "${changed[@]}"; do files+=(--file "$ROOT/$f"); done
log "lint-sql on ${changed[*]}"
"$BIN" lint-sql soak "${files[@]}" --json > "$LINT" || log "lint-sql exited non-zero"
render "$LINT"
