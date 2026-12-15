#!/usr/bin/env bash
# Heavy Hugging Face Hub suite (RFC 0058 §6.8): large files through a proxy
# registry (cases 11–13), the Xet read side (cases 20–27), publishing to a `local` one (cases 14–17, 19, 28,
# 29, 33; their text is in the `local` half below), and who owns a name on a
# `hybrid` one (case 18, in the `hybrid` half).
#
# The real `huggingface_hub` client against a `huggingface` registry whose
# upstream is the mock Hub of `perf/mock-upstream` — because no runner pulls
# 46 GiB — serving `soak-hf/big/model.safetensors` the way `huggingface.co`
# and its CDN serve a large file: `resolve` is a `302` to a signed URL that
# expires, and the CDN answers `Range`/`If-Range`, resets a full-body answer
# once at half, and counts what it was asked (`GET /_mock/stats`).
#
#   11. One `hf_hub_download` of the file succeeds with the tree's `lfs.oid`
#       as its SHA-256 though the CDN cut the fill at half: the mock saw one
#       full GET and exactly one ranged GET, `Range: bytes=<offset>-` with
#       `If-Range` equal to the first ETag, no request on an expired URL, and
#       `batlehub_upstream_resumes_total{outcome="resumed"}` moved by one.
#       The peak `batlehub_memory_allocated_bytes` stays under the baseline
#       plus the transfer budget (permits × 8 MiB), whatever the file size.
#   12. The same file on a fresh registry, two clients started 5 s apart: one
#       upstream body transfer (plus the resume), both complete with the right
#       SHA-256. During the fill, `bytes=0-1023` is answered only once the fill
#       is verified, and `bytes=N-` (N inside what is already staged) starts at
#       once. Resume from the client side is `curl -C` through the tap — the
#       tap has no fault injection, so this substitutes for §13's "tap cut
#       mid-body": a 206 from a mid-file offset that completes the file.
#   13. A registry whose `max_artifact_size_bytes` is one byte under the file:
#       the client fails, nothing is cached (no `batlehub_cached_bytes_total`,
#       a second request is again refused rather than hit), and no staging
#       file or directory is left in the storage.
#
# Run via `task test:huggingface-heavy` or directly. Environment knobs:
# DATABASE_URL (required), HEAVY_PORT (8230), HEAVY_TAP_PORT (8231),
# HEAVY_HF_MOCK_PORT (8232), HEAVY_HF_BIG_BYTES (6 GiB — the mock hashes it at
# startup, ~6 s/GiB; a local run can use less), HEAVY_HF_XET_BYTES (300 MiB,
# the Xet file of cases 20–27), HEAVY_HF_URL_TTL_SECS (60),
# HEAVY_HF_C33_FILES (1100, case 33's file count), COVERAGE. Network: PyPI
# only, for the client's own wheels.

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

heavy_init huggingface 8230 8231
# `large` (cases 11–13, the mock Hub), `xet` (cases 20–27, the mock Hub's CAS),
# `local` (cases 14–17, 19, 28, 29, 33, no upstream) and `hybrid` (case 18,
# the mock Hub):
# `bash tests/heavy/huggingface.sh local` runs one part.
HF_PARTS="${*:-large xet local hybrid}"
want() { [[ " $HF_PARTS " == *" $1 "* ]]; }
heavy_need uv "uv (https://docs.astral.sh/uv/)"
heavy_need python3 "python3"
heavy_need sha256sum "coreutils"

HF_HUB_VERSION="${HEAVY_HF_HUB:-2.7.0}"
HF_XET_VERSION="${HEAVY_HF_XET:-1.8.2}"
BIG_BYTES="${HEAVY_HF_BIG_BYTES:-6442450944}"
URL_TTL="${HEAVY_HF_URL_TTL_SECS:-60}"
XET_BYTES="${HEAVY_HF_XET_BYTES:-314572800}"
MOCK_PORT="${HEAVY_HF_MOCK_PORT:-8232}"
CUT_AT=$((BIG_BYTES / 2))
MIB=$((1024 * 1024))
REPO="soak-hf/big"
FILE="model.safetensors"

export HEAVY_HF_UPSTREAM="http://127.0.0.1:$MOCK_PORT"
export HEAVY_HF_CAP_BYTES=$((BIG_BYTES - 1))
BIG_REG="hf-big-$HEAVY_RUN"
JOIN_REG="hf-join-$HEAVY_RUN"
CAP_REG="hf-cap-$HEAVY_RUN"

# ── The mock Hub ──────────────────────────────────────────────────────────────
if want large || want xet || want hybrid; then
  heavy_log "Building the mock Hub (perf/mock-upstream, release)"
  cargo build --release --manifest-path perf/mock-upstream/Cargo.toml >"$HEAVY_WORK/mock-build.log" 2>&1 \
    || { cat "$HEAVY_WORK/mock-build.log" >&2; heavy_fail "the mock upstream did not build"; }
  ! curl -s -o /dev/null "$HEAVY_HF_UPSTREAM/health" \
    || heavy_fail "port $MOCK_PORT already answers: a mock from an earlier run is still up"
  heavy_log "Starting the mock Hub: $BIG_BYTES bytes, URL TTL ${URL_TTL}s, reset at $CUT_AT"
  perf/mock-upstream/target/release/mock-upstream --port "$MOCK_PORT" \
    --hf-big-bytes "$BIG_BYTES" --hf-url-ttl-secs "$URL_TTL" \
    --hf-reset-after-bytes "$CUT_AT" --hf-xet-bytes "$XET_BYTES" >"$HEAVY_WORK/mock.log" 2>&1 &
  MOCK_PID=$!
  HEAVY_EXTRA_PIDS+=("$MOCK_PID")
  # It hashes the whole file before it binds: ~6 s/GiB in release.
  for i in $(seq 1 600); do
    curl -sf -o /dev/null "$HEAVY_HF_UPSTREAM/health" && break
    kill -0 "$MOCK_PID" 2>/dev/null || { cat "$HEAVY_WORK/mock.log" >&2; heavy_fail "the mock exited"; }
    sleep 1
    [[ "$i" == 600 ]] && heavy_fail "the mock did not answer /health within 10 minutes"
  done
  heavy_log "$(grep 'hf big file' "$HEAVY_WORK/mock.log")"
fi

# ── The client ────────────────────────────────────────────────────────────────
VENV="$HEAVY_WORK/hf-venv"
PY="$VENV/bin/python"
heavy_log "Installing huggingface_hub==$HF_HUB_VERSION and hf_xet==$HF_XET_VERSION"
uv venv --quiet "$VENV" >"$HEAVY_WORK/venv.log" 2>&1 \
  && uv pip install --quiet --python "$PY" \
    "huggingface_hub==$HF_HUB_VERSION" "hf_xet==$HF_XET_VERSION" "psycopg[binary]==3.3.6" >>"$HEAVY_WORK/venv.log" 2>&1 \
  || { cat "$HEAVY_WORK/venv.log" >&2; heavy_fail "installing the client failed"; }

heavy_start_server tests/heavy/config.huggingface.toml
# Case 26 reads each request's wall time off the tap.
export TAP_LOG_MS=1
# Case 29 replays a commit body byte for byte.
export TAP_SAVE_BODY_DIR="$HEAVY_WORK/bodies" TAP_SAVE_BODY_RE="/commit/"
mkdir -p "$TAP_SAVE_BODY_DIR"
heavy_start_tap
grep -q "huggingface.anonymous-upstream" "$HEAVY_WORK/server.log" \
  || heavy_fail "no huggingface.anonymous-upstream warning for an upstream without a token"

# hf_download <registry> <home> <out> — one `hf_hub_download` of the big file
# through the tap, its own cache; prints the blob's path on success.
hf_download() {
  local reg="$1" home="$HEAVY_WORK/$2" out="$3"
  env -u HF_TOKEN HF_ENDPOINT="$HEAVY_TAP_BASE/proxy/$reg" HF_HOME="$home" \
    HF_HUB_CACHE="$home/hub" XDG_CACHE_HOME="$home/xdg" \
    HF_HUB_DISABLE_IMPLICIT_TOKEN=1 HF_HUB_DISABLE_TELEMETRY=1 \
    HF_HUB_DOWNLOAD_TIMEOUT="${HF_TIMEOUT:-60}" HF_HUB_ETAG_TIMEOUT=60 \
    "$PY" -c 'import os, sys
from huggingface_hub import hf_hub_download
print("HF-PATH", os.path.realpath(hf_hub_download(sys.argv[1], sys.argv[2])))' \
    "$REPO" "$FILE" >"$out" 2>&1
}
hf_path() { awk '/^HF-PATH /{print $2}' "$1"; }

# metric <name> <label-fragment>... — the sum of a counter/gauge's samples
# whose labels contain every fragment.
metric() {
  local name="$1" body
  shift
  body="$(curl -fsS "$HEAVY_BASE/metrics")"
  awk -v name="$name" -v frags="$*" '
    BEGIN { n = split(frags, f, " ") }
    index($0, name) == 1 && (substr($0, length(name) + 1, 1) == "{" || substr($0, length(name) + 1, 1) == " ") {
      for (i = 1; i <= n; i++) if (!index($0, f[i])) next
      s += $NF
    }
    END { printf "%.0f\n", s + 0 }' <<<"$body"
}

mock_stats() { curl -fsS "$HEAVY_HF_UPSTREAM/_mock/stats"; }
mock_reset() { curl -fsS -X POST -o /dev/null "$HEAVY_HF_UPSTREAM/_mock/stats/reset"; }
# jq-less field read: mock_field <json> <python expression over `s`>
mock_field() { "$PY" -c 'import json, sys; s = json.loads(sys.argv[1]); print(eval(sys.argv[2]))' "$1" "$2"; }

