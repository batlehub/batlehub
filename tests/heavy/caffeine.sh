#!/usr/bin/env bash
# RFC 0055 §6.P phase 4: the real `caffeine` client against a real instance.
#
# closed_world.sh's `phase_caffeine` drives the protocol with curl, egress
# denied: refused archives (obs. 3), `requires` at publish (4), ownership (5)
# and import (6–8) are proven there and not repeated. What only the client can
# say is here:
#
#    1  publish, then `pack add hub:p@1.0.0`: metadata,
#       then one archive, and the pack runs
#    2  other bytes for the same version: the hub's 409, quoted, exit 1, the
#       stored sha256 unchanged; the same bytes: accepted again
#    9  yank with a reason: search drops it, the metadata says so, and an
#       install from a lock pinning it succeeds printing the reason
#   10  `direct_git = "deny"`: a git source is refused before any git process
#   11  a `private` pack: the outsider's search does not reveal
#       it, and its metadata is the 404 of a name nobody published
#   12  a version held by a verdict: the metadata carries `quarantine`, the
#       archive is refused, and caffeine refuses it at resolution (its RFC
#       0001 §18: refused, not waited on)
#
# Client: `caffeine` on PATH, built from getcaffeine/caffeine b06f4633
# (caffeine#17). Not in CI until caffeine releases the hub: run it by hand.
# Ports: 8210 (server), 8211 (tap).
# Environment: DATABASE_URL (required); HEAVY_PORT, HEAVY_TAP_PORT; COVERAGE.

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"
heavy_init caffeine 8210 8211
heavy_need caffeine "cargo install --git https://github.com/getcaffeine/caffeine --rev b06f4633d0b3802571abe5b51d5b92cf87cef657"
heavy_need python3 "python3"
heavy_need curl "curl"
heavy_need git "git"

REG="caffeine-$HEAVY_RUN"
HELD="caffeine-held-$HEAVY_RUN"
READER="heavy-caffeine-reader"
OUTSIDER="heavy-caffeine-outsider"

heavy_start_server tests/heavy/config.caffeine.toml
heavy_start_tap
HUB="$HEAVY_TAP_BASE/proxy/$REG/caffeine"

# cf_home <label> <hub-url> — a fresh CAFFEINE_HOME pointed at a hub; echoes it.
cf_home() {
  local home="$HEAVY_WORK/home-$1"
  mkdir -p "$home/pipelines" "$home/prompts" "$HEAVY_WORK/work-$1"
  printf 'packs:\n  hub: %s\n' "$2" >"$home/config.yaml"
  echo "$home"
}

# cf <label> <token|-> <args…> — caffeine in that home, output in
# $HEAVY_WORK/out-<label>.txt, its exit status returned.
cf() {
  local label="$1" token="$2"
  shift 2
  local -a env=(CAFFEINE_HOME="$HEAVY_WORK/home-$label" NO_COLOR=1)
  [[ "$token" == "-" ]] || env+=(CAFFEINE_HUB_TOKEN="$token")
  (cd "$HEAVY_WORK/work-$label" && env "${env[@]}" caffeine "$@" --plain) \
    >"$HEAVY_WORK/out-$label.txt" 2>&1
}

# must_say <label> <fixed text> <what> — the client's own words, or fail.
must_say() {
  grep -qF -- "$2" "$HEAVY_WORK/out-$1.txt" \
    || { cat "$HEAVY_WORK/out-$1.txt" >&2; heavy_fail "caffeine: $3 (no '$2' in its output)"; }
}

# make_pack <dir> <name> <version> <greeting> — pack.yaml, one pipeline named
# after the pack that writes <greeting> to .agent/OUT, and its script.
make_pack() {
  local dir="$1"
  mkdir -p "$dir/pipelines" "$dir/checks"
  printf 'name: %s\nversion: %s\ndescription: the %s pack\nkeywords: [heavy]\n' "$2" "$3" "$2" >"$dir/pack.yaml"
  printf 'steps:\n  - name: hi\n    run: python3 {{pack}}/checks/hi.py > .agent/OUT\n' >"$dir/pipelines/$2-hi.yaml"
  printf "print('%s')\n" "$4" >"$dir/checks/hi.py"
}

