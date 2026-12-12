# shellcheck shell=bash
# `tests/heavy/airgap.sh git` — a git mirror across the gap (RFC 0056 §5.5,
# §6.9 "air gap"). Sourced by airgap.sh after `heavy_init`; ends the run.
#
#   1. The connected instance mirrors `acme/tool` from the suite's own forge
#      on a first clone, and `batlehub-cli git warm` reports it fresh.
#   2. `batlehub-cli git export` builds a signed, version-2 bundle of it.
#   3. The forge is stopped, the disconnected instance (`[air_gap]` on, a
#      ten-second branch TTL) imports the bundle: signature ok, 0 rejected.
#   4. A clone from the disconnected instance, the client's egress denied,
#      through a tap: the forge's HEAD and tags, `git fsck` clean, and the
#      instance never tried to refresh (no `failed` or `updated` refresh).

# Run directly — CI's matrix runs `tests/heavy/<suite>.sh` — it is the same
# as `airgap.sh git`.
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  exec bash "$(dirname "$0")/airgap.sh" git
fi

heavy_need git "git"
heavy_need openssl "openssl (the forge's certificate)"

export HEAVY_AG_GIT_FORGE_PORT="${HEAVY_AG_GIT_FORGE_PORT:-8124}"
AIRGAP_PORT="${HEAVY_AIRGAP_PORT:-8120}"
REPO="acme/tool"
REG="gh-$HEAVY_RUN"
AGW="$HEAVY_WORK/airgap-git"
mkdir -p "$AGW/forge/acme" "$AGW/home"

agit() {  # <dir> <args...> — git with nothing of the user's configuration
  local dir="$1"
  shift
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
    git -C "$dir" -c user.name=heavy -c user.email=heavy@example.test -c commit.gpgSign=false \
    -c tag.gpgSign=false "$@"
}
# client <stderr> <cmd...> — no prompt, no askpass, no route out but loopback.
client() {
  local err="$1"
  shift
  env -u GIT_ASKPASS -u SSH_ASKPASS -u VSCODE_GIT_ASKPASS_MAIN -u VSCODE_GIT_ASKPASS_NODE \
    HOME="$AGW/home" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 \
    HTTPS_PROXY=http://127.0.0.1:1 HTTP_PROXY=http://127.0.0.1:1 \
    https_proxy=http://127.0.0.1:1 http_proxy=http://127.0.0.1:1 \
    NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost \
    "$@" 2>"$err"
}
metric() {  # <base> <label-ere> → summed batlehub_git_mirror_refresh_total
  local base="$1" labels="$2"
  curl -fsS "$base/metrics" | awk -v re="$labels" '
    index($0, "batlehub_git_mirror_refresh_total") == 1 && $0 ~ re { s += $NF } END { printf "%d\n", s }'
}

# ── The forge: one repository, three commits, two annotated tags ───────────
agit . init -q --bare -b main "$AGW/forge/$REPO.git"
agit . init -q -b main "$AGW/src"
for v in 1 2 3; do
  echo "release $v" > "$AGW/src/VERSION"
  agit "$AGW/src" add -A
  agit "$AGW/src" commit -q -m "release $v"
  (( v > 1 )) && agit "$AGW/src" tag -a "v$v" -m "v$v"
done
agit "$AGW/src" push -q --tags "$AGW/forge/$REPO.git" main
HEAD_SHA="$(agit "$AGW/src" rev-parse HEAD)"

export HEAVY_GIT_CA
heavy_self_signed localhost >/dev/null
HEAVY_GIT_CA="$HEAVY_WORK/tls-pki/ca.pem"
python3 tests/heavy/git_fixtures.py forge "$HEAVY_LOG" "$HEAVY_AG_GIT_FORGE_PORT" \
  "$HEAVY_WORK/tls-cert.pem" "$HEAVY_WORK/tls-key.pem" "$AGW/forge" >"$AGW/forge.err" 2>&1 &
FORGE_PID=$!
HEAVY_EXTRA_PIDS+=("$FORGE_PID")
for _ in $(seq 1 30); do
  curl -s -o /dev/null --cacert "$HEAVY_GIT_CA" "https://localhost:$HEAVY_AG_GIT_FORGE_PORT/" && break
  sleep 1
done
curl -s -o /dev/null --cacert "$HEAVY_GIT_CA" "https://localhost:$HEAVY_AG_GIT_FORGE_PORT/" \
  || { cat "$AGW/forge.err" >&2; heavy_fail "the suite's forge never came up"; }

# ── 1. The connected side mirrors it, and warm finds it fresh ──────────────
heavy_start_server tests/heavy/config.airgap-git.toml
cargo build --quiet -p batlehub-cli >"$AGW/cli-build.txt" 2>&1 \
  || { cat "$AGW/cli-build.txt" >&2; heavy_fail "the CLI did not build"; }
CLI="$(cargo metadata --format-version 1 --no-deps \
  | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')/debug/batlehub-cli"
export BATLEHUB_TOKEN="$ADMIN_TOKEN"

rc=0
client "$AGW/c1.err" git clone -q "$HEAVY_BASE/proxy/$REG/$REPO" "$AGW/c1" || rc=$?
(( rc == 0 )) || { cat "$AGW/c1.err" >&2; heavy_fail "the connected clone exited $rc"; }
[[ "$(git -C "$AGW/c1" rev-parse HEAD)" == "$HEAD_SHA" ]] || heavy_fail "the connected clone is another HEAD"

