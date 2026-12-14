#!/usr/bin/env bash
# Heavy Hugging Face Hub suite, large files (RFC 0058 §6.8, cases 11–13).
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
# startup, ~6 s/GiB; a local run can use less), HEAVY_HF_URL_TTL_SECS (60),
# COVERAGE. Network: PyPI only, for the client's own wheels.

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

heavy_init huggingface 8230 8231
heavy_need uv "uv (https://docs.astral.sh/uv/)"
heavy_need python3 "python3"
heavy_need sha256sum "coreutils"

HF_HUB_VERSION="${HEAVY_HF_HUB:-2.7.0}"
HF_XET_VERSION="${HEAVY_HF_XET:-1.8.2}"
BIG_BYTES="${HEAVY_HF_BIG_BYTES:-6442450944}"
URL_TTL="${HEAVY_HF_URL_TTL_SECS:-60}"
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
heavy_log "Building the mock Hub (perf/mock-upstream, release)"
cargo build --release --manifest-path perf/mock-upstream/Cargo.toml >"$HEAVY_WORK/mock-build.log" 2>&1 \
  || { cat "$HEAVY_WORK/mock-build.log" >&2; heavy_fail "the mock upstream did not build"; }
! curl -s -o /dev/null "$HEAVY_HF_UPSTREAM/health" \
  || heavy_fail "port $MOCK_PORT already answers: a mock from an earlier run is still up"
heavy_log "Starting the mock Hub: $BIG_BYTES bytes, URL TTL ${URL_TTL}s, reset at $CUT_AT"
perf/mock-upstream/target/release/mock-upstream --port "$MOCK_PORT" \
  --hf-big-bytes "$BIG_BYTES" --hf-url-ttl-secs "$URL_TTL" \
  --hf-reset-after-bytes "$CUT_AT" >"$HEAVY_WORK/mock.log" 2>&1 &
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

# ── The client ────────────────────────────────────────────────────────────────
VENV="$HEAVY_WORK/hf-venv"
PY="$VENV/bin/python"
heavy_log "Installing huggingface_hub==$HF_HUB_VERSION and hf_xet==$HF_XET_VERSION"
uv venv --quiet "$VENV" >"$HEAVY_WORK/venv.log" 2>&1 \
  && uv pip install --quiet --python "$PY" \
    "huggingface_hub==$HF_HUB_VERSION" "hf_xet==$HF_XET_VERSION" >>"$HEAVY_WORK/venv.log" 2>&1 \
  || { cat "$HEAVY_WORK/venv.log" >&2; heavy_fail "installing the client failed"; }

heavy_start_server tests/heavy/config.huggingface.toml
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

heavy_done HUGGINGFACE-HEAVY-OK
