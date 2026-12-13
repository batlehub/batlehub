#!/usr/bin/env bash
# Heavy git integration test — RFC 0056 §6.9, the cases of phases 2 to 4
# (§15): 1–10 and 12–16. Cases 11, 17 and 18 need the air gap and setup
# (phase 5) and land with it.
#
# Two transcripts, one file:
#
#   * the client tap (http_tap.py) between git and the instance, logging
#     `User-Agent` and `Git-Protocol` as well, so a line says which client
#     spoke which protocol;
#   * the upstream tap (git_fixtures.py egress), the CONNECT proxy the github
#     registry's mirror fetch goes through: one `EGRESS CONNECT host:port` line
#     per tunnel. Case 1 is its positive control — the first clone must show
#     a tunnel to github.com — so every later "nothing went upstream" is a
#     claim about an instrument that is known to see.
#
# The clients run in a closed world (`HTTPS_PROXY` at a closed port, the
# loopback exempt), so a clone that escaped its `insteadOf` rule fails rather
# than quietly reaching github.com. The upstream is the real github.com for
# the ordinary cases, on two small repositories (asdf-vm/asdf-nodejs, and
# BurntSushi/toml for a path in another case, §14 q17); the suite's own TLS
# forge (git_fixtures.py forge) for what github.com cannot be made to do.
#
# Case 13 builds ruby and python from source, so it needs a C toolchain and
# the openssl, zlib, libffi and libyaml headers; where the system has none,
# the suite takes them from mise's conda backend (logged).
#
# Run via `task test:git-heavy` or directly. Needs network (github.com), git,
# cargo (case 9: libgit2), mise, python3, openssl, cc, make. Knobs: DATABASE_URL (required), HEAVY_PORT (8220),
# HEAVY_TAP_PORT (8221), HEAVY_GIT_EGRESS_PORT (8222), HEAVY_GIT_FORGE_PORT
# (8223), COVERAGE.

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

heavy_init git 8220 8221
heavy_need git "git"
heavy_need mise "mise (case 10: gix; case 13)"
heavy_need cargo "cargo (case 9: libgit2, protocol v0)"
EGRESS='^EGRESS '
# The clients run with their own HOME; rustup must still find its toolchains.
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
heavy_need cc "a C toolchain (case 13: ruby and python built from source)"
heavy_need make "make (case 13)"
heavy_need python3 "python3 (the taps and the forge)"
heavy_need openssl "openssl (the forge's certificate)"
heavy_need curl "curl"

export HEAVY_GIT_EGRESS_PORT="${HEAVY_GIT_EGRESS_PORT:-8222}"
export HEAVY_GIT_FORGE_PORT="${HEAVY_GIT_FORGE_PORT:-8223}"
export TAP_LOG_HEADERS="User-Agent,Git-Protocol"

REG="github-$HEAVY_RUN"
PRIVATE="private-$HEAVY_RUN"
MOVED="moved-$HEAVY_RUN"
BOMBS="bombs-$HEAVY_RUN"
NODEJS="asdf-vm/asdf-nodejs"
CFG_IF="rust-lang/cfg-if"
RUBY_BUILD="rbenv/ruby-build"
PYENV="pyenv/pyenv"
GW="$HEAVY_WORK/git"
mkdir -p "$GW/home" "$GW/forge/acme"
heavy_log "git: $(git --version); mise: $(mise --version 2>/dev/null | head -1)"

# ── The suite's forge: three repositories git builds here ───────────────────
fixture_repo() {  # <name> — an empty bare repository and a work tree pushing to it
  local bare="$GW/forge/acme/$1.git" work="$GW/src-$1"
  fgit . init -q --bare -b main "$bare"
  fgit . init -q -b main "$work"
  fgit "$work" remote add origin "$bare"
}
fgit() {  # <dir> <args...> — git with nothing of the user's configuration (no signing)
  local dir="$1"
  shift
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
    git -C "$dir" -c user.name=heavy -c user.email=heavy@example.test "$@"
}

fixture_repo widget
echo "a small repository behind a credential" > "$GW/src-widget/README"
fgit "$GW/src-widget" add -A && fgit "$GW/src-widget" commit -q -m widget
fgit "$GW/src-widget" push -q origin main

# Case 18's cargo dependency, on the forge behind a credential.
fixture_repo crate
printf '[package]\nname = "heavy-crate"\nversion = "0.1.0"\nedition = "2021"\n' > "$GW/src-crate/Cargo.toml"
mkdir -p "$GW/src-crate/src" && echo 'pub fn heavy() {}' > "$GW/src-crate/src/lib.rs"
fgit "$GW/src-crate" add -A && fgit "$GW/src-crate" commit -q -m crate
fgit "$GW/src-crate" push -q origin main

# One blob past the 16 MiB object cap (§14 q10): zeros, so it is a few KiB on
# the wire and only its declared size says what it would inflate to.
fixture_repo big-blob
head -c $((17 * 1024 * 1024)) /dev/zero > "$GW/src-big-blob/big.bin"
fgit "$GW/src-big-blob" add -A && fgit "$GW/src-big-blob" commit -q -m big
fgit "$GW/src-big-blob" push -q origin main

# §14 q25's comb: a 15 MiB blob of zeros and 24 deltas each copying all of the
# one before — 375 MiB of bases kept alive from a pack of 16 KiB, past the
# 256 MiB budget. Written by hand: git's own repack makes a star of
# near-identical blobs, never a chain.
fgit . init -q --bare -b main "$GW/forge/acme/comb.git"
python3 tests/heavy/git_fixtures.py comb 24 $((15 * 1024 * 1024)) >"$GW/comb.pack" 2>"$GW/comb.commit"
fgit "$GW/forge/acme/comb.git" index-pack --stdin <"$GW/comb.pack" >/dev/null
fgit "$GW/forge/acme/comb.git" update-ref refs/heads/main "$(cat "$GW/comb.commit")"
depth="$(fgit "$GW/forge/acme/comb.git" verify-pack -v "$GW"/forge/acme/comb.git/objects/pack/*.idx \
  | awk '/chain length = / { n = $4 + 0; if (n > max) max = n } END { print max + 0 }')"
(( depth >= 17 )) || heavy_fail "the comb fixture holds a delta chain of $depth, too shallow to exceed the budget"
heavy_log "comb fixture: delta chain of $depth"

export HEAVY_GIT_CA
heavy_self_signed localhost >/dev/null
HEAVY_GIT_CA="$HEAVY_WORK/tls-pki/ca.pem"
python3 tests/heavy/git_fixtures.py forge "$HEAVY_LOG" "$HEAVY_GIT_FORGE_PORT" \
  "$HEAVY_WORK/tls-cert.pem" "$HEAVY_WORK/tls-key.pem" "$GW/forge" >"$GW/forge.err" 2>&1 &
FORGE_PID=$!
HEAVY_EXTRA_PIDS+=("$FORGE_PID")
python3 tests/heavy/git_fixtures.py egress "$HEAVY_LOG" "$HEAVY_GIT_EGRESS_PORT" >"$GW/egress.err" 2>&1 &
HEAVY_EXTRA_PIDS+=("$!")

heavy_start_server tests/heavy/config.git.toml
heavy_start_tap
curl -s -o /dev/null --cacert "$HEAVY_GIT_CA" "https://localhost:$HEAVY_GIT_FORGE_PORT/" \
  || { cat "$GW/forge.err" >&2; heavy_fail "the suite's forge never came up"; }

BASE="$HEAVY_TAP_BASE/proxy/$REG"