if want large; then
  # The tree entry's `lfs.oid`, through the instance: what the file must hash to.
  OID="$(curl -fsS "$HEAVY_BASE/proxy/$BIG_REG/api/models/$REPO/tree/main" \
    | "$PY" -c 'import json, sys; print(next(e["lfs"]["oid"] for e in json.load(sys.stdin) if e["path"] == sys.argv[1]))' "$FILE")" \
    || heavy_fail "the tree of $REPO did not name $FILE's lfs.oid"
  heavy_log "lfs.oid of $REPO/$FILE: $OID"

  # check_blob <path> <who> — the downloaded file hashes to the tree's oid; the
  # file is then deleted, since a 6 GiB copy per client is disk the runner lacks.
  check_blob() {
    local path="$1" who="$2" got
    [[ -f "$path" ]] || heavy_fail "$who: no downloaded file at '$path'"
    [[ "$(stat -c %s "$path")" == "$BIG_BYTES" ]] \
      || heavy_fail "$who: the file is $(stat -c %s "$path") bytes, the tree says $BIG_BYTES"
    got="$(sha256sum "$path" | cut -d' ' -f1)"
    [[ "$got" == "$OID" ]] || heavy_fail "$who: sha256 $got, lfs.oid $OID"
    heavy_log "$who: $BIG_BYTES bytes, sha256 = lfs.oid"
  }

  # ── Case 11: one download across a CDN reset ──────────────────────────────────
  heavy_mark case11
  mock_reset
  # The log is coloured: strip the escapes before reading `permits=<n>`.
  PERMITS="$(sed 's/\x1b\[[0-9;]*m//g' "$HEAVY_WORK/server.log" | grep -o 'transfer budget.*permits=[0-9]*' | head -1 | sed 's/.*permits=//')" || true
  [[ -n "$PERMITS" ]] || heavy_fail "the server did not log its transfer budget"
  BUDGET=$((PERMITS * 8 * MIB))
  # The allocator gauge is refreshed every 5 s; one full refresh before the baseline.
  sleep 6
  BASELINE="$(metric batlehub_memory_allocated_bytes)"
  [[ "$BASELINE" -gt 0 ]] || heavy_fail "batlehub_memory_allocated_bytes is not exported (jemalloc stats off?)"
  resumed0="$(metric batlehub_upstream_resumes_total "registry=\"$BIG_REG\"" 'outcome="resumed"')"
  ( while :; do metric batlehub_memory_allocated_bytes >>"$HEAVY_WORK/mem.samples" 2>/dev/null || true; sleep 1; done ) &
  SAMPLER=$!
  HEAVY_EXTRA_PIDS+=("$SAMPLER")
  heavy_log "case 11: hf_hub_download $REPO $FILE ($BIG_BYTES B), reset at $CUT_AT, URL TTL ${URL_TTL}s"
  t0=$EPOCHREALTIME
  hf_download "$BIG_REG" c11 "$HEAVY_WORK/c11.out" \
    || { tail -40 "$HEAVY_WORK/c11.out" >&2; heavy_fail "case 11: hf_hub_download failed across the CDN reset"; }
  t11=$("$PY" -c "print(f'{$EPOCHREALTIME - $t0:.1f}')")
  # Two more refreshes of the gauge, so a peak at the end of the fill is sampled.
  sleep 11
  kill "$SAMPLER" 2>/dev/null || true
  check_blob "$(hf_path "$HEAVY_WORK/c11.out")" "case 11 (${t11}s)"
  rm -rf "$HEAVY_WORK/c11"

  stats="$(mock_stats)"
  heavy_log "mock stats after case 11: $stats"
  [[ "$(mock_field "$stats" 's["reset_fired"]')" == True ]] || heavy_fail "case 11: the mock never cut the CDN body"
  [[ "$(mock_field "$stats" 's["cdn"]["full"]')" == 1 ]] \
    || heavy_fail "case 11: the CDN served $(mock_field "$stats" 's["cdn"]["full"]') full bodies, not 1"
  [[ "$(mock_field "$stats" 's["cdn"]["ranged"]')" == 1 ]] \
    || heavy_fail "case 11: the CDN was asked $(mock_field "$stats" 's["cdn"]["ranged"]') ranged GETs, not exactly 1"
  [[ "$(mock_field "$stats" 's["cdn"]["forbidden"]')" == 0 ]] \
    || heavy_fail "case 11: a CDN request arrived on an expired signed URL"
  range="$(mock_field "$stats" 's["cdn"]["last_ranged"][0]["range"]')"
  if_range="$(mock_field "$stats" 's["cdn"]["last_ranged"][0]["if_range"]')"
  offset="${range#bytes=}"
  offset="${offset%-}"
  [[ "$range" =~ ^bytes=[0-9]+-$ && "$offset" -gt 0 && "$offset" -le "$CUT_AT" ]] \
    || heavy_fail "case 11: the resume asked '$range', not bytes=<offset>- with 0 < offset <= $CUT_AT"
  [[ "$if_range" == "\"$OID\"" ]] \
    || heavy_fail "case 11: the resume's If-Range is '$if_range', not the first ETag \"$OID\""
  # A resume re-resolves (a fresh signed URL): two GETs on resolve.
  [[ "$(mock_field "$stats" 's["resolve"]["get"]')" == 2 ]] \
    || heavy_fail "case 11: resolve was asked $(mock_field "$stats" 's["resolve"]["get"]') times, not 2 (first leg + resume)"
  resumed=$(( $(metric batlehub_upstream_resumes_total "registry=\"$BIG_REG\"" 'outcome="resumed"') - resumed0 ))
  [[ "$resumed" == 1 ]] || heavy_fail "case 11: batlehub_upstream_resumes_total{outcome=\"resumed\"} moved by $resumed, not 1"
  PEAK="$(sort -n "$HEAVY_WORK/mem.samples" | tail -1)"
  heavy_log "case 11: Range '$range', If-Range $if_range; allocated baseline $((BASELINE / MIB)) MiB, peak $((PEAK / MIB)) MiB, budget $PERMITS permits = $((BUDGET / MIB)) MiB"
  [[ "$PEAK" -lt $((BASELINE + BUDGET)) ]] \
    || heavy_fail "case 11: peak allocated $((PEAK / MIB)) MiB is over baseline + budget $(((BASELINE + BUDGET) / MIB)) MiB"
  heavy_wire_re_after case11 "GET /proxy/$BIG_REG/$REPO/resolve/main/$FILE -> 200 [(]${BIG_BYTES}B[)]" \
    "case 11: the client's GET was not one whole 200 through the tap"

  # ── Case 12: two clients and two ranges on one fill ───────────────────────────
  # A fresh registry is not a fresh fill: a cached file is content-addressed
  # (`blob/<sha256>`) and the next registry asking for the same `lfs.oid` is
  # linked to it without an upstream request (`link_content`). Delete the blob
  # so case 12 fills again; case 11's registry is not read after this.
  find "$HEAVY_STORAGE" -path "*blob/$OID*" -type f -delete
  heavy_mark case12
  mock_reset
  resumed0="$(metric batlehub_upstream_resumes_total "registry=\"$JOIN_REG\"" 'outcome="resumed"')"
  cached0="$(metric batlehub_cached_bytes_total "registry=\"$JOIN_REG\"")"
  URL="$HEAVY_TAP_BASE/proxy/$JOIN_REG/$REPO/resolve/main/$FILE"
  # The moment the fill is verified: `batlehub_cached_bytes_total` is counted
  # once the last segment is sealed, before promotion (cache.rs).
  ( while [[ "$(metric batlehub_cached_bytes_total "registry=\"$JOIN_REG\"")" == "$cached0" ]]; do sleep 0.2; done
    echo "$EPOCHREALTIME" >"$HEAVY_WORK/verified.at" ) &
  PID_V=$!
  HEAVY_EXTRA_PIDS+=("$PID_V")

  heavy_log "case 12: client A"
  tA=$EPOCHREALTIME
  ( rc=0; hf_download "$JOIN_REG" c12a "$HEAVY_WORK/c12a.out" || rc=$?; echo "$rc" >"$HEAVY_WORK/c12a.rc" ) &
  PID_A=$!
  # The fill's staging file, and how much of it is written.
  staged=0
  for _ in $(seq 1 600); do
    staged="$(find "$HEAVY_STORAGE" -path '*staging__*' -type f -printf '%s\n' 2>/dev/null | sort -n | tail -1)"
    [[ "${staged:-0}" -ge $((32 * MIB)) ]] && break
    sleep 0.1
  done
  [[ "${staged:-0}" -ge $((32 * MIB)) ]] || heavy_fail "case 12: no staged fill of 32 MiB appeared within 60 s"
  [[ -e "$HEAVY_WORK/verified.at" ]] && heavy_fail "case 12: the fill was verified before the ranges could be asked; raise HEAVY_HF_BIG_BYTES"
  N=$((staged / 2))
  tR=$EPOCHREALTIME
  heavy_log "case 12: $staged B staged; bytes=0-1023 and bytes=$N- during the fill"
  ( curl -sS -r 0-1023 -o "$HEAVY_WORK/closed.bin" -w '%{http_code}\n' "$URL" >"$HEAVY_WORK/closed.out" 2>&1 || true
    echo "$EPOCHREALTIME" >"$HEAVY_WORK/closed.at" ) &
  PID_C=$!
  ( curl -sS -r "$N-" -o /dev/null -w '%{http_code} %{time_starttransfer} %{size_download}\n' "$URL" \
      >"$HEAVY_WORK/open.out" 2>&1 || true ) &
  PID_O=$!
  # Client B, 5 s after A.
  sleep "$("$PY" -c "print(max(0.0, 5 - ($EPOCHREALTIME - $tA)))")"
  heavy_log "case 12: client B"
  hf_download "$JOIN_REG" c12b "$HEAVY_WORK/c12b.out" \
    || { tail -40 "$HEAVY_WORK/c12b.out" >&2; heavy_fail "case 12: client B failed"; }
  wait "$PID_A" "$PID_C" "$PID_O" "$PID_V" || true
  [[ "$(cat "$HEAVY_WORK/c12a.rc")" == 0 ]] \
    || { tail -40 "$HEAVY_WORK/c12a.out" >&2; heavy_fail "case 12: client A failed"; }
  check_blob "$(hf_path "$HEAVY_WORK/c12a.out")" "case 12, client A"
  # Keep A's first 1 KiB for the range checks below, then drop the rest.
  A_HEAD="$HEAVY_WORK/a.head"
  head -c 1024 "$(hf_path "$HEAVY_WORK/c12a.out")" >"$A_HEAD"
  rm -rf "$HEAVY_WORK/c12a"
  check_blob "$(hf_path "$HEAVY_WORK/c12b.out")" "case 12, client B"
  rm -rf "$HEAVY_WORK/c12b"

  tV="$(cat "$HEAVY_WORK/verified.at")"
  tC="$(cat "$HEAVY_WORK/closed.at")"
  read -r o_code o_ttfb o_size <"$HEAVY_WORK/open.out" || true
  [[ "$(cat "$HEAVY_WORK/closed.out")" == 206 ]] || heavy_fail "case 12: bytes=0-1023 answered $(cat "$HEAVY_WORK/closed.out")"
  cmp -s "$HEAVY_WORK/closed.bin" "$A_HEAD" || heavy_fail "case 12: bytes=0-1023 are not the file's first 1024 bytes"
  [[ "$o_code" == 206 && "$o_size" == $((BIG_BYTES - N)) ]] \
    || heavy_fail "case 12: bytes=$N- answered '$o_code' with $o_size bytes, not 206 with $((BIG_BYTES - N))"
  "$PY" - "$tR" "$tC" "$tV" "$o_ttfb" <<'PY' || heavy_fail "case 12: the ranges did not wait/join as §5.3 L3 says (above)"
import sys
asked, closed, verified, ttfb = map(float, sys.argv[1:])
fill_left = verified - asked
print(f"  fill left when asked {fill_left:.1f}s; bytes=0-1023 answered {closed - verified:+.2f}s from Verified; bytes=N- first byte after {ttfb:.3f}s")
# The verified time is polled every 0.2 s, so it is at most ~0.5 s late.
ok = closed >= verified - 0.5 and fill_left > 2 and ttfb < min(1.0, fill_left / 4)
sys.exit(0 if ok else 1)
PY
  stats="$(mock_stats)"
  heavy_log "mock stats after case 12: $stats"
  resumed=$(( $(metric batlehub_upstream_resumes_total "registry=\"$JOIN_REG\"" 'outcome="resumed"') - resumed0 ))
  [[ "$(mock_field "$stats" 's["cdn"]["full"]')" == 1 ]] \
    || heavy_fail "case 12: $(mock_field "$stats" 's["cdn"]["full"]') full upstream bodies for two clients and two ranges, not 1"
  [[ "$(mock_field "$stats" 's["cdn"]["ranged"]')" == "$resumed" && "$resumed" -le 1 ]] \
    || heavy_fail "case 12: $(mock_field "$stats" 's["cdn"]["ranged"]') ranged upstream GETs for $resumed resume(s): a client range reached upstream"
  heavy_wire_re_after case12 "GET /proxy/$JOIN_REG/$REPO/resolve/main/$FILE -> 206 [(]1024B[)] [|] Range: bytes=0-1023" \
    "case 12: the closed range is not a 206 of 1024 B on the wire"

  # Resume from the client side: A's first half, then `curl -C -` for the rest.
  heavy_log "case 12: curl -C from byte $CUT_AT through the tap"
  part="$HEAVY_WORK/resume.part"
  curl -sS -r "0-$((CUT_AT - 1))" -o "$part" "$URL" || heavy_fail "case 12: the first half did not download"
  code="$(curl -sS -C - -o "$part" -w '%{http_code}' "$URL")" || heavy_fail "case 12: curl -C failed"
  [[ "$code" == 206 ]] || heavy_fail "case 12: curl -C was answered $code, not 206"
  heavy_wire_re_after case12 "-> 206 [(]$((BIG_BYTES - CUT_AT))B[)] [|] Range: bytes=$CUT_AT-" \
    "case 12: no 206 from byte $CUT_AT on the wire"
  check_blob "$part" "case 12, curl -C"
  rm -f "$part"

  # ── Case 13: one byte over the cap ────────────────────────────────────────────
  heavy_mark case13
  mock_reset
  cached0="$(metric batlehub_cached_bytes_total "registry=\"$CAP_REG\"")"
  hits0="$(metric batlehub_artifact_cache_hits_total "registry=\"$CAP_REG\"")"
  heavy_log "case 13: max_artifact_size_bytes = $HEAVY_HF_CAP_BYTES, file $BIG_BYTES"
  # The tree gives the file's size before any byte moves, so the instance
  # refuses it at once: the client's `HEAD` is a `403` naming the limit, and
  # nothing of the file is fetched upstream.
  hf_download "$CAP_REG" c13 "$HEAVY_WORK/c13.out" \
    && heavy_fail "case 13: hf_hub_download got a file over max_artifact_size_bytes"
  grep -qF "byte limit" "$HEAVY_WORK/c13.out" \
    || { tail -n 20 "$HEAVY_WORK/c13.out" >&2; heavy_fail "case 13: the client's error does not name the size limit"; }
  rm -rf "$HEAVY_WORK/c13"
  code="$(curl -sS -o /dev/null -w '%{http_code}' "$HEAVY_TAP_BASE/proxy/$CAP_REG/$REPO/resolve/main/$FILE" || true)"
  heavy_log "case 13: a plain GET answered $code"
  [[ "$code" == 403 ]] || heavy_fail "case 13: a GET of a file over the cap answered $code, not 403"
  [[ "$(metric batlehub_cached_bytes_total "registry=\"$CAP_REG\"")" == "$cached0" ]] \
    || heavy_fail "case 13: batlehub_cached_bytes_total moved for a file over the cap"
  [[ "$(metric batlehub_artifact_cache_hits_total "registry=\"$CAP_REG\"")" == "$hits0" ]] \
    || heavy_fail "case 13: the second request was a cache hit"
  stats="$(mock_stats)"
  heavy_log "mock stats after case 13: $stats"
  [[ "$(mock_field "$stats" 's["cdn"]["full"] + s["cdn"]["ranged"]')" == 0 ]] \
    || heavy_fail "case 13: a file over the cap was still fetched from the CDN"
  # Nothing promoted under this registry, and no staging left anywhere.
  # The failed fill deletes its segments after the client has been cut, so a
  # check made the moment curl returns can still see the tree: give it 15 s.
  for _ in $(seq 1 30); do
    leftover="$(find "$HEAVY_STORAGE" \( -path '*staging__*' -o -name '*.tmp' \) -print)"
    [[ -z "$leftover" ]] && break
    sleep 0.5
  done
  [[ -z "$leftover" ]] || { echo "$leftover" >&2; heavy_fail "case 13: staging left in the storage"; }
  blobs="$(find "$HEAVY_STORAGE" -type f -size +$((BIG_BYTES / 1024 - 1))k | wc -l)"
  heavy_log "storage holds $blobs file(s) of the big file's size (case 12's blob)"
  [[ "$blobs" -le 1 ]] || heavy_fail "case 13: $blobs copies of the big file in the storage, case 12 accounts for 1"

fi
# ══ The Xet read side (RFC 0058 phase 7) ═════════════════════════════════════
#
# `soak-hf/xet`'s `model.safetensors` (HEAVY_HF_XET_BYTES, 300 MiB by default,
# case 23's size) is served by the mock's CAS as the Hub serves a Xet file:
# `xet-read-token`, `v2/reconstructions` by block, xorb ranges on signed URLs
# that expire after HEAVY_HF_URL_TTL_SECS. The registries lower
# `xet_above_bytes` to 1 MB, so the file takes the path a 500 GB one takes. §6.8
# runs cases 20–22 against the real Hub (`openai-community/gpt2`); here they run
# against the mock, which is what lets the suite count every upstream request.
#
#   20. `hf_hub_download` with `hf_xet` exits 0 and the file hashes to its
#       `lfs.oid`; the tap shows `xet-read-token`, `_xet/v2/reconstructions/…`
#       and `_xet/xorbs/…?token=…` on the instance; the mock's xorb host was
#       asked once per range the instance stored; the file pass ended
#       `verified` once and no request is left held.
#   22. `hf_xet`'s `POST …/v1/telemetry` (case 20's download) is answered 204
#       by the instance.
#   21. The same download from a second empty client cache: the mock's CAS
#       and xorb host are asked nothing.
#   25. A xorb URL replayed with a CAS token of another repository answers 403,
#       and so does the reconstruction asked with that token; nothing upstream.
#   27. `pytorch_model.bin` (above `xet_above_bytes`, `pickle = "deny"`): its
#       reconstruction, with a CAS token of its own commit, answers 403, and
#       the mock's CAS is asked nothing.
#   26. `hf_xet` in high-performance mode (`HF_XET_HIGH_PERFORMANCE=1`): the
#       download completes, the longest wait of a final-block range is under
#       120 s and the allocated peak stays under baseline + the transfer
#       budget. §6.8's 20 GB is HEAVY_HF_XET_BYTES here (disk: the instance
#       and the client each keep a copy).
#   24. A chunk of scheme 7 (`POST /_mock/hf-xet/fault/scheme7`): the range is
#       refused at I1 (502), never stored, and the client fails.
#   23. One payload byte flipped in the last xorb, lengths intact (fault
#       `flip`): every chunk decodes, the client does not finish, the server
#       logs the mismatch with both SHA-256s, the pass ends `mismatch`; once
#       the mock is fixed and the verdict is MISMATCH_RETRY (60 s) old, a new
#       download refetches the purged ranges and is verified.
if want xet; then
  XREPO="soak-hf/xet"
  XET_REG="hf-xet-$HEAVY_RUN"
  XBAD_REG="hf-xbad-$HEAVY_RUN"
  XMAL_REG="hf-xmal-$HEAVY_RUN"
  XHP_REG="hf-xhp-$HEAVY_RUN"
  # xet_download <registry> <home> <out> [VAR=value...] — `hf_hub_download` of
  # the Xet file, telemetry left on (case 22), its own caches.
  xet_download() {
    local reg="$1" home="$HEAVY_WORK/$2" out="$3"
    shift 3
    env -u HF_TOKEN -u HF_HUB_DISABLE_TELEMETRY HF_ENDPOINT="$HEAVY_TAP_BASE/proxy/$reg" \
      HF_HOME="$home" HF_HUB_CACHE="$home/hub" XDG_CACHE_HOME="$home/xdg" \
      HF_XET_CACHE="$home/xet" HF_HUB_DISABLE_IMPLICIT_TOKEN=1 \
      HF_HUB_DOWNLOAD_TIMEOUT=60 HF_HUB_ETAG_TIMEOUT=60 "$@" \
      "$PY" -c 'import os, sys
from huggingface_hub import hf_hub_download
print("HF-PATH", os.path.realpath(hf_hub_download(sys.argv[1], sys.argv[2])))' \
      "$XREPO" "$FILE" >"$out" 2>&1
  }
  xet_stats() { curl -fsS "$HEAVY_HF_UPSTREAM/_mock/stats/xet"; }
  xet_fault() { curl -fsS -X POST -o /dev/null "$HEAVY_HF_UPSTREAM/_mock/hf-xet/fault/$1"; }
  # stored_ranges <registry> [xorb] — the xorb ranges the instance records as
  # held for it: their cache rows (`xet:{xorb}`), which eviction counts.
  stored_ranges() {
    "$PY" -c 'import sys, psycopg
c = psycopg.connect(sys.argv[1])
print(c.execute("SELECT count(*) FROM artifact_cache_meta WHERE registry = %s AND package_name LIKE %s",
                (sys.argv[2], "xet:" + (sys.argv[3] if len(sys.argv) > 3 else "%"))).fetchone()[0])' \
      "$DATABASE_URL" "$@"
  }
  # held_zero — `batlehub_xet_held_requests` back to 0 within 10 s.
  held_zero() {
    for _ in $(seq 1 20); do
      [[ "$(metric batlehub_xet_held_requests)" == 0 ]] && return 0
      sleep 0.5
    done
    heavy_fail "$1: batlehub_xet_held_requests is $(metric batlehub_xet_held_requests), not back to 0"
  }
  check_xet_blob() {
    local path="$1" who="$2" got
    [[ -f "$path" ]] || heavy_fail "$who: no downloaded file at '$path'"
    [[ "$(stat -c %s "$path")" == "$XET_BYTES" ]] \
      || heavy_fail "$who: the file is $(stat -c %s "$path") bytes, the tree says $XET_BYTES"
    got="$(sha256sum "$path" | cut -d' ' -f1)"
    [[ "$got" == "$XOID" ]] || heavy_fail "$who: sha256 $got, lfs.oid $XOID"
    heavy_log "$who: $XET_BYTES bytes, sha256 = lfs.oid"
  }
  # cas_token <registry> <repo> <commit> — a CAS token of the instance, anonymous.
  cas_token() {
    curl -fsS "$HEAVY_BASE/proxy/$1/api/models/$2/xet-read-token/$3" \
      | "$PY" -c 'import json, sys; print(json.load(sys.stdin)["accessToken"])'
  }
  commit_of() {
    curl -fsS "$HEAVY_BASE/proxy/$1/api/models/$2/revision/main" \
      | "$PY" -c 'import json, sys; print(json.load(sys.stdin)["sha"])'
  }

  # The tree's lfs.oid through the instance; the Xet hashes from the mock
  # (the instance strips `xetHash`, §5.5).
  XOID="$(curl -fsS "$HEAVY_BASE/proxy/$XET_REG/api/models/$XREPO/tree/main" \
    | "$PY" -c 'import json, sys; print(next(e["lfs"]["oid"] for e in json.load(sys.stdin) if e["path"] == sys.argv[1]))' "$FILE")" \
    || heavy_fail "the tree of $XREPO did not name $FILE's lfs.oid"
  read -r XHASH PHASH < <(curl -fsS "$HEAVY_HF_UPSTREAM/api/models/$XREPO/tree/main" \
    | "$PY" -c 'import json, sys
t = {e["path"]: e.get("xetHash") for e in json.load(sys.stdin)}
print(t["model.safetensors"], t["pytorch_model.bin"])')
  XSHA="$(commit_of "$XET_REG" "$XREPO")"
  heavy_log "Xet file: $XET_BYTES B, lfs.oid $XOID, xetHash $XHASH, commit $XSHA"
  xet_fault none

  # ── Case 20 ──
  heavy_mark case20
  mock_reset
  v0="$(metric batlehub_xet_file_pass_total "registry=\"$XET_REG\"" 'outcome="verified"')"
  xet_download "$XET_REG" c20 "$HEAVY_WORK/c20.out" \
    || { tail -40 "$HEAVY_WORK/c20.out" >&2; heavy_fail "case 20: hf_hub_download through Xet failed"; }
  check_xet_blob "$(hf_path "$HEAVY_WORK/c20.out")" "case 20"
  rm -rf "$HEAVY_WORK/c20"
  heavy_wire_re_after case20 "HEAD /proxy/$XET_REG/$XREPO/resolve/main/$FILE -> 200 " \
    "case 20: no HEAD of the file through the tap"
  heavy_wire_re_after case20 "GET /proxy/$XET_REG/api/models/$XREPO/xet-read-token/$XSHA -> 200" \
    "case 20: the client did not ask the instance for a CAS token"
  heavy_wire_re_after case20 "GET /proxy/$XET_REG/_xet/v2/reconstructions/$XHASH -> 200" \
    "case 20: no reconstruction asked of the instance"
  heavy_wire_re_after case20 "GET /proxy/$XET_REG/_xet/xorbs/[0-9a-f]{64}/[0-9]+-[0-9]+[?]token=[^ ]+ -> 206" \
    "case 20: no xorb range served by the instance"
  [[ "$(heavy_wire_count_after case20 "/resolve/main/$FILE -> 200 [(][1-9]")" == 0 ]] \
    || heavy_fail "case 20: the file's bytes came over HTTP resolve, not Xet"
  stats="$(xet_stats)"
  ranges="$(stored_ranges "$XET_REG")"
  heavy_log "case 20: mock xet stats $stats; $ranges ranges stored"
  [[ "$ranges" -gt 0 ]] || heavy_fail "case 20: the instance stored no xorb range"
  [[ "$(mock_field "$stats" 's["xorb"]')" == "$ranges" ]] \
    || heavy_fail "case 20: the xorb host was asked $(mock_field "$stats" 's["xorb"]') ranges for $ranges stored (one GET per range)"
  [[ "$(mock_field "$stats" 's["token"]')" -ge 1 && "$(mock_field "$stats" 's["reconstruction"]')" -ge 1 ]] \
    || heavy_fail "case 20: the instance did not ask upstream's token and reconstruction"
  [[ $(( $(metric batlehub_xet_file_pass_total "registry=\"$XET_REG\"" 'outcome="verified"') - v0 )) == 1 ]] \
    || heavy_fail "case 20: batlehub_xet_file_pass_total{outcome=\"verified\"} did not move by 1"
  held_zero "case 20"

  # ── Case 22 ──
  heavy_wire_re_after case20 "POST /(proxy/$XET_REG/(_xet/)?)?v1/telemetry -> 204" \
    "case 22: hf_xet's telemetry was not answered 204 by the instance"
  heavy_log "case 22: $(heavy_wire_count_after case20 'v1/telemetry -> 204') telemetry POST(s) answered 204"

  # ── Case 21 ──
  heavy_mark case21
  mock_reset
  xet_download "$XET_REG" c21 "$HEAVY_WORK/c21.out" \
    || { tail -40 "$HEAVY_WORK/c21.out" >&2; heavy_fail "case 21: the second download failed"; }
  check_xet_blob "$(hf_path "$HEAVY_WORK/c21.out")" "case 21"
  rm -rf "$HEAVY_WORK/c21"
  stats="$(xet_stats)"
  heavy_log "case 21: mock xet stats $stats"
  [[ "$(mock_field "$stats" 's["token"] + s["reconstruction"] + s["xorb"]')" == 0 ]] \
    || heavy_fail "case 21: a second download asked upstream: $stats"

  # ── Case 25 ──
  heavy_mark case25
  mock_reset
  tok="$(cas_token "$XET_REG" "$XREPO" "$XSHA")" || heavy_fail "case 25: no CAS token for $XREPO"
  other="$(cas_token "$XET_REG" "$REPO" "$(commit_of "$XET_REG" "$REPO")")" \
    || heavy_fail "case 25: no CAS token for $REPO"
  url="$(curl -fsS -H "Authorization: Bearer $tok" -H 'Range: bytes=0-1023' \
    "$HEAVY_TAP_BASE/proxy/$XET_REG/_xet/v2/reconstructions/$XHASH" \
    | "$PY" -c 'import json, sys; d = json.load(sys.stdin); print(next(iter(d["xorbs"].values()))[0]["url"])')" \
    || heavy_fail "case 25: no reconstruction for the replay"
  replay="${url/token=$tok/token=$other}"
  [[ "$replay" != "$url" ]] || heavy_fail "case 25: the xorb URL carries no token= to swap"
  code="$(curl -sS -o /dev/null -w '%{http_code}' "$replay")"
  [[ "$code" == 403 ]] || heavy_fail "case 25: a xorb URL replayed with another repository's token answered $code, not 403"
  code="$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $other" -H 'Range: bytes=0-1023' \
    "$HEAVY_TAP_BASE/proxy/$XET_REG/_xet/v2/reconstructions/$XHASH")"
  [[ "$code" == 403 ]] || heavy_fail "case 25: the reconstruction asked with another repository's token answered $code, not 403"
  [[ "$(mock_field "$(xet_stats)" 's["xorb"]')" == 0 ]] || heavy_fail "case 25: a xorb range was fetched upstream"
  heavy_log "CASE-25-OK"

  # ── Case 27 ──
  heavy_mark case27
  mock_reset
  code="$(curl -sS -o "$HEAVY_WORK/c27.body" -w '%{http_code}' -H "Authorization: Bearer $tok" \
    -H 'Range: bytes=0-1023' "$HEAVY_TAP_BASE/proxy/$XET_REG/_xet/v2/reconstructions/$PHASH")"
  [[ "$code" == 403 ]] || heavy_fail "case 27: the pickle's reconstruction answered $code, not 403"
  grep -qi "pickle" "$HEAVY_WORK/c27.body" || { cat "$HEAVY_WORK/c27.body" >&2; heavy_fail "case 27: the 403 does not name the pickle rule"; }
  stats="$(xet_stats)"
  [[ "$(mock_field "$stats" 's["reconstruction"] + s["xorb"]')" == 0 ]] \
    || heavy_fail "case 27: the pickle was asked upstream: $stats"
  heavy_log "CASE-27-OK"

  # ── Case 26 ──
  heavy_mark case26
  mock_reset
  PERMITS="$(sed 's/\x1b\[[0-9;]*m//g' "$HEAVY_WORK/server.log" | grep -o 'transfer budget.*permits=[0-9]*' | head -1 | sed 's/.*permits=//')" || true
  [[ -n "$PERMITS" ]] || heavy_fail "the server did not log its transfer budget"
  BUDGET=$((PERMITS * 8 * MIB))
  sleep 6
  BASELINE="$(metric batlehub_memory_allocated_bytes)"
  : >"$HEAVY_WORK/mem26.samples"
  ( while :; do metric batlehub_memory_allocated_bytes >>"$HEAVY_WORK/mem26.samples" 2>/dev/null || true; sleep 1; done ) &
  SAMPLER=$!
  HEAVY_EXTRA_PIDS+=("$SAMPLER")
  xet_download "$XHP_REG" c26 "$HEAVY_WORK/c26.out" HF_XET_HIGH_PERFORMANCE=1 \
    || { tail -40 "$HEAVY_WORK/c26.out" >&2; heavy_fail "case 26: the high-performance download failed"; }
  sleep 11
  kill "$SAMPLER" 2>/dev/null || true
  check_xet_blob "$(hf_path "$HEAVY_WORK/c26.out")" "case 26"
  rm -rf "$HEAVY_WORK/c26"
  # The final block's ranges carry `&file=`; the tap ends each line with its time.
  longest="$(awk -v mark="### case26" 'index($0, mark) == 1 { seen = 1; next }
    seen && /\/_xet\/xorbs\// && /&file=/ && match($0, /\[[0-9]+ms\]$/) {
      ms = substr($0, RSTART + 1, RLENGTH - 4) + 0; if (ms > max) max = ms }
    END { print max + 0 }' "$HEAVY_LOG")"
  held="$(heavy_wire_count_after case26 '/_xet/xorbs/.*&file=')"
  PEAK="$(sort -n "$HEAVY_WORK/mem26.samples" | tail -1)"
  heavy_log "case 26: $held final-block range request(s), longest ${longest} ms; allocated baseline $((BASELINE / MIB)) MiB, peak $((PEAK / MIB)) MiB, budget $((BUDGET / MIB)) MiB"
  [[ "$held" -gt 0 ]] || heavy_fail "case 26: no final-block range was asked (no &file= on the wire)"
  [[ "$longest" -lt 120000 ]] || heavy_fail "case 26: a final-block range waited ${longest} ms, over 120 s"
  [[ "$PEAK" -lt $((BASELINE + BUDGET)) ]] \
    || heavy_fail "case 26: peak allocated $((PEAK / MIB)) MiB is over baseline + budget $(((BASELINE + BUDGET) / MIB)) MiB"
  held_zero "case 26"

  # ── Case 24 ──
  heavy_mark case24
  mock_reset
  xet_fault scheme7
  X0="$("$PY" -c 'import hashlib; print(hashlib.sha256(b"soak-hf-xet xorb 0").hexdigest())')"
  xet_download "$XMAL_REG" c24 "$HEAVY_WORK/c24.out" \
    && { xet_fault none; heavy_fail "case 24: a file with a scheme-7 chunk downloaded"; }
  xet_fault none
  heavy_client_said "$HEAVY_WORK/c24.out" 'error|fail|502' 8
  heavy_wire_re_after case24 "GET /proxy/$XMAL_REG/_xet/xorbs/$X0/[^ ]+ -> 502" \
    "case 24: the scheme-7 range was not refused 502"
  [[ "$(stored_ranges "$XMAL_REG" "$X0")" == 0 ]] || heavy_fail "case 24: the malformed range was stored"
  grep -q "scheme" "$HEAVY_WORK/server.log" || heavy_fail "case 24: the server did not log the refused scheme"
  rm -rf "$HEAVY_WORK/c24"
  held_zero "case 24"
  heavy_log "CASE-24-OK"

  # ── Case 23 ──
  heavy_mark case23
  mock_reset
  m0="$(metric batlehub_xet_file_pass_total "registry=\"$XBAD_REG\"" 'outcome="mismatch"')"
  v0="$(metric batlehub_xet_file_pass_total "registry=\"$XBAD_REG\"" 'outcome="verified"')"
  xet_fault flip
  xet_download "$XBAD_REG" c23 "$HEAVY_WORK/c23.out" \
    && { xet_fault none; heavy_fail "case 23: a file that does not hash to its lfs.oid downloaded"; }
  xet_fault none
  t_mismatch=$EPOCHREALTIME
  heavy_client_said "$HEAVY_WORK/c23.out" 'error|fail|502' 8
  rm -rf "$HEAVY_WORK/c23"
  # hf_xet retries the 502s for minutes, and a verdict older than
  # MISMATCH_RETRY lets a retry run a new pass: at least one, one a minute at most.
  passes=$(( $(metric batlehub_xet_file_pass_total "registry=\"$XBAD_REG\"" 'outcome="mismatch"') - m0 ))
  heavy_log "case 23: $passes pass(es) ended mismatch while the client retried"
  [[ "$passes" -ge 1 ]] || heavy_fail "case 23: batlehub_xet_file_pass_total{outcome=\"mismatch\"} did not move"
  sed 's/\x1b\[[0-9;]*m//g' "$HEAVY_WORK/server.log" \
    | grep "does not hash to its lfs.oid" | grep -E "expected=\"?$XOID" | grep -qE 'computed="?[0-9a-f]{64}' \
    || heavy_fail "case 23: the server did not log the mismatch with the expected and computed SHA-256"
  heavy_wire_re_after case23 "GET /proxy/$XBAD_REG/_xet/[^ ]+ -> 502" \
    "case 23: no 502 to the client on the mismatched file"
  [[ "$(stored_ranges "$XBAD_REG")" == 0 ]] || heavy_fail "case 23: $(stored_ranges "$XBAD_REG") ranges left after the purge"
  held_zero "case 23"
  # The verdict refuses the file for MISMATCH_RETRY (60 s), then a read retries.
  sleep "$("$PY" -c "print(max(0.0, 62 - ($EPOCHREALTIME - $t_mismatch)))")"
  heavy_mark case23-fixed
  mock_reset
  xet_download "$XBAD_REG" c23b "$HEAVY_WORK/c23b.out" \
    || { tail -40 "$HEAVY_WORK/c23b.out" >&2; heavy_fail "case 23: the download after the mock was fixed failed"; }
  check_xet_blob "$(hf_path "$HEAVY_WORK/c23b.out")" "case 23, fixed"
  rm -rf "$HEAVY_WORK/c23b"
  [[ "$(mock_field "$(xet_stats)" 's["xorb"]')" -gt 0 ]] || heavy_fail "case 23: the purged ranges were not fetched again"
  [[ $(( $(metric batlehub_xet_file_pass_total "registry=\"$XBAD_REG\"" 'outcome="verified"') - v0 )) == 1 ]] \
    || heavy_fail "case 23: the second pass did not end verified"
  held_zero "case 23, fixed"
  heavy_log "CASE-23-OK"
  heavy_log "XET-CASES-OK"