# meta <token> <hub-path> <python expression over d> — one value of a hub answer.
meta() {
  curl -sS -H "Authorization: Bearer $1" "$HUB/$2" \
    | python3 -c 'import json, sys; d = json.load(sys.stdin); print(eval(sys.argv[1]))' "$3"
}

cf_home pub "$HUB" >/dev/null
cf_home use "$HUB" >/dev/null
cf_home out "$HUB" >/dev/null
cf_home git "$HUB" >/dev/null
cf_home held "$HEAVY_TAP_BASE/proxy/$HELD/caffeine" >/dev/null

# ── 1. Publish, install with the client, run ─────────────────────────────────
P="$HEAVY_WORK/src/p"
make_pack "$P" p 1.0.0 "hi from p 1.0.0"
heavy_mark publish
cf pub "$ADMIN_TOKEN" pack publish "$P" || { cat "$HEAVY_WORK/out-pub.txt" >&2; heavy_fail "caffeine pack publish of p 1.0.0 failed"; }
must_say pub "p 1.0.0 → 127.0.0.1" "the publish did not report the hub"
heavy_wire_re_after publish "^PUT /proxy/$REG/caffeine/p/1[.]0[.]0/p-1[.]0[.]0[.]tar[.]zst -> 201" \
  "the publish did not reach this instance as a 201"
SHA="$(meta "$ADMIN_TOKEN" -/packs/p/1.0.0 'd["sha256"]')"
[[ "$(meta "$ADMIN_TOKEN" -/packs/p 'd["latest"]')" == 1.0.0 ]] || heavy_fail "p 1.0.0 is not latest once published"

heavy_mark add
cf use "$READER" pack add hub:p@1.0.0 --yes \
  || { cat "$HEAVY_WORK/out-use.txt" >&2; heavy_fail "caffeine pack add hub:p@1.0.0 failed"; }
heavy_wire_re_after add "^GET /proxy/$REG/caffeine/-/packs/p/1[.]0[.]0 -> 200" "the add did not read p's metadata"
[[ "$(heavy_wire_count_after add "^GET /proxy/$REG/caffeine/p/1[.]0[.]0/p-1[.]0[.]0[.]tar[.]zst -> 200")" == 1 ]] \
  || heavy_fail "the add did not download p's archive exactly once"
LOCK="$HEAVY_WORK/home-use/packs.lock"
[[ "$(python3 -c 'import json, sys; print([e["sha256"] for e in json.load(open(sys.argv[1]))["packs"] if e["name"] == "p"][0])' "$LOCK")" == "$SHA" ]] \
  || { cat "$LOCK" >&2; heavy_fail "packs.lock does not pin the hub's sha256 $SHA"; }
cf use - run p-hi || { cat "$HEAVY_WORK/out-use.txt" >&2; heavy_fail "the installed pack does not run"; }
# `.agent/` is the run's log folder, under the home's runs/.
grep -qx 'hi from p 1.0.0' "$(find "$HEAVY_WORK/home-use/runs" -name OUT | head -1)" \
  || heavy_fail "the pack ran but did not write its greeting"
heavy_log "CAFFEINE-ADD-OK (published, added from metadata then one archive, pinned $SHA, ran)"

# ── 2. Versions are immutable ───────────────────────────────────────────────
heavy_mark republish
cf pub "$ADMIN_TOKEN" pack publish "$P" || { cat "$HEAVY_WORK/out-pub.txt" >&2; heavy_fail "the identical republish failed"; }
must_say pub "already published with these bytes" "the identical republish was not reported as such"
printf "print('changed')\n" >"$P/checks/hi.py"
if cf pub "$ADMIN_TOKEN" pack publish "$P"; then
  heavy_fail "a republish of p 1.0.0 with other bytes exited 0"