# The client's global configuration: the §4.1 lines, one `insteadOf` per
# `repos` entry with its identity `pushInsteadOf`.
{
  for r in "$NODEJS" "$CFG_IF" "$RUBY_BUILD" "$PYENV"; do
    printf '[url "%s"]\n\tinsteadOf = %s\n' "$BASE/$r" "https://github.com/$r"
    printf '[url "%s"]\n\tpushInsteadOf = %s\n' "https://github.com/$r" "https://github.com/$r"
  done
  printf '[user]\n\tname = heavy\n\temail = heavy@example.test\n[init]\n\tdefaultBranch = main\n'
} > "$GW/gitconfig"
# libgit2 (case 9) reads no GIT_CONFIG_GLOBAL, only $HOME/.gitconfig.
cp "$GW/gitconfig" "$GW/home/.gitconfig"

# client <stderr-file> <cmd...> — one client run in the closed world: its own
# HOME and global config, no prompt, and no route out but the loopback.
client() {
  local err="$1"
  shift
  # No askpass either: an IDE's (VS Code exports GIT_ASKPASS) answers the
  # prompt case 8 expects git to give up on, and the clone waits on a dialog.
  env -u GIT_ASKPASS -u SSH_ASKPASS -u VSCODE_GIT_ASKPASS_MAIN -u VSCODE_GIT_ASKPASS_NODE \
    HOME="$GW/home" GIT_CONFIG_GLOBAL="${CLIENT_GITCONFIG:-$GW/gitconfig}" GIT_CONFIG_NOSYSTEM=1 \
    GIT_TERMINAL_PROMPT=0 \
    HTTPS_PROXY=http://127.0.0.1:1 HTTP_PROXY=http://127.0.0.1:1 \
    https_proxy=http://127.0.0.1:1 http_proxy=http://127.0.0.1:1 \
    NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost \
    "$@" 2>"$err"
}

# direct <cmd...> — git straight at github.com, nothing of this run's rules.
direct() {
  env -u GIT_ASKPASS -u SSH_ASKPASS HOME="$GW/home" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 \
    GIT_TERMINAL_PROMPT=0 "$@"
}

metric() {  # <name> <label-ere> → the summed value on stdout, 0 when absent
  local name="$1" labels="$2" page
  page="$(curl -fsS "$HEAVY_BASE/metrics")" || heavy_fail "GET /metrics failed"
  printf '%s\n' "$page" | awk -v n="$name" -v re="$labels" '
    index($0, n) == 1 && $0 ~ re { s += $NF } END { printf "%d\n", s }'
}

storage_listing() { (cd "$HEAVY_STORAGE" && find . -type f -printf '%p %s\n' | sort); }

INFO_RE="GET /proxy/$REG/$NODEJS/info/refs[?]service=git-upload-pack -> 200"
POST_RE="POST /proxy/$REG/$NODEJS/git-upload-pack -> 200"

# ── 1. A clone through insteadOf, v2; then a path in another case ──────────
heavy_log "1. git clone (v2) through insteadOf"
upstream_head="$(heavy_retry 3 "ls-remote github.com" direct git ls-remote "https://github.com/$NODEJS" HEAD | cut -f1)"
[[ "$upstream_head" =~ ^[0-9a-f]{40}$ ]] || heavy_fail "git ls-remote of github.com gave no HEAD"
heavy_mark case1
rc=0
client "$GW/c1.err" git clone -q "https://github.com/$NODEJS" "$GW/c1" || rc=$?
(( rc == 0 )) || { cat "$GW/c1.err" >&2; heavy_fail "case 1: git clone exited $rc"; }
heavy_wire_re_after case1 "$INFO_RE .*Git-Protocol: version=2" "case 1: no v2 info/refs at the instance"
n_get="$(heavy_wire_count_after case1 "$INFO_RE")"
n_post="$(heavy_wire_count_after case1 "$POST_RE")"
[[ "$n_get" == 1 && "$n_post" == 2 ]] \
  || heavy_fail "case 1: expected one GET info/refs and two POST git-upload-pack, saw $n_get and $n_post"
heavy_wire_re_after case1 "^EGRESS CONNECT github[.]com:443" \
  "case 1: the first clone reached github.com through no tunnel — the upstream tap sees nothing, and every later 'no upstream request' would be vacuous"
[[ "$(git -C "$GW/c1" rev-parse HEAD)" == "$upstream_head" ]] \
  || heavy_fail "case 1: HEAD $(git -C "$GW/c1" rev-parse HEAD) is not github.com's $upstream_head"
git -C "$GW/c1" fsck --strict >"$GW/c1.fsck" 2>&1 || { cat "$GW/c1.fsck" >&2; heavy_fail "case 1: git fsck failed"; }

# The same mirror under another case (§14 q17): served from the mirror just
# filled, with no new tunnel; and a repository whose canonical name has
# capitals, fetched lowercased from the forge, which must answer without a
# redirect (a redirect fails the refresh, §14 q15).
heavy_mark case1-case
rc=0
client "$GW/c1b.err" git clone -q "$BASE/ASDF-VM/Asdf-NodeJS" "$GW/c1b" || rc=$?
(( rc == 0 )) || { cat "$GW/c1b.err" >&2; heavy_fail "case 1: the mixed-case clone exited $rc"; }
[[ "$(git -C "$GW/c1b" rev-parse HEAD)" == "$upstream_head" ]] || heavy_fail "case 1: the mixed-case clone is another HEAD"
heavy_wire_re_after case1-case "GET /proxy/$REG/ASDF-VM/Asdf-NodeJS/info/refs[?]service=git-upload-pack -> 200" \
  "case 1: the mixed-case path was not answered"
[[ "$(heavy_wire_count_after case1-case "$EGRESS")" == 0 ]] \
  || heavy_fail "case 1: the mixed-case path opened a tunnel: it was keyed as another mirror"
toml_head="$(heavy_retry 3 "ls-remote github.com" direct git ls-remote https://github.com/BurntSushi/toml HEAD | cut -f1)"
heavy_mark case1-capitals
rc=0
client "$GW/c1c.err" git clone -q "$BASE/BurntSushi/toml" "$GW/c1c" || rc=$?
(( rc == 0 )) || { cat "$GW/c1c.err" >&2; heavy_fail "case 1: BurntSushi/toml exited $rc (a redirect on the lowercased path?)"; }
heavy_wire_re_after case1-capitals "^EGRESS CONNECT github[.]com:443" "case 1: BurntSushi/toml was not fetched"
[[ "$(git -C "$GW/c1c" rev-parse HEAD)" == "$toml_head" ]] || heavy_fail "case 1: BurntSushi/toml is not github.com's HEAD"
heavy_log "CASE 1 OK (one GET, two POSTs, HEAD $upstream_head, fsck clean; the lowercased forge path answered)"

# ── 2. A second clone within branch_ttl_secs: nothing upstream ─────────────
heavy_log "2. a second clone, into an empty directory, within the TTL"
fresh_before="$(metric batlehub_git_mirror_refresh_total "result=\"fresh\"")"
heavy_mark case2
rc=0
client "$GW/c2.err" git clone -q "https://github.com/$NODEJS" "$GW/c2" || rc=$?
(( rc == 0 )) || { cat "$GW/c2.err" >&2; heavy_fail "case 2: git clone exited $rc"; }
heavy_wire_re_after case2 "$POST_RE" "case 2: the clone never reached the instance"
[[ "$(heavy_wire_count_after case2 "$EGRESS")" == 0 ]] || heavy_fail "case 2: a fresh mirror opened a tunnel upstream"
fresh_after="$(metric batlehub_git_mirror_refresh_total "result=\"fresh\"")"
(( fresh_after > fresh_before )) || heavy_fail "case 2: refresh_total{result=\"fresh\"} did not move ($fresh_before → $fresh_after)"
heavy_log "CASE 2 OK (no tunnel; fresh $fresh_before → $fresh_after)"