BATLEHUB_SERVER="$HEAVY_BASE" "$CLI" git warm "$REG" >"$AGW/warm.txt" 2>&1 \
  || { cat "$AGW/warm.txt" >&2; heavy_fail "git warm exited non-zero"; }
heavy_client_must_say "$AGW/warm.txt" "^  $REPO +fresh" "git warm did not find the mirror fresh"
heavy_log "AIRGAP-GIT-CONNECTED-OK ($(tail -1 "$AGW/warm.txt"))"

# ── 2. The bundle ──────────────────────────────────────────────────────────
head -c 32 /dev/urandom | od -An -tx1 | tr -d " \n" > "$AGW/bundle.key"
BATLEHUB_SERVER="$HEAVY_BASE" "$CLI" git export "$REG" --sign-key "$AGW/bundle.key" -o "$AGW/git.bhub" \
  >"$AGW/export.txt" 2>&1 || { cat "$AGW/export.txt" >&2; heavy_fail "git export exited non-zero"; }
heavy_client_must_say "$AGW/export.txt" "git.bhub: 1 repositories" "the export did not carry the mirror"
HEAVY_BUNDLE_PUBKEY="$(sed -n 's/^public key (air_gap.bundle_trusted_keys): \([0-9a-f]\{64\}\)$/\1/p' "$AGW/export.txt")"
[[ -n "$HEAVY_BUNDLE_PUBKEY" ]] || { cat "$AGW/export.txt" >&2; heavy_fail "the export printed no public key"; }
export HEAVY_BUNDLE_PUBKEY
tar -xOf "$AGW/git.bhub" manifest.json > "$AGW/manifest.json"
python3 - "$AGW/manifest.json" <<'PY' || heavy_fail "the bundle is not a version-2 git-mirror bundle"
import json, sys
m = json.load(open(sys.argv[1]))
assert m["bundle_version"] == 2, m["bundle_version"]
assert {e.get("kind") for e in m["entries"]} == {"git-mirror"}
exts = sorted(e["key"].rsplit(".", 1)[-1] for e in m["entries"])
assert exts == ["idx", "json", "pack"], exts
PY
heavy_log "AIRGAP-GIT-EXPORT-OK ($(head -1 "$AGW/export.txt"))"

# ── 3. The gap: the forge goes, the other side imports ─────────────────────
kill "$FORGE_PID"
wait "$FORGE_PID" 2>/dev/null || true
! curl -s -o /dev/null --max-time 2 --cacert "$HEAVY_GIT_CA" "https://localhost:$HEAVY_AG_GIT_FORGE_PORT/" \
  || heavy_fail "the forge still answers"
heavy_start_second_server tests/heavy/config.airgap-git-disconnected.toml "$AIRGAP_PORT" "$AGW/storage2"
AG_BASE="$HEAVY_BASE2"
BATLEHUB_SERVER="$AG_BASE" "$CLI" mise import "$AGW/git.bhub" >"$AGW/import.txt" 2>&1 \
  || { cat "$AGW/import.txt" >&2; heavy_fail "the import failed"; }
heavy_client_must_say "$AGW/import.txt" "signature ok" "the import did not verify the signature"
heavy_client_must_say "$AGW/import.txt" " 0 rejected" "the import rejected something"
heavy_log "AIRGAP-GIT-IMPORT-OK ($(head -1 "$AGW/import.txt"))"

# ── 4. A clone on the disconnected side ────────────────────────────────────
python3 tests/heavy/http_tap.py "$HEAVY_LOG" "$HEAVY_TAP_PORT" "$AIRGAP_PORT" >"$AGW/tap.err" 2>&1 &
HEAVY_TAP_PID=$!
export HEAVY_TAP_PID  # stopped by lib.sh's cleanup
for _ in $(seq 1 30); do
  curl -s -o /dev/null "$HEAVY_TAP_BASE/healthz" && break
  sleep 1
done
sleep 11  # past the disconnected side's branch_ttl_secs = 10
before_failed="$(metric "$AG_BASE" 'result="failed"')"
before_updated="$(metric "$AG_BASE" 'result="updated"')"
heavy_mark airgap-git-clone
rc=0
client "$AGW/c4.err" git clone -q "$HEAVY_TAP_BASE/proxy/$REG/$REPO" "$AGW/c4" || rc=$?
(( rc == 0 )) || { cat "$AGW/c4.err" >&2; heavy_fail "the disconnected clone exited $rc"; }
heavy_wire_re_after airgap-git-clone "POST /proxy/$REG/$REPO/git-upload-pack -> 200" \
  "the clone never reached the disconnected instance"
[[ "$(git -C "$AGW/c4" rev-parse HEAD)" == "$HEAD_SHA" ]] || heavy_fail "the disconnected clone is another HEAD"
[[ "$(git -C "$AGW/c4" tag | sort | tr '\n' ' ')" == "v2 v3 " ]] || heavy_fail "the disconnected clone's tags: $(git -C "$AGW/c4" tag | tr '\n' ' ')"
git -C "$AGW/c4" fsck --strict >"$AGW/c4.fsck" 2>&1 || { cat "$AGW/c4.fsck" >&2; heavy_fail "git fsck failed"; }
(( $(metric "$AG_BASE" 'result="failed"') == before_failed && $(metric "$AG_BASE" 'result="updated"') == before_updated )) \
  || heavy_fail "the disconnected instance tried to refresh an imported mirror"
heavy_log "AIRGAP-GIT-CLONE-OK (HEAD $HEAD_SHA, tags v2 v3, fsck clean, no refresh attempted)"

heavy_done AIRGAP-GIT-HEAVY-OK
exit 0