fi
must_say pub "(409)" "the other-bytes republish did not quote the hub's 409"
heavy_wire_re_after republish "^PUT /proxy/$REG/caffeine/p/1[.]0[.]0/p-1[.]0[.]0[.]tar[.]zst -> 409" \
  "the other-bytes republish was not refused by this instance"
[[ "$(meta "$ADMIN_TOKEN" -/packs/p/1.0.0 'd["sha256"]')" == "$SHA" ]] \
  || heavy_fail "the refused republish changed the stored sha256"
heavy_log "CAFFEINE-IMMUTABLE-OK (same bytes accepted again; other bytes 409, quoted, exit 1, sha256 kept)"

# ── 9. Yank with a reason ───────────────────────────────────────────────────
REASON="posts to the wrong channel"
heavy_mark yank
code="$(curl -sS -o "$HEAVY_WORK/yank.json" -w '%{http_code}' -X POST \
  -H "Authorization: Bearer $ADMIN_TOKEN" -H 'Content-Type: application/json' \
  --data "{\"packages\":[{\"name\":\"p\",\"version\":\"1.0.0\"}],\"reason\":\"$REASON\"}" \
  "$HEAVY_TAP_BASE/api/v1/admin/registries/$REG/bulk-yank")"
[[ "$code" == 200 ]] || { cat "$HEAVY_WORK/yank.json" >&2; heavy_fail "the yank answered $code"; }
cf use "$READER" pack search p || { cat "$HEAVY_WORK/out-use.txt" >&2; heavy_fail "caffeine pack search failed"; }
must_say use "no pack matches \`p\`" "search still lists the yanked p"
[[ "$(meta "$READER" -/packs/p '[v["yanked"] for v in d["versions"] if v["version"] == "1.0.0"]')" == "[True]" ]] \
  || heavy_fail "-/packs/p does not show 1.0.0 as yanked"
rm -rf "$HEAVY_WORK/home-use/packs/p"
cf use "$READER" pack install || { cat "$HEAVY_WORK/out-use.txt" >&2; heavy_fail "install from a lock pinning a yanked version failed"; }
must_say use "p 1.0.0 is yanked on the hub: \"$REASON\"" "the install did not print the yank reason"
[[ -d "$HEAVY_WORK/home-use/packs/p" ]] || heavy_fail "the yanked pin was not installed"
heavy_log "CAFFEINE-YANK-OK (not found by search, yanked in the metadata, installed from the lock with the reason)"

# ── 10. direct_git = "deny" ─────────────────────────────────────────────────
heavy_mark policy
TRACE="$HEAVY_WORK/git-trace"
if GIT_TRACE="$TRACE" cf git "$READER" pack add https://github.com/acme/tools --name tools --yes; then
  heavy_fail "a git source was installed past direct_git = deny"
fi
must_say git "does not allow direct git sources" "the git refusal did not name the hub's policy"
[[ ! -e "$TRACE" ]] || heavy_fail "a git process started before the policy refused the source"
heavy_wire_re_after policy "^GET /proxy/$REG/caffeine/-/policy -> 200" "the client did not read the hub's policy"
heavy_log "CAFFEINE-POLICY-OK (git refused with the hub's message, no git process)"

# ── 12. A version held by a verdict ─────────────────────────────────────────
make_pack "$HEAVY_WORK/src/q" q 1.0.0 "hi from q"
cf held "$ADMIN_TOKEN" pack publish "$HEAVY_WORK/src/q" || { cat "$HEAVY_WORK/out-held.txt" >&2; heavy_fail "the publish of q to the held hub failed"; }
HELD_HUB="$HEAVY_TAP_BASE/proxy/$HELD/caffeine"
curl -sS -H "Authorization: Bearer $READER" "$HELD_HUB/-/packs/q/1.0.0" \
  | python3 -c 'import json, sys; q = json.load(sys.stdin)["quarantine"]; sys.exit(0 if q and q.get("reason") else 1)' \
  || heavy_fail "the held version's metadata carries no quarantine reason"