# ── 3. A shallow clone, v2: deepen 1, shallow-info ─────────────────────────
heavy_log "3. git clone --depth 1"
heavy_mark case3
rc=0
GIT_TRACE_PACKET="$GW/c3.trace" client "$GW/c3.err" git clone -q --depth 1 "https://github.com/$NODEJS" "$GW/c3" || rc=$?
(( rc == 0 )) || { cat "$GW/c3.err" >&2; heavy_fail "case 3: git clone --depth 1 exited $rc"; }
[[ "$(wc -l < "$GW/c3/.git/shallow")" == 1 ]] || heavy_fail "case 3: .git/shallow does not hold one line"
grep -qE '(clone|fetch)> deepen 1$' "$GW/c3.trace" || heavy_fail "case 3: the POST carried no deepen 1"
grep -qE '(clone|fetch)< shallow-info$' "$GW/c3.trace" || heavy_fail "case 3: the answer carried no shallow-info section"
grep -qE "(clone|fetch)< shallow $upstream_head\$" "$GW/c3.trace" || heavy_fail "case 3: the tip was not named the shallow boundary"
[[ "$(git -C "$GW/c3" rev-list --count HEAD)" == 1 ]] || heavy_fail "case 3: the clone holds more than its tip"
[[ "$(git -C "$GW/c3" rev-parse HEAD)" == "$upstream_head" ]] || heavy_fail "case 3: HEAD is not github.com's"
git -C "$GW/c3" fsck --strict >"$GW/c3.fsck" 2>&1 || { cat "$GW/c3.fsck" >&2; heavy_fail "case 3: git fsck failed"; }
heavy_wire_re_after case3 "$POST_RE .*Git-Protocol: version=2" "case 3: no v2 POST at the instance"
[[ "$(heavy_wire_count_after case3 "$EGRESS")" == 0 ]] || heavy_fail "case 3: a fresh mirror opened a tunnel"
heavy_log "CASE 3 OK (deepen 1, shallow-info naming the tip, one commit, fsck clean)"

# ── 4. Incremental fetch: haves, acknowledgments, ready ────────────────────
# rewind <dir> — the clone ten commits back, with nothing left that reaches
# what it dropped, so the next fetch has to negotiate.
rewind() {
  local d="$1"
  fgit "$d" reset -q --hard HEAD~10
  fgit "$d" tag -l | xargs -r git -C "$d" tag -d >/dev/null
  fgit "$d" for-each-ref --format='%(refname)' refs/remotes | while read -r r; do
    git -C "$d" update-ref "$r" HEAD
  done
  fgit "$d" reflog expire --expire=now --all
  fgit "$d" gc -q --prune=now
}
heavy_log "4. an incremental fetch"
rewind "$GW/c2"
heavy_mark case4
rc=0
GIT_TRACE_PACKET="$GW/c4.trace" client "$GW/c4.err" git -C "$GW/c2" fetch --progress origin || rc=$?
(( rc == 0 )) || { cat "$GW/c4.err" >&2; heavy_fail "case 4: git fetch exited $rc"; }
grep -qE 'fetch> have [0-9a-f]{40}' "$GW/c4.trace" || heavy_fail "case 4: the fetch sent no have line"
grep -qE 'fetch< acknowledgments' "$GW/c4.trace" || heavy_fail "case 4: the answer carried no acknowledgments section"
grep -qE 'fetch< ready' "$GW/c4.trace" || heavy_fail "case 4: the answer carried no ready"
[[ "$(git -C "$GW/c2" rev-parse origin/master)" == "$upstream_head" ]] || heavy_fail "case 4: the fetch did not reach github.com's HEAD"
full_bytes="$(awk -v mark='### case1' -v re="$POST_RE" 'index($0, mark) == 1 && $0 == mark { s = 1; next } /^### / { s = 0 } s && $0 ~ re { sub(/.*\(/, ""); sub(/B\).*/, ""); n += $0 } END { print n + 0 }' "$HEAVY_LOG")"
fetch_bytes="$(awk -v mark='### case4' -v re="POST /proxy/$REG/$NODEJS/git-upload-pack -> 200" 'index($0, mark) == 1 { s = 1; next } /^### / { s = 0 } s && $0 ~ re { sub(/.*\(/, ""); sub(/B\).*/, ""); n += $0 } END { print n + 0 }' "$HEAVY_LOG")"
direct git clone -q "https://github.com/$NODEJS" "$GW/c4-direct" \
  || heavy_fail "case 4: the comparison clone from github.com failed"
rewind "$GW/c4-direct"
direct git -C "$GW/c4-direct" fetch --progress origin 2>"$GW/c4-direct.err" \
  || heavy_fail "case 4: the comparison fetch from github.com failed"
# Off a tty git prints no local progress; github.com's own "Total" line remains.
github_line="$(tr '\r' '\n' <"$GW/c4-direct.err" | grep -E 'remote: Total' | tail -1 || true)"
heavy_log "case 4 measured: full clone ${full_bytes}B through the instance; this fetch ${fetch_bytes}B on the wire; the same fetch from github.com: '${github_line:-no progress line}'"
heavy_log "CASE 4 OK (haves sent; acknowledgments and ready answered)"

# ── 5. A repository not in repos: refused, nothing upstream ────────────────
heavy_log "5. a repository outside repos"
heavy_mark case5
rc=0
client "$GW/c5.err" git clone -q "$BASE/rbenv/rbenv" "$GW/c5" || rc=$?
(( rc == 128 )) || { cat "$GW/c5.err" >&2; heavy_fail "case 5: expected exit 128, got $rc"; }
heavy_client_must_say "$GW/c5.err" "fatal: remote error: repository allowlist: 'rbenv/rbenv' is not listed" \
  "case 5: git did not print the allowlist refusal"
heavy_wire_re_after case5 "GET /proxy/$REG/rbenv/rbenv/info/refs[?]service=git-upload-pack -> 200" \
  "case 5: the refusal is not a 200 ERR"
[[ "$(heavy_wire_count_after case5 "$EGRESS")" == 0 ]] || heavy_fail "case 5: a refused repository opened a tunnel"
heavy_client_said "$GW/c5.err" "fatal"
heavy_log "CASE 5 OK"

# ── 7. Push: pushInsteadOf sends it to the forge; the instance refuses one ─
heavy_log "7. push"
fgit "$GW/c1" commit -q --allow-empty -m "heavy: a push that must not reach the instance"
[[ "$(client "$GW/c7-url.err" git -C "$GW/c1" remote get-url --push origin)" == "https://github.com/$NODEJS" ]] \
  || heavy_fail "case 7: pushInsteadOf did not keep the push URL on the forge"
heavy_mark case7
rc=0
client "$GW/c7.err" git -C "$GW/c1" push origin HEAD:refs/heads/heavy-never || rc=$?
(( rc != 0 )) || heavy_fail "case 7: a push to github.com succeeded from a closed world"
heavy_client_must_say "$GW/c7.err" "github[.]com/$NODEJS" "case 7: the push did not go to the forge"
[[ "$(heavy_wire_count_after case7 '/proxy/')" == 0 ]] || heavy_fail "case 7: the push reached the instance"
before="$(storage_listing)"
heavy_mark case7-instance
rc=0
client "$GW/c7b.err" git -C "$GW/c1" push "$BASE/$NODEJS" HEAD:refs/heads/heavy-never || rc=$?
(( rc != 0 )) || heavy_fail "case 7: a push to the instance succeeded"
heavy_client_must_say "$GW/c7b.err" "remote: pushing is not served" "case 7: git did not print the refusal"
heavy_client_must_say "$GW/c7b.err" "403" "case 7: git did not report the 403"
heavy_wire_re_after case7-instance "GET /proxy/$REG/$NODEJS/info/refs[?]service=git-receive-pack -> 403" \
  "case 7: the receive-pack advertisement was not a 403"