fi

# ══ Local mode: publishing with `hf upload` (RFC 0058 phase 5) ═══════════════
#
#   14. `hf upload acme/tiny ./model` (a safetensors file over 8 MiB, so two
#       parts) exits 0; the tap shows create, preupload, batch, the part PUTs
#       with no `Authorization`, the completion, verify and commit; no upload
#       token reaches the server's log; `hf download` from an empty cache
#       returns the same bytes with `X-BatleHub-Origin: local`.
#   29. Case 14's commit body replayed answers the same `commitOid`, and the
#       repository still has two commits (create + upload).
#   15. The folder again with config.json changed: the batch answers the
#       safetensors without `actions` (the client uploads 0 LFS files), no PUT,
#       and the new commit's parent is case 14's.
#   16. `pickle = "deny"`: a folder with `pytorch_model.bin` fails at preupload
#       with the pickle refusal; no PUT, no commit request.
#   17. Without HF_HUB_DISABLE_XET, `hf_xet` installed: the upload fails at
#       `xet-write-token`, no commit beyond the initial one; what the client
#       prints is recorded.
#   19. A part PUT replayed after the commit and one with a forged token are
#       404; a commit naming an oid never uploaded is refused (403, the answer
#       for an oid held where the caller cannot read too) and writes nothing.
#   28. A publisher with no read on acme/tiny uploads the same safetensors to
#       other/copy: the batch carries `actions`, verify before the upload is
#       404, and the upload then commits.
#   33. `upload_folder` of HEAVY_HF_C33_FILES regular files of 900 KB in one
#       commit, straight to the server (the tap buffers a body whole): the
#       commit lands and the allocated peak stays flat; a 2 MiB line is 413
#       before the body is read. The default is 1 100 files, not §6.8's 5 000:
#       §5.6 caps the regular files of one commit at 1 GiB decoded (q56), and
#       5 000 × 900 KB is 4.6 GB.
if want local; then
  LOCAL_REG="hf-local-$HEAVY_RUN"
  LBASE="$HEAVY_TAP_BASE/proxy/$LOCAL_REG"
  T_PUB="heavy-hf-publisher-token"
  T_OTHER="heavy-hf-other-token"
  LMODEL="$HEAVY_WORK/model"

  # said <file> <ere> <explanation> — an assertion on what the client printed.
  said() {
    grep -qiE -- "$2" "$1" 2>/dev/null && return 0
    tail -n 40 "$1" >&2
    heavy_fail "$3 (nothing matching /$2/)"
  }
  # hf_as <label> <token> <hf args…> — the `hf` CLI against the local
  # registry through the tap, its own home; HF_HUB_DISABLE_XET=1 unless
  # HF_XET=1, HF_ENDPOINT_OVERRIDE to bypass the tap.
  hf_as() {
    local label="$1" token="$2" home="$HEAVY_WORK/home-$1"
    shift 2
    local -a xet=(HF_HUB_DISABLE_XET=1)
    [[ "${HF_XET:-0}" == 1 ]] && xet=()
    env -u HF_TOKEN -u HF_HUB_DISABLE_XET "${xet[@]}" HF_ENDPOINT="${HF_ENDPOINT_OVERRIDE:-$LBASE}" \
      HF_TOKEN="$token" HF_HOME="$home" HF_HUB_CACHE="$home/hub" XDG_CACHE_HOME="$home/xdg" \
      HF_HUB_DISABLE_TELEMETRY=1 HF_HUB_VERBOSITY=debug HF_HUB_DOWNLOAD_TIMEOUT=60 \
      "$VENV/bin/hf" "$@" >"$HEAVY_WORK/$label.out" 2>&1
  }
  # hf_sql <sql> — rows of the run's database, `|`-separated.
  hf_sql() {
    "$PY" - "$1" <<'PY'
import os, sys, psycopg
with psycopg.connect(os.environ["DATABASE_URL"]) as c:
    for row in c.execute(sys.argv[1]).fetchall():
        print("|".join("" if v is None else str(v) for v in row))
PY
  }
  commits_of() { hf_sql "SELECT count(*) FROM hf_commits WHERE registry = '$LOCAL_REG' AND repository = '$1'"; }
  head_of() {
    curl -fsS -H "Authorization: Bearer $T_PUB" "$HEAVY_BASE/proxy/$LOCAL_REG/api/models/$1/revision/main" \
      | "$PY" -c 'import json, sys; print(json.load(sys.stdin)["sha"])'
  }
  # A model folder: config.json, a model card, and one valid safetensors file
  # of <bytes> payload bytes.
  make_model() {
    "$PY" - "$1" "$2" <<'PY'
import json, os, struct, sys
d, n = sys.argv[1], int(sys.argv[2])
os.makedirs(d, exist_ok=True)
with open(f"{d}/config.json", "w") as f:
    json.dump({"model_type": "bert", "hidden_size": 32, "num_hidden_layers": 2}, f, indent=2)
with open(f"{d}/README.md", "w") as f:
    f.write("---\nlicense: mit\n---\n# tiny\n")
header = json.dumps({"w": {"dtype": "U8", "shape": [n], "data_offsets": [0, n]}}).encode()
header += b" " * (-len(header) % 8)
with open(f"{d}/model.safetensors", "wb") as f:
    f.write(struct.pack("<Q", len(header)) + header + os.urandom(n))
PY
  }
  put_lines_after() {  # <mark> → the part PUT lines of the local registry
    awk -v mark="### $1" -v p="PUT /proxy/$LOCAL_REG/_upload/" \
      'index($0, mark) == 1 { s = 1; next } s && index($0, p) == 1' "$HEAVY_LOG"
  }

  make_model "$LMODEL" $((9 * MIB + 123))
  SAFE_OID="$(sha256sum "$LMODEL/model.safetensors" | cut -d' ' -f1)"
  SAFE_SIZE="$(stat -c %s "$LMODEL/model.safetensors")"

  # ── Case 14 ──
  heavy_mark case14
  hf_as c14 "$T_PUB" upload acme/tiny "$LMODEL" \
    || { tail -40 "$HEAVY_WORK/c14.out" >&2; heavy_fail "case 14: hf upload acme/tiny failed"; }
  for step in "POST /proxy/$LOCAL_REG/api/repos/create -> 200" \
    "POST /proxy/$LOCAL_REG/api/models/acme/tiny/preupload/main -> 200" \
    "POST /proxy/$LOCAL_REG/acme/tiny[.]git/info/lfs/objects/batch -> 200" \
    "PUT /proxy/$LOCAL_REG/_upload/1[?]token=[^ ]+ -> 200" \
    "PUT /proxy/$LOCAL_REG/_upload/2[?]token=[^ ]+ -> 200" \
    "POST /proxy/$LOCAL_REG/_upload[?]token=[^ ]+ -> 200" \
    "POST /proxy/$LOCAL_REG/acme/tiny[.]git/info/lfs/objects/verify[?]token=[^ ]+ -> 200" \
    "POST /proxy/$LOCAL_REG/api/models/acme/tiny/commit/main -> 200"; do
    heavy_wire_re_after case14 "$step" "case 14: no /$step/ on the wire"
  done
  puts="$(put_lines_after case14)"
  [[ "$(grep -c . <<<"$puts")" == 2 ]] || heavy_fail "case 14: $(grep -c . <<<"$puts") part PUTs for a 9 MiB file, not 2"
  ! grep -q "Authorization" <<<"$puts" || heavy_fail "case 14: a part PUT carried Authorization: $puts"
  mapfile -t TOKENS < <(grep -oE '[?]token=[A-Za-z0-9_.~%-]+' "$HEAVY_LOG" | sed 's/.*token=//' | sort -u)
  [[ ${#TOKENS[@]} -ge 1 ]] || heavy_fail "case 14: no upload token on the wire"
  for t in "${TOKENS[@]}"; do
    ! grep -qF -- "$t" "$HEAVY_WORK/server.log" || heavy_fail "case 14: an upload token is in the server's log"
  done
  COMMIT14="$(head_of acme/tiny)"
  [[ "$(commits_of acme/tiny)" == 2 ]] || heavy_fail "case 14: acme/tiny has $(commits_of acme/tiny) commits, not create + upload"
  BODY14="$(ls "$TAP_SAVE_BODY_DIR" | tail -1)"
  heavy_log "case 14: commit $COMMIT14, ${#TOKENS[@]} distinct tokens, none in the server log"

  heavy_mark case14-download
  hf_as c14dl "$T_PUB" download acme/tiny \
    || { tail -40 "$HEAVY_WORK/c14dl.out" >&2; heavy_fail "case 14: hf download acme/tiny failed"; }
  # `hf download` ends with `  path: <snapshot>`.
  snap="$(tail -n 1 "$HEAVY_WORK/c14dl.out" | sed 's/^ *path: *//')"
  for f in config.json README.md model.safetensors; do
    [[ "$(sha256sum <"$snap/$f")" == "$(sha256sum <"$LMODEL/$f")" ]] \
      || heavy_fail "case 14: the downloaded $f differs from the uploaded one ($snap)"
  done
  heavy_wire_re_after case14-download \
    "/proxy/$LOCAL_REG/acme/tiny/resolve/[^ ]+/model[.]safetensors -> 200 .*X-BatleHub-Origin: local" \
    "case 14: the download was not answered X-BatleHub-Origin: local"
  heavy_log "CASE-14-OK"

  # ── Case 29: the same commit body again ──
  heavy_mark case29
  code="$(curl -sS -o "$HEAVY_WORK/c29.json" -w '%{http_code}' -X POST \
    -H "Authorization: Bearer $T_PUB" -H "Content-Type: application/x-ndjson" \
    --data-binary "@$TAP_SAVE_BODY_DIR/$BODY14" "$LBASE/api/models/acme/tiny/commit/main")"
  [[ "$code" == 200 ]] || { cat "$HEAVY_WORK/c29.json" >&2; heavy_fail "case 29: the replayed commit answered $code"; }
  oid29="$("$PY" -c 'import json, sys; print(json.load(open(sys.argv[1]))["commitOid"])' "$HEAVY_WORK/c29.json")"
  [[ "$oid29" == "$COMMIT14" ]] || heavy_fail "case 29: the replay answered $oid29, not case 14's $COMMIT14"
  [[ "$(commits_of acme/tiny)" == 2 ]] || heavy_fail "case 29: the replay made a commit"
  heavy_log "CASE-29-OK"

  # ── Case 15: one file changed ──
  "$PY" - "$LMODEL/config.json" <<'PY'
import json, sys
c = json.load(open(sys.argv[1])); c["vocab_size"] = 99
json.dump(c, open(sys.argv[1], "w"), indent=2)
PY
  heavy_mark case15
  hf_as c15 "$T_PUB" upload acme/tiny "$LMODEL" \
    || { tail -40 "$HEAVY_WORK/c15.out" >&2; heavy_fail "case 15: the second hf upload failed"; }
  heavy_wire_re_after case15 "POST /proxy/$LOCAL_REG/acme/tiny[.]git/info/lfs/objects/batch -> 200" \
    "case 15: the client did not ask the batch"
  # The batch answered the safetensors without `actions`: the client drops
  # it from its upload list (`_commit_api.py:_upload_lfs_files`).
  said "$HEAVY_WORK/c15.out" "Upload 0 LFS files" \
    "case 15: the client did not skip the held safetensors"
  [[ -z "$(put_lines_after case15)" ]] || heavy_fail "case 15: a part was PUT for content already held"
  COMMIT15="$(head_of acme/tiny)"
  parent="$(hf_sql "SELECT parent_sha FROM hf_commits WHERE registry = '$LOCAL_REG' AND commit_sha = '$COMMIT15'")"
  [[ "$COMMIT15" != "$COMMIT14" && "$parent" == "$COMMIT14" ]] \
    || heavy_fail "case 15: head $COMMIT15 has parent '$parent', not case 14's $COMMIT14"
  heavy_log "CASE-15-OK"

  # ── Case 16: pickle ──
  mkdir -p "$HEAVY_WORK/pickled"
  echo '{}' >"$HEAVY_WORK/pickled/config.json"
  head -c 4096 /dev/urandom >"$HEAVY_WORK/pickled/pytorch_model.bin"
  heavy_mark case16
  hf_as c16 "$T_PUB" upload acme/pickled "$HEAVY_WORK/pickled" \
    && heavy_fail "case 16: a pickle file was published under pickle = \"deny\""
  said "$HEAVY_WORK/c16.out" "pickle" "case 16: the client's error does not carry the pickle refusal"
  heavy_wire_re_after case16 "POST /proxy/$LOCAL_REG/api/models/acme/pickled/preupload/main -> 403" \
    "case 16: preupload did not refuse the folder"
  [[ "$(heavy_wire_count_after case16 "^(PUT /proxy/$LOCAL_REG/_upload|POST /proxy/$LOCAL_REG/api/models/acme/pickled/commit/)")" == 0 ]] \
    || heavy_fail "case 16: a part or a commit was sent after the refusal"
  heavy_log "CASE-16-OK"

  # ── Case 17: Xet left on ──
  make_model "$HEAVY_WORK/xet" $((2 * MIB))
  heavy_mark case17
  HF_XET=1 hf_as c17 "$T_PUB" upload acme/xet "$HEAVY_WORK/xet" \
    && heavy_fail "case 17: hf upload with hf_xet succeeded"
  heavy_wire_re_after case17 "/proxy/$LOCAL_REG/api/models/acme/xet/xet-write-token/main -> 403" \
    "case 17: the client never asked the Xet write token, or it was not refused"
  [[ "$(commits_of acme/xet)" == 1 ]] || heavy_fail "case 17: acme/xet has a commit beyond its initial one"
  relayed=no
  grep -q "HF_HUB_DISABLE_XET" "$HEAVY_WORK/c17.out" && relayed=yes
  heavy_client_said "$HEAVY_WORK/c17.out" "HF_HUB_DISABLE_XET|403|Error" 6
  heavy_log "CASE-17-OK: the client relays the instance's HF_HUB_DISABLE_XET instruction: $relayed"

  # ── Case 19: tokens after the fact, an oid never uploaded ──
  heavy_mark case19
  tok="$(grep -oE "PUT /proxy/$LOCAL_REG/_upload/1[?]token=[^ ]+" "$HEAVY_LOG" | head -1 | sed 's/.*token=//')"
  head -c 1024 /dev/urandom >"$HEAVY_WORK/part.bin"
  for t in "$tok" "$(printf 'f%.0s' $(seq 64))"; do
    code="$(curl -sS -o /dev/null -w '%{http_code}' -X PUT --data-binary "@$HEAVY_WORK/part.bin" "$LBASE/_upload/1?token=$t")"
    [[ "$code" == 404 ]] || heavy_fail "case 19: a part PUT with a spent or forged token answered $code, not 404"
  done
  never="$(printf never | sha256sum | cut -d' ' -f1)"
  printf '%s\n%s\n' '{"key":"header","value":{"summary":"never","description":""}}' \
    "{\"key\":\"lfsFile\",\"value\":{\"path\":\"w.safetensors\",\"algo\":\"sha256\",\"oid\":\"$never\",\"size\":5}}" \
    >"$HEAVY_WORK/c19.ndjson"
  code="$(curl -sS -o "$HEAVY_WORK/c19.json" -w '%{http_code}' -X POST -H "Authorization: Bearer $T_PUB" \
    -H "Content-Type: application/x-ndjson" --data-binary "@$HEAVY_WORK/c19.ndjson" \
    "$LBASE/api/models/acme/tiny/commit/main")"
  [[ "$code" == 403 ]] || { cat "$HEAVY_WORK/c19.json" >&2; heavy_fail "case 19: a commit of an oid never uploaded answered $code"; }
  [[ "$(head_of acme/tiny)" == "$COMMIT15" && "$(commits_of acme/tiny)" == 3 ]] \
    || heavy_fail "case 19: the refused commit moved main or wrote a commit"
  heavy_log "CASE-19-OK"

  # ── Case 28: no dedup across a repository the caller cannot read ──
  heavy_mark case28
  code="$(curl -sS -o "$HEAVY_WORK/c28-create.json" -w '%{http_code}' -X POST -H "Authorization: Bearer $T_OTHER" \
    -H "Content-Type: application/json" -d '{"name":"copy","organization":"other","type":"model"}' "$LBASE/api/repos/create")"
  [[ "$code" == 200 ]] || { cat "$HEAVY_WORK/c28-create.json" >&2; heavy_fail "case 28: other/copy was not created ($code)"; }
  code="$(curl -sS -o "$HEAVY_WORK/c28-batch.json" -w '%{http_code}' -X POST -H "Authorization: Bearer $T_OTHER" \
    -H "Content-Type: application/vnd.git-lfs+json" \
    -d "{\"operation\":\"upload\",\"transfers\":[\"basic\",\"multipart\"],\"hash_algo\":\"sha256\",\"objects\":[{\"oid\":\"$SAFE_OID\",\"size\":$SAFE_SIZE}]}" \
    "$LBASE/other/copy.git/info/lfs/objects/batch")"
  [[ "$code" == 200 ]] || { cat "$HEAVY_WORK/c28-batch.json" >&2; heavy_fail "case 28: the batch answered $code"; }
  verify="$("$PY" -c 'import json, sys; print(json.load(open(sys.argv[1]))["objects"][0]["actions"]["verify"]["href"])' "$HEAVY_WORK/c28-batch.json")" \
    || { cat "$HEAVY_WORK/c28-batch.json" >&2; heavy_fail "case 28: the batch answered no actions for an oid held only in acme/tiny"; }
  code="$(curl -sS -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $T_OTHER" \
    -H "Content-Type: application/vnd.git-lfs+json" -d "{\"oid\":\"$SAFE_OID\",\"size\":$SAFE_SIZE}" "$verify")"
  [[ "$code" == 404 ]] || heavy_fail "case 28: verify before the upload answered $code, not 404"
  hf_as c28 "$T_OTHER" upload other/copy "$LMODEL" \
    || { tail -40 "$HEAVY_WORK/c28.out" >&2; heavy_fail "case 28: hf upload other/copy failed"; }
  [[ -n "$(put_lines_after case28)" ]] || heavy_fail "case 28: the bytes were never PUT, the batch deduplicated across acme/tiny"
  heavy_wire_re_after case28 "POST /proxy/$LOCAL_REG/api/models/other/copy/commit/main -> 200" "case 28: no commit"
  heavy_log "CASE-28-OK"

  # ── Case 33: a commit of many regular files ──
  N33="${HEAVY_HF_C33_FILES:-1100}"
  "$PY" - "$HEAVY_WORK/many" "$N33" <<'PY'
import os, sys
d, n = sys.argv[1], int(sys.argv[2])
os.makedirs(d, exist_ok=True)
block = os.urandom(900_000)
for i in range(n):
    with open(f"{d}/f{i:05d}.txt", "wb") as f:
        f.write(i.to_bytes(4, "big") + block[4:])
PY
  heavy_mark case33
  sleep 6
  BASE33="$(metric batlehub_memory_allocated_bytes)"
  ( while :; do metric batlehub_memory_allocated_bytes >>"$HEAVY_WORK/mem33.samples" 2>/dev/null || true; sleep 1; done ) &
  SAMPLER33=$!
  HEAVY_EXTRA_PIDS+=("$SAMPLER33")
  t0=$EPOCHREALTIME
  HF_ENDPOINT_OVERRIDE="$HEAVY_BASE/proxy/$LOCAL_REG" hf_as c33 "$T_PUB" upload acme/many "$HEAVY_WORK/many" \
    || { tail -40 "$HEAVY_WORK/c33.out" >&2; kill "$SAMPLER33"; heavy_fail "case 33: the upload of $N33 regular files failed"; }
  t33=$("$PY" -c "print(f'{$EPOCHREALTIME - $t0:.1f}')")
  sleep 6
  kill "$SAMPLER33" 2>/dev/null || true
  rm -rf "$HEAVY_WORK/many" "$HEAVY_WORK/home-c33"
  [[ "$(commits_of acme/many)" == 2 ]] || heavy_fail "case 33: acme/many has no upload commit"
  # The client's own listing: a `tree` page holds 1 000 entries, so this
  # also proves it follows the `Link` to the second page.
  n_files="$(HF_ENDPOINT="$HEAVY_BASE/proxy/$LOCAL_REG" HF_TOKEN="$T_PUB" HF_HUB_DISABLE_TELEMETRY=1 \
    "$PY" -c 'from huggingface_hub import HfApi; print(sum(1 for f in HfApi().list_repo_files("acme/many") if f.startswith("f")))')"
  [[ "$n_files" == "$N33" ]] || heavy_fail "case 33: the tree lists $n_files files, not $N33"
  PEAK33="$(sort -n "$HEAVY_WORK/mem33.samples" | tail -1)"
  srv="$(pgrep -P "$HEAVY_SERVER_PID" | head -1 || true)"
  hwm="$(awk '/VmHWM/ {print $2 " " $3}' "/proc/$srv/status" 2>/dev/null || true)"
  heavy_log "case 33: $N33 files in ${t33}s; allocated baseline $((BASE33 / MIB)) MiB, peak $((PEAK33 / MIB)) MiB; server VmHWM over the run: ${hwm:-unknown}"
  [[ "$PEAK33" -lt $((BASE33 + 256 * MIB)) ]] \
    || heavy_fail "case 33: the allocated peak rose $(((PEAK33 - BASE33) / MIB)) MiB over the commit"
  # A 2 MiB line, then 200 MiB more: refused before the rest is read.
  "$PY" - "$HEAVY_WORK/c33-line.ndjson" <<'PY'
import base64, json, os, sys
with open(sys.argv[1], "wb") as f:
    f.write(b'{"key":"header","value":{"summary":"big line","description":""}}\n')
    line = {"key": "file", "value": {"path": "big.txt", "encoding": "base64",
            "content": base64.b64encode(os.urandom(1_600_000)).decode()}}
    f.write(json.dumps(line).encode() + b"\n")
    pad = json.dumps({"key": "file", "value": {"path": "pad.txt", "encoding": "base64",
                      "content": base64.b64encode(os.urandom(700_000)).decode()}}).encode() + b"\n"
    for _ in range(220):
        f.write(pad)
PY
  total="$(stat -c %s "$HEAVY_WORK/c33-line.ndjson")"
  read -r code sent < <(curl -sS -o "$HEAVY_WORK/c33-line.json" -w '%{http_code} %{size_upload}\n' -X POST \
    -H "Authorization: Bearer $T_PUB" -H "Content-Type: application/x-ndjson" \
    --data-binary "@$HEAVY_WORK/c33-line.ndjson" "$HEAVY_BASE/proxy/$LOCAL_REG/api/models/acme/many/commit/main" || true)
  heavy_log "case 33: the 2 MiB line answered $code after $sent of $total bytes sent"
  [[ "$code" == 413 ]] || { cat "$HEAVY_WORK/c33-line.json" >&2; heavy_fail "case 33: a 2 MiB line answered $code, not 413"; }
  [[ "${sent:-$total}" -lt "$total" ]] || heavy_fail "case 33: the whole body was read before the 413"
  [[ "$(commits_of acme/many)" == 2 ]] || heavy_fail "case 33: the refused commit wrote one"
  heavy_log "CASE-33-OK"
fi

# ══ Hybrid mode: who owns a name (RFC 0058 phase 6) ══════════════════════════
#
#   18. Hybrid, its upstream the mock Hub (which has `openai-community/gpt2`,
#       answers a missing repository 401 with no code as the Hub does, and
#       vouches in `whoami-v2` for `hf_mock_good` only):
#       `create_repo("openai-community/gpt2")` without huggingface:repo:claim
#       fails with the claim refusal (403, §4.5's text); with it, the creation
#       succeeds, and `hf download openai-community/gpt2` afterwards is served
#       `X-BatleHub-Origin: local` while the mock is asked nothing about the
#       name. On a registry whose operator token is revoked, `create_repo` of
#       a name the Hub does not have answers 503, not a creation (§14 q30);
#       with the good token the same name is created after one whoami-v2.
if want hybrid; then
  HYB_REG="hf-hybrid-$HEAVY_RUN"
  REV_REG="hf-revoked-$HEAVY_RUN"
  T_PUB="heavy-hf-publisher-token"
  T_CLAIM="heavy-hf-claimer-token"

  # hold <file> <ere> <explanation> — an assertion on what the client printed.
  hold() {
    grep -qiE -- "$2" "$1" 2>/dev/null && return 0
    tail -n 40 "$1" >&2
    heavy_fail "$3 (nothing matching /$2/)"
  }
  # hf_create <label> <token> <registry> <repo> — `HfApi.create_repo`
  # through the tap, as `hf upload` calls it first.
  hf_create() {
    env -u HF_TOKEN HF_HUB_DISABLE_TELEMETRY=1 HF_HOME="$HEAVY_WORK/home-$1" \
      "$PY" -c 'import sys
from huggingface_hub import HfApi
print("URL", HfApi(endpoint=sys.argv[1], token=sys.argv[2]).create_repo(sys.argv[3]))' \
      "$HEAVY_TAP_BASE/proxy/$3" "$2" "$4" >"$HEAVY_WORK/$1.out" 2>&1
  }
  hub_stats() { mock_field "$(mock_stats)" "$1"; }

  # ── Case 18 ──
  mock_reset
  heavy_mark case18-refused
  hf_create c18a "$T_PUB" "$HYB_REG" openai-community/gpt2 \
    && heavy_fail "case 18: openai-community/gpt2 was created without huggingface:repo:claim"
  hold "$HEAVY_WORK/c18a.out" "403.*exists on the upstream of registry '$HYB_REG'.*needs huggingface:repo:claim" \
    "case 18: the client did not relay the claim refusal"
  heavy_wire_re_after case18-refused "POST /proxy/$HYB_REG/api/repos/create -> 403" \
    "case 18: create was not refused 403"
  [[ "$(hub_stats 's["hub"]["info"]')" == "['openai-community/gpt2']" ]] \
    || heavy_fail "case 18: the claim check read $(hub_stats 's["hub"]["info"]'), not the name's info once"

  # `hf upload` calls `create_repo(exist_ok=True)`, which reads a 403 as
  # "may already exist" and asks `repo_info` before giving up
  # (`hf_api.py:create_repo`); whichever answer stops it, it names the claim.
  mkdir -p "$HEAVY_WORK/c18u-model"
  echo '{"model_type": "gpt2"}' >"$HEAVY_WORK/c18u-model/config.json"
  heavy_mark case18-upload
  env -u HF_TOKEN HF_ENDPOINT="$HEAVY_TAP_BASE/proxy/$HYB_REG" HF_TOKEN="$T_PUB" \
    HF_HOME="$HEAVY_WORK/home-c18u" HF_HUB_DISABLE_XET=1 HF_HUB_DISABLE_TELEMETRY=1 \
    "$VENV/bin/hf" upload openai-community/gpt2 "$HEAVY_WORK/c18u-model" >"$HEAVY_WORK/c18u.out" 2>&1 \
    && heavy_fail "case 18: hf upload into the Hub's openai-community/gpt2 succeeded without the claim"
  hold "$HEAVY_WORK/c18u.out" "huggingface:repo:claim" "case 18: hf upload's error does not name the claim"
  [[ "$(heavy_wire_count_after case18-upload "^POST /proxy/$HYB_REG/api/models/openai-community/gpt2/commit/")" == 0 ]] \
    || heavy_fail "case 18: hf upload reached commit on a name the Hub owns"

  heavy_mark case18-claimed
  hf_create c18b "$T_CLAIM" "$HYB_REG" openai-community/gpt2 \
    || { tail -40 "$HEAVY_WORK/c18b.out" >&2; heavy_fail "case 18: the claim holder's create_repo failed"; }
  heavy_wire_re_after case18-claimed "POST /proxy/$HYB_REG/api/repos/create -> 200" \
    "case 18: the claim holder's create was not 200"

  mock_reset
  heavy_mark case18-download
  home="$HEAVY_WORK/home-c18dl"
  env -u HF_TOKEN HF_ENDPOINT="$HEAVY_TAP_BASE/proxy/$HYB_REG" HF_TOKEN="$T_PUB" HF_HOME="$home" \
    HF_HUB_CACHE="$home/hub" XDG_CACHE_HOME="$home/xdg" HF_HUB_DISABLE_TELEMETRY=1 \
    "$VENV/bin/hf" download openai-community/gpt2 >"$HEAVY_WORK/c18dl.out" 2>&1 \
    || { tail -40 "$HEAVY_WORK/c18dl.out" >&2; heavy_fail "case 18: hf download of the claimed name failed"; }
  heavy_wire_re_after case18-download \
    "/proxy/$HYB_REG/openai-community/gpt2/resolve/[^ ]+/[.]gitattributes -> 200 .*X-BatleHub-Origin: local" \
    "case 18: the claimed name's file was not answered X-BatleHub-Origin: local"
  [[ "$(hub_stats 's["hub"]["info"] + s["hub"]["other"]')" == "[]" ]] \
    || heavy_fail "case 18: the mock Hub was asked about the claimed name: $(mock_stats)"

  heavy_mark case18-revoked
  hf_create c18c "$T_PUB" "$REV_REG" acme/fresh \
    && heavy_fail "case 18: a revoked operator token let acme/fresh be created"
  heavy_wire_re_after case18-revoked "POST /proxy/$REV_REG/api/repos/create -> 503" \
    "case 18: a 401 with a revoked token was not 503"
  hold "$HEAVY_WORK/c18c.out" "503" "case 18: the client did not report the 503"
  [[ "$(hub_stats 's["hub"]["whoami"]')" == 1 ]] \
    || heavy_fail "case 18: whoami-v2 was asked $(hub_stats 's["hub"]["whoami"]') times, not once"

  heavy_mark case18-vouched
  hf_create c18d "$T_PUB" "$HYB_REG" acme/fresh \
    || { tail -40 "$HEAVY_WORK/c18d.out" >&2; heavy_fail "case 18: acme/fresh was not created with a good token"; }
  [[ "$(hub_stats 's["hub"]["whoami"]')" == 2 ]] \
    || heavy_fail "case 18: the good token's create asked whoami-v2 $(hub_stats 's["hub"]["whoami"]') times in all, not 2"
  heavy_log "CASE-18-OK"
fi

heavy_done HUGGINGFACE-HEAVY-OK
