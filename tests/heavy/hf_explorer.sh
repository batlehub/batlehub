#!/usr/bin/env bash
# Heavy RFC 0058 phase 4 suite: the Explorer's Hugging Face columns, read in a
# real browser off the built console, against a real BatleHub proxying
# huggingface.co.
#
# `openai-community/gpt2` is read through the instance at two commits — `main`
# and an older one by its SHA — by `curl` on `resolve`, as a client's file read
# would. The console's package page must then show one row per commit, each
# with its short SHA, the ref that resolved to it (`main (branch)` on main's
# row only), the licence (`mit`, from the model card) and `not gated`, and
# `1 file, <size> cached`. The page and the API are one origin, served by the
# same process from `static_dir`, as deployed.
#
# Ports: 8240 (server), 8241 (tap). Needs the network for huggingface.co.
# Environment knobs: DATABASE_URL (required), CDP_URL (default:
# http://127.0.0.1:9222 if it answers), CHROME_BIN, HEAVY_HF_EXPLORER_SHOTS
# (where the screenshot goes; default the run's work dir), COVERAGE.

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"
heavy_init hf_explorer 8240 8241
heavy_need python3 "python3"
heavy_need node "nodejs"
heavy_need curl "curl"

REG="hf-$HEAVY_RUN"
NAME="openai-community/gpt2"
# Two commits of gpt2's history, both of whose model cards say `license: mit`.
OLD="e7da7f221d5bf496a48136c0cd264e630fe9fcc8"
USER_TOKEN="heavy-user-token"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SHOTS="${HEAVY_HF_EXPLORER_SHOTS:-$HEAVY_WORK/shots}"
mkdir -p "$SHOTS"

[[ -d "$REPO/ui/node_modules/puppeteer-core" ]] \
  || heavy_fail "ui/node_modules/puppeteer-core is missing — run 'pnpm install --frozen-lockfile' in ui/"
BROWSER_ARGS=()
if [[ -n "${CDP_URL:-}" ]]; then
  curl -sf "$CDP_URL/json/version" >/dev/null || heavy_fail "CDP_URL=$CDP_URL does not answer /json/version"
  BROWSER_ARGS=(--cdp "$CDP_URL")
elif curl -sf http://127.0.0.1:9222/json/version >/dev/null 2>&1; then
  BROWSER_ARGS=(--cdp http://127.0.0.1:9222)
else
  CHROME="${CHROME_BIN:-}"
  for c in google-chrome google-chrome-stable chromium chromium-browser; do
    [[ -n "$CHROME" ]] && break
    command -v "$c" >/dev/null 2>&1 && CHROME="$(command -v "$c")"
  done
  [[ -n "$CHROME" ]] || heavy_fail "no browser: set CDP_URL to a running Chrome or CHROME_BIN to a binary"
  BROWSER_ARGS=(--chrome "$CHROME")
fi

# An empty API base, stated: an absent one would inherit the repo's `.env`.
heavy_log "Building the console with an empty API base (same origin as the API)"
( cd "$REPO/ui" && pnpm run generate && VITE_API_BASE_URL="" pnpm run build ) >"$HEAVY_WORK/ui-build.log" 2>&1 \
  || { tail -30 "$HEAVY_WORK/ui-build.log" >&2; heavy_fail "the console did not build"; }
export PROXY_CACHE__SERVER__STATIC_DIR="$REPO/ui/dist"

heavy_start_server tests/heavy/config.hf-explorer.toml
heavy_start_tap

# ── Two commits read through the instance ────────────────────────────────────
MAIN="$(curl -fsS "$HEAVY_TAP_BASE/proxy/$REG/api/models/$NAME/revision/main" \
  | python3 -c 'import json, sys; print(json.load(sys.stdin)["sha"])')" \
  || heavy_fail "the instance did not resolve $NAME's main"
[[ "$MAIN" != "$OLD" ]] || heavy_fail "main is $OLD: pick another older commit"
heavy_mark seed
for rev in main "$OLD"; do
  curl -fsS -o "$HEAVY_WORK/config-$rev.json" "$HEAVY_TAP_BASE/proxy/$REG/$NAME/resolve/$rev/config.json" \
    || heavy_fail "config.json at $rev was not served"
done
heavy_wire_re_after seed "GET /proxy/$REG/$NAME/resolve/$OLD/config[.]json -> 200" "the old commit's file was not served"
heavy_log "seeded $NAME at main ($MAIN) and $OLD"

# ── The page, in a real browser ──────────────────────────────────────────────
heavy_mark explorer
node tests/heavy/hf_explorer.mjs --base "$HEAVY_TAP_BASE" --registry "$REG" --name "$NAME" --rows 2 \
  --token "$USER_TOKEN" --shots "$SHOTS" "${BROWSER_ARGS[@]}" >"$HEAVY_WORK/explorer.jsonl" 2>"$HEAVY_WORK/explorer.err" \
  || { cat "$HEAVY_WORK/explorer.jsonl" "$HEAVY_WORK/explorer.err" >&2; heavy_fail "the Explorer driver failed"; }
cat "$HEAVY_WORK/explorer.jsonl"
if ! python3 - "$HEAVY_WORK/explorer.jsonl" "$MAIN" "$OLD" <<'PY'
import json, re, sys
doc = json.loads(open(sys.argv[1]).read().splitlines()[-1])
main, old = sys.argv[2], sys.argv[3]
rows = {r["full"]: r for r in doc["rows"]}
assert set(rows) == {main, old}, ("one row per commit read", list(rows))
for sha, r in rows.items():
    assert r["sha"] == sha[:7], ("the short SHA", r)
    assert r["facts"] == "mit · not gated", ("licence and gated", r)
    assert re.fullmatch(r"1 file, [0-9.]+ ?[kK]?B cached", r["cached"] or ""), ("cached files and size", r)
assert "main (branch)" in (rows[main]["refs"] or ""), ("main's ref on its commit", rows[main])
assert not rows[old]["refs"], ("no ref on the old commit", rows[old])
assert not doc["errors"], doc["errors"]
print("EXPLORER-ROWS-OK", json.dumps(doc["rows"]))
PY
then
  # What the console read, beside what it drew.
  curl -sS -H "Authorization: Bearer $ADMIN_TOKEN" \
    "$HEAVY_TAP_BASE/api/v1/explore/packages/$REG/${NAME//\//%2F}?per_page=25&prereleases=hide" >&2
  heavy_fail "the Explorer's Hugging Face columns are not what the instance served"
fi
[[ -s "$SHOTS/hf-explorer.png" ]] || heavy_fail "no screenshot at $SHOTS/hf-explorer.png"
heavy_log "screenshot: $SHOTS/hf-explorer.png"

heavy_done HF-EXPLORER-HEAVY-OK