[[ "$(storage_listing)" == "$before" ]] || heavy_fail "case 7: the refused push changed storage"
heavy_log "CASE 7 OK"

# ── 8. A registry that is not anonymous-readable ───────────────────────────
heavy_log "8. a registry behind a credential"
heavy_mark case8
rc=0
client "$GW/c8.err" git clone -q "$HEAVY_TAP_BASE/proxy/$PRIVATE/acme/widget" "$GW/c8" || rc=$?
(( rc == 128 )) || { cat "$GW/c8.err" >&2; heavy_fail "case 8: expected exit 128 without a credential, got $rc"; }
heavy_client_must_say "$GW/c8.err" "could not read Username" "case 8: git did not ask for a credential"
heavy_wire_re_after case8 "GET /proxy/$PRIVATE/acme/widget/info/refs[?]service=git-upload-pack -> 401" \
  "case 8: the anonymous request was not challenged"
cp "$GW/gitconfig" "$GW/gitconfig-cred"
printf '[credential "%s"]\n\thelper = store --file=%s\n' "$HEAVY_TAP_BASE" "$GW/credentials" >> "$GW/gitconfig-cred"
printf 'protocol=http\nhost=127.0.0.1:%s\nusername=token\npassword=heavy-git-reader\n\n' "$HEAVY_TAP_PORT" \
  | CLIENT_GITCONFIG="$GW/gitconfig-cred" client "$GW/c8-approve.err" git credential approve
heavy_mark case8-helper
rc=0
CLIENT_GITCONFIG="$GW/gitconfig-cred" client "$GW/c8b.err" git clone -q "$HEAVY_TAP_BASE/proxy/$PRIVATE/acme/widget" "$GW/c8b" || rc=$?
(( rc == 0 )) || { cat "$GW/c8b.err" >&2; heavy_fail "case 8: the clone with a stored credential exited $rc"; }
heavy_wire_re_after case8-helper "GET /proxy/$PRIVATE/acme/widget/info/refs[?]service=git-upload-pack -> 200 .*Authorization: Basic" \
  "case 8: the retried request did not carry Authorization: Basic"
[[ "$(git -C "$GW/c8b" rev-parse HEAD)" == "$(git -C "$GW/src-widget" rev-parse HEAD)" ]] || heavy_fail "case 8: wrong HEAD"
heavy_log "CASE 8 OK"

# ── 9. cargo fetch of a git dependency: libgit2, protocol v0 ───────────────
heavy_log "9. cargo fetch (libgit2, v0) of a git = dependency"
heavy_log "cargo: $(cargo --version)"
mkdir -p "$GW/c9/src" "$GW/c9-err/src"
printf '[package]\nname = "heavy-git-dep"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\ncfg-if = { git = "https://github.com/%s" }\n' \
  "$CFG_IF" > "$GW/c9/Cargo.toml"
: > "$GW/c9/src/lib.rs"
heavy_mark case9
rc=0
CARGO_HOME="$GW/cargo" CARGO_NET_GIT_FETCH_WITH_CLI=false \
  client "$GW/c9.err" cargo fetch --manifest-path "$GW/c9/Cargo.toml" || rc=$?
(( rc == 0 )) || { cat "$GW/c9.err" >&2; heavy_fail "case 9: cargo fetch exited $rc"; }
heavy_wire_re_after case9 "GET /proxy/$REG/$CFG_IF([.]git)?/info/refs[?]service=git-upload-pack -> 200" \
  "case 9: cargo's fetch never reached the instance"
heavy_wire_re_after case9 "POST /proxy/$REG/$CFG_IF([.]git)?/git-upload-pack -> 200" "case 9: cargo sent no upload-pack POST"
[[ "$(heavy_wire_count_after case9 "/proxy/$REG/$CFG_IF.*Git-Protocol")" == 0 ]] \
  || heavy_fail "case 9: cargo's requests carried Git-Protocol: libgit2 is expected to speak v0"
cargo_ua="$(awk '/^### case9/ { s = 1; next } s && /cfg-if.*info\/refs/ { sub(/.*User-Agent: /, ""); sub(/ ;.*/, ""); print; exit }' "$HEAVY_LOG")"
heavy_log "case 9: cargo's git client sent User-Agent '$cargo_ua'"
advertised="$(client "$GW/c9-ls.err" git ls-remote "$BASE/$CFG_IF" HEAD | cut -f1)"
[[ "$advertised" =~ ^[0-9a-f]{40}$ ]] || heavy_fail "case 9: the mirror advertised no HEAD for $CFG_IF"
grep -qF "source = \"git+https://github.com/$CFG_IF#$advertised\"" "$GW/c9/Cargo.lock" \
  || { cat "$GW/c9/Cargo.lock" >&2; heavy_fail "case 9: Cargo.lock does not pin the commit the mirror advertised ($advertised)"; }
# What cargo prints for an `ERR`, captured once for use/git.md.
printf '[package]\nname = "heavy-git-dep-refused"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nrbenv = { git = "%s" }\n' \
  "$BASE/rbenv/rbenv" > "$GW/c9-err/Cargo.toml"
: > "$GW/c9-err/src/lib.rs"
rc=0
CARGO_HOME="$GW/cargo" client "$GW/c9-err.err" cargo fetch --manifest-path "$GW/c9-err/Cargo.toml" || rc=$?
(( rc != 0 )) || heavy_fail "case 9: cargo fetched a repository outside repos"
heavy_log "case 9: what cargo prints for an ERR (exit $rc):"
heavy_client_said "$GW/c9-err.err" "error|allowlist|remote" 8
heavy_log "CASE 9 OK (libgit2 spoke v0 to the instance; Cargo.lock pins $advertised)"

# ── 10. mise plugins install by URL: gix, v2 ───────────────────────────────
heavy_log "10. mise plugins install (gix)"
export MISE_DATA_DIR="$GW/mise/data" MISE_CACHE_DIR="$GW/mise/cache" MISE_CONFIG_DIR="$GW/mise/config" \
  MISE_STATE_DIR="$GW/mise/state"
heavy_mark case10
rc=0
client "$GW/c10.err" mise plugins install --force heavy-nodejs "https://github.com/$NODEJS" || rc=$?
if (( rc != 0 )) || ! heavy_wire_re_seen_after case10 "POST /proxy/$REG/$NODEJS/git-upload-pack -> 200"; then
  heavy_client_said "$GW/c10.err" "error|insteadof|github" 6
  # §6.9: if gix does not apply the global insteadOf, the case uses the
  # instance URL and the registry page says so.
  heavy_log "case 10: mise did not reach the instance through insteadOf (exit $rc) — the instance URL instead"
  heavy_mark case10-direct
  rc=0
  client "$GW/c10b.err" mise plugins install --force heavy-nodejs "$BASE/$NODEJS" || rc=$?
  (( rc == 0 )) || { cat "$GW/c10b.err" >&2; heavy_fail "case 10: mise plugins install from the instance URL exited $rc"; }
  case10_mark=case10-direct case10_how="the instance URL"
else
  case10_mark=case10 case10_how="insteadOf"
