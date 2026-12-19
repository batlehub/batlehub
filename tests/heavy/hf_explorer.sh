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
# Case 38 (§14 q61) then watches a Xet file's integrity check from the same
# console: the mock Hub of `perf/mock-upstream` serves `soak-hf/xet` (a file
# of HEAVY_HF_EXPLORER_XET_BYTES, 4 GiB, so the pass checkpoints its progress
# 16 times) and one reconstruction asked by `curl` starts its file pass. While
# it runs, the commit's row shows `verifying` with a progress that grows
# between two reloads, the catalogue row the same badge, and the integrity
# tab lists the file; the row then shows `verified`. `soak-hf/xet-badoid`
# (case 35's file: the right Xet hash, a wrong lfs.oid) is read on a registry
# of its own, and the tab lists it `sha256_mismatch` once its audit ends.
#
# Ports: 8240 (server), 8241 (tap), 8242 (the mock Hub). Needs the network for
# huggingface.co.
# Environment knobs: DATABASE_URL (required), HEAVY_HF_EXPLORER_XET_BYTES, CDP_URL (default:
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

# ── The mock Hub (case 38), before the server reads its URL ─────────────────
MOCK_PORT=8242
XET_BYTES="${HEAVY_HF_EXPLORER_XET_BYTES:-4294967296}"
export HEAVY_HF_UPSTREAM="http://127.0.0.1:$MOCK_PORT"
heavy_log "Building the mock Hub (perf/mock-upstream, release)"
cargo build --release --manifest-path "$REPO/perf/mock-upstream/Cargo.toml" >"$HEAVY_WORK/mock-build.log" 2>&1 \
  || { cat "$HEAVY_WORK/mock-build.log" >&2; heavy_fail "the mock upstream did not build"; }
! curl -s -o /dev/null "$HEAVY_HF_UPSTREAM/health" \
  || heavy_fail "port $MOCK_PORT already answers: a mock from an earlier run is still up"
"$REPO/perf/mock-upstream/target/release/mock-upstream" --port "$MOCK_PORT" \
  --hf-big-bytes 1048576 --hf-xet-bytes "$XET_BYTES" --hf-xet-hp-bytes 1048576 \
  >"$HEAVY_WORK/mock.log" 2>&1 &
MOCK_PID=$!
HEAVY_EXTRA_PIDS+=("$MOCK_PID")
# It hashes the file before it binds.
for i in $(seq 1 600); do
  curl -sf -o /dev/null "$HEAVY_HF_UPSTREAM/health" && break
  kill -0 "$MOCK_PID" 2>/dev/null || { cat "$HEAVY_WORK/mock.log" >&2; heavy_fail "the mock exited"; }
  sleep 1
  [[ "$i" == 600 ]] && heavy_fail "the mock did not answer /health within 10 minutes"
done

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

# ── Case 38: the integrity check, watched from the console ──────────────────
XREG="hfx-$HEAVY_RUN"
OREG="hfxo-$HEAVY_RUN"
XREPO="soak-hf/xet"
OREPO="soak-hf/xet-badoid"
# start_pass <registry> <repo> — the commit's row, then the file's pass,
# started by one whole-file reconstruction: no client needed to run it.
start_pass() {
  local reg="$1" repo="$2" sha tok hash
  sha="$(curl -fsS "$HEAVY_TAP_BASE/proxy/$reg/api/models/$repo/revision/main" \
    | python3 -c 'import json, sys; print(json.load(sys.stdin)["sha"])')" \
    || heavy_fail "case 38: the instance did not resolve $repo's main"
  curl -fsS -o /dev/null "$HEAVY_TAP_BASE/proxy/$reg/$repo/resolve/$sha/config.json" \
    || heavy_fail "case 38: $repo's config.json was not served"
  hash="$(curl -fsS "$HEAVY_HF_UPSTREAM/api/models/$repo/tree/main" \
    | python3 -c 'import json, sys; print(next(e["xetHash"] for e in json.load(sys.stdin) if e["path"] == "model.safetensors"))')"
  tok="$(curl -fsS "$HEAVY_TAP_BASE/proxy/$reg/api/models/$repo/xet-read-token/$sha" \
    | python3 -c 'import json, sys; print(json.load(sys.stdin)["accessToken"])')" \
    || heavy_fail "case 38: no CAS token for $repo"
  curl -fsS -o /dev/null -H "Authorization: Bearer $tok" \
    "$HEAVY_TAP_BASE/proxy/$reg/_xet/v2/reconstructions/$hash" \
    || heavy_fail "case 38: $repo's reconstruction was refused"
}
heavy_mark case38
start_pass "$OREG" "$OREPO"
start_pass "$XREG" "$XREPO"
node tests/heavy/hf_integrity.mjs --base "$HEAVY_TAP_BASE" --registry "$XREG" --name "$XREPO" \
  --bad "$OREPO" --token "$ADMIN_TOKEN" --shots "$SHOTS" "${BROWSER_ARGS[@]}" \
  >"$HEAVY_WORK/integrity.jsonl" 2>"$HEAVY_WORK/integrity.err" \
  || { cat "$HEAVY_WORK/integrity.jsonl" "$HEAVY_WORK/integrity.err" >&2; heavy_fail "case 38: the integrity driver failed"; }
if ! python3 - "$HEAVY_WORK/integrity.jsonl" "$OREPO" <<'PY'
import json, re, sys
doc = json.loads(open(sys.argv[1]).read().splitlines()[-1])
bad = sys.argv[2]
seen = doc["versions"]
verifying = [v for v in seen if v["state"] == "verifying"]
assert verifying, ("the row never showed verifying", seen)
pct = [int(re.search(r"(\d+) %", v["text"]).group(1)) for v in verifying]
assert pct == sorted(pct) and pct[-1] > pct[0], ("a progress that grows between two reads", pct)
assert seen[-1]["state"] == "verified", ("the row ends verified", seen[-1])
assert doc["catalogue"] and doc["catalogue"]["state"] in ("verifying", "auditing"), ("the catalogue row's badge", doc["catalogue"])
running = doc["tabRunning"] or []
assert any("soak-hf/xet · model.safetensors" in r["text"] and r["state"] in ("verifying", "auditing") for r in running), ("the tab lists the running file", running)
assert any(bad in r["text"] and r["state"] == "sha256_mismatch" for r in doc["tabEnd"]), ("the tab lists the audit failure", doc["tabEnd"])
assert not doc["errors"], doc["errors"]
print("CASE-38-OK", json.dumps({"progress": pct, "states": [v["state"] for v in seen]}))
PY
then
  curl -sS -H "Authorization: Bearer $ADMIN_TOKEN" "$HEAVY_TAP_BASE/api/v1/admin/integrity" >&2
  heavy_fail "case 38: the console did not show the integrity check as the instance ran it"
fi

heavy_done HF-EXPLORER-HEAVY-OK