# A local publish is dated now and `min_age_secs` is at least an hour, so the
# hold is MIN_AGE_NOT_MET as well as SCAN_PENDING: the 403, not the 503 kept
# for a version whose only hold is the pending scan.
code="$(curl -sS -o /dev/null -D "$HEAVY_WORK/held.h" -w '%{http_code}' -H "Authorization: Bearer $READER" "$HELD_HUB/q/1.0.0/q-1.0.0.tar.zst")"
if [[ "$code" != 403 ]] || ! grep -qi '^x-batlehub-reason:.*MIN_AGE_NOT_MET' "$HEAVY_WORK/held.h"; then
  cat "$HEAVY_WORK/held.h" >&2
  heavy_fail "the held archive answered $code, expected 403 MIN_AGE_NOT_MET"
fi
heavy_mark held
if cf held "$READER" pack add hub:q@1.0.0 --yes; then
  heavy_fail "caffeine installed a held version"
fi
must_say held "q 1.0.0 is held by the hub" "the held refusal did not say so"
[[ "$(heavy_wire_count_after held "^GET /proxy/$HELD/caffeine/q/")" == 0 ]] \
  || heavy_fail "caffeine downloaded the held archive"
heavy_log "CAFFEINE-HELD-OK (quarantine in the metadata, archive 403, refused at resolution, nothing downloaded)"

# ── 11. A pack in a namespace the caller cannot see ─────────────────────────
# The outsider reads the whole registry, but `secret` is `private` (only grants
# written on the package apply): it must look absent, the same answer as a name
# nobody published.
make_pack "$HEAVY_WORK/src/p2" p 1.1.0 "hi from p 1.1.0"
cf pub "$ADMIN_TOKEN" pack publish "$HEAVY_WORK/src/p2" || { cat "$HEAVY_WORK/out-pub.txt" >&2; heavy_fail "the publish of p 1.1.0 failed"; }
make_pack "$HEAVY_WORK/src/secret" secret 1.0.0 "hi from secret"
cf pub "$ADMIN_TOKEN" pack publish "$HEAVY_WORK/src/secret" || { cat "$HEAVY_WORK/out-pub.txt" >&2; heavy_fail "the publish of secret 1.0.0 failed"; }
code="$(curl -sS -o "$HEAVY_WORK/vis.json" -w '%{http_code}' -X PUT \
  -H "Authorization: Bearer $ADMIN_TOKEN" -H 'Content-Type: application/json' \
  --data '{"visibility":"private"}' \
  "$HEAVY_TAP_BASE/api/v1/admin/registries/$REG/packages/secret/visibility")"
[[ "$code" == 204 ]] || { cat "$HEAVY_WORK/vis.json" >&2; heavy_fail "setting secret private answered $code"; }
heavy_mark outsider
cf out "$OUTSIDER" pack search heavy || { cat "$HEAVY_WORK/out-out.txt" >&2; heavy_fail "the outsider's search failed"; }
must_say out "1.1.0" "the outsider's search does not find p, which it may see"
if grep -q 'secret' "$HEAVY_WORK/out-out.txt"; then
  cat "$HEAVY_WORK/out-out.txt" >&2
  heavy_fail "the outsider's search reveals secret"
fi
code="$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $OUTSIDER" "$HUB/-/packs/secret")"
absent="$(curl -sS -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $OUTSIDER" "$HUB/-/packs/nobody-published-this")"
[[ "$code" == 404 && "$absent" == 404 ]] \
  || heavy_fail "the outsider's -/packs/secret answered $code and an absent name $absent, expected 404 for both"
if cf out "$OUTSIDER" pack add hub:secret@1.0.0 --yes; then
  heavy_fail "the outsider installed secret"
fi
[[ "$(heavy_wire_count_after outsider "^GET /proxy/$REG/caffeine/secret/")" == 0 ]] \
  || heavy_fail "the outsider reached secret's archive"
heavy_log "CAFFEINE-HIDDEN-OK (search shows p and not secret; secret's metadata is the 404 of an absent name; the add fails)"

heavy_done "CAFFEINE-HEAVY-OK"