fi
heavy_wire_re_after "$case10_mark" "POST /proxy/$REG/$NODEJS/git-upload-pack -> 200 .*User-Agent: git/oxide-" \
  "case 10: mise's request did not come from gix (User-Agent git/oxide-…)"
heavy_wire_re_after "$case10_mark" "Git-Protocol: version=2" "case 10: gix did not speak v2"
[[ -f "$MISE_DATA_DIR/plugins/heavy-nodejs/bin/list-all" ]] || heavy_fail "case 10: the plugin's files are not there"
heavy_log "CASE 10 OK (mise reached the instance through $case10_how; gix spoke v2)"

# ── 13. mise builds ruby and python from source: ruby-build, pyenv ────────
# The motivation of §1. The builds download their tarballs, so this case is
# not in the closed world; what keeps git off github.com is the client's own
# config: its `insteadOf` rules, and github.com's git route pointed at a dead
# proxy, so a clone that escaped its rule fails instead of succeeding there.
heavy_log "13. MISE_RUBY_COMPILE / MISE_PYTHON_COMPILE: ruby-build and pyenv through the instance"
cp "$GW/gitconfig" "$GW/gitconfig-13"
printf '[http "https://github.com/"]\n\tproxy = http://127.0.0.1:1\n' >> "$GW/gitconfig-13"
open_client() {  # <stderr-file> <cmd...> — client() with the network open
  local err="$1"
  shift
  # Out of the checkout: mise would otherwise write what it installs into the
  # repository's own mise.lock.
  ( cd "$GW" && env -u GIT_ASKPASS -u SSH_ASKPASS -u VSCODE_GIT_ASKPASS_MAIN -u VSCODE_GIT_ASKPASS_NODE \
    -u HTTPS_PROXY -u HTTP_PROXY -u https_proxy -u http_proxy \
    HOME="$GW/home" GIT_CONFIG_GLOBAL="$GW/gitconfig-13" GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 \
    "$@" 2>"$err" )
}
# Headers for the builds: the system's, else mise's conda packages, installed
# into this run's mise directories (case 10's) so no shim reaches the user's.
build_env=(MISE_YES=1)
if [[ -f /usr/include/openssl/ssl.h && -f /usr/include/zlib.h && -f /usr/include/yaml.h && -f /usr/include/ffi.h ]]; then
  heavy_log "case 13: building against the system's headers"
else
  prefixes=()
  for pkg in conda:openssl@3 conda:zlib conda:libffi conda:yaml; do
    (cd "$GW" && mise install -q "$pkg") >/dev/null 2>&1 || heavy_fail "case 13: no system headers, and mise could not install $pkg"
    prefixes+=("$(mise where "$pkg")")
  done
  cppflags="" ldflags=""
  for p in "${prefixes[@]}"; do
    cppflags+=" -I$p/include"
    ldflags+=" -L$p/lib -Wl,-rpath,$p/lib"
  done
  build_env+=(
    CPPFLAGS="$cppflags" LDFLAGS="$ldflags"
    RUBY_CONFIGURE_OPTS="--with-openssl-dir=${prefixes[0]} --with-zlib-dir=${prefixes[1]} --with-libffi-dir=${prefixes[2]} --with-libyaml-dir=${prefixes[3]} --disable-install-doc"
    PYTHON_CONFIGURE_OPTS="--with-openssl=${prefixes[0]} --with-openssl-rpath=auto"
  )
  heavy_log "case 13: no system headers; building against mise's conda packages: ${prefixes[*]}"
fi
# python-build applies its patches with patch(1). Run, not looked up: a
# mise shim named patch can be on PATH with nothing behind it.
if ! patch --version >/dev/null 2>&1; then
  (cd "$GW" && mise install -q conda:patch) >/dev/null 2>&1 || heavy_fail "case 13: no patch(1), and mise could not install conda:patch"
  build_env+=(PATH="$(mise where conda:patch)/bin:$PATH")
  heavy_log "case 13: patch(1) from mise's conda:patch"
fi

heavy_mark case13-ruby
rc=0
open_client "$GW/c13-ruby.err" env "${build_env[@]}" MISE_RUBY_COMPILE=1 mise install ruby@3.4.1 || rc=$?
(( rc == 0 )) || { tail -40 "$GW/c13-ruby.err" >&2; heavy_fail "case 13: mise install ruby@3.4.1 exited $rc"; }
heavy_wire_re_after case13-ruby "GET /proxy/$REG/$RUBY_BUILD([.]git)?/info/refs[?]service=git-upload-pack -> 200" \
  "case 13: the ruby-build clone never reached the instance"
heavy_wire_re_after case13-ruby "POST /proxy/$REG/$RUBY_BUILD([.]git)?/git-upload-pack -> 200" \
  "case 13: the ruby-build clone sent no upload-pack POST"
ruby_ua="$(awk '/^### case13-ruby/ { s = 1; next } s && /ruby-build.*git-upload-pack -> 200/ { sub(/.*User-Agent: /, ""); sub(/ ;.*/, ""); print; exit }' "$HEAVY_LOG")"
heavy_log "case 13: mise cloned ruby-build with User-Agent '$ruby_ua'"
open_client "$GW/c13-ruby-v.err" env MISE_YES=1 mise exec ruby@3.4.1 -- \
  ruby -e 'require "openssl"; require "zlib"; require "psych"; puts RUBY_VERSION' > "$GW/c13-ruby.version" \
  || { cat "$GW/c13-ruby-v.err" >&2; heavy_fail "case 13: the built ruby does not run"; }
[[ "$(cat "$GW/c13-ruby.version")" == 3.4.1 ]] || heavy_fail "case 13: the built ruby says $(cat "$GW/c13-ruby.version")"

# pyenv through mise's git CLI path (gix and libgit2 both off: with gix off
# alone mise clones through libgit2): `git clone --depth 1`, shallow.
heavy_mark case13-python
rc=0
open_client "$GW/c13-python.err" env "${build_env[@]}" MISE_PYTHON_COMPILE=1 MISE_GIX=false MISE_LIBGIT2=false \
  mise install python@3.12.8 || rc=$?
(( rc == 0 )) || { tail -40 "$GW/c13-python.err" >&2; heavy_fail "case 13: mise install python@3.12.8 exited $rc"; }
heavy_wire_re_after case13-python "POST /proxy/$REG/$PYENV([.]git)?/git-upload-pack -> 200 .*User-Agent: git/[0-9]" \
  "case 13: pyenv was not cloned through the instance by the git CLI"
pyenv_shallow="$(find "$MISE_CACHE_DIR" -path '*/.git/shallow' 2>/dev/null | grep -i pyenv | head -1 || true)"
[[ -n "$pyenv_shallow" ]] || heavy_fail "case 13: mise's pyenv clone is not shallow — the git CLI path did not clone --depth 1"
open_client "$GW/c13-python-v.err" env MISE_YES=1 mise exec python@3.12.8 -- \
  python3 -c 'import ssl, zlib, platform; print(platform.python_version())' > "$GW/c13-python.version" \
  || { cat "$GW/c13-python-v.err" >&2; heavy_fail "case 13: the built python does not run"; }
[[ "$(cat "$GW/c13-python.version")" == 3.12.8 ]] || heavy_fail "case 13: the built python says $(cat "$GW/c13-python.version")"
heavy_log "CASE 13 OK (ruby 3.4.1 built from ruby-build cloned by '$ruby_ua'; python 3.12.8 from pyenv cloned shallow ($pyenv_shallow) by the git CLI; both through the instance)"

# ── 12. --filter=blob:none: warned, full clone ─────────────────────────────
heavy_log "12. a partial clone asked for"
heavy_mark case12
rc=0
client "$GW/c12.err" git clone -q --filter=blob:none "https://github.com/$NODEJS" "$GW/c12" || rc=$?
(( rc == 0 )) || { cat "$GW/c12.err" >&2; heavy_fail "case 12: exit $rc"; }
heavy_client_must_say "$GW/c12.err" "filtering not recognized by server" "case 12: git did not warn the filter was ignored"
missing="$(git -C "$GW/c12" rev-list --objects --all --missing=print | grep -c '^?' || true)"
[[ "$missing" == 0 ]] || heavy_fail "case 12: $missing objects missing from a clone the server sent whole"
heavy_log "CASE 12 OK"

# ── 6. A blocked tag: not advertised, not clonable, explained ─────────────
# The tag is chosen from the advertisement itself — the newest annotated one,
# so case 14 has a tag *object* to want — and blocked through the admin API,
# as an operator would; its neighbour is the positive control.
heavy_log "6. a blocked tag of $RUBY_BUILD"
client "$GW/c6-tags.err" git ls-remote --tags "$BASE/$RUBY_BUILD" > "$GW/c6-tags.before" \
  || { cat "$GW/c6-tags.err" >&2; heavy_fail "case 6: git ls-remote --tags through the instance failed"; }
mapfile -t annotated < <(sed -n 's|^[0-9a-f]\{40\}\trefs/tags/\(.*\)\^{}$|\1|p' "$GW/c6-tags.before")
(( ${#annotated[@]} >= 2 )) || heavy_fail "case 6: $RUBY_BUILD advertised ${#annotated[@]} annotated tags, the case needs two"
TAG="${annotated[-1]}" KEPT="${annotated[-2]}"
TAG_OBJ="$(awk -v r="refs/tags/$TAG" '$2 == r { print $1 }' "$GW/c6-tags.before")"
KEPT_OBJ="$(awk -v r="refs/tags/$KEPT" '$2 == r { print $1 }' "$GW/c6-tags.before")"
[[ "$TAG_OBJ" =~ ^[0-9a-f]{40}$ && "$KEPT_OBJ" =~ ^[0-9a-f]{40}$ ]] || heavy_fail "case 6: no object id for $TAG or $KEPT"
heavy_log "case 6: blocking $TAG (tag object $TAG_OBJ); $KEPT stays"
heavy_block "$REG" "$RUBY_BUILD" "$TAG"
heavy_mark case6
client "$GW/c6-tags.err" git ls-remote --tags "$BASE/$RUBY_BUILD" > "$GW/c6-tags.after" \
  || { cat "$GW/c6-tags.err" >&2; heavy_fail "case 6: git ls-remote --tags after the block failed"; }
! grep -q "refs/tags/$TAG\(\^{}\)\?\$" "$GW/c6-tags.after" \
  || heavy_fail "case 6: git ls-remote --tags still lists the blocked $TAG"
grep -q "refs/tags/$KEPT\$" "$GW/c6-tags.after" || heavy_fail "case 6: the unblocked $KEPT left the advertisement too"
(( $(wc -l < "$GW/c6-tags.after") == $(wc -l < "$GW/c6-tags.before") - 2 )) \
  || heavy_fail "case 6: the block hid $(( $(wc -l < "$GW/c6-tags.before") - $(wc -l < "$GW/c6-tags.after") )) lines, not the tag and its peeled line"
heavy_wire_re_after case6 "GET /proxy/$REG/$RUBY_BUILD/info/refs[?]service=git-upload-pack -> 200" \
  "case 6: ls-remote did not reach the instance"
rc=0
client "$GW/c6.err" git clone -q --depth 1 --branch "$TAG" "https://github.com/$RUBY_BUILD" "$GW/c6" || rc=$?
(( rc == 128 )) || { cat "$GW/c6.err" >&2; heavy_fail "case 6: git clone --branch $TAG: expected exit 128, got $rc"; }
heavy_client_must_say "$GW/c6.err" "Remote branch $TAG not found in upstream origin" \
  "case 6: git did not say the blocked tag is not there"
rc=0
client "$GW/c6-kept.err" git clone -q --depth 1 --branch "$KEPT" "https://github.com/$RUBY_BUILD" "$GW/c6-kept" || rc=$?
(( rc == 0 )) || { cat "$GW/c6-kept.err" >&2; heavy_fail "case 6: git clone --branch $KEPT (not blocked) exited $rc"; }
heavy_cli "$ADMIN_TOKEN" why "$REG/$RUBY_BUILD@$TAG"
(( HEAVY_CLI_CODE == 4 )) || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 6: batlehub-cli why exited $HEAVY_CLI_CODE, not 4 (refused)"; }
heavy_client_must_say "$HEAVY_CLI_OUT" "block" "case 6: batlehub-cli why does not name the block"
heavy_client_said "$HEAVY_CLI_OUT" "block|refused" 4
heavy_log "CASE 6 OK ($TAG hidden from ls-remote and refused to clone --branch; $KEPT still clones; why names the block)"

# ── 14. A cold POST, no GET, outside repos: ERR, nothing upstream ─────────
heavy_log "14. a cold POST git-upload-pack outside repos"
heavy_mark case14
printf '0014command=ls-refs\n0000' > "$GW/c14.req"
curl -sS -o "$GW/c14.body" -w '%{http_code}' -X POST \
  -H 'Content-Type: application/x-git-upload-pack-request' -H 'Git-Protocol: version=2' \
  --data-binary @"$GW/c14.req" "$BASE/rbenv/rbenv.git/git-upload-pack" > "$GW/c14.code"
[[ "$(cat "$GW/c14.code")" == 200 ]] || heavy_fail "case 14: answered $(cat "$GW/c14.code"), not a 200 carrying ERR"
grep -q "ERR repository allowlist: 'rbenv/rbenv'" "$GW/c14.body" || heavy_fail "case 14: no ERR in $(head -c 200 "$GW/c14.body")"
[[ "$(heavy_wire_count_after case14 "$EGRESS")" == 0 ]] || heavy_fail "case 14: the cold POST opened a tunnel"
heavy_log "CASE 14 (first half) OK"

# The second half: a want naming the blocked tag's object, which no filtered
# ref reaches — a cold v2 POST, then a real `git fetch` by id; the kept tag's
# object, fetched the same way, is the positive control.
heavy_mark case14-blocked
printf '0012command=fetch\n0001000eofs-delta\n0032want %s\n0009done\n0000' "$TAG_OBJ" > "$GW/c14b.req"
curl -sS -o "$GW/c14b.body" -w '%{http_code}' -X POST \
  -H 'Content-Type: application/x-git-upload-pack-request' -H 'Git-Protocol: version=2' \
  --data-binary @"$GW/c14b.req" "$BASE/$RUBY_BUILD.git/git-upload-pack" > "$GW/c14b.code"
[[ "$(cat "$GW/c14b.code")" == 200 ]] || heavy_fail "case 14: the want on $TAG answered $(cat "$GW/c14b.code")"
grep -q "ERR upload-pack: not our ref $TAG_OBJ" "$GW/c14b.body" \
  || heavy_fail "case 14: a want on the blocked tag object got $(head -c 200 "$GW/c14b.body")"
fgit . init -q "$GW/c14b"
rc=0
client "$GW/c14b.err" git -C "$GW/c14b" fetch -q "$BASE/$RUBY_BUILD" "$TAG_OBJ" || rc=$?
(( rc == 128 )) || { cat "$GW/c14b.err" >&2; heavy_fail "case 14: git fetch of the blocked tag object: expected exit 128, got $rc"; }
heavy_client_must_say "$GW/c14b.err" "not our ref $TAG_OBJ" "case 14: git did not print the refusal of the blocked tag object"
rc=0
client "$GW/c14b-kept.err" git -C "$GW/c14b" fetch -q "$BASE/$RUBY_BUILD" "$KEPT_OBJ" || rc=$?
(( rc == 0 )) || { cat "$GW/c14b-kept.err" >&2; heavy_fail "case 14: git fetch of the kept tag object exited $rc"; }
[[ "$(fgit "$GW/c14b" cat-file -t "$KEPT_OBJ")" == tag ]] || heavy_fail "case 14: the kept tag object did not arrive"
heavy_wire_re_after case14-blocked "POST /proxy/$REG/$RUBY_BUILD/git-upload-pack -> 200 .*Git-Protocol: version=2" \
  "case 14: git's fetch by id never reached the instance"
[[ "$(heavy_wire_count_after case14-blocked "$EGRESS")" == 0 ]] || heavy_fail "case 14: a want on a fresh mirror opened a tunnel"
heavy_log "CASE 14 (second half) OK (ERR not our ref $TAG_OBJ, by curl and by git fetch; $KEPT_OBJ fetched)"

# ── 15. An upstream that redirects: refused, the credential stays home ─────
heavy_log "15. a redirecting upstream"
heavy_mark case15
rc=0
client "$GW/c15.err" git clone -q "$HEAVY_TAP_BASE/proxy/$MOVED/acme/moved" "$GW/c15" || rc=$?
(( rc == 128 )) || { cat "$GW/c15.err" >&2; heavy_fail "case 15: expected exit 128, got $rc"; }
heavy_client_must_say "$GW/c15.err" "fatal: remote error: upstream redirected the mirror fetch of acme/moved" \
  "case 15: git did not print the fixed redirect refusal"
heavy_wire_re_after case15 "^FORGE GET /acme/moved[.]git/info/refs[?]service=git-upload-pack host=localhost:$HEAVY_GIT_FORGE_PORT [|] Authorization: Basic" \
  "case 15: the mirror fetch never reached the configured forge with its credential"
[[ "$(heavy_wire_count_after case15 '^FORGE .*/elsewhere')" == 0 ]] \
  || heavy_fail "case 15: the redirect was followed to the other host"
heavy_log "CASE 15 OK"

# ── 16. Inflation bombs: too_large, inside the budget ──────────────────────
heavy_log "16. a blob past the object cap and a deep delta chain"
budget=$((256 * 1024 * 1024))
too_large_before="$(metric batlehub_git_mirror_refresh_total "registry=\"$BOMBS\".*result=\"too_large\"|result=\"too_large\".*registry=\"$BOMBS\"")"
( while :; do
    curl -fsS "$HEAVY_BASE/metrics" 2>/dev/null | awk '/^batlehub_git_budget_bytes_in_use / { print $NF }'
    sleep 0.1
  done ) > "$GW/c16.samples" &
sampler=$!
HEAVY_EXTRA_PIDS+=("$sampler")
for repo in big-blob comb; do
  heavy_mark "case16-$repo"
  rc=0
  client "$GW/c16-$repo.err" git clone -q "$HEAVY_TAP_BASE/proxy/$BOMBS/acme/$repo" "$GW/c16-$repo" || rc=$?
  (( rc == 128 )) || { cat "$GW/c16-$repo.err" >&2; heavy_fail "case 16: $repo: expected exit 128, got $rc"; }
  heavy_client_must_say "$GW/c16-$repo.err" "fatal: remote error: acme/$repo exceeds max_repo_bytes" \
    "case 16: $repo was not refused as too large"
  heavy_wire_re_after "case16-$repo" "^FORGE POST /acme/${repo}[.]git/git-upload-pack" "case 16: $repo was never fetched"
done
kill "$sampler" 2>/dev/null || true
too_large_after="$(metric batlehub_git_mirror_refresh_total "registry=\"$BOMBS\".*result=\"too_large\"|result=\"too_large\".*registry=\"$BOMBS\"")"
(( too_large_after - too_large_before == 2 )) \
  || heavy_fail "case 16: refresh_total{result=\"too_large\"} moved by $((too_large_after - too_large_before)), not 2"
peak="$(awk '{ v = $1 + 0; if (v > m) m = v } END { printf "%d\n", m }' "$GW/c16.samples")"
[[ -s "$GW/c16.samples" ]] || heavy_fail "case 16: batlehub_git_budget_bytes_in_use was never exported"
(( peak <= budget )) || heavy_fail "case 16: the budget gauge reached $peak, past $budget"
heavy_log "CASE 16 OK (too_large ×2; budget gauge peak ${peak}B of ${budget}B over $(wc -l < "$GW/c16.samples") samples)"

# ── 17. Warm and export: the connected half of the air gap ────────────────
# The import on a disconnected instance and the clone there are
# `tests/heavy/airgap.sh git`'s: that suite runs the two servers.
heavy_log "17. batlehub-cli git warm and git export"
heavy_mark case17
heavy_cli "$ADMIN_TOKEN" git warm "$REG"
(( HEAVY_CLI_CODE == 0 )) || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 17: git warm $REG exited $HEAVY_CLI_CODE"; }
heavy_client_must_say "$HEAVY_CLI_OUT" "^warming '$REG': 5 repositories, 0 globs" "case 17: the warm header is not the §4.4 one"
heavy_client_must_say "$HEAVY_CLI_OUT" "^done: [0-9]+ updated, [0-9]+ fresh, 0 failed, 0 skipped" "case 17: the warm did not end clean"
[[ "$(grep -ciE "^  ($NODEJS|BurntSushi/toml|$CFG_IF|$RUBY_BUILD|$PYENV) +(updated|fresh)" "$HEAVY_CLI_OUT")" == 5 ]] \
  || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 17: not every repository was warmed updated or fresh"; }
heavy_wire_re_after case17 "POST /api/v1/admin/registries/$REG/git/warm -> 202" "case 17: the warm route did not answer 202"
heavy_cli "$ADMIN_TOKEN" git warm "$BOMBS"
(( HEAVY_CLI_CODE == 1 )) || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 17: warming the bombs exited $HEAVY_CLI_CODE, not 1"; }
[[ "$(grep -cE "^  acme/(big-blob|comb) +too_large" "$HEAVY_CLI_OUT")" == 2 ]] \
  || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 17: the bombs were not reported too_large"; }
heavy_client_must_say "$HEAVY_CLI_OUT" "^done: 0 updated, 0 fresh, 2 failed, 0 skipped" "case 17: too_large did not count as failed"
heavy_cli heavy-git-reader git warm "$REG"
(( HEAVY_CLI_CODE == 4 )) || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 17: a non-admin warm exited $HEAVY_CLI_CODE, not 4"; }
openssl rand -hex 32 > "$GW/bundle.key"
heavy_cli "$ADMIN_TOKEN" git export "$REG" --sign-key "$GW/bundle.key" -o "$GW/git.bhub"
(( HEAVY_CLI_CODE == 0 )) || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 17: git export exited $HEAVY_CLI_CODE"; }
heavy_client_must_say "$HEAVY_CLI_OUT" "git.bhub: 5 repositories, [0-9]+ objects, bundle git-$REG-" "case 17: the export did not carry the five mirrors"
tar -tf "$GW/git.bhub" > "$GW/git.bhub.list" || heavy_fail "case 17: the bundle is not a tar"
for member in manifest.json manifest.sig; do
  grep -qx "$member" "$GW/git.bhub.list" || heavy_fail "case 17: the bundle has no $member"
done
tar -xOf "$GW/git.bhub" manifest.json > "$GW/git.manifest.json"
python3 - "$GW/git.manifest.json" <<'PY' || heavy_fail "case 17: the manifest is not a version-2 git-mirror manifest"
import json, sys
m = json.load(open(sys.argv[1]))
kinds = {e.get("kind") for e in m["entries"]}
assert m["bundle_version"] == 2, m["bundle_version"]
assert kinds == {"git-mirror"}, kinds
assert len({e["package_name"] for e in m["entries"]}) == 5
assert any(e["key"].endswith(".pack") for e in m["entries"])
PY
heavy_log "CASE 17 OK (warm: 5 clean, bombs too_large exit 1, non-admin refused; export: $(wc -l < "$GW/git.bhub.list") members, version 2, signed)"

# ── 18. cargo, configured only by `setup env`, on a closed registry ───────
heavy_log "18. cargo fetch through GIT_CONFIG_* and http.extraHeader from setup env"
HOME="$HEAVY_WORK/cli-home" BATLEHUB_SERVER="$HEAVY_TAP_BASE" BATLEHUB_TOKEN=heavy-git-reader GIT_CONFIG_COUNT=1 \
  "$HEAVY_CLI" setup env --only git > "$GW/c18.env" 2> "$GW/c18.env.err" \
  || { cat "$GW/c18.env.err" >&2; heavy_fail "case 18: setup env --only git failed"; }
FORGE="https://localhost:$HEAVY_GIT_FORGE_PORT"
# Every registry the token reaches gets its rules: the first is numbered
# after the count already set, and the closed one's is among them.
[[ "$(grep -m1 -oE '^export GIT_CONFIG_KEY_[0-9]+' "$GW/c18.env")" == "export GIT_CONFIG_KEY_1" ]] \
  || { cat "$GW/c18.env" >&2; heavy_fail "case 18: setup env did not number the rules after GIT_CONFIG_COUNT=1"; }
grep -qE "^export GIT_CONFIG_KEY_[1-9][0-9]*='url\.$HEAVY_TAP_BASE/proxy/$PRIVATE/acme/crate\.insteadOf'$" "$GW/c18.env" \
  || { cat "$GW/c18.env" >&2; heavy_fail "case 18: setup env printed no rule for $PRIVATE/acme/crate"; }
grep -qF "'Authorization: Bearer heavy-git-reader'" "$GW/c18.env" || heavy_fail "case 18: setup env printed no extraHeader"
# The count setup env saw was 1: the slot it skipped is filled here, as a CI
# image's own variable would be.
mkdir -p "$GW/c18/src"
printf '[package]\nname = "heavy-git-dep-closed"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nheavy-crate = { git = "%s/acme/crate" }\n' \
  "$FORGE" > "$GW/c18/Cargo.toml"
: > "$GW/c18/src/lib.rs"
c18() {  # <mark> <stderr> <fetch-with-cli> — cargo fetch with only the env form
  local mark="$1" err="$2" cli="$3"
  heavy_mark "$mark"
  # shellcheck source=/dev/null
  ( set -a; . "$GW/c18.env"; set +a
    export GIT_CONFIG_KEY_0=core.askPass GIT_CONFIG_VALUE_0=
    CARGO_HOME="$GW/cargo18-$cli" CARGO_NET_GIT_FETCH_WITH_CLI="$cli" CLIENT_GITCONFIG=/dev/null \
      client "$err" cargo fetch --manifest-path "$GW/c18/Cargo.toml" )
}
c18_reached() {
  local mark="$1"
  heavy_wire_re_seen_after "$mark" "POST /proxy/$PRIVATE/acme/crate([.]git)?/git-upload-pack -> 200 .*Authorization: Bearer"
}
rc=0
c18 case18 "$GW/c18.err" false || rc=$?
if (( rc == 0 )) && c18_reached case18; then
  case18_how="libgit2 read GIT_CONFIG_* and http.extraHeader"
else
  heavy_client_said "$GW/c18.err" "error|insteadof|auth|401|localhost" 6
  heavy_log "case 18: libgit2 did not clone through the env form (exit $rc); CARGO_NET_GIT_FETCH_WITH_CLI=true"
  rc=0
  c18 case18-cli "$GW/c18b.err" true || rc=$?
  (( rc == 0 )) || { cat "$GW/c18b.err" >&2; heavy_fail "case 18: cargo fetch with the git CLI exited $rc"; }
  c18_reached case18-cli || heavy_fail "case 18: the git CLI did not reach the instance with the Bearer header"
  case18_how="libgit2 did not; the git CLI (CARGO_NET_GIT_FETCH_WITH_CLI=true) did"
fi
grep -qF "source = \"git+$FORGE/acme/crate#$(git -C "$GW/src-crate" rev-parse HEAD)\"" "$GW/c18/Cargo.lock" \
  || { cat "$GW/c18/Cargo.lock" >&2; heavy_fail "case 18: Cargo.lock does not pin the crate's commit"; }
heavy_log "CASE 18 OK ($case18_how)"

# ── 11. The forge goes away after a first clone ────────────────────────────
# Last: it kills the suite's forge.
heavy_log "11. an unreachable upstream with a held mirror"
for r in "stale-$HEAVY_RUN" "nostale-$HEAVY_RUN"; do
  rc=0
  client "$GW/c11-$r.err" git clone -q "$HEAVY_TAP_BASE/proxy/$r/acme/widget" "$GW/c11-$r" || rc=$?
  (( rc == 0 )) || { cat "$GW/c11-$r.err" >&2; heavy_fail "case 11: the first clone from $r exited $rc"; }
done
kill "$FORGE_PID"
wait "$FORGE_PID" 2>/dev/null || true
! curl -s -o /dev/null --max-time 2 --cacert "$HEAVY_GIT_CA" "https://localhost:$HEAVY_GIT_FORGE_PORT/" \
  || heavy_fail "case 11: the forge still answers"
sleep 11  # past branch_ttl_secs = 10
heavy_mark case11
failed_before="$(metric batlehub_git_mirror_refresh_total "result=\"failed\"")"
rc=0
client "$GW/c11-stale.err" git clone -q "$HEAVY_TAP_BASE/proxy/stale-$HEAVY_RUN/acme/widget" "$GW/c11-stale" || rc=$?
(( rc == 0 )) || { cat "$GW/c11-stale.err" >&2; heavy_fail "case 11: the stale clone exited $rc"; }
[[ "$(git -C "$GW/c11-stale" rev-parse HEAD)" == "$(git -C "$GW/src-widget" rev-parse HEAD)" ]] \
  || heavy_fail "case 11: the stale clone is another HEAD"
rc=0
client "$GW/c11-nostale.err" git clone -q "$HEAVY_TAP_BASE/proxy/nostale-$HEAVY_RUN/acme/widget" "$GW/c11-nostale" || rc=$?
(( rc == 128 )) || { cat "$GW/c11-nostale.err" >&2; heavy_fail "case 11: serve_stale = false: expected exit 128, got $rc"; }
heavy_client_must_say "$GW/c11-nostale.err" "fatal: remote error: upstream unreachable for acme/widget" \
  "case 11: git did not print the upstream-unreachable refusal"
failed_after="$(metric batlehub_git_mirror_refresh_total "result=\"failed\"")"
(( failed_after - failed_before >= 2 )) || heavy_fail "case 11: refresh_total{result=\"failed\"} moved by $((failed_after - failed_before)), not 2"
heavy_log "CASE 11 OK (stale served with the forge gone; serve_stale = false refused)"

heavy_done GIT-HEAVY-OK
