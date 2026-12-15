#!/usr/bin/env bash
# Heavy authorization test — RFC 0015's grants, against real clients and a real
# server.
#
# Every other heavy suite asks whether a client can do the thing. This one asks
# whether a client that **may not** is stopped, and whether the one that may is
# not stopped by accident. Both halves are required, and the second is the one
# that is usually missing: §13.16 records all three new ecosystem verbs shipping
# *unreachable* — held by nobody, so every endpoint answered `403` to the
# administrator — while every test passed, because each test granted its own
# verb explicitly and nothing ever asserted the identical request works for
# somebody. A negative test cannot distinguish a correct denial from a denial
# for the wrong reason (§13.17). So every assertion here is a pair.
#
# ── What only this layer can prove ───────────────────────────────────────────
#
# `crates/web/tests/authz_matrix.rs` already walks the route table in-process,
# and it is the more precise instrument. Three things it structurally cannot
# see, all of which have shipped broken before:
#
#   1. **The TOML.** The matrix builds its hierarchy from fixtures in Rust. The
#      path from `[registries.grants]` in a file, through the loader, through
#      §10's translation, into the resolver, is exercised by nothing that boots
#      a server — and §13.18 found `config.example.toml` offering a verb that
#      has never existed and stops the server starting. This suite's grants come
#      from a file the loader reads.
#   2. **The client.** A `403` a package manager turns into a silent partial
#      install is not a boundary. RFC 0009 §5.2's whole point is that "the route
#      answers correctly" and "the client is stopped" are different claims, and
#      only one of them can be checked with `curl`.
#   3. **The diagnostic agreeing with the server.** §11.6: *"a diagnostic that
#      can disagree with reality is worse than none, because it is trusted."*
#      It has disagreed twice — under a shadow (§13.7) and at the instance tier
#      (§13.9), where `explain` said `deny` and the server said `allow`. Here
#      `explain` is asked about the same request the wire just answered, on the
#      same running server, and the two must agree.
#
# ── The vocabulary is covered, and the suite proves that it is ───────────────
#
# The verb list is read out of `crates/core/src/entities/permission.rs` at run
# time rather than copied here, and the run fails if it ends with a verb it
# never exercised. A suite that silently stops covering a verb the day one is
# added is the failure mode §11.5's dead-end test exists to prevent, one layer
# up; this is the same check asked of the wire instead of of the source.
#
# ── Usage ────────────────────────────────────────────────────────────────────
#
#     tests/heavy/authz.sh [target]
#
#   matrix      every verb, every grant shape, over curl        (no client)
#   reads       the read boundary on the sixteen kinds no client phase drives,
#               and the check that every `RegistryKind` is claimed by some
#               target at all                                     (no client)
#   signing     RFC 0012 capabilities: artifact binding, expiry, and secret
#               rotation in both directions                      (no client)
#   allowlist   RFC 0051: the package allowlist, through npm — a listed and an
#               unlisted local package, and a refusal made before the dial  (npm)
#   orgs        RFC 0015-bis §6.P cases 1–12: organisations through npm,
#               mvn and batlehub-cli — create, attach, the org write gate,
#               default visibility, the seal, detach   (npm, mvn, cli)
#   audit       RFC 0036 §6.7: the audit stream under `[logging] format =
#               "json"`, as npm produces it, replayed through the shipped
#               Sigma rules                                        (npm, uv)
#   npm | pypi | nuget | composer | conda | openvsx | rubygems | terraform |
#   maven | cargo | caffeine
#               the pull boundary, driven by that ecosystem's real client.
#               Both are hermetic like the rest — they have a local mode, so the
#               run publishes its own fixture and reads it back
#   live:<kind> the same pull boundary for a kind with **no local mode**, which
#               therefore needs a real upstream for its positive arm: goproxy,
#               nodedist, godist, mise-java, sdkman, github, forgejo, gitlab,
#               generic, deb, rpm, pacman, rustup — and git, the forges' git
#               facet (RFC 0056), a target and not a kind. The one family here that reaches the internet;
#               CI runs it nightly rather than per-PR
#
# One target per invocation, like every other heavy suite: each starts its own
# server and its own tap, and Terraform's tap has to terminate TLS while the
# others must not. `task test:authz-heavy` runs them in sequence; CI runs them
# as a matrix.
#
# Environment knobs: DATABASE_URL (required), HEAVY_PORT (8089), HEAVY_TAP_PORT
# (8099, or 8444 for terraform), COVERAGE, plus the per-client version pins the
# corresponding ecosystem suite documents.

TARGET="${1:-matrix}"

# The proxy an egress-denied client is pointed at: nothing listens on port 1.
readonly AUTHZ_NO_EGRESS='http://127.0.0.1:1'
# The mise `heavy_runner_for` falls back to when none is on PATH.
readonly AUTHZ_MISE='mise@latest'

# Terraform refuses a plain-`http:` registry host outright (RFC 0009 §12.3), so
# its tap terminates TLS on a port that looks like one. Set before `heavy_init`,
# which is what reads the default.
#
# The Go tool is the same about credentials: it never sends userinfo to a
# plain-http `GOPROXY` (`web.DefaultSecurity` in modfetch/proxy.go, "refusing
# to pass credentials to insecure URL"), and `GOAUTH` is HTTPS-only too. So
# `live:goproxy` gets the TLS tap as well, or its reader arm can never pass.
if [[ "$TARGET" == "terraform" || "$TARGET" == "live:goproxy" ]]; then
  HEAVY_TAP_PORT="${HEAVY_TAP_PORT:-8444}"
  export HEAVY_TAP_HOST=localhost
fi

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

# The curl write-out that prints only the status code.
readonly CURL_STATUS='%{http_code}'

heavy_init authz 8089 8099
heavy_need python3 "python3"
heavy_need curl "curl"

# `until` is required on a shadow block and config load refuses a date already
# past — a shadow that cannot be forgotten is the entire point (§4.7) — so the
# date cannot be committed. Thirty days out: long enough that a clock skew or a
# slow CI queue cannot expire it mid-run, short enough to be obviously a test.
HEAVY_SHADOW_UNTIL="$(date -u -d '+30 days' +%F 2>/dev/null || date -u -v+30d +%F)"
export HEAVY_SHADOW_UNTIL

# RFC 0012's instance signing key. Interpolated by the loader rather than
# committed, and 32 bytes is the floor it enforces. A fixed value rather than a
# random one: the run must be reproducible, and this secret protects nothing but
# a throwaway registry on 127.0.0.1.
export HEAVY_SIGNING_SECRET="heavy-authz-url-signing-secret-not-a-real-key-0123456789"

# ── The roster ───────────────────────────────────────────────────────────────

NPM="authz-npm-$HEAVY_RUN"
SHADOW="authz-shadow-$HEAVY_RUN"
PYPI="authz-pypi-$HEAVY_RUN"
NUGET="authz-nuget-$HEAVY_RUN"
COMPOSER_REG="authz-composer-$HEAVY_RUN"
CONDA="authz-conda-$HEAVY_RUN"
VSX="authz-vsx-$HEAVY_RUN"
GEMS="authz-gems-$HEAVY_RUN"
TFREG="authz-tf-$HEAVY_RUN"
JB="authz-jb-$HEAVY_RUN"
# The `reads` sweep's registries — one per kind no client phase drives.
GO_R="authz-go-$HEAVY_RUN"
MVN_R="authz-maven-$HEAVY_RUN"
CARGO_R="authz-cargo-$HEAVY_RUN"
VSCODE_R="authz-vscode-$HEAVY_RUN"
DEB_R="authz-deb-$HEAVY_RUN"
RPM_R="authz-rpm-$HEAVY_RUN"
PACMAN_R="authz-pacman-$HEAVY_RUN"
APK_R="authz-apk-$HEAVY_RUN"
GH_R="authz-github-$HEAVY_RUN"
FJ_R="authz-forgejo-$HEAVY_RUN"
GL_R="authz-gitlab-$HEAVY_RUN"
NODEDIST_R="authz-nodedist-$HEAVY_RUN"
GODIST_R="authz-godist-$HEAVY_RUN"
MISE_JAVA_R="authz-mise-java-$HEAVY_RUN"
MV_R="authz-mise-versions-$HEAVY_RUN"
DEVFILE_R="authz-devfile-$HEAVY_RUN"
NIX_R="authz-nix-$HEAVY_RUN"
SDKMAN_R="authz-sdkman-$HEAVY_RUN"
JETBRAINS_R="authz-jetbrains-$HEAVY_RUN"
GENERIC_R="authz-generic-$HEAVY_RUN"
GALAXY_R="authz-galaxy-$HEAVY_RUN"
HELM_R="authz-helm-$HEAVY_RUN"
RUSTUP_R="authz-rustup-$HEAVY_RUN"
CAFFEINE_R="authz-caffeine-$HEAVY_RUN"
HF_R="authz-hf-$HEAVY_RUN"

# The kinds a *client* target drives. Declared here rather than inferred,
# because `authz_check_kinds_covered` has to see them from a target that drives
# none of them — every target runs in its own process against its own server,
# so no single run can observe the whole matrix. Add a client phase, add its
# kind here.
AUTHZ_CLIENT_KINDS=(npm pypi nuget composer conda openvsx rubygems terraform maven cargo
                    galaxy helm caffeine huggingface)
declare -A AUTHZ_KIND_SEEN=()

T_ADMIN="$ADMIN_TOKEN"
T_READER="authz-reader-token"
T_DENIED="authz-denied-token"
T_LISTER="authz-lister-token"
T_CARGO_PEER="authz-cargo-peer-token"
T_BROWSER="authz-browser-token"
T_SRE="authz-sre-token"
T_AUDITOR="authz-auditor-token"
T_GRANTS_READER="authz-grants-reader-token"
T_SUPPORT="authz-support-token"
T_GATE="authz-gatekeeper-token"
T_SECOPS="authz-secops-token"
# The literal used where a request must carry no credential at all. `-` rather
# than an empty string so an accidentally-unset token variable cannot silently
# turn an authenticated assertion into an anonymous one that still passes.
T_ANON="-"

PKG="authz-probe-$HEAVY_RUN"
# The subject RFC 0017's version-tier grant is written for. Holds nothing in
# `config.authz.toml` and is named nowhere else, so an `allow` about it is
# attributable to the row the suite writes and to no config tier.
GRANTEE="authz-grantee-$HEAVY_RUN"
TEAM_PKG="@team/probe-$HEAVY_RUN"
# The segment-boundary probe. `@teamx` shares `@team`'s prefix and is a
# different namespace; RFC 0011-bis §4.2 records the bug where it was not
# (`digital` matching `digital.pipeline-tools`).
TEAMX_PKG="@teamx/probe-$HEAVY_RUN"
SEALED_PKG="@sealed/probe-$HEAVY_RUN"
# A scope whose namespace grants the metadata verbs and not `source:read`.
META_PKG="@metaonly/probe-$HEAVY_RUN"
# On the shadowed registry, under the namespace whose grants are in shadow.
SHADOW_PKG="@shadowed/probe-$HEAVY_RUN"

# ── The literals this suite repeats ──────────────────────────────────────────
#
# Named rather than retyped, because each of them is load-bearing in a way a
# typo does not announce. A JSON body sent without the header is a `400` from an
# extractor that runs *before* the handler, so the request never reaches the gate
# and a negative arm passes without authorization having been consulted (the
# reason the body is not optional at §13's `explore/invalidate`). A wire
# assertion spelled `-> 403` in twenty places and `->403` in one is an assertion
# that silently stops matching. And a label is what `heavy_fail` prints: the same
# subject has to read the same way in every line of the report.
HDR_JSON="Content-Type: application/json"
WIRE_403="-> 403"
IP_BLOCKS="/api/v1/admin/ip-blocks"
WHO_DENIED="the denied user"
# The denied subject as the *oracle* names it — a `user:` principal, not the
# token that resolves to it. The two are spelled differently on purpose
# (`T_DENIED` is the credential), and an oracle asked about the token instead
# answers about a subject that holds nothing, which is an `allow`-shaped pass.
SUBJECT_DENIED="user:authz-denied"
# The verb the client phases assert a pull with, and ask `explain` about.
VERB_RELEASES_READ="releases:read"
AUTHZ_READER="user:authz-reader"

# ── Assertion helpers ────────────────────────────────────────────────────────

AUTHZ_CHECKS=0
# Verbs this run has exercised, checked against the enum at the end.
declare -A AUTHZ_VERB_SEEN=()

authz_note_verb() {
  local verb="$1"
  AUTHZ_VERB_SEEN["$verb"]=1
  return 0
}

# authz_status <method> <token|-> <path> [curl args…] — echoes the status code.
#
# Through the tap, not through the server: the transcript is what `heavy_fail`
# dumps, and an assertion whose request never appears in it is unactionable.
authz_status() {
  local method="$1" token="$2" path="$3"
  shift 3
  local args=(-s -o /dev/null -w "$CURL_STATUS" -X "$method")
  if [[ "$token" != "-" ]]; then
    args+=(-H "Authorization: Bearer $token")
  fi
  curl "${args[@]}" "$@" "$HEAVY_TAP_BASE$path"
  return 0
}

# authz_body <method> <token|-> <path> [curl args…] — echoes the response body.
authz_body() {
  local method="$1" token="$2" path="$3"
  shift 3
  local args=(-s -X "$method")
  if [[ "$token" != "-" ]]; then
    args+=(-H "Authorization: Bearer $token")
  fi
  curl "${args[@]}" "$@" "$HEAVY_TAP_BASE$path"
  return 0
}

# authz_denied <verb> <label> <method> <token> <path> [curl args…]
#
# **Exactly `403`.** Not "some error": a `404` where a `403` was meant is how
# §4.4 rule 2's deliberate not-found and an accidental routing failure become
# indistinguishable, and a `400` means the request never reached the gate.
authz_denied() {
  local verb="$1" label="$2"
  shift 2
  # What is left is `<method> <token> <path> [curl args…]`, and the report names
  # the request rather than the argument position it came from.
  local method="$1" path="$3"
  authz_note_verb "$verb"
  local got
  got="$(authz_status "$@")"
  if [[ "$got" != "403" ]]; then
    heavy_fail "$verb — $label: expected 403, got $got ($method $path)"
  fi
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))
  return 0
}

# authz_allowed <verb> <label> <method> <token> <path> [curl args…]
#
# **Not-403, rather than a specific success.** The claim being made is
# "authorization did not refuse this", and a holder can legitimately meet a
# `404` (no such package), a `400` (a body this call did not bother to build) or
# a `409` (already exists) on the far side of the gate. Asserting `200` would
# make every positive control a hostage to the fixture, and the fixtures are not
# what is under test. A `401` is treated as a refusal too: it is the
# authentication layer refusing, which is still "this request did not get past
# the gates", and a positive control that passes on one is not a control.
authz_allowed() {
  local verb="$1" label="$2"
  shift 2
  local method="$1" path="$3"
  authz_note_verb "$verb"
  local got
  got="$(authz_status "$@")"
  if [[ "$got" == "403" || "$got" == "401" ]]; then
    heavy_fail "$verb — $label: expected anything but a refusal, got $got ($method $path). \
This is the positive control: the verb is requested by a route nobody can reach."
  fi
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))
  return 0
}

# authz_refused_anonymous <verb> <label> <method> <path> [curl args…]
#
# `401` or `403`. Which one a route answers an unauthenticated caller depends on
# whether the auth layer or the grant layer speaks first, and that is a property
# of the middleware chain rather than of this document — pinning either spelling
# here would be asserting something this suite has no opinion about.
authz_refused_anonymous() {
  local verb="$1" label="$2" method="$3" path="$4"
  shift 4
  authz_note_verb "$verb"
  local got
  got="$(authz_status "$method" "$T_ANON" "$path" "$@")"
  if [[ "$got" != "403" && "$got" != "401" ]]; then
    heavy_fail "$verb — $label: an unauthenticated caller got $got, expected 401 or 403 ($method $path)"
  fi
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))
  return 0
}

# authz_explain <registry> <subject> <action> [package] [version]
#   — echoes allow | deny.
#
# The oracle. `explain` resolves the same hierarchy the request path does, and
# §11.6 requires the two to agree; asking it here, on the running server, is the
# only place that claim is checked against an answer the server actually gave.
#
# `version` is the fifth argument because RFC 0017 made the deepest tier
# writable, and `explain` was resolving without it: it composed the tiers a
# config file declares and stopped, while the request path appends the stored
# package and version nodes afterwards. So it answered `deny` where the server
# answers `allow` — the third time this diagnostic has drifted from the server
# (§13.7 under a shadow, §13.9 at the instance tier), and the reason a version
# argument that nothing passed would be a coverage hole rather than an
# unimplemented convenience.
authz_explain() {
  local registry="$1" subject="$2" action="$3" package="${4:-}" version="${5:-}"
  local q
  # Encoded by a real encoder rather than pasted: a `*` subject and the `:` in
  # `group:*:eng` are not URL-safe, and a hand-built query answers about a
  # different subject while looking correct.
  q="$(python3 -c '
import sys, urllib.parse
registry, subject, action, package, version = sys.argv[1:6]
fields = {"registry": registry, "subject": subject, "action": action}
if package:
    fields["package"] = package
if version:
    fields["version"] = version
print(urllib.parse.urlencode(fields))
' "$registry" "$subject" "$action" "$package" "$version")"
  authz_body GET "$T_ADMIN" "/api/v1/admin/authz/explain?$q" | python3 -c '
import json, sys
try:
    print(json.load(sys.stdin).get("decision", "?"))
except Exception:
    print("?")
'
  return 0
}

# authz_oracle <verb> <registry> <subject> <expected> [package] [version]
#
# Asserts `explain` answers what the wire just did.
authz_oracle() {
  local verb="$1" registry="$2" subject="$3" expected="$4" package="${5:-}" version="${6:-}"
  local got
  got="$(authz_explain "$registry" "$subject" "$verb" "$package" "$version")"
  if [[ "$got" != "$expected" ]]; then
    heavy_fail "explain disagrees with the server: $subject / $verb on \
${package:-$registry}${version:+@$version} — the wire said $expected, explain says '$got'. \
A diagnostic that can disagree with reality is worse than none (§11.6)."
  fi
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))
  return 0
}

# ── Fixtures ─────────────────────────────────────────────────────────────────

# authz_npm_publish <token> <name> <version> — echoes the status code.
#
# The wire format `npm publish` sends, built here rather than by npm: the
# matrix phase must be able to publish a *scoped* name into a sealed namespace
# and read the refusal, and installing node to do it would make the fast phase
# depend on the slow one's toolchain. The npm phase below uses the real client.
authz_npm_publish() {
  local token="$1" name="$2" version="$3"
  local body="$HEAVY_WORK/npm-publish.json"
  python3 - "$name" "$version" > "$body" <<'PY'
import base64, json, sys
name, version = sys.argv[1], sys.argv[2]
tarball = base64.b64encode(b"authz-heavy-probe").decode()
print(json.dumps({
    "name": name,
    "versions": {version: {
        "name": name,
        "version": version,
        "description": "RFC 0015 heavy authorization probe",
        "dist": {"shasum": "0" * 40},
    }},
    "_attachments": {f"{name.split('/')[-1]}-{version}.tgz": {
        "content_type": "application/octet-stream",
        "data": tarball,
        "length": len(base64.b64decode(tarball)),
    }},
}))
PY
  # The scope separator is percent-encoded because the publish route takes the
  # whole name as one path segment, which is what npm itself sends.
  local encoded="${name//\//%2f}"
  authz_status PUT "$token" "/proxy/$NPM/$encoded" \
    -H "$HDR_JSON" --data-binary @"$body"
  return 0
}

# ═════════════════════════════════════════════════════════════════════════════
# The matrix — every verb, every grant shape
# ═════════════════════════════════════════════════════════════════════════════

phase_matrix() {
  heavy_log "Seeding fixtures as the administrator"

  local rc
  rc="$(authz_npm_publish "$T_ADMIN" "$PKG" 1.0.0)"
  [[ "$rc" == 2* ]] || heavy_fail "seeding $PKG failed with $rc — the administrator cannot publish, so nothing below means anything"
  rc="$(authz_npm_publish "$T_ADMIN" "$TEAM_PKG" 1.0.0)"
  [[ "$rc" == 2* ]] || heavy_fail "seeding $TEAM_PKG failed with $rc"
  rc="$(authz_npm_publish "$T_ADMIN" "$TEAMX_PKG" 1.0.0)"
  [[ "$rc" == 2* ]] || heavy_fail "seeding $TEAMX_PKG failed with $rc"
  rc="$(authz_npm_publish "$T_ADMIN" "$META_PKG" 1.0.0)"
  [[ "$rc" == 2* ]] || heavy_fail "seeding $META_PKG failed with $rc"

  # ── 1. source:read — the pull boundary ─────────────────────────────────────
  #
  # The bytes a package manager downloads, which on npm is `source:read` rather
  # than `releases:read`: a tarball is a source archive, and
  # `handlers/proxy/npm/read.rs` says so at the route. Getting this label right
  # matters more than it looks — the reader holds all three read verbs, so an
  # assertion mislabelled `releases:read` would pass here and would be testing a
  # verb it never named.
  #
  # Same URL, same server, same second; the only thing that differs is which
  # `user:` the token resolves to.

  heavy_mark "source-read"
  heavy_log "source:read — the pull boundary"

  authz_denied source:read "$WHO_DENIED pulls an artifact" \
    GET "$T_DENIED" "/proxy/$NPM/$PKG/1.0.0/tarball"
  authz_allowed source:read "the reader pulls the same artifact" \
    GET "$T_READER" "/proxy/$NPM/$PKG/1.0.0/tarball"
  authz_refused_anonymous source:read "no credential at all" \
    GET "/proxy/$NPM/$PKG/1.0.0/tarball"
  authz_denied source:read "the lister, who holds neither read verb for bytes" \
    GET "$T_LISTER" "/proxy/$NPM/$PKG/1.0.0/tarball"

  authz_oracle source:read "$NPM" "$SUBJECT_DENIED" deny "$PKG"
  authz_oracle source:read "$NPM" "$AUTHZ_READER" allow "$PKG"

  # ── 2. releases:list — wired on one document path and not the other ────────
  #
  # §4.2 splits `releases:list` out of `releases:read` so that "build agents
  # resolve everything, people browse nothing" is expressible, and §13.14 records
  # the verb being wired at `authorize_listing`.
  #
  # There are **two** document paths, and only one of them reaches that funnel
  # before deciding:
  #
  #   `fetch_proxy_document` → `authorize_listing_audited`, which substitutes
  #   `Action::ReleasesList` for the handler's own action on purpose
  #   (`services/proxy/handle.rs`). The PyPI simple page and Composer's
  #   `packages.json` go this way, and a caller holding `releases:list` alone is
  #   served them — verified by this suite's §15 and by the pypi client phase.
  #
  #   `local_first` (`handlers/proxy/common.rs`) → `authorize_read(pkg, identity,
  #   action)` with the **handler's** action, before the local service is called
  #   at all. Every handler that goes this way passes `Action::ReleasesRead`, so
  #   the `authorize_listing(ReleasesList)` inside the local service runs only
  #   after `releases:read` has already been required. The npm packument on a
  #   local registry is one of these, and the assertions below are it: a subject
  #   granted `releases:list` alone is refused.
  #
  # So the split is real on one path and unreachable on the other, and which one
  # a document takes is not a property an operator writing a grant can see. The
  # suite pins **what the server does** rather than what §4.2 describes —
  # asserting the RFC would leave a red suite describing an intention — and the
  # day `local_first` passes a listing verb, these assertions fail and whoever
  # changed it reads this paragraph.

  heavy_mark "releases-list"
  heavy_log "releases:list — pinned as the server implements it, not as §4.2 describes it"

  authz_denied releases:list "the lister reads an npm packument (the split is not wired here)" \
    GET "$T_LISTER" "/proxy/$NPM/$PKG"
  authz_denied releases:list "$WHO_DENIED reads the packument" \
    GET "$T_DENIED" "/proxy/$NPM/$PKG"
  authz_allowed releases:list "the reader, who holds releases:read as well" \
    GET "$T_READER" "/proxy/$NPM/$PKG"

  # The oracle is asked about `releases:read`, which is the verb this route
  # actually requests. Asking it about `releases:list` would report a
  # disagreement that is the route's, not the resolver's — the model does grant
  # the lister that verb, and `explain` is right to say so.
  authz_oracle releases:read "$NPM" "user:authz-lister" deny "$PKG"

  # ── 3. The namespace tier: widening, and the segment boundary ──────────────
  #
  # The sentence `[registries.rbac]` could not say. One token, one registry,
  # two packages, two answers.

  heavy_mark "namespace"
  heavy_log "the namespace tier — a grant below the registry widens, and stops at the separator"

  local team_enc="${TEAM_PKG//\//%2f}" teamx_enc="${TEAMX_PKG//\//%2f}"
  local meta_enc="${META_PKG//\//%2f}"
  authz_allowed source:read "$WHO_DENIED pulls from the namespace that grants them" \
    GET "$T_DENIED" "/proxy/$NPM/$team_enc/1.0.0/tarball"
  authz_denied source:read "…and is still refused one namespace over" \
    GET "$T_DENIED" "/proxy/$NPM/$teamx_enc/1.0.0/tarball"
  authz_oracle source:read "$NPM" "$SUBJECT_DENIED" allow "$TEAM_PKG"
  authz_oracle source:read "$NPM" "$SUBJECT_DENIED" deny "$TEAMX_PKG"

  # A namespace granting the metadata verbs and not `source:read`: the same
  # caller resolves every version of the package and can install none of them.
  # Defensible as a policy, and the shape of an operator's mistake when they read
  # `releases:read` as "may download" — either way it is now observable.
  authz_allowed releases:read "the metadata-only namespace resolves" \
    GET "$T_DENIED" "/proxy/$NPM/$meta_enc"
  authz_denied source:read "…and hands over no bytes" \
    GET "$T_DENIED" "/proxy/$NPM/$meta_enc/1.0.0/tarball"

  # ── 4. The seal, and the administrative floor ──────────────────────────────
  #
  # `grants = {}` is the only construct in the model that takes access away, and
  # the only reason a `role:user` cannot publish to a local registry: §10 rule 5
  # hands `releases:publish` to every `role:user` and grants are additive, so
  # withholding it is not otherwise expressible.

  heavy_mark "seal"
  heavy_log "the seal — it stops inheritance, including the administrator's"

  rc="$(authz_npm_publish "$T_ADMIN" "$SEALED_PKG" 1.0.0)"
  [[ "$rc" == "403" ]] || heavy_fail \
    "the administrator published into a sealed namespace and got $rc — a seal that \
role:admin walks through is not a seal (§4.3)"
  authz_note_verb releases:publish
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  rc="$(authz_npm_publish "$T_DENIED" "$SEALED_PKG" 1.0.0)"
  [[ "$rc" == "403" ]] || heavy_fail "a role:user published into a sealed namespace and got $rc"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  # The floor. An administrator can always see what a seal contains and change
  # it — a subtree nobody can reopen is an outage that looks like a config.
  authz_allowed owners:read "the administrative floor survives the seal" \
    GET "$T_ADMIN" "/api/v1/admin/registries/$NPM/packages/${SEALED_PKG//\//%2F}/owners"
  # …and nothing else does: the floor is the ability to administer the sealed
  # node, never to use it.
  authz_denied source:read "the read verbs do not survive the seal" \
    GET "$T_ADMIN" "/proxy/$NPM/${SEALED_PKG//\//%2f}/1.0.0/tarball"

  # ── 5. Grants only widen — the surprise, pinned ────────────────────────────
  #
  # The denied user cannot read a byte of this registry and can publish to it,
  # because publish authority comes from §10 rule 5's `role:user` grant and no
  # deeper node can narrow (§4.3: "a deeper node cannot narrow… the only way to
  # withhold something an ancestor granted is to seal"). Anyone reading
  # `[registries.grants]` and expecting the absence of `releases:publish` to
  # withhold it is reading a deny rule that is not there.

  heavy_mark "additive"
  heavy_log "grants only widen — the denied puller can still publish, and that is the model"

  rc="$(authz_npm_publish "$T_DENIED" "widening-probe-$HEAVY_RUN" 1.0.0)"
  [[ "$rc" == 2* ]] || heavy_fail \
    "a role:user was refused an unsealed publish with $rc — either §10 rule 5 stopped \
granting publish to role:user, or something in front of the engine is asserting a role"

  # ── 6. The subject forms ───────────────────────────────────────────────────

  heavy_mark "subjects"
  heavy_log "the subject forms — role:, user:, and the one that matches nothing"

  # `token:` parses, loads, and prints in `explain-config` — and matches no
  # subject: `Subject` has one variant, so `SubjectMatcher::Token` answers
  # `false` for everyone. The registry block grants that subject all three read
  # verbs and the effect of that grant is nil, which §1 above is what shows: no
  # credential in this config reads anything it did not get from a `user:` or a
  # `role:` grant.
  #
  # `explain` refuses the question rather than answering `deny`, which is the
  # right refusal and worth pinning: `deny` would read as "this token is not
  # permitted", when what is true is that no principal can *be* that subject yet.
  local token_explain
  token_explain="$(authz_status GET "$T_ADMIN" \
    "/api/v1/admin/authz/explain?registry=$NPM&subject=token%3Aauthz-release-bot&action=releases%3Aread&package=$PKG")"
  [[ "$token_explain" == "400" ]] || heavy_fail \
    "explain answered $token_explain for a 'token:' subject, expected 400 — a machine token \
is not a principal any credential resolves to yet (§4.3), and answering the question at all \
would report the absence of a subject as the denial of one"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  # `role:` is `has_role_at_least`, not equality — an admin holds what a user
  # holds, which is what every existing config has always meant (§10 rule 1).
  authz_oracle releases:publish "$NPM" "role:admin" allow "$PKG"
  authz_oracle releases:publish "$NPM" "role:user" allow "$PKG"
  authz_oracle releases:read "$NPM" "*" deny "$PKG"

  # ── 7. Shadow mode ─────────────────────────────────────────────────────────
  #
  # Two npm registries with identical grant blocks; one carries a
  # `[registries.grants_shadow]`. The same token is refused by the first and
  # served by the second, and the refusal that did not happen is on record.

  heavy_mark "shadow"
  heavy_log "shadow mode — the grants refuse, the request is served, the would-have-been is recorded"

  local shadow_body="$HEAVY_WORK/shadow-publish.json"
  python3 - "$SHADOW_PKG" > "$shadow_body" <<'PY'
import base64, json, sys
name = sys.argv[1]
tarball = base64.b64encode(b"authz-heavy-probe").decode()
print(json.dumps({
    "name": name,
    "versions": {"1.0.0": {"name": name, "version": "1.0.0", "dist": {"shasum": "0" * 40}}},
    "_attachments": {f"{name.split('/')[-1]}-1.0.0.tgz": {
        "content_type": "application/octet-stream", "data": tarball, "length": 17}},
}))
PY
  rc="$(authz_status PUT "$T_ADMIN" "/proxy/$SHADOW/${SHADOW_PKG//\//%2f}" \
    -H "$HDR_JSON" --data-binary @"$shadow_body")"
  [[ "$rc" == 2* ]] || heavy_fail "seeding the shadowed registry failed with $rc"

  authz_allowed source:read "a caller the grants refuse is served under a shadow" \
    GET "$T_DENIED" "/proxy/$SHADOW/${SHADOW_PKG//\//%2f}/1.0.0/tarball"

  # `explain` must say both things: the grants refuse, and the shadow serves it.
  # Folding either into the other is the §13.7 bug — a diagnostic contradicting
  # the server it describes.
  local explained
  explained="$(authz_body GET "$T_ADMIN" \
    "/api/v1/admin/authz/explain?registry=$SHADOW&subject=user%3Aauthz-denied&action=source%3Aread&package=%40shadowed%2Fprobe-$HEAVY_RUN")"
  python3 -c '
import json, sys
d = json.loads(sys.stdin.read())
decision = d.get("decision")
assert decision == "deny", "explain should still report the grants refusing, got " + repr(decision)
assert d.get("shadowed_by"), "explain reported no shadowed_by, so it contradicts a server that served the request"
' <<<"$explained" || heavy_fail "explain does not report the shadow beside the denial (§4.7, §13.7)"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  # And the shadow log has it. A shadow whose would-have-beens are not visible
  # is failing open with no way to find out.
  local shadow_log
  shadow_log="$(authz_body GET "$T_ADMIN" "/api/v1/admin/authz/shadow")"
  python3 -c '
import json, sys
d = json.loads(sys.stdin.read())
assert not d.get("no_shadow_configured"), "the server reports no shadow configured, but the config carries one"
assert d.get("recent"), "the shadow served a refusal and recorded nothing"
' <<<"$shadow_log" || heavy_fail "the shadow log did not record the denial it served (§4.7)"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  # ── 8. catalogue:browse ────────────────────────────────────────────────────
  #
  # Not `releases:list`, and the distinction is load-bearing: browsing a
  # catalogue in a console and resolving a version from a package manager are
  # different exposures. "Build agents resolve everything, people browse
  # nothing" is a real configuration and one verb cannot express it.

  heavy_mark "browse"
  heavy_log "catalogue:browse — the console surface, which is not a listing"

  # **It filters, it does not refuse** — so the assertion is on the document, not
  # on the status. A `403` would tell a caller the catalogue exists and has
  # something in it; `200` with an empty page and `total: 0` tells them nothing,
  # and it is §4.4 rule 1 done correctly: the total is computed over the filtered
  # set rather than over the rows they may not see. An accurate count over a
  # wrong scope is not a smaller bug than no count — it is what makes the wrong
  # scope worth exploiting (survey finding 2).
  #
  # Checking the status alone here would pass against a server that discloses the
  # whole catalogue to everyone, which is the one outcome this section exists to
  # rule out.
  explore_as() {  # token -> echoes "<status> <item-count> <total>"
    local tok="$1" body status
    status="$(authz_status GET "$tok" "/api/v1/explore/packages")"
    body="$(authz_body GET "$tok" "/api/v1/explore/packages")"
    echo "$status $(python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
    print(len(d.get("items", [])), d.get("total"))
except Exception:
    print("? ?")
' <<<"$body")"
    return 0
  }

  authz_note_verb catalogue:browse
  local seen
  seen="$(explore_as "$T_BROWSER")"
  # `200 0 <n>` is an empty page too: an empty page over a total that still
  # counted the hidden rows passed this control from #404 to TD-0007 M1, while
  # the browser was shown nothing (the page was filtered by `releases:read`).
  [[ "$seen" == "200 0 "* ]] && heavy_fail \
    "the caller holding catalogue:browse sees an empty catalogue — the positive control: \
without it, every assertion below passes against a server that discloses nothing to anyone \
because the surface is broken"
  [[ "$seen" == 200\ * ]] || heavy_fail "the browser got '$seen' from explore, expected a 200"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  local who
  for who in "$T_READER" "$T_DENIED" "$T_ANON"; do
    seen="$(explore_as "$who")"
    [[ "$seen" == "200 0 0" ]] || heavy_fail \
      "a caller without catalogue:browse got '$seen' from the explore catalogue, expected \
\"200 0 0\" — an empty page whose total is also zero. Anything else is a disclosure: the \
reader holds every read verb and still must not enumerate the catalogue (§4.2), and the count \
must be taken over the filtered set (§4.4 rule 1)."
    AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))
  done

  # ── 9. The write verbs ─────────────────────────────────────────────────────
  #
  # Until §13.10 these were translated, stored and reported by `explain` while
  # being requested by **no route** — so a grants block withholding publish
  # changed nothing about who could publish, and `explain` answered `deny` for a
  # request the server served.

  heavy_mark "writes"
  heavy_log "the write verbs — on the request path, not only in the model"

  # Publish needs an identified principal: an anonymous publish creates an
  # owner-less package. That is not a role check, which is why it survived the
  # deletion of all nine `has_role_at_least` assertions.
  authz_note_verb releases:publish
  rc="$(authz_npm_publish "$T_ANON" "anon-probe-$HEAVY_RUN" 1.0.0)"
  if [[ "$rc" != "401" && "$rc" != "403" ]]; then
    heavy_fail "an anonymous publish got $rc — publish keeps one identified-principal check, \
because an anonymous publish creates an owner-less package and \`can_publish\` answers true for one"
  fi
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  authz_allowed releases:yank "the administrator yanks" \
    POST "$T_ADMIN" "/api/v1/admin/registries/$NPM/bulk-yank" \
    -H "$HDR_JSON" \
    --data "{\"packages\":[{\"name\":\"$PKG\",\"version\":\"1.0.0\"}]}"
  authz_denied releases:yank "$WHO_DENIED yanks" \
    POST "$T_DENIED" "/api/v1/admin/registries/$NPM/bulk-yank" \
    -H "$HDR_JSON" \
    --data "{\"packages\":[{\"name\":\"$PKG\",\"version\":\"1.0.0\"}]}"

  authz_allowed releases:delete "the administrator deletes" \
    POST "$T_ADMIN" "/api/v1/admin/packages/delete" \
    -H "$HDR_JSON" \
    --data "{\"registry\":\"$NPM\",\"name\":\"gone-$HEAVY_RUN\",\"version\":\"1.0.0\"}"
  authz_denied releases:delete "$WHO_DENIED deletes" \
    POST "$T_DENIED" "/api/v1/admin/packages/delete" \
    -H "$HDR_JSON" \
    --data "{\"registry\":\"$NPM\",\"name\":\"$PKG\",\"version\":\"1.0.0\"}"

  # `releases:overwrite` is consumed at exactly `immutable`'s scope, and this
  # server refuses every republish except on Maven's multi-file path (§13.6), so
  # what is assertable here is the refusal rather than a replacement. The verb
  # is reached: a republish resolves it before it resolves immutability.
  authz_note_verb releases:overwrite
  rc="$(authz_npm_publish "$T_DENIED" "$PKG" 1.0.0)"
  if [[ "$rc" == "200" || "$rc" == "201" ]]; then
    heavy_fail "republishing an existing version succeeded ($rc) — immutability is not being enforced"
  fi
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  # ── 10. Governance ─────────────────────────────────────────────────────────

  heavy_mark "governance"
  heavy_log "the governance verbs"

  authz_allowed owners:read "the administrator reads owners" \
    GET "$T_ADMIN" "/api/v1/admin/registries/$NPM/packages/$PKG/owners"
  authz_denied owners:read "$WHO_DENIED reads owners" \
    GET "$T_DENIED" "/api/v1/admin/registries/$NPM/packages/$PKG/owners"

  authz_allowed owners:write "the administrator adds an owner" \
    POST "$T_ADMIN" "/api/v1/admin/registries/$NPM/packages/$PKG/owners" \
    -H "$HDR_JSON" --data '{"principal_type":"user","principal_id":"authz-reader"}'
  authz_denied owners:write "$WHO_DENIED adds an owner" \
    POST "$T_DENIED" "/api/v1/admin/registries/$NPM/packages/$PKG/owners" \
    -H "$HDR_JSON" --data '{"principal_type":"user","principal_id":"authz-denied"}'

  authz_allowed packages:block "the administrator blocks" \
    POST "$T_ADMIN" "/api/v1/admin/packages/block" \
    -H "$HDR_JSON" \
    --data "{\"registry\":\"$NPM\",\"name\":\"$PKG\",\"version\":\"1.0.0\",\"reason\":\"heavy authz probe\"}"
  authz_denied packages:block "$WHO_DENIED blocks" \
    POST "$T_DENIED" "/api/v1/admin/packages/block" \
    -H "$HDR_JSON" \
    --data "{\"registry\":\"$NPM\",\"name\":\"$PKG\",\"version\":\"1.0.0\",\"reason\":\"nope\"}"

  authz_allowed packages:read "the administrator reads the inventory" \
    GET "$T_ADMIN" "/api/v1/admin/packages"
  authz_denied packages:read "$WHO_DENIED reads the inventory" \
    GET "$T_DENIED" "/api/v1/admin/packages"

  # §4.4's boundary for an aggregate, made explicit: **held nowhere is a 403,
  # held somewhere filters.** The `403` arm is the one that matters, and it is
  # fragile in a way worth stating — `visible_registries` refuses only when the
  # filtered set comes out *empty*, so anything that makes one registry resolve
  # `stats:read` for everybody removes the refusal for everybody. A registry-tier
  # `grants_shadow` does exactly that; this config keeps its shadow on a
  # namespace so the arm below is testing the gate rather than the shadow. See
  # the note in config.authz.toml.
  authz_allowed stats:read "the administrator reads the aggregates" \
    GET "$T_ADMIN" "/api/v1/admin/stats"
  authz_denied stats:read "$WHO_DENIED reads the aggregates" \
    GET "$T_DENIED" "/api/v1/admin/stats"
  authz_refused_anonymous stats:read "an unauthenticated caller reads the aggregates" \
    GET "/api/v1/admin/stats"

  # `gates:exempt` is granted to **nobody** by any translation rule — not even
  # to `role:admin`, deliberately (§4.5), so that silencing a gate finding is a
  # decision an estate makes rather than one it inherits. This is the only
  # assertion in the suite where the administrator is the negative arm.
  heavy_log "gates:exempt — the one verb the administrator does not hold"
  authz_denied gates:exempt "the administrator, who holds every other verb" \
    PUT "$T_ADMIN" "/api/v1/admin/registries/$NPM/policy/version/$PKG/1.0.0/rules/cve_gate" \
    -H "$HDR_JSON" \
    --data '{"reason":"heavy authz probe","exempt_until":"2030-01-01T00:00:00Z"}'
  authz_allowed gates:exempt "the token the config grants it to" \
    PUT "$T_GATE" "/api/v1/admin/registries/$NPM/policy/version/$PKG/1.0.0/rules/cve_gate" \
    -H "$HDR_JSON" \
    --data '{"reason":"heavy authz probe","exempt_until":"2030-01-01T00:00:00Z"}'

  # ── 11. The audit pair ─────────────────────────────────────────────────────
  #
  # An estate that wants a reviewer to *read* the trail does not thereby want
  # them able to erase it — including the record of their own actions, and
  # including the `audit:purge` event the purge itself writes.

  heavy_mark "audit"
  heavy_log "audit:read / audit:purge — the split that makes the delegation safe"

  authz_allowed audit:read "the auditor reads the log" \
    GET "$T_AUDITOR" "/api/v1/admin/audit-log"
  authz_denied audit:read "$WHO_DENIED reads the log" \
    GET "$T_DENIED" "/api/v1/admin/audit-log"
  authz_denied audit:purge "the auditor erases the log" \
    DELETE "$T_AUDITOR" "/api/v1/admin/audit-log?before=2020-01-01T00:00:00Z"
  authz_allowed audit:purge "the administrator erases the log" \
    DELETE "$T_ADMIN" "/api/v1/admin/audit-log?before=2020-01-01T00:00:00Z"

  # ── 12. The quota pair ─────────────────────────────────────────────────────

  heavy_mark "quota"
  heavy_log "quota:read / quota:write — a support engineer inspects, and does not zero"

  authz_allowed quota:read "support reads quota usage" \
    GET "$T_SUPPORT" "/api/v1/admin/quota"
  authz_denied quota:read "$WHO_DENIED reads quota usage" \
    GET "$T_DENIED" "/api/v1/admin/quota"
  authz_denied quota:write "support resets a user's counters" \
    DELETE "$T_SUPPORT" "/api/v1/admin/quota/$NPM/authz-reader"
  authz_allowed quota:write "the administrator resets them" \
    DELETE "$T_ADMIN" "/api/v1/admin/quota/$NPM/authz-reader"

  # ── 12-bis. The grants pair, and the tier it writes (RFC 0017) ─────────────
  #
  # The editor for the two tiers a config file cannot enumerate. Three things
  # are asserted, in the order they can fail:
  #
  #   1. **The pair is split.** `grants:read` does not confer `grants:write`.
  #      Open question 2 closed them as separate verbs because a grant listing
  #      enumerates every subject that can reach a private package — the larger
  #      of the two disclosures, and not the one `audit:read` covers.
  #   2. **The version tier is writable at all.** Migration 041 has carried
  #      `node_kind = 'version'` since RFC 0015 and nothing could populate it;
  #      the whole RFC is that this `PUT` exists.
  #   3. **`explain` agrees about the row that was just written.** This is the
  #      one that failed. §6.3 said the diagnostic needed no change because it
  #      "resolves through the same path"; it did not — the stored tiers are
  #      appended after a short-circuit no diagnostic reaches, so `explain`
  #      answered `deny` about a grant the server honours.

  heavy_mark "grants"
  heavy_log "grants:read / grants:write — RFC 0017's editor, and the version tier it writes"

  authz_allowed grants:read "the grants reader lists a package's grants" \
    GET "$T_GRANTS_READER" "/api/v1/admin/registries/$NPM/grants?package=$PKG"
  authz_denied grants:read "$WHO_DENIED lists them" \
    GET "$T_DENIED" "/api/v1/admin/registries/$NPM/grants?package=$PKG"
  authz_denied grants:write "the grants reader writes one" \
    PUT "$T_GRANTS_READER" "/api/v1/admin/registries/$NPM/grants" \
    -H "$HDR_JSON" \
    --data "{\"package\":\"$PKG\",\"subject\":\"user:$GRANTEE\",\"actions\":[\"releases:read\"]}"

  # The version tier, written through the route and read back through the
  # diagnostic. `$GRANTEE` holds nothing anywhere else in this file, so an
  # `allow` here is attributable to this row and to nothing that came before it.
  authz_allowed grants:write "the administrator writes a version-tier grant" \
    PUT "$T_ADMIN" "/api/v1/admin/registries/$NPM/grants" \
    -H "$HDR_JSON" \
    --data "{\"package\":\"$PKG\",\"version\":\"1.0.0\",\"subject\":\"user:$GRANTEE\",\"actions\":[\"releases:read\"]}"

  authz_oracle releases:read "$NPM" "user:$GRANTEE" allow "$PKG" "1.0.0"
  # Grants only widen, and they widen *downward from where they are written*: a
  # row on `1.0.0` is not a row on the package, and the package question has to
  # keep answering deny or the tier means nothing.
  authz_oracle releases:read "$NPM" "user:$GRANTEE" deny "$PKG"

  # ── 13. The instance tier ──────────────────────────────────────────────────
  #
  # About a dozen control endpoints name no registry, and §4.1's hierarchy
  # started at `registry` — so `instance` is a fifth tier added above it. Both
  # diagnostics answered `deny` where the server answered `allow` until the path
  # builder could see it (§13.9), which is why the oracle is asked here too.

  heavy_mark "instance"
  heavy_log "the instance tier — verbs held above every registry"

  authz_allowed system:read "the SRE reads health" \
    GET "$T_SRE" "/api/v1/admin/health"
  authz_denied system:read "$WHO_DENIED reads health" \
    GET "$T_DENIED" "/api/v1/admin/health"
  # The body is not optional: `web::Json<ExploreInvalidateRequest>` is an
  # extractor, so it runs before the handler and a missing one is a `400` that
  # never reaches the gate — which would make the negative arm below pass
  # without authorization having been consulted at all.
  authz_denied system:write "the SRE, who holds only the read half" \
    POST "$T_SRE" "/api/v1/admin/explore/invalidate" \
    -H "$HDR_JSON" --data '{}'
  authz_allowed system:write "the administrator" \
    POST "$T_ADMIN" "/api/v1/admin/explore/invalidate" \
    -H "$HDR_JSON" --data '{}'

  authz_allowed config:read "the administrator reads the warnings" \
    GET "$T_ADMIN" "/api/v1/admin/config/warnings"
  authz_denied config:read "the SRE, whose instance grant does not include it" \
    GET "$T_SRE" "/api/v1/admin/config/warnings"
  authz_allowed config:write "the administrator reloads" \
    POST "$T_ADMIN" "/api/v1/admin/config/reload"
  authz_denied config:write "$WHO_DENIED reloads" \
    POST "$T_DENIED" "/api/v1/admin/config/reload"

  authz_allowed blocks:read "the administrator lists IP blocks" \
    GET "$T_ADMIN" "$IP_BLOCKS"
  authz_denied blocks:read "$WHO_DENIED lists IP blocks" \
    GET "$T_DENIED" "$IP_BLOCKS"
  authz_allowed blocks:write "the administrator places one" \
    POST "$T_ADMIN" "$IP_BLOCKS" \
    -H "$HDR_JSON" \
    --data '{"ip":"192.0.2.1","reason":"heavy authz probe"}'
  authz_denied blocks:write "$WHO_DENIED places one" \
    POST "$T_DENIED" "$IP_BLOCKS" \
    -H "$HDR_JSON" --data '{"ip":"192.0.2.2","reason":"nope"}'

  authz_allowed authz:read "the administrator probes the resolver" \
    GET "$T_ADMIN" "/api/v1/admin/authz/shadow"
  authz_denied authz:read "the auditor, who may read the trail but not the resolver" \
    GET "$T_AUDITOR" "/api/v1/admin/authz/shadow"

  # `cache:evict` is granted at the instance tier and the endpoint names a
  # registry: the path is [instance, registry] and a grant at either passes.
  # That composition is the reason both scopes exist rather than one.
  authz_allowed cache:evict "the SRE, holding it at the instance tier, evicts on a registry" \
    POST "$T_SRE" "/api/v1/admin/registries/$NPM/clear-cache"
  authz_denied cache:evict "$WHO_DENIED" \
    POST "$T_DENIED" "/api/v1/admin/registries/$NPM/clear-cache"

  authz_allowed cache:warm "the administrator reads the warming state" \
    GET "$T_ADMIN" "/api/v1/admin/warming"
  authz_denied cache:warm "$WHO_DENIED" \
    GET "$T_DENIED" "/api/v1/admin/warming"

  authz_allowed retention:run "the administrator runs retention" \
    POST "$T_ADMIN" "/api/v1/admin/registries/$NPM/retention?dry_run=true"
  authz_denied retention:run "$WHO_DENIED" \
    POST "$T_DENIED" "/api/v1/admin/registries/$NPM/retention?dry_run=true"

  authz_allowed tombstones:read "the administrator reads tombstones" \
    GET "$T_ADMIN" "/api/v1/admin/registries/$NPM/tombstones"
  authz_denied tombstones:read "$WHO_DENIED" \
    GET "$T_DENIED" "/api/v1/admin/registries/$NPM/tombstones"

  # `flags:read` (RFC 0002 recast, §13). Instance-wide as `audit:read` is: the
  # listing spans every registry, so the filter narrows what is shown and not
  # who may look. It is `role:admin` only — a pushed flag names its source, and
  # naming the source is the same disclosure as a finding's SOC case — so the
  # denied user, who is `role:user`, is the negative arm without any grant row
  # having to withhold it.
  authz_allowed flags:read "the administrator lists pushed flags" \
    GET "$T_ADMIN" "/api/v1/admin/flags"
  authz_denied flags:read "$WHO_DENIED, who is role:user" \
    GET "$T_DENIED" "/api/v1/admin/flags"

  # `gdpr:erase` (RFC 0036 §6.3): instance-wide like `audit:purge`, since a
  # subject's audit rows span every registry. The subject has never existed,
  # so the allowed arm erases nothing. It answers 200, or 501 when no
  # `[audit] erasure_key` is set, and either one is a non-refusal.
  authz_denied gdpr:erase "$WHO_DENIED erases a data subject" \
    POST "$T_DENIED" "/api/v1/admin/gdpr/erase" \
    -H "$HDR_JSON" --data "{\"user_id\":\"authz-nobody-$HEAVY_RUN\"}"
  authz_allowed gdpr:erase "the administrator erases a data subject" \
    POST "$T_ADMIN" "/api/v1/admin/gdpr/erase" \
    -H "$HDR_JSON" --data "{\"user_id\":\"authz-nobody-$HEAVY_RUN\"}"

  # ── 13-bis. The security console (RFC 0042 §6.6) ───────────────────────────
  #
  # A security team is a group with instance grants, not an administrator. The
  # console decides what to show from `/me`'s verbs, so `/me` has to say what
  # the server enforces — and the cross-package reads have to refuse the
  # registry-tier `quarantine:read` every `role:user` holds by default
  # (decision 8), or any developer could list every held coordinate.

  heavy_mark "security-console"
  heavy_log "RFC 0042 — the security console's verbs, delegated without admin"

  # Case 1: `/me` names what the grant gave, and nothing it did not.
  authz_body GET "$T_SECOPS" /api/v1/me | python3 -c '
import json, sys
verbs = set(json.load(sys.stdin)["verbs"])
want = {"quarantine:read", "findings:read", "flags:read", "audit:read", "scans:run"}
missing, extra = want - verbs, verbs & {"config:read", "system:read", "system:write"}
if missing or extra:
    sys.exit(f"/me for secops: missing {sorted(missing)}, unexpected {sorted(extra)}")
' || heavy_fail "/me does not report secops's instance verbs as the server resolves them"
  authz_body GET "$T_ADMIN" /api/v1/me | python3 -c '
import json, sys
verbs = set(json.load(sys.stdin)["verbs"])
if not {"scans:run", "quarantine:read", "findings:read"} <= verbs or "gates:exempt" in verbs:
    sys.exit(f"/me for the administrator: {sorted(verbs)}")
' || heavy_fail "the administrator's floor is not what RFC 0042 §4.3 says it is"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 2))

  # Case 2: the listing, for the delegate and not for a developer, who holds
  # `quarantine:read` on every registry and not at the instance tier (case 3).
  # No `[security]` profile here, so the allowed arm is a `404` past the gate.
  authz_allowed quarantine:read "secops lists a registry's verdicts" \
    GET "$T_SECOPS" "/api/v1/admin/verdicts?registry=$NPM"
  authz_denied quarantine:read "$WHO_DENIED, holding it at registry tier only" \
    GET "$T_DENIED" "/api/v1/admin/verdicts?registry=$NPM"
  authz_allowed quarantine:read "secops reads the summary" \
    GET "$T_SECOPS" "/api/v1/admin/verdicts/summary"
  authz_denied quarantine:read "$WHO_DENIED reads the summary" \
    GET "$T_DENIED" "/api/v1/admin/verdicts/summary"
  # `findings:read` empties the findings rather than refusing; the refusal half
  # is the listing's own gate, so this arm proves only that holding it is not
  # enough on its own to be turned away. The emptying is asserted in
  # `security_registry.rs`, which has a verdict to empty.
  authz_note_verb findings:read

  # Case 4: bulk rescans moved off `system:write`.
  authz_allowed scans:run "secops queues a bulk rescan" \
    POST "$T_SECOPS" /api/v1/admin/verdicts/rescan \
    -H "$HDR_JSON" --data "{\"registry\":\"$NPM\"}"
  authz_denied scans:run "the SRE, holding system:read only" \
    POST "$T_SRE" /api/v1/admin/verdicts/rescan \
    -H "$HDR_JSON" --data "{\"registry\":\"$NPM\"}"
  authz_body POST "$T_SRE" /api/v1/admin/verdicts/rescan \
    -H "$HDR_JSON" --data "{\"registry\":\"$NPM\"}" | grep -q "scans:run" \
    || heavy_fail "a refused bulk rescan does not name scans:run"

  # Case 5: what the grant did not open stays shut.
  authz_denied config:read "secops reads the configuration warnings" \
    GET "$T_SECOPS" "/api/v1/admin/config/warnings"
  authz_denied system:read "secops reads health" \
    GET "$T_SECOPS" "/api/v1/admin/health"
  authz_allowed flags:read "secops lists pushed flags" \
    GET "$T_SECOPS" "/api/v1/admin/flags"

  # Case 6 (RFC 0050 §6.P obs. 1–3): the overview, per verb. secops holds
  # quarantine:read and flags:read, so every block is there; the developer is
  # refused before any source is read.
  authz_allowed quarantine:read "secops reads the security overview" \
    GET "$T_SECOPS" /api/v1/admin/security/overview
  authz_body GET "$T_SECOPS" /api/v1/admin/security/overview | python3 -c '
import json, sys
body = json.load(sys.stdin)
missing = [k for k in ("holds", "flags", "scanners", "coverage", "decisions") if k not in body]
if missing:
    sys.exit(f"the overview for secops lacks {missing}: {body}")
' || heavy_fail "the security overview does not carry every block secops may read (obs. 1)"
  authz_denied quarantine:read "$WHO_DENIED reads the security overview" \
    GET "$T_DENIED" /api/v1/admin/security/overview
  authz_body GET "$T_DENIED" /api/v1/admin/security/overview | grep -q "quarantine:read" \
    || heavy_fail "a refused overview does not name quarantine:read (obs. 3)"
  authz_allowed quarantine:read "secops reads the trends" \
    GET "$T_SECOPS" "/api/v1/admin/security/trends?window=7d"
  authz_allowed quarantine:read "secops reads the coverage" \
    GET "$T_SECOPS" /api/v1/admin/security/coverage
  authz_allowed quarantine:read "secops reads the scanners" \
    GET "$T_SECOPS" /api/v1/admin/security/scanners

  # Obs. 7: `security status` exits 1 on an ATTENTION line (the proxies here
  # have no [security] profile: coverage is ATTENTION), 4 on a refusal.
  heavy_cli "$T_SECOPS" security status
  [[ "$HEAVY_CLI_CODE" == 1 ]] \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "security status as secops exited $HEAVY_CLI_CODE, expected 1"; }
  grep -q "^COVERAGE *ATTENTION" "$HEAVY_CLI_OUT" \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "security status printed no COVERAGE ATTENTION line"; }
  heavy_cli "$T_DENIED" security status
  [[ "$HEAVY_CLI_CODE" == 4 ]] \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "security status as $WHO_DENIED exited $HEAVY_CLI_CODE, expected 4"; }

  # Obs. 9: instance security. Every static token in this config is in clear,
  # so each is an `auth.plain-static-token`; the SRE (system:read only) gets
  # paths, the administrator user ids too, and no body carries a token value.
  authz_denied system:read "secops reads instance security" \
    GET "$T_SECOPS" /api/v1/admin/instance-security
  authz_allowed system:read "the SRE reads instance security" \
    GET "$T_SRE" /api/v1/admin/instance-security
  authz_body GET "$T_SRE" /api/v1/admin/instance-security >"$HEAVY_WORK/instance-sre.json"
  authz_body GET "$T_ADMIN" /api/v1/admin/instance-security >"$HEAVY_WORK/instance-admin.json"
  python3 - "$HEAVY_WORK/instance-sre.json" "$HEAVY_WORK/instance-admin.json" tests/heavy/config.authz.toml <<'PY' \
    || heavy_fail "instance security leaks what its verbs withhold (obs. 9)"
import json, re, sys
sre, admin = (json.load(open(p)) for p in sys.argv[1:3])
values = re.findall(r'^value\s*=\s*"([^"]+)"', open(sys.argv[3]).read(), re.M)
for name, body in (("sre", sre), ("admin", admin)):
    text = json.dumps(body)
    leaked = [v for v in values if v in text]
    assert not leaked, f"{name}: token values in the body: {len(leaked)}"
assert sre["static_tokens"]["plain"] >= 1 and sre["static_tokens"]["paths"], sre
assert "user_ids" not in sre["static_tokens"], sre
assert "addresses" not in sre["sign_ins"], sre
assert admin["static_tokens"]["user_ids"], admin
PY
  grep -q "auth.plain-static-token" "$HEAVY_WORK/server.log" \
    || heavy_fail "the startup log carries no auth.plain-static-token warning (obs. 9)"

  # The organisation verbs (RFC 0015-bis §4.1). The denied user is made a
  # member first, so its attach reaches the registry-tier gate instead of T8's
  # 404 for an organisation it cannot see. `phase_orgs` drives both with the CLI.
  local org="authz-org-$HEAVY_RUN" code
  authz_denied orgs:create "$WHO_DENIED founds an organisation" \
    POST "$T_DENIED" "/api/v1/orgs" -H "$HDR_JSON" --data "{\"slug\":\"$org-x\"}"
  authz_allowed orgs:create "the administrator founds one" \
    POST "$T_ADMIN" "/api/v1/orgs" -H "$HDR_JSON" --data "{\"slug\":\"$org\"}"
  code="$(authz_status PUT "$T_ADMIN" "/api/v1/orgs/$org/members/user%3Astatic-token%3Aauthz-denied" \
    -H "$HDR_JSON" --data '{"role":"member"}')"
  [[ "$code" == 2?? ]] || heavy_fail "adding $WHO_DENIED to $org answered $code"
  authz_denied namespaces:claim "$WHO_DENIED, a member, attaches a prefix" \
    POST "$T_DENIED" "/api/v1/orgs/$org/namespaces" \
    -H "$HDR_JSON" --data "{\"registry\":\"$NPM\",\"prefix\":\"@authzorg\"}"
  authz_allowed namespaces:claim "the administrator attaches it" \
    POST "$T_ADMIN" "/api/v1/orgs/$org/namespaces" \
    -H "$HDR_JSON" --data "{\"registry\":\"$NPM\",\"prefix\":\"@authzorg\"}"

  # ── 14. The ecosystem verbs ────────────────────────────────────────────────
  #
  # All three shipped **unreachable**: no §10 rule produces a verb no legacy
  # config means, so each was held by nobody and every one of these endpoints
  # answered `403` to the administrator, with passing tests, because each test
  # granted its own verb. The positive arm below is the control that caught it.

  heavy_mark "ecosystem"
  heavy_log "the ecosystem verbs — each with the positive control that found them unreachable"

  authz_allowed terraform:signing-keys:write "the administrator registers a signing key" \
    PUT "$T_ADMIN" "/api/v1/admin/registries/$TFREG/signing-keys/hashicorp" \
    -H "$HDR_JSON" \
    --data '{"key_id":"51852D87348FFC4C","ascii_armor":"-----BEGIN PGP PUBLIC KEY BLOCK-----\nnot-a-key\n-----END PGP PUBLIC KEY BLOCK-----"}'
  authz_denied terraform:signing-keys:write "$WHO_DENIED" \
    PUT "$T_DENIED" "/api/v1/admin/registries/$TFREG/signing-keys/hashicorp" \
    -H "$HDR_JSON" --data '{"key_id":"x","ascii_armor":"x"}'

  authz_allowed jetbrains:channel:assign "the administrator assigns a channel" \
    PUT "$T_ADMIN" "/api/v1/admin/registries/$JB/plugins/com.example.probe/1.0.0/channel" \
    -H "$HDR_JSON" --data '{"channel":"eap"}'
  authz_denied jetbrains:channel:assign "$WHO_DENIED" \
    PUT "$T_DENIED" "/api/v1/admin/registries/$JB/plugins/com.example.probe/1.0.0/channel" \
    -H "$HDR_JSON" --data '{"channel":"eap"}'

  # Administrative rather than self-service, deliberately: a namespace is a tier
  # grants are written on, so upstream's first-come model would let a user mint
  # the scope their own permissions are then read from.
  authz_allowed openvsx:namespace:claim "the administrator claims a namespace" \
    POST "$T_ADMIN" "/proxy/$VSX/api/-/namespace/create?name=heavyorg" \
    -H "$HDR_JSON" --data '{"group_id":"heavy"}'
  authz_denied openvsx:namespace:claim "a user claims one for themselves" \
    POST "$T_DENIED" "/proxy/$VSX/api/-/namespace/create?name=heavygrab" \
    -H "$HDR_JSON" --data '{"group_id":"heavy"}'

  # ── 15. Listings filter, they do not refuse (§4.4) ─────────────────────────
  #
  # A whole-registry document is the one place a grant boundary must *not* be a
  # status code: the caller gets what they may see. Composer's
  # `available-packages` is the document with no per-package fallback, which is
  # why a namespace seal leaking into it is visible here and nowhere else.

  heavy_mark "filter"
  heavy_log "§4.4 — a whole-registry document filters rather than refusing"

  # Composer's `packages.json` is one of the two routes that request
  # `releases:list` directly, so this is the pair the verb has: held, the
  # document is served and filtered; not held, it is refused.
  local composer_status
  composer_status="$(authz_status GET "$T_LISTER" "/proxy/$COMPOSER_REG/packages.json")"
  [[ "$composer_status" == "200" ]] || heavy_fail \
    "the lister got $composer_status from a whole-registry document — §4.4 is explicit that \
a listing filters rather than refusing, and that an empty filtered result is 200 with an \
empty document"
  authz_note_verb releases:list
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  authz_denied releases:list "$WHO_DENIED asks for the whole-registry document" \
    GET "$T_DENIED" "/proxy/$COMPOSER_REG/packages.json"

  heavy_log "MATRIX-OK ($AUTHZ_CHECKS assertions)"
  return 0
}

# ═════════════════════════════════════════════════════════════════════════════
# The client phases — the boundary as a package manager meets it
# ═════════════════════════════════════════════════════════════════════════════

# Each is the same three-part shape, and the shape is the point:
#
#   seed   the administrator publishes, so there is something to be refused
#   deny   the denied identity drives the real client — it must FAIL, and the
#          wire must show a 403 rather than a 404 or a silent empty answer
#   allow  the permitted identity drives the identical command — it must WORK
#
# Without the third part the second proves only that something went wrong.

phase_npm() {
  heavy_need npm "nodejs"
  heavy_log "npm $(npm --version)"

  local base="$HEAVY_TAP_BASE/proxy/$NPM/"

  npmrc_for() {  # token, suffix -> echoes the file path
    local token="$1" suffix="$2"
    local file="$HEAVY_WORK/npmrc-$suffix"
    # npm keys auth by `//host/path/`; a token on the wrong key is silently no
    # token at all, and the request then goes out anonymous — which would make
    # every denial below pass for the wrong reason.
    local host_key="//127.0.0.1:$HEAVY_TAP_PORT/proxy/$NPM/"
    {
      echo "registry=$base"
      if [[ "$token" != "$T_ANON" ]]; then
        echo "${host_key}:_authToken=$token"
      fi
    } > "$file"
    echo "$file"
    return 0
  }

  export NPM_CONFIG_FUND=false NPM_CONFIG_AUDIT=false NPM_CONFIG_UPDATE_NOTIFIER=false

  make_pkg() {  # dir, name, version
    local dir="$1" name="$2" version="$3"
    mkdir -p "$dir"
    cat > "$dir/package.json" <<EOF
{ "name": "$name", "version": "$version", "description": "RFC 0015 heavy authz probe",
  "license": "MIT", "main": "index.js" }
EOF
    echo "module.exports = '$name';" > "$dir/index.js"
    return 0
  }

  # ── seed ──
  heavy_mark "npm-seed"
  make_pkg "$HEAVY_WORK/pkg" "$PKG" 1.0.0
  make_pkg "$HEAVY_WORK/team" "$TEAM_PKG" 1.0.0
  NPM_CONFIG_USERCONFIG="$(npmrc_for "$T_ADMIN" admin)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-seed-cache" \
    bash -c "cd '$HEAVY_WORK/pkg' && npm publish --registry '$base'" \
    >"$HEAVY_WORK/npm-seed.log" 2>&1 \
    || { tail -20 "$HEAVY_WORK/npm-seed.log" >&2; heavy_fail "seeding $PKG with npm publish failed"; }
  NPM_CONFIG_USERCONFIG="$(npmrc_for "$T_ADMIN" admin)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-seed-cache" \
    bash -c "cd '$HEAVY_WORK/team' && npm publish --access public --registry '$base'" \
    >>"$HEAVY_WORK/npm-seed.log" 2>&1 \
    || { tail -20 "$HEAVY_WORK/npm-seed.log" >&2; heavy_fail "seeding $TEAM_PKG with npm publish failed"; }

  # ── deny ──
  #
  # Each install gets its own cache. `npm publish` seeds the tarball it packed
  # into cacache, and a shared cache would let an install succeed without the
  # server being asked — which for a denial test means passing while the
  # boundary does not exist.
  heavy_mark "npm-deny"
  heavy_log "npm install as the denied user — must fail"
  set +e
  NPM_CONFIG_USERCONFIG="$(npmrc_for "$T_DENIED" denied)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-deny-cache" \
    npm install --prefix "$HEAVY_WORK/consumer-deny" --no-save "$PKG@1.0.0" \
    >"$HEAVY_WORK/npm-deny.log" 2>&1
  local deny_rc=$?
  set -e
  if [[ $deny_rc -eq 0 ]]; then
    cat "$HEAVY_WORK/npm-deny.log" >&2
    heavy_fail "npm install SUCCEEDED for a caller holding no read verb — the boundary is not there"
  fi
  heavy_wire_after "npm-deny" "$WIRE_403" \
    "npm was stopped, but no 403 appears in the transcript after the denial phase — it failed \
for some other reason, which is a denial that proves nothing"
  [[ -d "$HEAVY_WORK/consumer-deny/node_modules/$PKG" ]] \
    && heavy_fail "npm exited non-zero and installed the package anyway"

  # ── allow ──
  heavy_mark "npm-allow"
  heavy_log "npm install as the reader — must succeed"
  NPM_CONFIG_USERCONFIG="$(npmrc_for "$T_READER" reader)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-allow-cache" \
    npm install --prefix "$HEAVY_WORK/consumer-allow" --no-save "$PKG@1.0.0" \
    >"$HEAVY_WORK/npm-allow.log" 2>&1 \
    || { cat "$HEAVY_WORK/npm-allow.log" >&2; heavy_fail "npm install failed for the reader — the positive control"; }
  [[ -d "$HEAVY_WORK/consumer-allow/node_modules/$PKG" ]] \
    || heavy_fail "npm reported success and installed nothing"

  # ── the namespace tier, through the client ──
  #
  # `npm view`, not `npm install`, and the reason is a bug this suite found
  # rather than a weaker claim: **a scoped package published to a local registry
  # is not installable at all**, for any caller. The packument's `dist.tarball`
  # is written with the scope separator unencoded —
  # `…/proxy/{reg}/@team/probe/1.0.0/tarball` — and the download route takes the
  # package as **one** path segment, so the URL the server hands npm is four
  # segments and matches nothing. It answers `404`; the `%2f` spelling answers
  # `200`. Reproduce with `npm publish` of any `@scope/name` and `npm install`
  # of it.
  #
  # That is a routing defect, not an authorization one, and this suite must not
  # assert it either way. So the namespace arm is made on the packument, which
  # the client really does fetch and which the registry-tier denial really would
  # have refused: the same token that cannot resolve `$PKG` resolves
  # `$TEAM_PKG`. The tarball URL was fixed on 2026-12-05 (the `orgs` target's
  # case 7 met the same 404): this arm can now become an `npm install`.
  heavy_mark "npm-namespace"
  heavy_log "npm view of the namespace-granted scope, as the denied user — must succeed"
  local viewed
  viewed="$(NPM_CONFIG_USERCONFIG="$(npmrc_for "$T_DENIED" denied)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-ns-cache" \
    npm view "$TEAM_PKG" version --registry "$base" 2>"$HEAVY_WORK/npm-ns.log")" \
    || { cat "$HEAVY_WORK/npm-ns.log" >&2; heavy_fail \
      "the namespace grant did not reach the client — the same token was refused $PKG and must be served $TEAM_PKG"; }
  [[ "$viewed" == "1.0.0" ]] || heavy_fail "npm view reported '$viewed', expected 1.0.0"

  # …and the boundary the grant stops at, through the client too.
  set +e
  NPM_CONFIG_USERCONFIG="$(npmrc_for "$T_DENIED" denied)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-nsx-cache" \
    npm view "$PKG" version --registry "$base" >"$HEAVY_WORK/npm-nsx.log" 2>&1
  local nsx_rc=$?
  set -e
  [[ $nsx_rc -ne 0 ]] || heavy_fail \
    "the denied user resolved $PKG, which no grant covers — the namespace grant is reaching \
outside its own subtree"

  # ── `why` is no oracle (RFC 0040 heavy case 12) ──
  #
  # The denied user may pull `@team/*` and not `$PKG`. They ask about `$PKG`
  # and about a name that does not exist, twice: through the CLI, and straight
  # at `GET /api/v1/packages/access`. Each pair must be the same not-found —
  # the same exit code or status, the same bytes with the name swapped — and
  # neither may name a grant, a rule or the namespace that lets them in (T1, T2).
  #
  # Both halves are the namespace-tier branch: their `@team` grant makes the
  # registry visible (`/api/v1/registries` lists it, `installable: false`), so
  # the refusal is the coordinate's grant, asked of the server (RFC 0040 §17.1).
  heavy_mark "npm-why-oracle"
  cargo build --quiet -p batlehub-cli >"$HEAVY_WORK/cli-build.txt" 2>&1 \
    || { cat "$HEAVY_WORK/cli-build.txt" >&2; heavy_fail "the CLI did not build"; }
  local cli
  cli="$(cargo metadata --format-version 1 --no-deps \
    | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')/debug/batlehub-cli"
  local nope="authz-nope-$HEAVY_RUN" name rc stream code
  for name in "$PKG" "$nope"; do
    set +e
    BATLEHUB_SERVER="$HEAVY_TAP_BASE" BATLEHUB_TOKEN="$T_DENIED" \
      "$cli" why "$NPM/$name@1.0.0" >"$HEAVY_WORK/why-$name.out" 2>"$HEAVY_WORK/why-$name.err"
    rc=$?
    set -e
    [[ $rc -eq 5 ]] || { cat "$HEAVY_WORK/why-$name.err" >&2; heavy_fail \
      "why $NPM/$name@1.0.0 as the denied user exited $rc; expected 5 (not found), for a package that exists and one that does not alike"; }
    code="$(curl -s -o "$HEAVY_WORK/why-$name.api" -w "$CURL_STATUS" -H "Authorization: Bearer $T_DENIED" \
      "$HEAVY_TAP_BASE/api/v1/packages/access?registry=$NPM&name=$name&version=1.0.0")"
    [[ "$code" == 404 ]] || { cat "$HEAVY_WORK/why-$name.api" >&2; heavy_fail \
      "/api/v1/packages/access answered the denied user $code for $name; expected 404 for a package that exists and one that does not alike"; }
  done
  for stream in out err api; do
    sed "s/$nope/NAME/g" "$HEAVY_WORK/why-$nope.$stream" >"$HEAVY_WORK/why-nope-norm.$stream"
    sed "s/$PKG/NAME/g" "$HEAVY_WORK/why-$PKG.$stream" >"$HEAVY_WORK/why-pkg-norm.$stream"
    cmp -s "$HEAVY_WORK/why-pkg-norm.$stream" "$HEAVY_WORK/why-nope-norm.$stream" \
      || { diff "$HEAVY_WORK/why-pkg-norm.$stream" "$HEAVY_WORK/why-nope-norm.$stream" >&2; heavy_fail \
        "the $stream answer tells a package the denied user may not read from one that does not exist"; }
  done
  if grep -qiE "grant|rule|@team|releases:read" "$HEAVY_WORK/why-$PKG.out" "$HEAVY_WORK/why-$PKG.err" "$HEAVY_WORK/why-$PKG.api"; then
    cat "$HEAVY_WORK/why-$PKG.out" "$HEAVY_WORK/why-$PKG.err" "$HEAVY_WORK/why-$PKG.api" >&2
    heavy_fail "a refusal names a grant, a rule or a namespace to a caller who may not read the package"
  fi
  heavy_wire_re_after "npm-why-oracle" "GET /api/v1/packages/access.* -> 404" \
    "the pullability endpoint was never asked — the not-found proves nothing"

  # ── RFC 0040 §6.P case 13: a destructive command with no TTY and no --yes ──
  #
  # The administrator could delete it; the CLI must not, because nobody said
  # yes. Exit 9, and no DELETE or bulk-delete crosses the tap — the refusal is
  # the CLI's own, before any request that could act.
  heavy_mark "npm-delete-unconfirmed"
  heavy_cli "$T_ADMIN" package delete "$NPM/$PKG@1.0.0"
  [[ "$HEAVY_CLI_CODE" == 9 ]] \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "package delete with no TTY and no --yes exited $HEAVY_CLI_CODE, expected 9"; }
  ! heavy_wire_re_seen_after "npm-delete-unconfirmed" "^DELETE |bulk-delete" \
    || heavy_fail "an unconfirmed package delete reached the server"

  heavy_log "NPM-AUTHZ-OK (refused, served, and the namespace grant visible to the client)"
  return 0
}

phase_pypi() {
  heavy_need python3 "python3 with venv"

  local upload="$HEAVY_TAP_BASE/proxy/$PYPI/legacy/"
  local dist="authz-probe-$HEAVY_RUN" module="authz_probe_$HEAVY_RUN"

  heavy_log "Creating the build virtualenv ($(python3 --version))"
  python3 -m venv "$HEAVY_WORK/venv" || heavy_fail "python3 -m venv failed (python3-venv missing?)"
  local vpy="$HEAVY_WORK/venv/bin/python"
  "$vpy" -m pip install --quiet --upgrade pip setuptools wheel build twine \
    || heavy_fail "could not install the build toolchain"

  local src="$HEAVY_WORK/src"
  mkdir -p "$src/$module"
  cat > "$src/pyproject.toml" <<EOF
[build-system]
requires = ["setuptools>=68"]
build-backend = "setuptools.build_meta"

[project]
name = "$dist"
version = "1.0.0"
description = "RFC 0015 heavy authz probe"
requires-python = ">=3.8"

[tool.setuptools]
packages = ["$module"]
EOF
  echo "VALUE = '$dist'" > "$src/$module/__init__.py"
  (cd "$src" && "$vpy" -m build --wheel --no-isolation) >"$HEAVY_WORK/build.log" 2>&1 \
    || { tail -30 "$HEAVY_WORK/build.log" >&2; heavy_fail "python -m build failed"; }

  heavy_mark "pypi-seed"
  TWINE_USERNAME="__token__" TWINE_PASSWORD="$T_ADMIN" \
    "$HEAVY_WORK/venv/bin/twine" upload --repository-url "$upload" \
    --disable-progress-bar "$src"/dist/*.whl \
    || heavy_fail "twine upload failed — the documented publish flow sends HTTP Basic, not Bearer"

  # pip carries the credential in the URL's userinfo, which is the shape the
  # registry page documents. `__token__` as the username matches twine's.
  local host="127.0.0.1:$HEAVY_TAP_PORT"
  local deny_index="http://__token__:$T_DENIED@$host/proxy/$PYPI/simple/"
  local allow_index="http://__token__:$T_READER@$host/proxy/$PYPI/simple/"

  heavy_mark "pypi-deny"
  heavy_log "pip install as the denied user — must fail"
  python3 -m venv "$HEAVY_WORK/deny-venv" || heavy_fail "consumer venv failed"
  set +e
  "$HEAVY_WORK/deny-venv/bin/python" -m pip install --no-cache-dir \
    --index-url "$deny_index" "$dist==1.0.0" >"$HEAVY_WORK/pip-deny.log" 2>&1
  local deny_rc=$?
  set -e
  [[ $deny_rc -ne 0 ]] || { cat "$HEAVY_WORK/pip-deny.log" >&2; \
    heavy_fail "pip install SUCCEEDED for a caller holding no read verb"; }
  heavy_wire_after "pypi-deny" "$WIRE_403" "pip was stopped without a 403 in the transcript"

  heavy_mark "pypi-allow"
  heavy_log "pip install as the reader — must succeed"
  python3 -m venv "$HEAVY_WORK/allow-venv" || heavy_fail "consumer venv failed"
  "$HEAVY_WORK/allow-venv/bin/python" -m pip install --no-cache-dir \
    --index-url "$allow_index" "$dist==1.0.0" >"$HEAVY_WORK/pip-allow.log" 2>&1 \
    || { tail -30 "$HEAVY_WORK/pip-allow.log" >&2; heavy_fail "pip install failed for the reader — the positive control"; }
  "$HEAVY_WORK/allow-venv/bin/python" -c "import $module; assert ${module}.VALUE == '$dist'" \
    || heavy_fail "the installed distribution is not the one that was published"

  # The simple page is a listing (`releases:list`) and the wheel is an artifact
  # (`releases:read`), so the lister gets one and not the other. This is the
  # split as pip meets it, and it is the reason the two verbs exist.
  heavy_mark "pypi-lister"
  local page_status
  page_status="$(authz_status GET "$T_LISTER" "/proxy/$PYPI/simple/$dist/")"
  [[ "$page_status" == "200" ]] || heavy_fail "the lister got $page_status from the simple page, expected 200"
  heavy_log "PYPI-AUTHZ-OK (refused, served, and the listing/artifact split visible)"
  return 0
}

phase_nuget() {
  local dotnet_version="${DOTNET_VERSION:-10}"
  heavy_runner_for dotnet "dotnet@$dotnet_version"
  local dotnet=("${HEAVY_RUNNER[@]}" dotnet)

  local index="$HEAVY_TAP_BASE/proxy/$NUGET/nuget/v3/index.json"
  local id="heavyauthz.probe$HEAVY_RUN"
  local sealed_id="heavysealed.probe$HEAVY_RUN"

  # **`dotnet restore` authenticates only when challenged.** `packageSourceCredentials`
  # are attached to `HttpClientHandler.Credentials`, which .NET sends only in
  # answer to a `401` with a `WWW-Authenticate` header. BatleHub used to answer
  # an unauthenticated read `403` with no challenge, so the credential was never
  # offered and the read boundary was asserted over curl alone; an anonymous
  # proxy read a credential could open is now a challenged `401` (RFC 0015
  # §13.19), and the restore arms below drive the boundary through the client.
  #
  # A push is asserted on a **seal**: `dotnet nuget push` sends `--api-key`
  # explicitly, so it is attributable, and the one thing a push can be refused
  # for on a local registry is a seal, because §10 rule 5 hands
  # `releases:publish` to every `role:user` and grants only widen.
  export DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 DOTNET_SKIP_FIRST_TIME_EXPERIENCE=1
  export NUGET_PACKAGES="$HEAVY_WORK/nuget-packages"
  export NUGET_HTTP_CACHE_PATH="$HEAVY_WORK/nuget-http-cache"

  # `allowInsecureConnections` is not optional: NuGet refuses a plain-HTTP source
  # outright, on push as well as on restore (RFC 0009 §12.4). A real deployment
  # is HTTPS; a local one needs this line. NuGet walks up from the working
  # directory for `nuget.config`, so one file at the root of the work tree covers
  # every `dotnet` call below.
  cat > "$HEAVY_WORK/nuget.config" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <add key="batlehub" value="$index" allowInsecureConnections="true" />
  </packageSources>
</configuration>
EOF

  local sdk tfm
  sdk="$("${dotnet[@]}" --version)"
  tfm="net${sdk%%.*}.0"
  heavy_log "dotnet $sdk, targeting $tfm"

  pack() {  # id -> echoes the .nupkg path
    local pkg_id="$1"
    local dir="$HEAVY_WORK/src/$pkg_id"
    mkdir -p "$dir"
    cat > "$dir/$pkg_id.csproj" <<EOF
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>$tfm</TargetFramework>
    <PackageId>$pkg_id</PackageId>
    <Version>1.0.0</Version>
    <Authors>batlehub heavy tests</Authors>
    <Description>RFC 0015 heavy authz probe</Description>
  </PropertyGroup>
</Project>
EOF
    echo "namespace Probe { public static class Marker { public const string Id = \"$pkg_id\"; } }" \
      > "$dir/Marker.cs"
    (cd "$dir" && "${dotnet[@]}" pack -c Release -o "$dir/out") >>"$HEAVY_WORK/pack.log" 2>&1 \
      || { tail -30 "$HEAVY_WORK/pack.log" >&2; heavy_fail "dotnet pack failed for $pkg_id"; }
    echo "$dir/out/$pkg_id.1.0.0.nupkg"
    return 0
  }

  # ── the client, pushing where it may ──
  heavy_mark "nuget-push"
  heavy_log "dotnet nuget push into an open prefix — the positive control"
  local open_nupkg
  open_nupkg="$(pack "$id")"
  (cd "$HEAVY_WORK" && "${dotnet[@]}" nuget push "$open_nupkg" \
    --source "$index" --api-key "$T_ADMIN") >"$HEAVY_WORK/push.log" 2>&1 \
    || { tail -30 "$HEAVY_WORK/push.log" >&2; heavy_fail "dotnet nuget push failed — the positive control"; }
  heavy_wire_after "nuget-push" "PUT /proxy/$NUGET/nuget/api/v2/package/ -> 201" \
    "dotnet nuget push did not reach the publish endpoint"

  # ── the client, pushing where it may not ──
  heavy_mark "nuget-sealed"
  heavy_log "dotnet nuget push into the sealed prefix — must fail, for everybody"
  local sealed_nupkg
  sealed_nupkg="$(pack "$sealed_id")"
  set +e
  (cd "$HEAVY_WORK" && "${dotnet[@]}" nuget push "$sealed_nupkg" \
    --source "$index" --api-key "$T_ADMIN") >"$HEAVY_WORK/push-sealed.log" 2>&1
  local sealed_rc=$?
  set -e
  [[ $sealed_rc -ne 0 ]] || { tail -30 "$HEAVY_WORK/push-sealed.log" >&2; heavy_fail \
    "dotnet nuget push put a package into a sealed prefix — a seal that role:admin walks \
through is not a seal"; }
  heavy_wire_after "nuget-sealed" "$WIRE_403" \
    "the push was rejected without a 403 on the wire, so it failed for some other reason"

  # ── the read boundary, over curl ──
  heavy_mark "nuget-read"
  heavy_log "the flat index — refused and served, over curl"
  local flat="/proxy/$NUGET/nuget/v3/flat/$id/index.json"
  local denied_status reader_status anon_status
  denied_status="$(authz_status GET "$T_DENIED" "$flat")"
  reader_status="$(authz_status GET "$T_READER" "$flat")"
  anon_status="$(authz_status GET "$T_ANON" "$flat")"
  [[ "$denied_status" == "403" ]] || heavy_fail "the denied caller got $denied_status, expected 403"
  [[ "$reader_status" != "403" && "$reader_status" != "401" ]] || heavy_fail \
    "the reader got $reader_status for the flat index — the positive control"
  [[ "$anon_status" == "401" ]] || heavy_fail "an unauthenticated caller got $anon_status, expected 401"

  # The challenge itself, pinned: without it `dotnet restore` never offers
  # `packageSourceCredentials`, and the restore arms below would all fail alike.
  local challenge
  challenge="$(curl -s -D - -o /dev/null "$HEAVY_TAP_BASE$flat" | grep -ci '^www-authenticate: Basic' || true)"
  [[ "$challenge" == "1" ]] || heavy_fail \
    "the anonymous refusal of the flat index carries no WWW-Authenticate: Basic challenge — \
NuGet never offers the credential it holds without one"

  # ── the read boundary, through the client itself ──
  # Now that an anonymous refusal is a challenged 401, `dotnet restore` offers
  # `packageSourceCredentials` — so the boundary above is asserted again with
  # the credential NuGet actually sends, not only with curl's.
  restore_as() {  # arm user token|- → the restore's exit status
    local arm="$1" user="$2" token="$3"
    local dir="$HEAVY_WORK/restore/$arm"
    mkdir -p "$dir"
    local creds=""
    [[ "$token" == "-" ]] || creds="<packageSourceCredentials><batlehub>
      <add key=\"Username\" value=\"$user\" />
      <add key=\"ClearTextPassword\" value=\"$token\" />
    </batlehub></packageSourceCredentials>"
    cat > "$dir/nuget.config" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <add key="batlehub" value="$index" allowInsecureConnections="true" />
  </packageSources>
  $creds
</configuration>
EOF
    cat > "$dir/consumer.csproj" <<EOF
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>$tfm</TargetFramework></PropertyGroup>
  <ItemGroup><PackageReference Include="$id" Version="1.0.0" /></ItemGroup>
</Project>
EOF
    # A cache of its own per arm: a package another arm restored must not
    # satisfy this one without a request.
    (cd "$dir" && NUGET_PACKAGES="$dir/packages" NUGET_HTTP_CACHE_PATH="$dir/http-cache" \
      "${dotnet[@]}" restore --configfile "$dir/nuget.config") >"$dir/restore.log" 2>&1
  }

  heavy_mark "nuget-restore-reader"
  heavy_log "dotnet restore as the reader — the challenge answered, the package served"
  restore_as reader authz-reader "$T_READER" \
    || { tail -30 "$HEAVY_WORK/restore/reader/restore.log" >&2; heavy_fail \
      "dotnet restore failed for the reader — the positive control"; }
  heavy_wire_after "nuget-restore-reader" "GET $flat -> 401" \
    "the reader's restore was never challenged, so it proves nothing about the credential"
  heavy_wire_re_after "nuget-restore-reader" \
    "GET /proxy/$NUGET/nuget/v3/flat/$id/1[.]0[.]0/[^ ]+[.]nupkg -> 200" \
    "the reader's restore did not download the package through the instance"

  heavy_mark "nuget-restore-denied"
  heavy_log "dotnet restore as a caller holding no read — must fail with its credential sent"
  restore_as denied authz-denied "$T_DENIED" \
    && heavy_fail "dotnet restore succeeded for a caller with no read grant"
  heavy_wire_after "nuget-restore-denied" "GET $flat -> 403" \
    "the denied restore never met a 403, so it failed before its credential was judged"

  heavy_mark "nuget-restore-anon"
  heavy_log "dotnet restore with no credential — must fail on the challenge"
  restore_as anon - - \
    && heavy_fail "dotnet restore succeeded with no credential"
  heavy_wire_after "nuget-restore-anon" "GET $flat -> 401" \
    "the anonymous restore was not refused with the challenge"

  heavy_log "NUGET-AUTHZ-OK (a seal the client meets, and the read boundary through restore)"
  return 0
}

phase_composer() {
  local composer_version="${COMPOSER_VERSION:-2.10.2}"
  local static_php_version="${STATIC_PHP_VERSION:-8.3.28}"

  # The runner image usually has both. `mise`'s PHP backends compile from
  # source, which is not something a test may assume, so the fallback is the
  # static build RFC 0009 §12.5 used.
  local php
  if php --version >/dev/null 2>&1; then
    php="$(command -v php)"
  else
    local php_dir
    php_dir="$(heavy_cached_dir "static-php-$static_php_version" \
      "https://dl.static-php.dev/static-php-cli/common/php-$static_php_version-cli-linux-x86_64.tar.gz" tar.gz)"
    php="$php_dir/php"
    [[ -x "$php" ]] || heavy_fail "the static PHP archive did not contain a php binary at $php"
  fi

  local composer=()
  if command -v composer >/dev/null 2>&1 && composer --version >/dev/null 2>&1; then
    composer=(composer)
  else
    local phar="$HEAVY_CACHE/composer-$composer_version.phar"
    if [[ ! -f "$phar" ]]; then
      mkdir -p "$HEAVY_CACHE"
      curl -fsSL --proto '=https' --proto-redir '=https' \
        -o "$phar" "https://getcomposer.org/download/$composer_version/composer.phar" \
        || heavy_fail "could not download composer.phar $composer_version"
    fi
    composer=("$php" "$phar")
  fi

  export COMPOSER_HOME="$HEAVY_WORK/composer-home"
  export COMPOSER_NO_INTERACTION=1
  mkdir -p "$COMPOSER_HOME"

  local url="$HEAVY_TAP_BASE/proxy/$COMPOSER_REG"
  local host="127.0.0.1:$HEAVY_TAP_PORT"
  local pkg="heavyauthz/p$HEAVY_RUN"
  local zip="$HEAVY_WORK/probe.zip"

  python3 tests/heavy/make_composer_zip.py "$zip" "$pkg" 1.0.0 \
    || heavy_fail "building the composer zip failed"

  heavy_mark "composer-seed"
  curl -fsS -o /dev/null -X POST -H "Authorization: Bearer $T_ADMIN" \
    --data-binary @"$zip" "$url/api/upload" || heavy_fail "publishing failed"

  # `secure-http: false` because this instance is plain HTTP, and
  # `packagist.org: false` because Composer adds it implicitly and a resolve it
  # satisfies is a resolve BatleHub was not asked for — which for a *denial*
  # test would be a fallback that hides the boundary rather than a slow path.
  project() {  # dir
    local dir="$1"
    mkdir -p "$dir"
    cat > "$dir/composer.json" <<EOF
{
  "name": "heavyauthz/consumer",
  "config": { "secure-http": false },
  "repositories": [
    { "type": "composer", "url": "$url" },
    { "packagist.org": false }
  ],
  "require": { "$pkg": "1.0.0" }
}
EOF
    return 0
  }

  # Composer carries a bearer credential per host, which is how a private
  # repository is configured for real.
  heavy_mark "composer-deny"
  heavy_log "composer update as the denied user — must fail"
  project "$HEAVY_WORK/composer-deny"
  set +e
  COMPOSER_CACHE_DIR="$HEAVY_WORK/composer-cache-deny" \
    COMPOSER_AUTH="{\"bearer\":{\"$host\":\"$T_DENIED\"}}" \
    bash -c "cd '$HEAVY_WORK/composer-deny' && ${composer[*]} update --no-progress" \
    >"$HEAVY_WORK/composer-deny.log" 2>&1
  local deny_rc=$?
  set -e
  [[ $deny_rc -ne 0 ]] || { tail -30 "$HEAVY_WORK/composer-deny.log" >&2; \
    heavy_fail "composer update SUCCEEDED for a caller holding no read verb"; }
  [[ -d "$HEAVY_WORK/composer-deny/vendor/$pkg" ]] \
    && heavy_fail "composer failed and installed the package anyway"
  heavy_wire_after "composer-deny" "$WIRE_403" "composer was stopped without a 403 in the transcript"

  heavy_mark "composer-allow"
  heavy_log "composer update as the reader — must succeed"
  project "$HEAVY_WORK/composer-allow"
  COMPOSER_CACHE_DIR="$HEAVY_WORK/composer-cache-allow" \
    COMPOSER_AUTH="{\"bearer\":{\"$host\":\"$T_READER\"}}" \
    bash -c "cd '$HEAVY_WORK/composer-allow' && ${composer[*]} update --no-progress" \
    >"$HEAVY_WORK/composer-allow.log" 2>&1 \
    || { tail -30 "$HEAVY_WORK/composer-allow.log" >&2; \
         heavy_fail "composer update failed for the reader — the positive control"; }
  [[ -f "$HEAVY_WORK/composer-allow/vendor/$pkg/composer.json" ]] \
    || heavy_fail "$pkg was not installed into vendor/"

  heavy_log "COMPOSER-AUTHZ-OK (refused, served)"
  return 0
}

phase_conda() {
  local mm_version="${MICROMAMBA_VERSION:-2.9.0}"
  local subdir="${CONDA_SUBDIR:-linux-64}"
  local mm_dir mm
  mm_dir="$(heavy_cached_dir "micromamba-$mm_version" \
    "https://micro.mamba.pm/api/micromamba/linux-64/$mm_version" tar.bz2)"
  mm="$mm_dir/bin/micromamba"
  [[ -x "$mm" ]] || heavy_fail "micromamba was not where the archive was expected to put it ($mm)"

  local channel="$HEAVY_TAP_BASE/proxy/$CONDA"
  local name="heavy-authz-$HEAVY_RUN"
  local file="$HEAVY_WORK/$name-1.0.0-0.tar.bz2"

  python3 tests/heavy/make_conda_package.py "$file" "$name" 1.0.0 0 "$subdir" \
    || heavy_fail "building the conda package failed"

  heavy_mark "conda-seed"
  curl -fsS -o /dev/null -X POST -H "Authorization: Bearer $T_ADMIN" \
    --data-binary @"$file" "$channel/$subdir/" || heavy_fail "publishing failed"

  # micromamba sends no Authorization header of its own, so the credential goes
  # in the channel URL's userinfo — which is also how a real conda user
  # configures a private channel.
  local host="127.0.0.1:$HEAVY_TAP_PORT"
  local deny_channel="http://authz-denied:$T_DENIED@$host/proxy/$CONDA"
  local allow_channel="http://authz-reader:$T_READER@$host/proxy/$CONDA"

  create_env() {  # suffix, channel, package
    local suffix="$1" channel_url="$2" package="$3"
    local root="$HEAVY_WORK/mamba-root-$suffix"
    mkdir -p "$root"
    MAMBA_ROOT_PREFIX="$root" "$mm" create -y --no-rc --override-channels \
      -c "$channel_url" --platform "$subdir" -n probe "$package"
    # micromamba's exit status **is** the assertion in both arms below — the
    # denial reads it out of `$?` under `set +e`, and the positive control hangs
    # a `||` off it. `return 0` here would make both pass unconditionally.
    return $?
  }

  # **`repodata.json` filters, it does not refuse** — it is a whole-registry
  # document (§4.4) and conda fetches it on every `install`, so the assertion is
  # on the *document* rather than on a status. A `403` would be the wrong answer
  # twice: it would tell an unauthorised caller the channel exists and has
  # something in it, and it would break the mirror case the filter is for.
  #
  # This is also the surface where wiring the filter found a disclosure that
  # predates RFC 0015 — `repodata.json` was built from `get_versions` with no
  # visibility check at all, so a team-visible package was named to everyone who
  # fetched the channel. This is that, asked of grants instead of visibility.
  heavy_mark "conda-document"
  heavy_log "repodata.json — the inventory the denied caller receives"
  local reader_doc denied_doc
  reader_doc="$(authz_body GET "$T_READER" "/proxy/$CONDA/$subdir/repodata.json")"
  denied_doc="$(authz_body GET "$T_DENIED" "/proxy/$CONDA/$subdir/repodata.json")"
  grep -q "$name" <<<"$reader_doc" \
    || heavy_fail "the reader's repodata does not name $name — the positive control: without \
it the assertion below passes against a channel that names nothing to anybody"
  if grep -q "$name" <<<"$denied_doc"; then
    heavy_fail "the repodata served to a caller holding no read verb names $name — conda \
fetches this document on every install, so that is the channel's inventory disclosed"
  fi

  heavy_mark "conda-deny"
  heavy_log "micromamba create as the denied user — must fail"
  set +e
  create_env deny "$deny_channel" "$name" >"$HEAVY_WORK/conda-deny.log" 2>&1
  local deny_rc=$?
  set -e
  [[ $deny_rc -ne 0 ]] || { tail -40 "$HEAVY_WORK/conda-deny.log" >&2; \
    heavy_fail "micromamba resolved the channel for a caller holding no read verb"; }

  heavy_mark "conda-allow"
  heavy_log "micromamba create as the reader — must succeed"
  create_env allow "$allow_channel" "$name" >"$HEAVY_WORK/conda-allow.log" 2>&1 \
    || { tail -40 "$HEAVY_WORK/conda-allow.log" >&2; heavy_fail "micromamba failed for the reader — the positive control"; }
  [[ -d "$HEAVY_WORK/mamba-root-allow/envs/probe" ]] || heavy_fail "no environment was created"

  heavy_log "CONDA-AUTHZ-OK (refused, served)"
  return 0
}

phase_rubygems() {
  local ruby_version="${RUBY_VERSION:-3.3.6}"
  local bundler_version="${BUNDLER_VERSION:-2.5.23}"
  local rb=()
  if ruby -v >/dev/null 2>&1; then
    :
  elif command -v mise >/dev/null 2>&1 && mise x "ruby@$ruby_version" -- ruby -v >/dev/null 2>&1; then
    rb=(mise x "ruby@$ruby_version" --)
  else
    heavy_fail "no working ruby (and no mise toolchain for ruby@$ruby_version)"
  fi
  # The status is the answer at the `gem list -i` probe below, so it is returned
  # rather than swallowed.
  ruby_run() { "${rb[@]}" "$@"; return $?; }

  heavy_log "Ruby: $(ruby_run ruby -v)"
  if ! ruby_run gem list -i bundler -v "$bundler_version" >/dev/null 2>&1; then
    ruby_run gem install bundler -v "$bundler_version" --no-document >/dev/null
  fi

  local gem_name="heavy_authz_$HEAVY_RUN"
  local source="$HEAVY_TAP_BASE/proxy/$GEMS"
  mkdir -p "$HEAVY_WORK/gems/$gem_name/lib"
  echo "module Probe; end" > "$HEAVY_WORK/gems/$gem_name/lib/$gem_name.rb"

  # **Three versions, not one.** RFC 0017's filter narrows a version index, and
  # an index with one entry narrows to either one entry or none — neither of
  # which distinguishes a filter that works from a filter that is inert. The
  # middle version is the one granted below, so the assertion is that Bundler
  # resolves to `2.0.0` while `3.0.0` exists and is newer: a resolver picking
  # what the filter left rather than what the registry holds.
  heavy_mark "gems-seed"
  local gem_version
  for gem_version in 1.0.0 2.0.0 3.0.0; do
    printf '%s\n' \
      "Gem::Specification.new do |s|" \
      "  s.name        = \"$gem_name\"" \
      "  s.version     = \"$gem_version\"" \
      "  s.summary     = \"RFC 0015 heavy authz probe\"" \
      "  s.authors     = [\"batlehub heavy tests\"]" \
      "  s.files       = [\"lib/$gem_name.rb\"]" \
      "end" > "$HEAVY_WORK/gems/$gem_name/$gem_name.gemspec"
    (cd "$HEAVY_WORK/gems/$gem_name" && ruby_run gem build "$gem_name.gemspec" >/dev/null)
    curl -fsS -o /dev/null -X POST -H "Authorization: Bearer $T_ADMIN" \
      --data-binary @"$HEAVY_WORK/gems/$gem_name/$gem_name-$gem_version.gem" \
      "$source/api/v1/gems" || heavy_fail "publishing $gem_name-$gem_version failed"
  done

  export BUNDLE_USER_HOME="$HEAVY_WORK/bundle-home"
  mkdir -p "$BUNDLE_USER_HOME"

  bundle_install() {  # suffix, credential
    local suffix="$1" credential="$2"
    local host="127.0.0.1:$HEAVY_TAP_PORT"
    local dir="$HEAVY_WORK/proj-$suffix"
    mkdir -p "$dir"
    cat > "$dir/Gemfile" <<EOF
source "http://$credential@$host/proxy/$GEMS"
gem "$gem_name"
EOF
    (cd "$dir" && "${rb[@]}" bundle "_${bundler_version}_" config set --local path "$dir/vendor" >/dev/null \
      && "${rb[@]}" bundle "_${bundler_version}_" install)
    # Bundler's exit status is what both arms assert on — see `create_env`.
    return $?
  }

  # **The compact index filters, it does not refuse.** `/versions` is a
  # whole-registry document (§4.4) — the very one RFC 0015 phase 0b measured —
  # so a caller holding no read verb gets `200` with an index naming nothing,
  # and Bundler then fails with "could not find gem" rather than with a `403`.
  # That is the correct answer twice over: a `403` would disclose that the
  # registry has something in it, and it would break the mirror case the filter
  # exists for. So the assertion is on the document.
  heavy_mark "gems-document"
  heavy_log "the compact index — the inventory the denied caller receives"
  local reader_index denied_index
  reader_index="$(authz_body GET "$T_READER" "/proxy/$GEMS/versions")"
  denied_index="$(authz_body GET "$T_DENIED" "/proxy/$GEMS/versions")"
  grep -q "$gem_name" <<<"$reader_index" \
    || heavy_fail "the reader's compact index does not name $gem_name — the positive control: \
without it the assertion below passes against an index that names nothing to anybody"
  if grep -q "$gem_name" <<<"$denied_index"; then
    heavy_fail "the compact index served to a caller holding no read verb names $gem_name — \
Bundler fetches this document on every resolve, so that is the registry's inventory disclosed"
  fi

  heavy_mark "gems-deny"
  heavy_log "bundle install as the denied user — must fail"
  set +e
  bundle_install deny "authz-denied:$T_DENIED" >"$HEAVY_WORK/gems-deny.log" 2>&1
  local deny_rc=$?
  set -e
  [[ $deny_rc -ne 0 ]] || { tail -40 "$HEAVY_WORK/gems-deny.log" >&2; \
    heavy_fail "bundle install SUCCEEDED for a caller holding no read verb"; }

  heavy_mark "gems-allow"
  heavy_log "bundle install as the reader — must succeed"
  bundle_install allow "authz-reader:$T_READER" >"$HEAVY_WORK/gems-allow.log" 2>&1 \
    || { tail -40 "$HEAVY_WORK/gems-allow.log" >&2; heavy_fail "bundle install failed for the reader — the positive control"; }
  grep -q "$gem_name" "$HEAVY_WORK/proj-allow/Gemfile.lock" \
    || heavy_fail "$gem_name missing from Gemfile.lock"

  # ── RFC 0017 — the version tier, under a real resolver ─────────────────────
  #
  # §4.4 rule 2's second half, which nothing could reach before the grants
  # editor: a caller holding `releases:list` **without** `releases:read` has a
  # read verdict decided per version, so a version-tier row is the only thing
  # that puts a version in their index. `authz-lister` is exactly that caller
  # here — `[registries.grants]` gives it the list and nothing else.
  #
  # This is the one protocol document where the filter is observable. Most
  # version documents gate on `releases:read` at the handler, so a list-only
  # caller is refused before the funnel the filter lives in; the rubygems
  # compact index authorizes *inside* the funnel, through `check_read_access`'s
  # `releases:list`.
  #
  # And it is asked of Bundler rather than of `curl` alone, because the claim is
  # not "the document has fewer lines" — it is that a real resolver, offered a
  # filtered index, resolves to what the grant left. A route test cannot tell
  # those apart.

  heavy_mark "gems-version-inert"
  heavy_log "before any version grant — §9's promise: the index is what it always was"
  local lister_index
  lister_index="$(authz_body GET "$T_LISTER" "/proxy/$GEMS/info/$gem_name")"
  local v
  for v in 1.0.0 2.0.0 3.0.0; do
    grep -q "^$v " <<<"$lister_index" || heavy_fail "before any version-tier row exists the \
list-only caller's compact index must name every version, and $v is missing — RFC 0017 §9 \
promises the filter is inert until an operator writes the first grant, and an index that is \
already short makes every assertion below pass for the wrong reason"
  done

  heavy_mark "gems-version-grant"
  heavy_log "a version-tier grant on 2.0.0 — written through the editor RFC 0017 adds"
  # `source:read` alongside `releases:read`: the index decides what Bundler
  # *resolves*, the download gate decides what it may *fetch*, and a grant
  # carrying only the first would filter the index correctly and then fail the
  # install for a reason that has nothing to do with the filter.
  local grant_status
  grant_status="$(authz_status PUT "$T_ADMIN" "/api/v1/admin/registries/$GEMS/grants" \
    -H "$HDR_JSON" \
    --data "{\"package\":\"$gem_name\",\"version\":\"2.0.0\",\"subject\":\"user:authz-lister\",\"actions\":[\"releases:read\",\"source:read\"]}")"
  [[ "$grant_status" == "200" ]] || heavy_fail \
    "writing the version-tier grant returned $grant_status — the whole RFC is that this PUT exists"

  lister_index="$(authz_body GET "$T_LISTER" "/proxy/$GEMS/info/$gem_name")"
  grep -q "^2.0.0 " <<<"$lister_index" || heavy_fail \
    "the granted version is absent from the list-only caller's index — the positive control, \
without which 'names neither of the others' passes against an empty document"
  for v in 1.0.0 3.0.0; do
    if grep -q "^$v " <<<"$lister_index"; then
      heavy_fail "the compact index served to a caller granted the read on 2.0.0 alone names \
$v — that is the existence and the number of a release they may not read, which is the \
disclosure §2.3 says the filter has to ship with the writer to prevent"
    fi
  done

  # Grants only widen (§4.3). The reader holds `releases:read` on the registry,
  # so it holds it on every version beneath, and a row written for someone else
  # cannot subtract from that. This is the assertion the RFC's own before/after
  # example got backwards.
  local reader_info
  reader_info="$(authz_body GET "$T_READER" "/proxy/$GEMS/info/$gem_name")"
  for v in 1.0.0 2.0.0 3.0.0; do
    grep -q "^$v " <<<"$reader_info" || heavy_fail "the reader's index lost $v — a version-tier \
row written for another subject narrowed what this one sees, which §4.3 forbids and a union \
cannot express"
  done

  # §11.6's oracle, asked about the row that was just written, on the server
  # that just accepted it.
  authz_oracle releases:read "$GEMS" "user:authz-lister" allow "$gem_name" "2.0.0"
  authz_oracle releases:read "$GEMS" "user:authz-lister" deny "$gem_name" "3.0.0"

  heavy_mark "gems-version-resolve"
  heavy_log "bundle install as the lister — must resolve to 2.0.0, not to the newest"
  bundle_install lister "authz-lister:$T_LISTER" >"$HEAVY_WORK/gems-lister.log" 2>&1 \
    || { tail -40 "$HEAVY_WORK/gems-lister.log" >&2; heavy_fail "bundle install failed for the \
caller granted 2.0.0 — the filter left them a resolvable index and the install still did not work"; }
  grep -qE "^    $gem_name \(2\.0\.0\)" "$HEAVY_WORK/proj-lister/Gemfile.lock" || {
    cat "$HEAVY_WORK/proj-lister/Gemfile.lock" >&2
    heavy_fail "Bundler did not pin 2.0.0. The Gemfile names no version, so an unfiltered index \
resolves to 3.0.0 — pinning 2.0.0 is the filter changing what a real resolver picks, and it is \
the only assertion here that a route test could not have made"
  }

  heavy_log "RUBYGEMS-AUTHZ-OK (refused, served, filtered to the granted version)"
  return 0
}

phase_openvsx() {
  heavy_need npx "nodejs"
  local ovsx_version="${OVSX_VERSION:-1.1.1}"
  local ext_name="probe$HEAVY_RUN"
  local registry_url="$HEAVY_TAP_BASE/proxy/$VSX"

  # `ovsx get` sends **no credential** — not a header, not the `?token=` query
  # parameter it uses on publish — which the first version of this phase
  # discovered the hard way: the denied arm and the reader arm were both
  # anonymous, both got `403`, and the denial "passed" while proving nothing.
  # The positive control is what caught it, which is the whole argument for
  # having one.
  #
  # So this phase splits along what the client can actually carry:
  #
  #   publish  ovsx sends `--pat`, so the refusal is attributable — and the one
  #            thing a publish can be refused for on a local registry is a seal
  #            (§10 rule 5 hands `releases:publish` to every `role:user`, and
  #            grants only widen). Same client, same command, one namespace
  #            apart.
  #   read     asserted with curl, because no identity can be attached to
  #            `ovsx get`. The VSIX download asks for `source:read` rather than
  #            `releases:read`, which is why a reader granted only the latter
  #            still cannot fetch an extension.

  build_vsix() {  # publisher -> echoes the vsix path
    local publisher="$1"
    local dir="$HEAVY_WORK/ext-$publisher"
    local vsce_version="${VSCE_VERSION:-3.9.2}"
    mkdir -p "$dir"
    cat > "$dir/package.json" <<EOF
{ "name": "$ext_name", "displayName": "RFC 0015 heavy authz probe",
  "description": "Published here and refused to a caller who may not read it.",
  "publisher": "$publisher", "version": "1.0.0", "license": "MIT",
  "engines": { "vscode": "^1.75.0" }, "categories": ["Other"],
  "main": "./extension.js", "activationEvents": ["onStartupFinished"], "contributes": {} }
EOF
    printf 'function activate() {}\nmodule.exports = { activate };\n' > "$dir/extension.js"
    echo "# probe" > "$dir/README.md"
    echo "MIT" > "$dir/LICENSE"
    local vsix="$HEAVY_WORK/$publisher-$ext_name-1.0.0.vsix"
    (cd "$dir" && npx --yes "@vscode/vsce@$vsce_version" package \
      --no-dependencies --allow-missing-repository --skip-license -o "$vsix") \
      >>"$HEAVY_WORK/vsce.log" 2>&1 \
      || { tail -30 "$HEAVY_WORK/vsce.log" >&2; heavy_fail "vsce package failed for $publisher"; }
    echo "$vsix"
    return 0
  }

  # ── the client, publishing where it may ──
  heavy_mark "vsx-seed"
  heavy_log "ovsx publish into an open namespace — the positive control"
  local open_vsix
  open_vsix="$(build_vsix heavyorg)"
  npx --yes "ovsx@$ovsx_version" publish "$open_vsix" \
    --registryUrl "$registry_url" --pat "$T_ADMIN" >"$HEAVY_WORK/vsx-publish.log" 2>&1 \
    || { cat "$HEAVY_WORK/vsx-publish.log" >&2; heavy_fail "ovsx publish failed — the positive control"; }
  heavy_wire_after "vsx-seed" "POST /proxy/$VSX/api/-/publish" "ovsx did not reach the publish endpoint"

  # ── the client, publishing where it may not ──
  heavy_mark "vsx-sealed"
  heavy_log "ovsx publish into the sealed namespace — must fail, for everybody"
  local sealed_vsix
  sealed_vsix="$(build_vsix sealed)"
  set +e
  npx --yes "ovsx@$ovsx_version" publish "$sealed_vsix" \
    --registryUrl "$registry_url" --pat "$T_ADMIN" >"$HEAVY_WORK/vsx-sealed.log" 2>&1
  local sealed_rc=$?
  set -e
  [[ $sealed_rc -ne 0 ]] || { cat "$HEAVY_WORK/vsx-sealed.log" >&2; heavy_fail \
    "ovsx published into a sealed namespace — a seal that role:admin walks through is not a seal"; }
  heavy_wire_after "vsx-sealed" "$WIRE_403" \
    "ovsx was stopped, but no 403 followed the sealed publish — so it failed for some other reason"

  # ── the read boundary, over curl for the reason above ──
  heavy_mark "vsx-read"
  heavy_log "the VSIX download — source:read, refused and served"
  local vsix_path="/proxy/$VSX/heavyorg.$ext_name/1.0.0/vsix"
  local denied_status reader_status
  denied_status="$(authz_status GET "$T_DENIED" "$vsix_path")"
  reader_status="$(authz_status GET "$T_READER" "$vsix_path")"
  [[ "$denied_status" == "403" ]] || heavy_fail \
    "the denied caller got $denied_status for the VSIX, expected 403"
  [[ "$reader_status" != "403" && "$reader_status" != "401" ]] || heavy_fail \
    "the reader got $reader_status for the VSIX — the positive control"

  heavy_log "OPENVSX-AUTHZ-OK (a seal the client meets, and the read boundary beside it)"
  return 0
}

# ── Ansible Galaxy ───────────────────────────────────────────────────────────
#
# **The one kind whose client carries a credential on a read.** `GalaxyToken`
# puts `Authorization: Bearer` on *every* request once a `token` is configured,
# reads included — so unlike `dotnet restore` (which only offers a credential in
# answer to a `401` challenge this server does not send) and unlike `ovsx`
# (which sends nothing on a read), all three arms below are attributable to the
# identity the client actually presented.
#
# The registry is `local`, so the allowed arm genuinely succeeds: the collection
# is published here first, by the admin, and then installed by three different
# callers.

phase_galaxy() {
  heavy_need uv "uv (https://docs.astral.sh/uv/)"
  local ansible_core="${ANSIBLE_CORE_VERSION:-2.19.3}"
  local venv="$HEAVY_WORK/galaxy-venv"
  uv venv --quiet "$venv" >"$HEAVY_WORK/galaxy-venv.log" 2>&1 \
    || { cat "$HEAVY_WORK/galaxy-venv.log" >&2; heavy_fail "galaxy: creating the virtualenv failed"; }
  uv pip install --quiet --python "$venv/bin/python" "ansible-core==$ansible_core" \
    >>"$HEAVY_WORK/galaxy-venv.log" 2>&1 \
    || { cat "$HEAVY_WORK/galaxy-venv.log" >&2; heavy_fail "galaxy: installing ansible-core failed"; }
  local galaxy_bin="$venv/bin/ansible-galaxy"
  heavy_log "$("$galaxy_bin" --version | head -1)"

  local api="$HEAVY_TAP_BASE/proxy/$GALAXY_R/galaxy/api/"
  local ns="authz$HEAVY_RUN" name="probe" version="1.0.0"

  # One config per caller: the token is a line in the file, so "who asked" is a
  # property of the file rather than of an environment variable a later step
  # could forget to change.
  galaxy_cfg() {  # <label> <token|-> → echoes the path
    # `cfg` on a second line: bash expands every word of a `local` statement
    # before any of its assignments take effect, so `$label` here would be the
    # *outer* one — unset, and fatal under `set -u`.
    local label="$1" token="$2"
    local cfg="$HEAVY_WORK/galaxy-$label.cfg"
    {
      printf '[galaxy]\nserver_list = batlehub\n\n'
      printf '[galaxy_server.batlehub]\nurl = %s\n' "$api"
      [[ "$token" == "$T_ANON" ]] || printf 'token = %s\n' "$token"
    } > "$cfg"
    echo "$cfg"
    return 0
  }

  galaxy_install() {  # <label> <token> → exit status of the install
    local label="$1" token="$2" cfg home
    cfg="$(galaxy_cfg "$label" "$token")"
    home="$HEAVY_WORK/galaxy-home-$label"
    rm -rf "$home"; mkdir -p "$home"
    ANSIBLE_CONFIG="$cfg" ANSIBLE_HOME="$home" \
    ANSIBLE_GALAXY_CACHE_DIR="$home/cache" ANSIBLE_LOCAL_TEMP="$home/tmp" \
      "$galaxy_bin" collection install "$ns.$name" \
      > "$HEAVY_WORK/galaxy-$label.out" 2>&1
    return $?
  }

  # ── the admin publishes, which is also the positive control for the route ──
  local src="$HEAVY_WORK/galaxy-src/$ns/$name"
  mkdir -p "$src"
  cat > "$src/galaxy.yml" <<YML
namespace: $ns
name: $name
version: $version
readme: README.md
authors:
  - authz heavy suite
description: RFC 0015 heavy authz probe
license:
  - MIT
YML
  echo "# $ns.$name" > "$src/README.md"

  heavy_mark "galaxy-publish"
  local admin_cfg
  admin_cfg="$(galaxy_cfg admin "$T_ADMIN")"
  ( cd "$src" && ANSIBLE_CONFIG="$admin_cfg" "$galaxy_bin" collection build \
      --output-path "$HEAVY_WORK" ) >"$HEAVY_WORK/galaxy-build.out" 2>&1 \
    || { cat "$HEAVY_WORK/galaxy-build.out" >&2; heavy_fail "galaxy: collection build failed"; }
  # No `--api-key`: it attaches nothing when the server comes from
  # `server_list` (captured against ansible-core 2.19.3 — the request carried no
  # `Authorization` header). The credential is the `token =` line `galaxy_cfg`
  # writes, which the client sends as `Authorization: Token <token>`.
  ANSIBLE_CONFIG="$admin_cfg" ANSIBLE_HOME="$HEAVY_WORK/galaxy-home-admin" \
    "$galaxy_bin" collection publish "$HEAVY_WORK/$ns-$name-$version.tar.gz" \
    --server batlehub >"$HEAVY_WORK/galaxy-publish.out" 2>&1 \
    || { cat "$HEAVY_WORK/galaxy-publish.out" >&2; heavy_fail "galaxy: the admin could not publish"; }
  AUTHZ_KIND_SEEN["galaxy"]=1

  # ── the reader, who holds every read verb ──
  heavy_mark "galaxy-reader"
  galaxy_install reader "$T_READER" \
    || { cat "$HEAVY_WORK/galaxy-reader.out" >&2;
         heavy_fail "releases:read — galaxy, the reader: the install was refused"; }
  # `heavy_client_said` only *reports* — it always returns 0 and its third
  # argument is a line count — so the assertion is a grep of its own.
  grep -qiF "was installed successfully" "$HEAVY_WORK/galaxy-reader.out" \
    || { tail -n 40 "$HEAVY_WORK/galaxy-reader.out" >&2;
         heavy_fail "releases:read — galaxy, the reader: the install did not report success"; }
  authz_note_verb "$VERB_RELEASES_READ"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  # ── the caller holding no read verb ──
  heavy_mark "galaxy-denied"
  if galaxy_install denied "$T_DENIED"; then
    cat "$HEAVY_WORK/galaxy-denied.out" >&2
    heavy_fail "releases:read — galaxy, holding no read verb: the install succeeded"
  fi
  heavy_wire_re_after "galaxy-denied" \
    "/proxy/$GALAXY_R/galaxy/api/v3/collections/$ns/$name/ $WIRE_403" \
    "galaxy: the denied caller's read was not refused at the collection document"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  # ── and the one the other clients cannot show: an anonymous read ──
  heavy_mark "galaxy-anon"
  if galaxy_install anon "$T_ANON"; then
    cat "$HEAVY_WORK/galaxy-anon.out" >&2
    heavy_fail "releases:read — galaxy, anonymous: the install succeeded without a credential"
  fi
  heavy_wire_re_after "galaxy-anon" \
    "/proxy/$GALAXY_R/galaxy/api/v3/collections/$ns/$name/ -> 40[13]" \
    "galaxy: the anonymous read was not refused"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  # The oracle agrees with the answers above (§11.6).
  local verdict
  verdict="$(authz_explain "$GALAXY_R" "$AUTHZ_READER" "$VERB_RELEASES_READ" "$ns.$name" "$version")"
  [[ "$verdict" == "allow" ]] \
    || heavy_fail "galaxy: explain says '$verdict' for the reader the server just served"
  verdict="$(authz_explain "$GALAXY_R" "$SUBJECT_DENIED" "$VERB_RELEASES_READ" "$ns.$name" "$version")"
  [[ "$verdict" == "deny" ]] \
    || heavy_fail "galaxy: explain says '$verdict' for the caller the server just refused"
  return 0
}

# ── helm (RFC 0029) ──────────────────────────────────────────────────────────
#
# `helm` sends basic auth from `--username/--password` on every request to the
# repository's host — and the served index puts every chart URL on that host,
# so each arm below is attributable to the identity the client presented, on
# the index *and* on the archive. Hermetic: the admin publishes a chart the
# phase packages itself, through ChartMuseum's `POST api/charts`.
phase_helm() {
  heavy_need helm "helm (https://helm.sh)"
  local repo="$HEAVY_TAP_BASE/proxy/$HELM_R/helm" src="$HEAVY_WORK/helm-src"
  mkdir -p "$src/authzchart"
  printf 'apiVersion: v2\nname: authzchart\nversion: 9.8.7\n' > "$src/authzchart/Chart.yaml"
  tar -czf "$src/authzchart-9.8.7.tgz" -C "$src" authzchart

  heavy_mark "helm-publish"
  local code
  code="$(curl -sS -o "$HEAVY_WORK/helm-publish.json" -w "$CURL_STATUS" \
    --data-binary "@$src/authzchart-9.8.7.tgz" \
    -H "Authorization: Bearer $T_ADMIN" "$repo/api/charts")"
  [[ "$code" == 201 ]] \
    || { cat "$HEAVY_WORK/helm-publish.json" >&2; heavy_fail "helm: the admin could not publish ($code)"; }
  AUTHZ_KIND_SEEN["helm"]=1

  helm_as() {  # <label> <token|-> → exit status of add + pull
    local label="$1" token="$2" home="$HEAVY_WORK/helm-home-$1"
    local -a creds=()
    [[ "$token" == "$T_ANON" ]] || creds=(--username authz --password "$token")
    # `helm pull -d` never creates its destination; without this every arm
    # fails on the directory, and the denied ones pass for the wrong reason.
    mkdir -p "$home/pulled"
    HELM_CONFIG_HOME="$home/config" HELM_CACHE_HOME="$home/cache" HELM_DATA_HOME="$home/data" \
      bash -c 'helm repo add authz "$0" "${@:2}" && helm pull authz/authzchart --version 9.8.7 -d "$1"' \
      "$repo" "$home/pulled" "${creds[@]}" > "$HEAVY_WORK/helm-$label.out" 2>&1
    return $?
  }

  heavy_mark "helm-reader"
  helm_as reader "$T_READER" \
    || { cat "$HEAVY_WORK/helm-reader.out" >&2; heavy_fail "releases:read — helm, the reader: the pull was refused"; }
  heavy_wire_re_after "helm-reader" "GET /proxy/$HELM_R/helm/charts/authzchart-9[.]8[.]7[.]tgz -> 200" \
    "helm: the reader's archive fetch did not reach this instance"
  authz_note_verb "$VERB_RELEASES_READ"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  heavy_mark "helm-denied"
  if helm_as denied "$T_DENIED"; then
    cat "$HEAVY_WORK/helm-denied.out" >&2
    heavy_fail "releases:list — helm, holding no read verb: the repository was readable"
  fi
  heavy_wire_re_after "helm-denied" "/proxy/$HELM_R/helm/index[.]yaml $WIRE_403" \
    "helm: the denied caller was not refused at the index"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  heavy_mark "helm-anon"
  if helm_as anon "$T_ANON"; then
    cat "$HEAVY_WORK/helm-anon.out" >&2
    heavy_fail "releases:list — helm, anonymous: the repository was readable without a credential"
  fi
  heavy_wire_re_after "helm-anon" "/proxy/$HELM_R/helm/index[.]yaml -> 40[13]" \
    "helm: the anonymous read was not refused"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  local verdict
  verdict="$(authz_explain "$HELM_R" "$AUTHZ_READER" "$VERB_RELEASES_READ" "authzchart" "9.8.7")"
  [[ "$verdict" == "allow" ]] \
    || heavy_fail "helm: explain says '$verdict' for the reader the server just served"
  verdict="$(authz_explain "$HELM_R" "$SUBJECT_DENIED" "$VERB_RELEASES_READ" "authzchart" "9.8.7")"
  [[ "$verdict" == "deny" ]] \
    || heavy_fail "helm: explain says '$verdict' for the caller the server just refused"
  return 0
}

# ── RFC 0058 phase 5: a hosted Hugging Face repository ──────────────────────
#
# `hf upload` and `hf download`, the instance's token in HF_TOKEN, which the
# client sends as `Bearer` on every request (the live:huggingface target's
# note). Hermetic: the reader publishes acme/authz and downloads it back. The
# reader's publish is allowed by §10 rule 5 (every `role:user` publishes on a
# local registry) and refused in `hfsealed`, the sealed namespace — the only
# way to withhold it; the denied user holds no read verb and is refused the
# download as itself, which the transcript shows by its `Bearer`.
phase_huggingface() {
  heavy_need uv "uv (https://docs.astral.sh/uv/)"
  live_hf_venv >"$HEAVY_WORK/hf-venv.log" 2>&1 \
    || { cat "$HEAVY_WORK/hf-venv.log" >&2; heavy_fail "huggingface: installing huggingface_hub==$LIVE_HF_HUB failed"; }
  local src="$HEAVY_WORK/hf-src" rc
  mkdir -p "$src"
  printf '{"model_type": "bert"}\n' >"$src/config.json"
  head -c 2097152 /dev/urandom >"$src/model.safetensors"
  AUTHZ_KIND_SEEN["huggingface"]=1

  hf_authz() {  # <label> <token|-> <hf args…> → the client's exit status
    local label="$1" token="$2" home="$HEAVY_WORK/hf-home-$1"
    shift 2
    local -a tok=()
    [[ "$token" == "$T_ANON" ]] || tok=(HF_TOKEN="$token")
    rm -rf "$home"
    # No HF_HUB_DISABLE_IMPLICIT_TOKEN: it withholds HF_TOKEN from every call
    # not given `token=` explicitly, so the reader would arrive anonymous.
    env -u HF_TOKEN "${tok[@]}" HF_ENDPOINT="$HEAVY_TAP_BASE/proxy/$HF_R" HF_HOME="$home" \
      HF_HUB_DISABLE_XET=1 HF_HUB_DISABLE_TELEMETRY=1 \
      "$HEAVY_WORK/live-hf-venv/bin/hf" "$@" >"$HEAVY_WORK/hf-$label.out" 2>&1
    return $?
  }

  heavy_mark "hf-publish"
  hf_authz publish "$T_READER" upload acme/authz "$src" \
    || { cat "$HEAVY_WORK/hf-publish.out" >&2; heavy_fail "releases:publish — huggingface, the reader: hf upload was refused"; }
  heavy_wire_re_after "hf-publish" "POST /proxy/$HF_R/api/models/acme/authz/commit/main -> 200 .*Authorization: Bearer" \
    "huggingface: the reader's commit did not reach this instance as the reader"
  authz_note_verb "releases:publish"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  heavy_mark "hf-sealed"
  rc=0
  hf_authz sealed "$T_READER" upload hfsealed/authz "$src" || rc=$?
  (( rc != 0 )) || heavy_fail "releases:publish — huggingface: the reader published into a sealed namespace"
  heavy_wire_re_after "hf-sealed" "POST /proxy/$HF_R/api/repos/create $WIRE_403 .*Authorization: Bearer" \
    "huggingface: the sealed create was not refused as the reader"
  heavy_wire_count_after "hf-sealed" "/proxy/$HF_R/api/models/hfsealed/authz/commit/" | grep -qx 0 \
    || heavy_fail "huggingface: a commit reached the sealed namespace"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  heavy_mark "hf-reader"
  hf_authz reader "$T_READER" download acme/authz \
    || { cat "$HEAVY_WORK/hf-reader.out" >&2; heavy_fail "releases:read — huggingface, the reader: hf download was refused"; }
  cmp -s "$(tail -n 1 "$HEAVY_WORK/hf-reader.out" | sed 's/^ *path: *//')/model.safetensors" "$src/model.safetensors" \
    || heavy_fail "huggingface: the reader downloaded other bytes than it published"
  heavy_wire_re_after "hf-reader" "/proxy/$HF_R/acme/authz/resolve/[^ ]+/model[.]safetensors -> 200 .*Authorization: Bearer" \
    "huggingface: the reader's download was not served by this instance"
  authz_note_verb "$VERB_RELEASES_READ"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  heavy_mark "hf-denied"
  rc=0
  hf_authz denied "$T_DENIED" download acme/authz || rc=$?
  (( rc != 0 )) || heavy_fail "releases:read — huggingface, holding no read verb: the repository was readable"
  heavy_wire_re_after "hf-denied" "/proxy/$HF_R/api/models/acme/authz[^ ]* $WIRE_403 .*Authorization: Bearer" \
    "huggingface: the denied caller was not refused as itself"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  heavy_mark "hf-anon"
  rc=0
  hf_authz anon "$T_ANON" download acme/authz || rc=$?
  (( rc != 0 )) || heavy_fail "releases:read — huggingface, anonymous: the repository was readable"
  heavy_wire_re_after "hf-anon" "/proxy/$HF_R/api/models/acme/authz[^ ]* -> 40[13]" \
    "huggingface: the anonymous read was not refused"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  local verdict
  verdict="$(authz_explain "$HF_R" "$AUTHZ_READER" "$VERB_RELEASES_READ" "acme/authz")"
  [[ "$verdict" == "allow" ]] || heavy_fail "huggingface: explain says '$verdict' for the reader the server just served"
  verdict="$(authz_explain "$HF_R" "$SUBJECT_DENIED" "$VERB_RELEASES_READ" "acme/authz")"
  [[ "$verdict" == "deny" ]] || heavy_fail "huggingface: explain says '$verdict' for the caller the server just refused"
  verdict="$(authz_explain "$HF_R" "$AUTHZ_READER" "releases:publish" "hfsealed/authz")"
  [[ "$verdict" == "deny" ]] || heavy_fail "huggingface: explain says '$verdict' for the sealed publish the server just refused"
  return 0
}

# ── RFC 0055 §6.P phase 1: caffeine packs ────────────────────────────────────
#
# curl is the client until caffeine's own exists (phase 4). Hermetic: the run
# publishes its own pack and reads it back. Every arm carries the identity it
# names: the reader's reads must *succeed* (the archive byte-equal to the one
# published), the denied user's are refused while the reader's identical
# requests pass, and `explain` agrees with both. Publish is not a grant pair
# here: §10 rule 5 hands `releases:publish` to every `role:user` on a local
# registry, so the write boundary a user meets is ownership — the reader may
# not publish a version of the admin's pack, and is told so.
phase_caffeine() {
  local src="$HEAVY_WORK/caffeine-src" pack="$HEAVY_WORK/authzpack-1.0.0.tar.zst"
  local base="/proxy/$CAFFEINE_R/caffeine" code
  mkdir -p "$src/pipelines"
  printf 'name: authzpack\nversion: 1.0.0\n' >"$src/pack.yaml"
  printf 'steps: []\n' >"$src/pipelines/main.yaml"
  tar -C "$src" -cf "$pack.tar" pack.yaml pipelines
  if command -v zstd >/dev/null 2>&1; then
    zstd -q -f -o "$pack" "$pack.tar"
  else
    python3 -c 'import sys, compression.zstd as z
open(sys.argv[2], "wb").write(z.compress(open(sys.argv[1], "rb").read()))' "$pack.tar" "$pack"
  fi
  local put=(-H "Content-Type: application/zstd" --data-binary "@$pack")
  local file="$base/authzpack/1.0.0/authzpack-1.0.0.tar.zst"

  heavy_mark "caffeine-publish"
  code="$(curl -sS -o "$HEAVY_WORK/caffeine-publish.json" -w "$CURL_STATUS" -X PUT \
    -H "Authorization: Bearer $T_ADMIN" "${put[@]}" "$HEAVY_TAP_BASE$file")"
  [[ "$code" == 201 ]] \
    || { cat "$HEAVY_WORK/caffeine-publish.json" >&2; heavy_fail "caffeine: the admin could not publish ($code)"; }
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))
  AUTHZ_KIND_SEEN["caffeine"]=1

  # A second version of the admin's pack, by the reader: refused as a non-owner.
  local pack2="$HEAVY_WORK/authzpack-1.0.1.tar.zst"
  printf 'name: authzpack\nversion: 1.0.1\n' >"$src/pack.yaml"
  tar -C "$src" -cf "$pack2.tar" pack.yaml pipelines
  if command -v zstd >/dev/null 2>&1; then
    zstd -q -f -o "$pack2" "$pack2.tar"
  else
    python3 -c 'import sys, compression.zstd as z
open(sys.argv[2], "wb").write(z.compress(open(sys.argv[1], "rb").read()))' "$pack2.tar" "$pack2"
  fi
  authz_note_verb releases:publish
  code="$(curl -sS -o "$HEAVY_WORK/caffeine-nonowner.json" -w "$CURL_STATUS" -X PUT \
    -H "Authorization: Bearer $T_READER" -H "Content-Type: application/zstd" --data-binary "@$pack2" \
    "$HEAVY_TAP_BASE$base/authzpack/1.0.1/authzpack-1.0.1.tar.zst")"
  [[ "$code" == 403 ]] && grep -qF "you are not an owner of 'authzpack'" "$HEAVY_WORK/caffeine-nonowner.json" \
    || { cat "$HEAVY_WORK/caffeine-nonowner.json" >&2; heavy_fail "caffeine: the reader's publish of the admin's pack answered $code, not the ownership refusal"; }
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))

  heavy_mark "caffeine-reader"
  curl -fsS -o "$HEAVY_WORK/caffeine-got.tar.zst" -H "Authorization: Bearer $T_READER" "$HEAVY_TAP_BASE$file" \
    || heavy_fail "releases:read — caffeine, the reader: the archive was refused"
  cmp -s "$HEAVY_WORK/caffeine-got.tar.zst" "$pack" \
    || heavy_fail "caffeine: the reader was served something other than the published archive"
  code="$(authz_body GET "$T_READER" "$base/-/packs/authzpack" | python3 -c 'import json, sys; print(json.load(sys.stdin).get("latest"))')"
  [[ "$code" == 1.0.0 ]] || heavy_fail "releases:list — caffeine, the reader: -/packs/authzpack has no latest 1.0.0 ($code)"
  heavy_wire_re_after "caffeine-reader" "GET $file -> 200" \
    "caffeine: the reader's archive fetch did not reach this instance"
  authz_note_verb releases:list
  authz_note_verb "$VERB_RELEASES_READ"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 2))

  # The same three requests as the reader's, so a refusal is the identity's.
  authz_denied releases:read "caffeine, $WHO_DENIED reads the archive" GET "$T_DENIED" "$file"
  authz_denied releases:list "caffeine, $WHO_DENIED reads the metadata" GET "$T_DENIED" "$base/-/packs/authzpack/1.0.0"
  authz_denied releases:list "caffeine, $WHO_DENIED lists the versions" GET "$T_DENIED" "$base/-/packs/authzpack"
  authz_refused_anonymous releases:read "caffeine, the archive" GET "$file"
  authz_refused_anonymous releases:list "caffeine, the versions" GET "$base/-/packs/authzpack"

  authz_oracle "$VERB_RELEASES_READ" "$CAFFEINE_R" "$AUTHZ_READER" allow authzpack 1.0.0
  authz_oracle "$VERB_RELEASES_READ" "$CAFFEINE_R" "$SUBJECT_DENIED" deny authzpack 1.0.0
  return 0
}

phase_terraform() {
  local terraform_version="${TERRAFORM_VERSION:-1.16.2}"
  heavy_runner_for terraform "terraform@$terraform_version"
  local tf=("${HEAVY_RUNNER[@]}" terraform)

  local provider="${TF_PROVIDER:-hashicorp/null}"
  local provider_version="${TF_PROVIDER_VERSION:-3.2.2}"
  local ns="${provider%%/*}" ptype="${provider##*/}"
  local tf_host="localhost:$HEAVY_TAP_PORT"

  export SSL_CERT_FILE="$HEAVY_AUTHZ_CERT"
  heavy_log "terraform $("${tf[@]}" version | head -1)"

  local project="$HEAVY_WORK/project"
  mkdir -p "$project"
  cat > "$project/main.tf" <<EOF
terraform {
  required_providers {
    probe = {
      source  = "$tf_host/$ns/$ptype"
      version = "$provider_version"
    }
  }
}
EOF
  export TF_PLUGIN_CACHE_DIR="$HEAVY_WORK/plugin-cache"
  mkdir -p "$TF_PLUGIN_CACHE_DIR"
  export TF_IN_AUTOMATION=1 CHECKPOINT_DISABLE=1

  tf_credentials() {  # token, suffix
    local token="$1" suffix="$2"
    export TF_CLI_CONFIG_FILE="$HEAVY_WORK/terraformrc-$suffix"
    cat > "$TF_CLI_CONFIG_FILE" <<EOF
plugin_cache_dir = "$TF_PLUGIN_CACHE_DIR"
disable_checkpoint = true
credentials "$tf_host" {
  token = "$token"
}
EOF
    return 0
  }

  # Terraform sends its credential to the two metadata documents and fetches the
  # provider archive, its `SHA256SUMS` and the `.sig` with **no** Authorization
  # header (RFC 0009 §12.3 — measured against 1.8.5, not read). That is what
  # RFC 0012's signed URLs exist for, and this registry has them on
  # (`signed_downloads = true`), so the whole install is assertable against a
  # registry that grants anonymous **nothing**:
  #
  #   deny   the credential reaches the versions document, is refused, and
  #          `init` stops there.
  #   allow  the same `init`, one token different, runs to completion — the
  #          documents on the credential, the archive on a minted signature.
  #
  # An earlier version of this phase asserted only the versions document and
  # said a whole `init` was "not reproducible here without making the registry
  # anonymous-readable, which would delete the boundary being tested". That was
  # wrong, and wrong in the direction that matters: it left the one mechanism
  # that closes this hole — seven landed phases of it — covered by no heavy test
  # at all.
  heavy_mark "tf-deny"
  heavy_log "terraform init as the denied user — must fail at the versions document"
  tf_credentials "$T_DENIED" denied
  set +e
  (cd "$project" && rm -rf .terraform && "${tf[@]}" init -no-color) >"$HEAVY_WORK/tf-deny.log" 2>&1
  local deny_rc=$?
  set -e
  [[ $deny_rc -ne 0 ]] || { cat "$HEAVY_WORK/tf-deny.log" >&2; \
    heavy_fail "terraform init SUCCEEDED for a caller holding no read verb"; }
  # The path is the **client's**, with no `/proxy/{registry}` prefix: this
  # registry is host-routed, and the middleware rewrites the request after the
  # tap has already recorded what Terraform sent.
  heavy_wire_after "tf-deny" "GET /v1/providers/$ns/$ptype/versions -> 403" \
    "terraform was stopped, but not by a 403 on the versions document — so the denial is not \
the grant hierarchy's and this phase proves nothing"

  heavy_mark "tf-allow"
  heavy_log "terraform init as the reader — the whole install, on a registry closed to anonymous"
  tf_credentials "$T_READER" reader
  set +e
  (cd "$project" && rm -rf .terraform && "${tf[@]}" init -no-color) >"$HEAVY_WORK/tf-allow.log" 2>&1
  local allow_rc=$?
  set -e
  if [[ $allow_rc -ne 0 ]]; then
    cat "$HEAVY_WORK/tf-allow.log" >&2
    heavy_fail "terraform init failed for the reader — the positive control. On a registry with \
signed_downloads = true and no anonymous grant this is RFC 0012's whole claim, so a failure here \
is either the signature not being minted into the download document or not being accepted on the \
artifact routes."
  fi
  grep -q "Terraform has been successfully initialized" "$HEAVY_WORK/tf-allow.log" \
    || heavy_fail "terraform init reported no success line"
  heavy_wire_after "tf-allow" "GET /v1/providers/$ns/$ptype/versions -> 200" \
    "the reader was refused the versions document"

  # ── the signature is what did it, not an anonymous grant ───────────────────
  #
  # The distinction this phase would otherwise be unable to make. A minted URL
  # carries `bh_sig`, and the archive request that follows it carries no
  # credential — so if the same URL answers with the signature stripped, the
  # registry is open and the signing is decorative.
  heavy_mark "tf-signature"
  local archive_line signed_url stripped_status
  archive_line="$(awk '/### tf-allow/{seen=1; next} seen && /bh_sig=/ && / -> 200/ {print; exit}' "$HEAVY_LOG")"
  [[ -n "$archive_line" ]] || heavy_fail \
    "no request carrying bh_sig answered 200 during the install — the download document was \
served unsigned, so this registry is not exercising RFC 0012 at all"
  heavy_log "signed request observed: ${archive_line% -> *}"

  # Replay one signed path with the signature removed, unauthenticated. The
  # capability is the only thing that opened it, so without it this must refuse.
  signed_url="$(sed -E 's/^[A-Z]+ //; s/ -> .*$//' <<<"$archive_line")"
  stripped_status="$(authz_status GET "$T_ANON" "${signed_url%%\?*}")"
  [[ "$stripped_status" == "401" ]] || heavy_fail \
    "the same artifact URL answered $stripped_status with the bh_sig stripped and no credential, \
expected 401 (anonymous, no grant: the challenge) — the install above was served by an open registry rather than by a signature, and \
every signed-URL assertion in this phase is vacuous"

  # A minted document is a bearer capability. Served with a cacheable answer, a
  # shared cache hands one caller's capability to the next.
  local cache_header
  cache_header="$(curl -s -D - -o /dev/null --cacert "$HEAVY_AUTHZ_CERT" \
    -H "Authorization: Bearer $T_READER" \
    "$HEAVY_TAP_BASE/v1/providers/$ns/$ptype/$provider_version/download/linux/amd64" \
    | grep -i '^cache-control' || true)"
  grep -qi "no-store" <<<"$cache_header" || heavy_fail \
    "the signed download document came back with Cache-Control '${cache_header:-<absent>}' — it \
carries a minted capability and must be no-store, or a shared cache replays one caller's \
signature to the next"

  heavy_log "TERRAFORM-AUTHZ-OK (refused, installed end-to-end on a closed registry, and the signature proven load-bearing)"
  return 0
}

# ═════════════════════════════════════════════════════════════════════════════
# Signed URLs — expiry, binding, and secret rotation (RFC 0012)
# ═════════════════════════════════════════════════════════════════════════════
#
# The `terraform` target proves a minted capability *works*: a closed registry
# serves a whole `terraform init`, and the same URL with `bh_sig` stripped is
# refused. What it cannot prove is the three properties that make a capability
# safe to hand out, because each needs a clock or a key change that a single
# `terraform init` cannot produce:
#
#   expiry     a URL replayed after `ttl_seconds` must stop working. Without
#              this, `ttl_seconds` is a number in a config file that nothing
#              enforces, and a leaked URL is a permanent grant.
#   binding    a capability minted for one artifact must not open another. The
#              payload names `art`, and this is the assertion that the name is
#              load-bearing rather than decorative.
#   rotation   `previous_secrets` is documented as "verified against but never
#              minted with, so a secret can be rotated without a flag day". Both
#              halves need asserting: the old URL keeps working during the
#              overlap, and it stops the moment the old secret is retired. An
#              operator who rotates and finds every in-flight install broken has
#              a worse outage than the one they were avoiding.
#
# It needs neither a client nor TLS — the capability is a URL, and `curl` is the
# honest way to replay one. What it does need is the ability to change the
# server's key mid-run, which `[server.signed_urls]` supports because
# `build_hot_config` rebuilds `signed_url` on every reload. So this target runs
# against a **generated** copy of the config whose signing block it rewrites,
# and drives the changes through `POST /api/v1/admin/config/reload`.

SECRET_A="heavy-authz-rotation-secret-alpha-000000000000000"
SECRET_B="heavy-authz-rotation-secret-bravo-111111111111111"

# signing_config <path> <ttl> <secret> [previous-secret…] — write a config whose
# `[server.signed_urls]` block says exactly this.
#
# A literal secret rather than `${HEAVY_SIGNING_SECRET}`: the loader expands
# `${VAR}` before parsing, so a placeholder would make every stage read the same
# key and the rotation stages would silently test nothing.
signing_config() {
  local path="$1" ttl="$2" secret="$3"
  shift 3
  python3 - "$path" "$ttl" "$secret" "$@" <<'PY'
import sys

path, ttl, secret, previous = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4:]
lines = open(path).read().split("\n")
start = lines.index("[server.signed_urls]")
end = start + 1
while end < len(lines) and not lines[end].startswith("["):
    end += 1

block = ["[server.signed_urls]", f'secret = "{secret}"', f"ttl_seconds = {ttl}"]
if previous:
    inner = ", ".join(f'"{p}"' for p in previous)
    block.append(f"previous_secrets = [{inner}]")
block.append("")

open(path, "w").write("\n".join(lines[:start] + block + lines[end:]))
PY
  return 0
}

# signing_reload <what> <ttl> <secret> [previous-secret…] — put that signing
# block in force.
#
# Three things this does not do, each because it was tried:
#
# **It does not edit the file the server watches.** The watcher polls every two
# seconds and *stages* a pending rather than applying one, so editing that file
# races `load_pending_from_content`'s byte-identical dedup: whichever of the two
# loads the content first marks it seen, the other returns `pending_created:
# false`, and the apply that follows answers "no pending reload". Measured, not
# reasoned — and one `open(path, "w")` fires the watcher up to five times, which
# is exactly its rate limit, so it then disables itself mid-run.
#
# **It does not use `POST /config/reload`.** That endpoint consumes a snapshot
# the watcher stages; with nothing staged it answers "no pending reload".
#
# **It does not trust a 2xx.** `pending_created` is asserted, because the dedup
# path returns success with nothing to apply — a reload that quietly did nothing
# would leave every assertion after it describing the previous stage's key.
#
# The posted content goes through the same loader, so `${VAR}` is expanded from
# the *server's* environment exactly as at startup, which is why the block
# carries a literal secret and everything else stays a placeholder.
signing_reload() {
  local what="$1"
  shift
  local staged created status body

  signing_config "$HEAVY_AUTHZ_SIGNING_STAGE" "$@"
  python3 -c '
import json, sys
print(json.dumps({"content": open(sys.argv[1]).read()}))
' "$HEAVY_AUTHZ_SIGNING_STAGE" > "$HEAVY_WORK/from-content.json"

  staged="$(authz_body POST "$T_ADMIN" "/api/v1/admin/config/from-content" \
    -H "$HDR_JSON" --data-binary @"$HEAVY_WORK/from-content.json")"
  created="$(python3 -c '
import json, sys
try:
    print(json.load(sys.stdin).get("pending_created"))
except Exception:
    print("unparseable")
' <<<"$staged")"
  [[ "$created" == "True" ]] || heavy_fail \
    "staging the config for '$what' created no pending (pending_created=$created): $staged"

  status="$(authz_status POST "$T_ADMIN" "/api/v1/admin/config/pending/apply")"
  if [[ "$status" != 2* ]]; then
    body="$(authz_body POST "$T_ADMIN" "/api/v1/admin/config/pending/apply")"
    heavy_fail "applying the config for '$what' answered $status: $body"
  fi
  heavy_log "reloaded: $what"
  return 0
}

# signing_exp_in <signed-path> — seconds from now until the capability expires.
#
# Decoded from the token rather than inferred from the config, because those are
# two different claims: the config says what the server was told, and `exp` says
# what it actually minted. A phase that asserts expiry by sleeping and replaying
# cannot tell "the TTL is not enforced" from "the TTL was never applied", and
# those have opposite fixes.
signing_exp_in() {
  local signed_path="$1"
  python3 -c '
import base64, json, sys, time, urllib.parse

query = urllib.parse.urlsplit(sys.argv[1]).query
token = urllib.parse.parse_qs(query).get("bh_sig", [""])[0]
parts = token.split(".")
if len(parts) < 2:
    print("unparseable")
    raise SystemExit
raw = parts[1]
raw += "=" * (-len(raw) % 4)
try:
    print(int(json.loads(base64.urlsafe_b64decode(raw))["exp"] - time.time()))
except Exception:
    print("unparseable")
' "$signed_path"
  return 0
}

# signing_path <absolute-url> — the path+query, for the assertion helpers.
signing_path() {
  local url="$1"
  python3 -c '
import sys, urllib.parse
u = urllib.parse.urlsplit(sys.argv[1])
print(u.path + ("?" + u.query if u.query else ""))
' "$url"
  return 0
}

# signing_mint <field> — echo the signed path the download document carries.
#
# Minted by asking the server for the document as the reader, never by building
# one here: a suite that signs its own URLs is testing its copy of the algorithm
# rather than the server's, and the two can agree while both are wrong.
signing_mint() {
  local field="$1" doc url
  doc="$(authz_body GET "$T_READER" \
    "/proxy/$TFREG/v1/providers/$TF_NS/$TF_TYPE/$TF_VERSION/download/linux/amd64")"
  url="$(python3 -c '
import json, sys
try:
    print(json.load(sys.stdin).get(sys.argv[1], ""))
except Exception:
    print("")
' "$field" <<<"$doc")"
  [[ -n "$url" ]] || heavy_fail "the download document carried no $field — nothing to sign or replay"
  case "$url" in
    *bh_sig=*) ;;
    *) heavy_fail "the $field in the download document carries no bh_sig, so this registry is \
serving an unsigned document and every assertion in this phase would be vacuous" ;;
  esac
  signing_path "$url"
  return 0
}

phase_signing() {
  TF_NS="${TF_PROVIDER_NS:-hashicorp}"
  TF_TYPE="${TF_PROVIDER_TYPE:-null}"
  TF_VERSION="${TF_PROVIDER_VERSION:-3.2.2}"

  local signed replayed

  # ── 1. A minted capability opens exactly what it names ─────────────────────
  heavy_mark "sig-binding"
  heavy_log "a capability is bound to its artifact"

  local shasums_path sig_path
  shasums_path="$(signing_mint shasums_url)"
  sig_path="$(signing_mint shasums_signature_url)"

  # The positive control first: the capability works at all, anonymously.
  replayed="$(authz_status GET "$T_ANON" "$shasums_path")"
  [[ "$replayed" == "200" ]] || heavy_fail \
    "a freshly minted shasums capability answered $replayed to an anonymous caller, expected \
200 — the positive control, without which every refusal below is indistinguishable from a \
broken registry"

  # Now the binding. Take the signature minted for `shasums` and present it on
  # the `shasums.sig` route: same registry, same provider, same version, same
  # caller, different artifact. The payload names `art`, and this is where that
  # name earns its place.
  local swapped="${sig_path%%\?*}?${shasums_path#*\?}"
  replayed="$(authz_status GET "$T_ANON" "$swapped")"
  [[ "$replayed" == "403" ]] || heavy_fail \
    "a capability minted for 'shasums' answered $replayed on the 'shasums.sig' route, expected \
403 — one minted URL would then open every artifact of the version, which is a wider grant than \
the document that carried it"

  # ── 2. Expiry ──────────────────────────────────────────────────────────────
  #
  # Two seconds, applied by reload. Short enough that the run does not wait on
  # it, long enough that a slow round trip does not expire the URL before the
  # positive control below can prove it started out valid.
  heavy_mark "sig-expiry"
  heavy_log "a capability stops working when its ttl lapses"

  signing_reload "ttl_seconds = 2" 2 "$SECRET_A"

  signed="$(signing_mint shasums_url)"

  # What the server minted, not what the config said. These are different
  # claims, and telling them apart is the difference between "expiry is not
  # enforced" and "the reload never reached the signer".
  local exp_in
  exp_in="$(signing_exp_in "$signed")"
  [[ "$exp_in" =~ ^-?[0-9]+$ ]] || heavy_fail \
    "could not read exp out of the minted capability ($exp_in) — the token layout changed and \
this phase is no longer checking what it says it checks"
  if [[ "$exp_in" -gt 10 ]]; then
    heavy_fail "the capability minted after ttl_seconds = 2 expires in ${exp_in}s, so the signer \
is still using the previous TTL — the reload reached the config and not the minting path"
  fi

  replayed="$(authz_status GET "$T_ANON" "$signed")"
  [[ "$replayed" == "200" ]] || heavy_fail \
    "a capability minted under ttl_seconds = 2 answered $replayed immediately, expected 200 — \
it was born expired, so the expiry assertion below would pass for the wrong reason"

  # **A token is not dead at `exp`.** `verify_at` refuses at `exp + skew`, where
  # the skew is a deliberate backward-clock allowance: "a runner whose clock is a
  # minute behind the minter must not fail an install; forward skew is not
  # tolerated, because that direction only ever extends a credential's life."
  #
  # Read out of the source rather than written here, for the same reason the
  # verb list is: a constant copied into a test is a constant that drifts, and
  # this one drifting silently would turn the assertion below into a sleep.
  local skew
  skew="$(grep -oE 'CLOCK_SKEW_SECS: i64 = [0-9]+' crates/core/src/services/signed_url.rs \
    | grep -oE '[0-9]+$')"
  [[ "$skew" =~ ^[0-9]+$ ]] || heavy_fail \
    "could not read CLOCK_SKEW_SECS out of crates/core/src/services/signed_url.rs — the wait \
below would be a guess, and a guess that is too short reports a working expiry as broken"

  # Just past `exp`, still inside the allowance. Pinning this edge is what makes
  # the next assertion mean "expiry is enforced" rather than "something refused
  # eventually": without it, a token that died at `exp` and a token that died at
  # `exp + skew` are indistinguishable, and only one of them is the documented
  # behaviour.
  sleep $(( exp_in > 0 ? exp_in + 2 : 2 ))
  replayed="$(authz_status GET "$T_ANON" "$signed")"
  [[ "$replayed" == "200" ]] || heavy_fail \
    "a capability replayed just past exp but inside the ${skew}s clock-skew allowance answered \
$replayed, expected 200 — a runner whose clock is a minute behind the minter would fail every \
install, which is what the allowance exists to prevent"

  # And now past the allowance.
  heavy_log "waiting out the ${skew}s clock-skew allowance before replaying"
  sleep $(( skew + 3 ))
  replayed="$(authz_status GET "$T_ANON" "$signed")"
  [[ "$replayed" == "403" ]] || heavy_fail \
    "a capability replayed ${skew}s past its expiry answered $replayed, expected 403 — \
ttl_seconds is then a number nothing enforces, and a leaked URL is a permanent anonymous grant \
on a registry that grants anonymous nothing"

  # ── 3. Rotation ────────────────────────────────────────────────────────────
  #
  # The overlap window is the whole feature: an operator who rotates and finds
  # every in-flight install broken has caused a worse outage than the one they
  # were avoiding. Both halves are asserted, because only one of them failing is
  # the likely bug in either direction.
  heavy_mark "sig-rotation"
  heavy_log "secret rotation — the overlap window, and the end of it"

  signing_reload "secret A, ttl 3600" 3600 "$SECRET_A"
  local minted_under_a
  minted_under_a="$(signing_mint shasums_url)"
  replayed="$(authz_status GET "$T_ANON" "$minted_under_a")"
  [[ "$replayed" == "200" ]] || heavy_fail \
    "the URL minted under secret A answered $replayed before any rotation, expected 200"

  signing_reload "secret B, previous_secrets = [A]" 3600 "$SECRET_B" "$SECRET_A"

  replayed="$(authz_status GET "$T_ANON" "$minted_under_a")"
  [[ "$replayed" == "200" ]] || heavy_fail \
    "a URL minted under the old secret answered $replayed during the overlap window, expected \
200 — previous_secrets is documented as verified against, and an operator rotating a key would \
break every install already in flight"

  # …and the new secret mints too, so the overlap is an overlap rather than a
  # server still signing with the retired key.
  local minted_under_b
  minted_under_b="$(signing_mint shasums_url)"
  [[ "$minted_under_b" != "$minted_under_a" ]] || heavy_fail \
    "the URL minted after rotation is byte-identical to the one minted before it, so the new \
secret is not being used to sign — previous_secrets is 'verified against but never minted with'"
  replayed="$(authz_status GET "$T_ANON" "$minted_under_b")"
  [[ "$replayed" == "200" ]] || heavy_fail \
    "a URL minted under the new secret answered $replayed, expected 200"

  signing_reload "secret B alone — rotation complete" 3600 "$SECRET_B"

  replayed="$(authz_status GET "$T_ANON" "$minted_under_a")"
  [[ "$replayed" == "403" ]] || heavy_fail \
    "a URL minted under the retired secret answered $replayed after it was removed from \
previous_secrets, expected 403 — retiring a key would then not retire the capabilities it \
signed, which is the only reason to rotate one"
  replayed="$(authz_status GET "$T_ANON" "$minted_under_b")"
  [[ "$replayed" == "200" ]] || heavy_fail \
    "the URL minted under the current secret answered $replayed after the retirement, expected \
200 — rotation invalidated the wrong generation"

  heavy_log "SIGNING-AUTHZ-OK (bound to its artifact, expires, and rotates in both directions)"
  return 0
}

# ── Vocabulary coverage ──────────────────────────────────────────────────────

# The verb list comes out of the enum rather than being copied here, so a verb
# added tomorrow fails this run instead of silently going unexercised. Same
# shape as §11.5's dead-end test, asked of the wire.
authz_check_vocabulary_covered() {
  local -a all missing=()
  mapfile -t all < <(grep -oE '=> "[a-z][a-z:-]*:[a-z][a-z:-]*"' \
    crates/core/src/entities/permission.rs | sed 's/.*"\(.*\)"/\1/' | sort -u)
  [[ ${#all[@]} -ge 25 ]] || heavy_fail \
    "read ${#all[@]} verbs out of permission.rs, which cannot be right — the scan has \
drifted from the file and this check is no longer checking anything"

  local verb
  for verb in "${all[@]}"; do
    case "$verb" in
      # Requested by no route, deliberately and with the reason recorded in
      # `crates/web/tests/vocabulary_dead_ends.rs`: dist-tags here are *derived*
      # from the published version set so RFC 0006's block-repair can move
      # `latest`, and storing them has no good answer when the tagged version is
      # withdrawn. There is nothing to drive, so there is nothing to assert.
      npm:dist-tags:write) continue ;;
      # Visibility verbs on the read path (RFC 0018 §4.2). There neither ever
      # produces a `403`: `quarantine:read` chooses between a held version's
      # refusal and a plain `404` — that is §4.4 rule 2, a held version must not
      # be enumerable — and `findings:read` chooses between a reason-only body
      # and one that also carries the findings. The `authz_denied` /
      # `authz_allowed` pair this suite is built on asserts exactly `403` and
      # not-`403`, so it cannot express either without asserting the very
      # conflation (`404` as refusal) the pair exists to rule out.
      #
      # They are covered on the wire, elsewhere: `tests/heavy/quarantine.sh`
      # drives a real hold through npm and asserts the refusal body, the
      # `X-BatleHub-Reason` header and the findings `batlehub why` prints, and
      # `crates/web/tests/security_registry.rs` asserts all three visibility
      # tiers against the verdict endpoint. Both need a scanner verdict to
      # exist, which is why they are not here: this suite deliberately runs
      # without a security profile.
      #
      # RFC 0042 gave both a second, control-side meaning at the instance tier
      # — the verdict listing and its summary — and §13-bis of the matrix
      # exercises that half, so neither needs an exception any more.
      # A visibility verb too (RFC 0038): it decides whether the registry list
      # carries `upstream`/`upstreams`, never a `403`. Asserted against the
      # list in `crates/web/tests/registry_installable.rs`.
      upstreams:read) continue ;;
      # Refused only when upstream's index lists the name (RFC 0039 §4.5), and
      # this suite's devfile upstream does not exist: the denied arm gets the
      # `503` a cold index is by design (§11 decision 11), never a `403`.
      # Covered on the wire in `tests/heavy/devfile.sh` L5–L6 against the real
      # registry.devfile.io, through the real `batlehub publish`: the `403`
      # naming the claim, the `503` with upstream down, the holder's publish.
      devfile:stack:claim) continue ;;
      # The same shape (RFC 0058 §5.7): asked only on a hybrid registry whose
      # Hub has the name, and this suite's huggingface phase is local. Covered
      # on the wire in `tests/heavy/huggingface.sh` case 18, through the real
      # `huggingface_hub` against the mock Hub: the `403` naming the claim, the
      # one `info` read, and the holder's creation.
      huggingface:repo:claim) continue ;;
      # Every other verb falls through to the coverage check below, which is the
      # point: a verb added tomorrow is not in this list, so it is required to
      # have been exercised.
      *) ;;
    esac
    if [[ -z "${AUTHZ_VERB_SEEN[$verb]:-}" ]]; then
      missing+=("$verb")
    fi
  done

  if [[ ${#missing[@]} -gt 0 ]]; then
    heavy_fail "the vocabulary is not covered — ${#missing[@]} verb(s) exercised by nothing \
in this run: ${missing[*]}. Either add the pair, or add it to the exception list above with \
the reason."
  fi
  heavy_log "vocabulary covered: ${#all[@]} verbs in the enum, less the deliberate exceptions"
  return 0
}

# ── cargo — the pull boundary, hermetically ──────────────────────────────────
#
# What makes this phase possible at all is a server change, and it is worth
# recording why. Cargo sends a credential on a **read** only when the sparse
# index's `config.json` says `"auth-required": true` — the registry index
# reference defines the field as marking "a private registry that requires all
# operations to be authenticated including API requests, crate downloads and
# sparse index updates". This server emitted `dl` and `api` and nothing else, so
# the token went out on `cargo publish` and on nothing else: a reader and a
# denied caller were equally anonymous on a fetch, and a pair asserted against
# that would have been green on both arms for the same wrong reason.
#
# `cargo_registry_config` now derives the field from whether an anonymous caller
# can read the registry, and this suite's cargo registry grants `anonymous`
# nothing — so it is advertised as private and cargo authenticates. The second
# half of the same change is in `extractors.rs`: cargo's header is the bare
# token with no scheme, and the normalisation that turns it into a `Bearer` was
# scoped to `/api/v1/crates`, which is neither the index nor the download.
#
# So this phase is also the regression test for both halves. Drop either and the
# reader's arm fails exactly like the denied one.

AUTHZ_CARGO_CRATE="authz-probe"
AUTHZ_CARGO_VERSION="1.0.0"

# authz_cargo_home <dir> <token> — a CARGO_HOME whose credential for the
# `authz` registry is <token>. Its own home per identity: the index cache and
# the registry cache live there, so a fresh one is a client that has never seen
# this registry.
authz_cargo_home() {
  local home="$1" token="$2"
  mkdir -p "$home"
  cat >"$home/config.toml" <<EOF
[registries.authz]
index = "sparse+$HEAVY_TAP_BASE/proxy/$CARGO_R/registry/"
credential-provider = ["cargo:token"]
EOF
  cat >"$home/credentials.toml" <<EOF
[registries.authz]
token = "$token"
EOF
  chmod 600 "$home/credentials.toml"
  return $?
}

# ── RFC 0040 §6.P case 11: an owner yanks through the generic endpoint ──────
#
# The owner arm of §6.4, against cargo itself. Three callers, none holding
# `releases:yank`: the owner (exit 0, and cargo then refuses the version as
# yanked), a non-owner (exit 4, the version still resolves), and the same
# non-owner, who owns nothing, asking about a crate nobody owns (exit 4:
# ownership is never vacuously true). The non-owner reads the registry
# (`authz-cargo-peer`): one who cannot see it gets 5 from the CLI before any
# request. Ordered so the non-owner runs before the owner yanks.
#
# The yanked check resolves from scratch rather than `cargo update --precise`:
# current cargo lets `--precise` pick a yanked version on purpose, so that
# would succeed for the wrong reason. A fresh lockfile is what a new consumer
# gets, and cargo skips a yanked version there.
phase_cargo_owner_yank() {
  local work="$1"
  local owners="/api/v1/admin/registries/$CARGO_R/packages/$AUTHZ_CARGO_CRATE/owners"
  authz_body POST "$T_ADMIN" "$owners" -H "$HDR_JSON" \
    --data '{"principal_type":"user","principal_id":"authz-reader"}' >/dev/null
  # A bare id is scoped to the one provider that yields user ids, and listed so.
  grep -q '"static-token:authz-reader"' <<<"$(authz_body GET "$T_ADMIN" "$owners")" \
    || heavy_fail "cargo: could not make authz-reader an owner of $AUTHZ_CARGO_CRATE"

  # A resolve from scratch in the reader's consumer: what a new user gets.
  fresh_resolve() {
    rm -f "$work/consumer-allow/Cargo.lock"
    (cd "$work/consumer-allow" && CARGO_HOME="$work/home-allow" CARGO_TERM_COLOR=never \
      CARGO_NET_RETRY=1 cargo generate-lockfile)
  }

  heavy_mark "cargo-yank-nonowner"
  heavy_cli "$T_CARGO_PEER" package yank --yes "$CARGO_R/$AUTHZ_CARGO_CRATE@$AUTHZ_CARGO_VERSION"
  [[ "$HEAVY_CLI_CODE" == 4 ]] \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "a non-owner's yank exited $HEAVY_CLI_CODE, expected 4"; }
  heavy_wire_re_after "cargo-yank-nonowner" "POST [^ ]*/registries/$CARGO_R/bulk-yank -> 403" \
    "the non-owner's yank was not refused by the server"
  fresh_resolve >"$work/resolve-before.log" 2>&1 \
    || { cat "$work/resolve-before.log" >&2; heavy_fail "the version stopped resolving after a refused yank"; }

  heavy_mark "cargo-yank-owner"
  heavy_cli "$T_READER" package yank --yes "$CARGO_R/$AUTHZ_CARGO_CRATE@$AUTHZ_CARGO_VERSION"
  [[ "$HEAVY_CLI_CODE" == 0 ]] \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "the owner's yank exited $HEAVY_CLI_CODE, expected 0 — the owner arm of §6.4 refused an owner"; }
  heavy_wire_re_after "cargo-yank-owner" "POST [^ ]*/registries/$CARGO_R/bulk-yank -> 200" \
    "the owner's yank did not succeed on the wire"
  if fresh_resolve >"$work/resolve-after.log" 2>&1; then
    heavy_fail "cargo still resolved $AUTHZ_CARGO_CRATE $AUTHZ_CARGO_VERSION after its owner yanked it"
  fi
  heavy_client_must_say "$work/resolve-after.log" "yanked" \
    "cargo failed after the yank, but not on the version being yanked"

  # A crate nobody owns: published by the administrator, its one owner removed.
  local orphan="authz-orphan" seed="$work/orphan"
  mkdir -p "$seed/src" "$seed/.cargo"
  sed "s/^name = .*/name = \"$orphan\"/" "$work/seed/Cargo.toml" >"$seed/Cargo.toml"
  echo 'pub fn probe() {}' >"$seed/src/lib.rs"
  cp "$work/home-admin/config.toml" "$seed/.cargo/config.toml"
  (cd "$seed" && CARGO_HOME="$work/home-admin" CARGO_TERM_COLOR=never \
    cargo publish --registry authz --allow-dirty --no-verify) >"$work/orphan.log" 2>&1 \
    || { tail -30 "$work/orphan.log" >&2; heavy_fail "cargo: publishing the unowned fixture failed"; }
  local who
  for who in $(authz_body GET "$T_ADMIN" "/api/v1/admin/registries/$CARGO_R/packages/$orphan/owners" \
    | python3 -c 'import json,sys;print(" ".join(o["principal_type"] + "/" + o["principal_id"] for o in json.load(sys.stdin)))'); do
    authz_body DELETE "$T_ADMIN" "/api/v1/admin/registries/$CARGO_R/packages/$orphan/owners/$who" >/dev/null
  done
  local left
  left="$(authz_body GET "$T_ADMIN" "/api/v1/admin/registries/$CARGO_R/packages/$orphan/owners")"
  grep -q '"principal_id"' <<<"$left" && { echo "$left" >&2; heavy_fail "$orphan still has an owner"; }

  heavy_mark "cargo-yank-unowned"
  heavy_cli "$T_CARGO_PEER" package yank --yes "$CARGO_R/$orphan@$AUTHZ_CARGO_VERSION"
  [[ "$HEAVY_CLI_CODE" == 4 ]] \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "a yank of an unowned crate exited $HEAVY_CLI_CODE, expected 4 — ownership was vacuously true"; }
  heavy_wire_re_after "cargo-yank-unowned" "POST [^ ]*/registries/$CARGO_R/bulk-yank -> 403" \
    "the yank of an unowned crate was not refused by the server"
  return 0
}

phase_cargo() {
  heavy_need cargo "the Rust toolchain"
  local work="$HEAVY_WORK/cargo"
  mkdir -p "$work"

  # ── The `config.json` this registry serves ────────────────────────────────
  #
  # Asserted before anything else, because every claim below rests on it and a
  # missing field would otherwise surface as an unexplained refusal three steps
  # later.
  heavy_mark "cargo-config"
  local cfg
  cfg="$(authz_body GET "$T_ADMIN" "/proxy/$CARGO_R/registry/config.json")"
  grep -q '"auth-required":true' <<<"${cfg// /}" || {
    echo "$cfg" >&2
    heavy_fail "cargo: the sparse index config.json does not declare auth-required, so cargo \
will send no credential on a read and both arms below would be anonymous"
  }
  heavy_log "config.json declares auth-required: cargo will authenticate its reads"

  # ── Seed one version, as the administrator ────────────────────────────────
  heavy_mark "cargo-seed"
  local seed="$work/seed"
  mkdir -p "$seed/src"
  cat >"$seed/Cargo.toml" <<EOF
[package]
name = "$AUTHZ_CARGO_CRATE"
version = "$AUTHZ_CARGO_VERSION"
edition = "2021"
description = "authz heavy fixture"
license = "MIT"
publish = ["authz"]
EOF
  echo 'pub fn probe() {}' >"$seed/src/lib.rs"
  authz_cargo_home "$work/home-admin" "$T_ADMIN"
  cp "$work/home-admin/config.toml" "$seed/.cargo-config.toml"
  mkdir -p "$seed/.cargo" && cp "$work/home-admin/config.toml" "$seed/.cargo/config.toml"
  (cd "$seed" && CARGO_HOME="$work/home-admin" CARGO_TERM_COLOR=never \
    cargo publish --registry authz --allow-dirty --no-verify) >"$work/seed.log" 2>&1 \
    || { tail -30 "$work/seed.log" >&2; heavy_fail "cargo: seeding the fixture failed — \
the administrator cannot publish, so nothing below means anything"; }

  # ── The pair ──────────────────────────────────────────────────────────────
  cargo_arm() {  # <suffix> <token>
    local suffix="$1" token="$2"
    local dir="$work/consumer-$suffix" home="$work/home-$suffix"
    rm -rf "$dir" "$home"
    mkdir -p "$dir/src" "$dir/.cargo"
    authz_cargo_home "$home" "$token"
    cp "$home/config.toml" "$dir/.cargo/config.toml"
    cat >"$dir/Cargo.toml" <<EOF
[package]
name = "authz-consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
$AUTHZ_CARGO_CRATE = { version = "$AUTHZ_CARGO_VERSION", registry = "authz" }
EOF
    echo 'fn main() {}' >"$dir/src/main.rs"
    (cd "$dir" && CARGO_HOME="$home" CARGO_TERM_COLOR=never CARGO_NET_RETRY=1 \
      cargo fetch)
    return $?
  }

  heavy_mark "cargo-deny"
  heavy_log "cargo fetch as the caller holding no read verb — must fail"
  set +e
  cargo_arm deny "$T_DENIED" >"$work/deny.log" 2>&1
  local rc=$?
  set -e
  [[ $rc -ne 0 ]] || { tail -40 "$work/deny.log" >&2; heavy_fail \
    "cargo: fetch SUCCEEDED for a caller holding no read verb"; }
  heavy_log "cargo said:"
  heavy_client_said "$work/deny.log" '403|forbidden|denied|unauthor|failed to' 3
  # The refusal must be cargo's *own* request being refused, not a missing
  # index: if the token never reached the server the index read would 403 too,
  # and the two look alike in the client's output but not on the wire.
  heavy_wire_re_after "cargo-deny" \
    "GET /proxy/$CARGO_R/registry/[^ ]* -> 40[13]" \
    "cargo never met a refusal on the sparse index — the denied arm failed before it asked"

  heavy_mark "cargo-allow"
  heavy_log "cargo fetch as the reader — must succeed"
  cargo_arm allow "$T_READER" >"$work/allow.log" 2>&1 \
    || { tail -40 "$work/allow.log" >&2; heavy_fail \
      "cargo: fetch failed for the reader — the positive control (§13.17). If the index \
answered but the download did not, the bare-token normalisation is not reaching \
/proxy/<reg>/<crate>/<version>/download"; }
  heavy_wire_re_after "cargo-allow" \
    "GET /proxy/$CARGO_R/$AUTHZ_CARGO_CRATE/$AUTHZ_CARGO_VERSION/download -> 200" \
    "the reader's fetch never pulled the crate itself"

  phase_cargo_owner_yank "$work"

  AUTHZ_KIND_SEEN["cargo"]=1
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 5))
  heavy_log "AUTHZ-CARGO-OK (auth-required advertised, one refusal and one fetch; the owner arm of §6.4)"
}

# ── Maven — the pull boundary, hermetically ──────────────────────────────────
#
# The first client phase for a kind that `reads` also covers, and it is worth
# saying why both exist: `reads` asks whether the *route* refuses, over curl;
# this asks whether **Maven** is stopped, which is a different claim (RFC 0009
# §5.2) and the one an operator cares about. It needs no upstream — `maven` has
# a local mode, so the fixture is deployed by the run and read back by it.
#
# ── The trap this phase is built around ─────────────────────────────────────
#
# Maven fetches its own **plugins** through the same mirror as the dependency.
# A denied caller therefore fails at `dependency:get` — but on resolving the
# plugin, not the artifact, and the run would record a refusal that proves
# nothing about the boundary under test. `maven.sh` solved this once already:
# warm a local repository with the plugins as a caller who may read them, then
# give each arm a copy of it with the artifact under test removed. Both arms
# then differ in exactly one thing, which is the point of a pair.
#
# `<mirrorOf>*</mirrorOf>` and a `<server>` whose `<id>` matches the mirror's:
# that is how Maven decides to send credentials at all, and unlike cargo it
# sends them unconditionally rather than waiting to be told the registry wants
# them.

AUTHZ_MVN_GROUP="com.authzheavy"
AUTHZ_MVN_ARTIFACT="probe"
AUTHZ_MVN_VERSION="1.0.0"

# The two Maven plugins this phase drives, fully qualified and pinned.
#
# Spelled out rather than as the `deploy:` / `dependency:` prefixes Maven
# accepts, because a prefix is resolved through `org/apache/maven/plugins/
# maven-metadata.xml` — a lookup that goes to whatever the settings mirror at,
# i.e. the registry under test, which holds nothing and answers `404`. The
# prefix form also picks whatever version that metadata calls latest, so the
# warmed repository and the arms could disagree about which plugin to use from
# one week to the next. Qualified and pinned, no metadata is consulted and both
# arms run the same code as the warm.
AUTHZ_MVN_DEPLOY_PLUGIN="org.apache.maven.plugins:maven-deploy-plugin:3.1.4"
AUTHZ_MVN_DEPENDENCY_PLUGIN="org.apache.maven.plugins:maven-dependency-plugin:3.7.0"

# authz_mvn_settings <file> <login> <token> — a settings.xml for one identity.
# The warm-only settings: the same mirror *id* as the measured arms, pointing at
# Maven Central instead of the proxy, and **no `<servers>` entry**.
#
# Maven downloads its own plugins before it can run a goal, and the registry
# under test is `mode = "local"` and holds one fixture — by design, see the
# block above `[[registries]] type = "maven"` in `config.authz.toml`: an empty
# local registry is what makes the boundary observable, and pointing it at an
# upstream would turn the denied arm's refusal into an upstream error that reads
# as a pass. So the plugins cannot come through the mirror, and asking for them
# there resolves nothing at all: `mirrorOf = *` sent every plugin request to a
# registry that holds none, and the phase died on `No plugin found for prefix
# 'dependency'` before it had measured anything.
#
# Two details are load-bearing:
#
#   - **the same `<id>`**, because Maven records the repository an artifact came
#     from in `_remote.repositories` and re-resolves it when a later build sees
#     it under a different id. Warmed as `central` and read back as `authz`,
#     every plugin would be fetched again — from the proxy, which has none.
#   - **no `<servers>` entry**, because this phase sets
#     `aether.connector.http.preemptiveAuth=true`; with a credential attached to
#     the id `authz`, Maven would send the BatleHub token to Maven Central on the
#     first request.
#
# What is measured is unchanged: both arms still read the *fixture* through the
# proxy, with their own token, and Maven's own plugins are Maven's business.
authz_mvn_settings_warm() {
  local file="$1"
  cat >"$file" <<EOF
<settings>
  <mirrors>
    <mirror>
      <id>authz</id>
      <mirrorOf>*</mirrorOf>
      <url>https://repo1.maven.org/maven2</url>
    </mirror>
  </mirrors>
</settings>
EOF
  return $?
}

authz_mvn_settings() {
  local file="$1" login="$2" token="$3"
  cat >"$file" <<EOF
<settings>
  <mirrors>
    <mirror>
      <id>authz</id>
      <mirrorOf>*</mirrorOf>
      <url>$HEAVY_TAP_BASE/proxy/$MVN_R/maven2</url>
    </mirror>
  </mirrors>
  <servers>
    <server>
      <id>authz</id>
      <username>$login</username>
      <password>$token</password>
    </server>
  </servers>
</settings>
EOF
  return $?
}

# authz_mvn_warm <work> <warm-settings> — Maven's own plugins into <work>/warm,
# from Central or from the cache a previous run left. Shared by `maven` and
# `orgs`; the reasons are in the comments inside.
authz_mvn_warm() {
  local work="$1" s_warm="$2"
  local mvn=("${HEAVY_RUNNER[@]}" mvn -Daether.connector.http.preemptiveAuth=true
    -Daether.transport.http.preemptiveAuth=true)
  heavy_mark "mvn-warm"
  local warm_cache="$HEAVY_CACHE/mvn-warm-${AUTHZ_MVN_DEPENDENCY_PLUGIN##*:}-${AUTHZ_MVN_DEPLOY_PLUGIN##*:}"
  if [[ -d "$warm_cache" ]]; then
    heavy_log "Reusing the warmed plugin repository ($warm_cache) — Central is not touched"
    cp -r "$warm_cache" "$work/warm"
  else
    heavy_log "Warming the deploy and dependency plugins (from Central, under the arms' repository id)"
    # One command warms both: running the dependency plugin fetches *it*, and
    # what it is asked to get is the deploy plugin. `get` rather than
    # `resolve-plugins`, which is a project goal and dies with "Goal requires a
    # project to execute but there is no POM in this directory" — there is no
    # project here and there should not be one.
    #
    # Three attempts: a `429` is a burst, not a verdict, and the alternative to
    # waiting is a red run that says nothing about the boundary under test.
    # Its own loop rather than `heavy_retry`: a rate limit wants a longer wait
    # than that helper's 10s/20s, and each attempt has to start from a deleted
    # repository (below) rather than from the last one's leavings.
    local attempt
    for attempt in 1 2 3; do
      (cd "$work" && "${mvn[@]}" -B -s "$s_warm" -Dmaven.repo.local="$work/warm" \
        "$AUTHZ_MVN_DEPENDENCY_PLUGIN:get" -Dartifact="$AUTHZ_MVN_DEPLOY_PLUGIN:jar") \
        >"$work/warm.log" 2>&1 && break
      if [[ $attempt -eq 3 ]]; then
        tail -30 "$work/warm.log" >&2
        heavy_fail "maven: could not warm Maven's own plugins from Central after 3 attempts \
(a 429 in the log above is Central rate-limiting this source IP, not a fault in this server; \
the warmed repository is cached at $warm_cache, so a run that got through once does not ask again)"
      fi
      heavy_log "Central refused the warm (attempt $attempt/3); retrying in $((attempt * 20))s"
      sleep $((attempt * 20))
      # A partial download leaves resolution markers that Maven honours for the
      # rest of the day, so the next attempt starts from nothing.
      rm -rf "$work/warm"
    done
    # Captured before the seed below deploys the fixture into this tree, so the
    # cache holds plugins and nothing this suite publishes.
    local warm_tmp="$warm_cache.tmp"
    rm -rf "$warm_tmp"
    cp -r "$work/warm" "$warm_tmp"
    rm -rf "${warm_tmp:?}/${AUTHZ_MVN_GROUP//.//}"
    mv "$warm_tmp" "$warm_cache"
  fi
  return 0
}

phase_maven() {
  heavy_runner_for mvn maven@3.9.16 java@temurin-21.0.11+10.0.LTS
  # Preemptive authentication, or this phase measures nothing it means to.
  # Maven sends a credential only after a `401` challenge, and this server
  # answers an ungranted read with `403` — no challenge, so the token in
  # `settings.xml` is never sent and *every* arm is anonymous: the warm step
  # fails outright (the plugins are ungranted to nobody), and the denied arm
  # would be refused for carrying no identity rather than for holding no verb,
  # which is the failure mode `authz-heavy-client-credentials` exists to catch.
  # Both spellings: `aether.connector.http.*` is Resolver 1.9 (Maven 3.9), and
  # Resolver 2 (Maven 3.10+) renamed it `aether.transport.http.*` and silently
  # ignores the old key. `heavy_runner_for` prefers a `mvn` already on PATH,
  # and the GitHub image started shipping 3.10.0 on some runners in 2026-10.
  # With only the old key, every arm went anonymous and the reader got a 403.
  local mvn=("${HEAVY_RUNNER[@]}" mvn -Daether.connector.http.preemptiveAuth=true
    -Daether.transport.http.preemptiveAuth=true)
  local work="$HEAVY_WORK/mvn"
  mkdir -p "$work"

  local s_admin="$work/settings-admin.xml"
  local s_reader="$work/settings-reader.xml"
  local s_denied="$work/settings-denied.xml"
  local s_warm="$work/settings-warm.xml"
  authz_mvn_settings "$s_admin" ci-admin "$T_ADMIN"
  authz_mvn_settings "$s_reader" authz-reader "$T_READER"
  authz_mvn_settings "$s_denied" authz-denied "$T_DENIED"
  authz_mvn_settings_warm "$s_warm"

  # ── Warm Maven's own plugins, off the boundary ────────────────────────────
  #
  # From Central under the mirror id the arms use — see
  # `authz_mvn_settings_warm` for why both halves of that matter.
  #
  # **Kept between runs.** Central rate-limits by source IP and answers `429`
  # when it has had enough; a hosted runner's IP is shared with every other
  # project on it, so a warm step that re-downloads the same two plugins on
  # every run is one burst away from a red build that has nothing to do with
  # this server (observed 2026-09-17: *"maven-dependency-plugin:pom:3.7.0
  # (absent) … status code: 429"*). The cached tree is the plugins only — it is
  # captured before the fixture is seeded into it — and it is keyed by the
  # plugin coordinates, so bumping either version fetches afresh rather than
  # reusing a tree that no longer matches.
  #
  # It survives the run that made it for the same reason the warm settings use
  # the arms' repository id: Maven records the id it resolved from in
  # `_remote.repositories` and re-resolves anything a later build asks for under
  # a different one. The registry *name* carries the run id and changes every
  # run; the mirror id is `authz` in every settings file here, so a tree warmed
  # by one run is accepted by the next.
  authz_mvn_warm "$work" "$s_warm"

  # ── Seed one version, as the administrator ────────────────────────────────
  heavy_mark "mvn-seed"
  echo "authz heavy fixture" >"$work/payload.txt"
  (cd "$work" && "${HEAVY_RUNNER[@]}" jar cf probe.jar payload.txt 2>/dev/null) \
    || (cd "$work" && zip -q probe.jar payload.txt) \
    || heavy_fail "maven: neither jar nor zip could build a fixture jar"
  (cd "$work" && "${mvn[@]}" -B -s "$s_admin" -Dmaven.repo.local="$work/warm" \
    "$AUTHZ_MVN_DEPLOY_PLUGIN:deploy-file" -DrepositoryId=authz \
    -Durl="$HEAVY_TAP_BASE/proxy/$MVN_R/maven2" \
    -Dfile="$work/probe.jar" -DgroupId="$AUTHZ_MVN_GROUP" -DartifactId="$AUTHZ_MVN_ARTIFACT" \
    -Dversion="$AUTHZ_MVN_VERSION" -Dpackaging=jar -DgeneratePom=true) \
    >"$work/seed.log" 2>&1 \
    || { tail -30 "$work/seed.log" >&2; heavy_fail "maven: seeding the fixture failed — \
the administrator cannot publish, so nothing below means anything"; }

  # ── The pair ──────────────────────────────────────────────────────────────
  #
  # A fresh local repository per arm, copied from the warmed one with the
  # fixture removed: the plugins are present for both callers and the artifact
  # for neither, so the only thing that differs is the credential.
  local group_path="${AUTHZ_MVN_GROUP//.//}"
  mvn_arm() {  # <suffix> <settings>
    local suffix="$1" settings="$2"
    local repo="$work/repo-$suffix"
    rm -rf "$repo"
    cp -r "$work/warm" "$repo"
    rm -rf "${repo:?}/$group_path"
    (cd "$work" && "${mvn[@]}" -B -s "$settings" -Dmaven.repo.local="$repo" \
      "$AUTHZ_MVN_DEPENDENCY_PLUGIN:get" \
      -Dartifact="$AUTHZ_MVN_GROUP:$AUTHZ_MVN_ARTIFACT:$AUTHZ_MVN_VERSION")
    return $?
  }

  heavy_mark "mvn-deny"
  heavy_log "dependency:get as the caller holding no read verb — must fail"
  set +e
  mvn_arm deny "$s_denied" >"$work/deny.log" 2>&1
  local rc=$?
  set -e
  [[ $rc -ne 0 ]] || { tail -40 "$work/deny.log" >&2; heavy_fail \
    "maven: dependency:get SUCCEEDED for a caller holding no read verb"; }
  heavy_log "maven said:"
  heavy_client_said "$work/deny.log" '403|forbidden|denied|failed to (read|resolve|transfer)' 3
  # The refusal must be about the artifact. If Maven never asked for the jar,
  # the arm failed on something else — a plugin, a network hiccup — and the
  # warming above is what is supposed to have ruled that out.
  heavy_wire_re_after "mvn-deny" \
    "GET /proxy/$MVN_R/maven2/$group_path/$AUTHZ_MVN_ARTIFACT/[^ ]* -> 40[13]" \
    "maven never met a refusal on the fixture's own path — the denied arm failed for \
some other reason, which is exactly what the warmed repository exists to prevent"

  heavy_mark "mvn-allow"
  heavy_log "dependency:get as the reader — must succeed"
  mvn_arm allow "$s_reader" >"$work/allow.log" 2>&1 \
    || { tail -40 "$work/allow.log" >&2; heavy_fail \
      "maven: dependency:get failed for the reader — the positive control (§13.17)"; }
  [[ -f "$work/repo-allow/$group_path/$AUTHZ_MVN_ARTIFACT/$AUTHZ_MVN_VERSION/$AUTHZ_MVN_ARTIFACT-$AUTHZ_MVN_VERSION.jar" ]] \
    || heavy_fail "maven: the reader's build reported success but the jar is not in its repository"

  AUTHZ_KIND_SEEN["maven"]=1
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 2))
  heavy_log "AUTHZ-MAVEN-OK (the fixture was deployed, refused once and fetched once)"
}

# ── The live targets: the client boundary on the kinds with no local mode ────
#
# Everything above this line is hermetic: local registries, nothing published
# but what the run publishes, no upstream reached. These targets are the
# exception, and the exception is named rather than hidden, because it is the
# property that decides where they run — **nightly, not per-PR**, alongside the
# heavy client matrix, for the same reason: what they drive is not all in this
# repository.
#
# ── Why they cannot be hermetic ─────────────────────────────────────────────
#
# `reads` measures the **route** boundary on every kind, and it can do that
# against a registry that holds nothing, because a refusal is decided before
# anything is fetched. The **client** boundary is a different claim and it needs
# both arms: the denied caller must be stopped, and the identical request must
# *work* for the reader — §13.17's positive control, without which a client
# refused for an unrelated reason reads as a correct denial. The positive arm
# can only succeed if the artifact exists, and a forge, a Node distribution, a
# JDK broker and a file tree have nothing to publish *into*. So: a real upstream.
#
# ── What each phase asserts ─────────────────────────────────────────────────
#
# The same pair, nine times over: the real client, carrying a real credential,
# refused when that credential holds no read verb and working when it does.
# What differs is only how each client is *told* the credential, and that is
# the part worth reading — three of these four mechanisms are not what this
# project's setup snippets said they were before the phases were written.

AUTHZ_LIVE_KINDS=(goproxy nodedist godist mise-java sdkman github forgejo gitlab generic deb rpm pacman rustup
                  mise-versions mise-auto-wire git huggingface)

LIVE_GO="live-go-$HEAVY_RUN"
LIVE_NODEDIST="live-nodedist-$HEAVY_RUN"
LIVE_GODIST="live-godist-$HEAVY_RUN"
LIVE_MISE_JAVA="live-mise-java-$HEAVY_RUN"
# A Temurin JRE (52 MB, github.com → release-assets.githubusercontent.com),
# mise's own key for its row.
LIVE_MISE_JAVA_JRE="${HEAVY_AUTHZ_MISE_JAVA_JRE:-temurin-jre-21.0.6+7.0.LTS}"
LIVE_SDKMAN="live-sdkman-$HEAVY_RUN"
LIVE_GH="live-github-$HEAVY_RUN"
LIVE_FJ="live-forgejo-$HEAVY_RUN"
LIVE_GL="live-gitlab-$HEAVY_RUN"
LIVE_GENERIC="live-generic-$HEAVY_RUN"
LIVE_DEB="live-deb-$HEAVY_RUN"
LIVE_RPM="live-rpm-$HEAVY_RUN"
LIVE_PACMAN="live-pacman-$HEAVY_RUN"
LIVE_RUSTUP="live-rustup-$HEAVY_RUN"
LIVE_MV="live-mise-versions-$HEAVY_RUN"
LIVE_GIT="live-git-$HEAVY_RUN"
LIVE_HF="live-hf-$HEAVY_RUN"

# Pins, one per client the live targets resolve for themselves.
LIVE_GO_MODULE="${HEAVY_AUTHZ_GO_MODULE:-rsc.io/quote}"
LIVE_GO_VERSION="${HEAVY_AUTHZ_GO_VERSION:-v1.5.2}"
LIVE_NVM_VERSION="${HEAVY_AUTHZ_NVM:-0.40.3}"
LIVE_NODE_VERSION="${HEAVY_AUTHZ_NODE:-22.11.0}"
LIVE_GODIST_GO="${HEAVY_AUTHZ_GODIST_GO:-1.25.4}"
LIVE_SDKMAN_CLI="${HEAVY_AUTHZ_SDKMAN_CLI:-5.23.0}"
LIVE_HELM_VERSION="${HEAVY_AUTHZ_HELM:-3.16.4}"
LIVE_APT_SUITE="${HEAVY_AUTHZ_APT_SUITE:-noble}"
LIVE_APT_PACKAGE="${HEAVY_AUTHZ_APT_PACKAGE:-hello}"
LIVE_APT_KEYRING="${HEAVY_AUTHZ_APT_KEYRING:-/usr/share/keyrings/ubuntu-archive-keyring.gpg}"
LIVE_RPM_IMAGE="${HEAVY_AUTHZ_RPM_IMAGE:-quay.io/almalinuxorg/almalinux:9}"
# `pv`, not `htop`, for the reason `closed_world.sh` gives at its DNF_PACKAGE:
# only this repository is enabled, and EPEL's htop needs libnl/libhwloc from
# AlmaLinux's own BaseOS — "nothing provides libnl-3.so.200", a short repository
# set and not a refusal. pv needs libc and nothing else.
LIVE_RPM_PACKAGE="${HEAVY_AUTHZ_RPM_PACKAGE:-pv}"
LIVE_MISE_TOOL="${HEAVY_AUTHZ_MISE_TOOL:-cli/cli}"
LIVE_MISE_VERSION="${HEAVY_AUTHZ_MISE_VERSION:-2.60.0}"
LIVE_FORGEJO_TOOL="${HEAVY_AUTHZ_FORGEJO_TOOL:-forgejo/forgejo}"
LIVE_FORGEJO_VERSION="${HEAVY_AUTHZ_FORGEJO_VERSION:-16.0.4}"
LIVE_GITLAB_TOOL="${HEAVY_AUTHZ_GITLAB_TOOL:-gitlab-org/cli}"
LIVE_GITLAB_VERSION="${HEAVY_AUTHZ_GITLAB_VERSION:-1.117.0}"
LIVE_PACMAN_IMAGE="${HEAVY_AUTHZ_PACMAN_IMAGE:-ghcr.io/archlinux/archlinux:base}"
LIVE_PACMAN_PACKAGE="${HEAVY_AUTHZ_PACMAN_PACKAGE:-jq}"
LIVE_RUSTUP_TOOLCHAIN="${HEAVY_AUTHZ_RUSTUP_TOOLCHAIN:-stable}"
# A small repository, cloned whole; `live:git`'s namespace arm is refused the
# other one in `repos` before anything is fetched.
LIVE_GIT_REPO="${HEAVY_AUTHZ_GIT_REPO:-asdf-vm/asdf-nodejs}"
LIVE_GIT_OTHER="rbenv/ruby-build"
LIVE_HF_HUB="${HEAVY_AUTHZ_HF_HUB:-2.7.0}"
LIVE_HF_REPO="${HEAVY_AUTHZ_HF_REPO:-hf-internal-testing/tiny-random-bert}"

# authz_live_cred <login> <token> — the `login:token@` a URL carries.
#
# **The token goes in the password field**, which is what
# `adapters/src/auth/token.rs` reads out of a `Basic` header; the login is
# ignored by the server and is there because a URL with a password and no user
# is not a URL. This is the same thing `withCredentials` writes into the console's
# setup snippets, so a phase using it is exercising the documented shape.
authz_live_cred() { printf '%s:%s' "$1" "$2"; return $?; }

# authz_live_netrc <home> <token> — a `~/.netrc` under <home> for the tap host.
#
# `.netrc` matches by **hostname only** — it has no notion of a port — so one
# stanza for `127.0.0.1` covers the tap whatever port it is on. Mode 0600
# because several clients refuse to read a world-readable one.
authz_live_netrc() {
  local home="$1" login="$2" token="$3"
  mkdir -p "$home"
  printf 'machine 127.0.0.1\nlogin %s\npassword %s\n' "$login" "$token" > "$home/.netrc"
  chmod 600 "$home/.netrc"
  return $?
}

# authz_live_pair <kind> <label> <runner> — the pair, for one kind.
#
# `<runner> <suffix> <login> <token>` is called twice: once with the identity
# that holds no read verb, which must fail, and once with the reader, which must
# not. The negative arm quotes what the client said, because "it exited 1" and
# "it was refused" are not the same sentence and only one of them is evidence.
authz_live_pair() {
  local kind="$1" label="$2" runner="$3" rc=0
  AUTHZ_KIND_SEEN["$kind"]=1

  heavy_mark "live-$kind-deny"
  heavy_log "$label — as the caller holding no read verb; must fail"
  set +e
  "$runner" deny "authz-denied" "$T_DENIED" >"$HEAVY_WORK/live-$kind-deny.log" 2>&1
  rc=$?
  set -e
  if [[ $rc -eq 0 ]]; then
    tail -40 "$HEAVY_WORK/live-$kind-deny.log" >&2
    heavy_fail "$kind: the client SUCCEEDED for a caller holding no read verb — \
the pull boundary is not enforced for this kind, or the credential never reached the server"
  fi
  heavy_log "$kind said:"
  heavy_client_said "$HEAVY_WORK/live-$kind-deny.log" '403|denied|forbidden|unauthor|not found' 3

  heavy_mark "live-$kind-allow"
  heavy_log "$label — as the reader; must succeed"
  "$runner" allow "authz-reader" "$T_READER" >"$HEAVY_WORK/live-$kind-allow.log" 2>&1 \
    || { tail -40 "$HEAVY_WORK/live-$kind-allow.log" >&2; heavy_fail \
      "$kind: the client failed for the reader — this is the positive control, and without it \
the refusal above proves nothing (§13.17)"; }

  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 2))
  heavy_log "LIVE-$(echo "$kind" | tr '[:lower:]' '[:upper:]')-OK"
  return 0
}

# ── goproxy — credentials in the GOPROXY URL ────────────────────────────────
#
# Userinfo in `GOPROXY` is what the console's own snippet writes
# (`withCredentials(registryUrl)`). The Go tool sends it over HTTPS only, so
# this target runs behind the TLS tap (see the top of the file) and trusts its
# certificate through `SSL_CERT_FILE`.
live_run_goproxy() {
  local suffix="$1" login="$2" token="$3"
  local dir="$HEAVY_WORK/live-go-$suffix" cache="$HEAVY_WORK/live-go-cache-$suffix"
  mkdir -p "$dir" "$cache"
  cat >"$dir/go.mod" <<EOF
module authzlive

go 1.21

require $LIVE_GO_MODULE $LIVE_GO_VERSION
EOF
  (cd "$dir" && env \
    GOPROXY="https://$(authz_live_cred "$login" "$token")@$HEAVY_TAP_HOST:$HEAVY_TAP_PORT/proxy/$LIVE_GO" \
    SSL_CERT_FILE="$HEAVY_AUTHZ_CERT" \
    GOFLAGS="-mod=mod -modcacherw" GOTOOLCHAIN=local GOSUMDB=off GONOSUMCHECK=1 \
    GOMODCACHE="$cache/mod" GOCACHE="$cache/build" GOPATH="$cache/gopath" \
    go mod download "$LIVE_GO_MODULE")
  return $?
}

# ── nodedist — NVM_AUTH_HEADER, and why not `.netrc` ────────────────────────
#
# nvm downloads with `curl -q --fail`. `-q` disables `~/.curlrc`, and curl has
# never read `~/.netrc` unless asked with `-n`, so **neither file reaches this
# client** — measured, against a local server that demands Basic. What nvm does
# have is `NVM_AUTH_HEADER`, which it turns into `--header "Authorization: …"`,
# and that is the mechanism this phase uses. The console's `nodedist` snippet
# said `.netrc`; it is wrong, and `docs/registries/` now says so.
#
# `Bearer`, as the snippet writes it, and not `Basic`: nvm passes the value
# through `nvm_sanitize_auth_header`, which deletes everything outside
# `[a-zA-Z0-9:;_. -]` — base64's `+`, `/` and `=` padding included — so a
# `Basic` credential reached the server undecodable and the reader was refused.
live_run_nodedist() {
  local suffix="$1" token="$3"
  local dir="$HEAVY_WORK/live-nvm-$suffix" src sh
  src="$(heavy_cached_dir "nvm-$LIVE_NVM_VERSION" \
    "https://github.com/nvm-sh/nvm/archive/refs/tags/v$LIVE_NVM_VERSION.tar.gz")"
  sh="$src/nvm-$LIVE_NVM_VERSION/nvm.sh"
  [[ -f "$sh" ]] || heavy_fail "nodedist: nvm.sh not found under $src"
  mkdir -p "$dir"
  NVM_DIR="$dir" \
  NVM_NODEJS_ORG_MIRROR="$HEAVY_TAP_BASE/proxy/$LIVE_NODEDIST/nodedist" \
  NVM_AUTH_HEADER="Bearer $token" \
    bash -c '
      set -o pipefail
      export NVM_DIR NVM_NODEJS_ORG_MIRROR NVM_AUTH_HEADER
      # shellcheck disable=SC1090
      source "$1"
      nvm install "$2"
    ' _ "$sh" "$LIVE_NODE_VERSION"
  return $?
}

# ── mise-java — mise, and `~/.netrc` ────────────────────────────────────────
#
# The forges' mechanism once more: mise sends the netrc stanza on every URL a
# rule rewrote, the metadata document and the archive alike. Two rules, the
# metadata host and the one vendor prefix the JRE lives under, so the denied
# arm is refused at the document and cannot fail anywhere else (RFC 0048 §7.2).
live_run_mise_java() {
  local suffix="$1" login="$2" token="$3"
  local root="$HEAVY_WORK/live-mise-java-$suffix"
  local jvm="$HEAVY_TAP_BASE/proxy/$LIVE_MISE_JAVA/mise-java"
  mkdir -p "$root"/{data,cache,config,state,home}
  authz_live_netrc "$root/home" "$login" "$token"
  cat >"$root/config/config.toml" <<EOF
[settings.url_replacements]
"regex:^https://mise-java\\\\.jdx\\\\.dev/(.+)" = "$jvm/\$1"
"regex:^https://github\\\\.com/adoptium/(.+)" = "$jvm/dl/github.com/adoptium/\$1"
EOF
  HOME="$root/home" \
  MISE_DATA_DIR="$root/data" MISE_CACHE_DIR="$root/cache" \
  MISE_CONFIG_DIR="$root/config" MISE_STATE_DIR="$root/state" MISE_YES=1 \
    "${HEAVY_RUNNER[@]}" mise install "java@$LIVE_MISE_JAVA_JRE"
  return $?
}

# ── godist — mise, and `~/.netrc` ───────────────────────────────────────────
#
# The forges' mechanism again: mise sends the netrc stanza on the URL the rule
# rewrote. Only `dl.google.com/go` is rewritten — the version list still comes
# from the real versions host — so the one request a refusal can stop is the
# archive's (and its `.sha256`'s) on this registry, and the denied arm cannot
# fail for any other reason than this kind's boundary (RFC 0048 §6.7).
live_run_godist() {
  local suffix="$1" login="$2" token="$3"
  local root="$HEAVY_WORK/live-godist-$suffix"
  mkdir -p "$root"/{data,cache,config,state,home}
  authz_live_netrc "$root/home" "$login" "$token"
  cat >"$root/config/config.toml" <<EOF
[settings.url_replacements]
"regex:^https://dl\\\\.google\\\\.com/go/(.+)" = "$HEAVY_TAP_BASE/proxy/$LIVE_GODIST/godist/\$1"
EOF
  # The list first: `go.repo` pointed here, so mise runs `git ls-remote` on
  # this registry (RFC 0048 Q13). git reads the same `~/.netrc`, but sends it
  # only in answer to a `401` carrying a challenge — the reason the server
  # challenges an anonymous proxy read at all.
  live_godist_ls_remote "$root" "$root/ls-remote.txt" || return 1
  grep -qx "$LIVE_GODIST_GO" "$root/ls-remote.txt" \
    || { echo "mise ls-remote go does not list $LIVE_GODIST_GO"; return 1; }
  HOME="$root/home" \
  MISE_DATA_DIR="$root/data" MISE_CACHE_DIR="$root/cache" \
  MISE_CONFIG_DIR="$root/config" MISE_STATE_DIR="$root/state" MISE_YES=1 \
    "${HEAVY_RUNNER[@]}" mise install "go@$LIVE_GODIST_GO"
  return $?
}

# live_godist_ls_remote <root> <out> — `mise ls-remote go` off the versions
# host, `go.repo` on this registry, HOME (and so `~/.netrc`) under <root>.
# `GIT_TERMINAL_PROMPT=0`: with no credential git would otherwise ask on a TTY.
# The askpass variables go too: an IDE terminal (VS Code, Che) exports its own
# `GIT_ASKPASS`, and git then waits on a dialog nobody answers until mise's
# 20 s fetch timeout — a failure, but not the one this arm is about.
live_godist_ls_remote() {
  local root="$1" out="$2"
  mkdir -p "$root"/{data,cache-ls,config,state,home}
  env -u GIT_ASKPASS -u SSH_ASKPASS \
  HOME="$root/home" GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 \
  MISE_DATA_DIR="$root/data" MISE_CACHE_DIR="$root/cache-ls" \
  MISE_CONFIG_DIR="$root/config" MISE_STATE_DIR="$root/state" MISE_YES=1 \
  MISE_USE_VERSIONS_HOST=false MISE_GO_REPO="$HEAVY_TAP_BASE/proxy/$LIVE_GODIST/godist" \
    "${HEAVY_RUNNER[@]}" mise ls-remote go >"$out"
  return $?
}

# The third caller, beside the pair: no credential at all. It must be refused
# with the challenge — a `401` and `WWW-Authenticate` on the wire — and the
# reader's list above must have been a `401` answered by the netrc stanza.
live_godist_anonymous() {
  local root="$HEAVY_WORK/live-godist-anon" rc=0
  heavy_mark live-godist-anon
  heavy_log "mise ls-remote go, no credential anywhere; must fail on the challenge"
  set +e
  live_godist_ls_remote "$root" "$root.txt" >"$HEAVY_WORK/live-godist-anon.log" 2>&1
  rc=$?
  set -e
  [[ $rc -ne 0 ]] || heavy_fail "godist: an anonymous git ls-remote listed the closed registry"
  heavy_client_said "$HEAVY_WORK/live-godist-anon.log" 'Authentication|401|terminal prompts|Username' 3
  # Asserted, not only printed: a timeout or a DNS error also exits non-zero.
  grep -qE 'terminal prompts disabled|Authentication failed|could not read Username' \
    "$HEAVY_WORK/live-godist-anon.log" || heavy_fail \
    "godist: the anonymous git ls-remote failed, but not on the credential git was asked for"
  heavy_wire_re_after live-godist-anon \
    "GET /proxy/$LIVE_GODIST/godist/info/refs[?]service=git-upload-pack -> 401" \
    "godist: the anonymous ref list was not refused with a 401 — git never offers its credential to a bare 403"
  heavy_wire_re_after live-godist-allow \
    "GET /proxy/$LIVE_GODIST/godist/info/refs[?]service=git-upload-pack -> 200" \
    "godist: the reader's git ls-remote never read the ref list"
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 1))
  heavy_log "LIVE-GODIST-ANON-OK"
  return 0
}

# ── sdkman — credentials in the two API URLs ────────────────────────────────
#
# SDKMAN calls `curl --silent --location "$url"` and offers no credential of its
# own. It does *not* pass `-q`, so a `~/.curlrc` containing `netrc` would make
# curl read `~/.netrc` — measured, and it works — but userinfo in the two API
# URLs is the direct path and needs no file at all. The console's `sdkman`
# snippet said "libcurl reads ~/.netrc without being asked"; it does not.
live_run_sdkman() {
  local suffix="$1" login="$2" token="$3"
  local dir="$HEAVY_WORK/live-sdkman-$suffix" src root cred api
  src="$(heavy_cached_dir "sdkman-cli-$LIVE_SDKMAN_CLI" \
    "https://github.com/sdkman/sdkman-cli/releases/download/$LIVE_SDKMAN_CLI/sdkman-cli-$LIVE_SDKMAN_CLI.zip" zip)"
  root="$src/sdkman-$LIVE_SDKMAN_CLI"
  [[ -f "$root/bin/sdkman-init.sh" ]] || heavy_fail "sdkman: no sdkman-init.sh under $src"
  cred="$(authz_live_cred "$login" "$token")"
  api="http://$cred@127.0.0.1:$HEAVY_TAP_PORT/proxy/$LIVE_SDKMAN/sdkman"

  mkdir -p "$dir"/{bin,src,contrib,var,tmp,etc,ext,candidates}
  cp -R "$root/bin/." "$dir/bin/"
  cp -R "$root/src/." "$dir/src/"
  cp -R "$root/contrib/." "$dir/contrib/"
  echo "linuxx64" > "$dir/var/platform"
  touch "$dir/var/delay_upgrade"
  # The candidate cache, through the proxy and with the same credential: on the
  # denied arm this is where the refusal lands, which is the point — `sdk` needs
  # this file to exist before it will run at all.
  curl -fsS "$api/candidates/all" > "$dir/var/candidates" || return 1
  [[ -s "$dir/var/candidates" ]] || return 1
  cat > "$dir/etc/config" <<'EOF'
sdkman_auto_answer=true
sdkman_auto_selfupdate=false
sdkman_selfupdate_feature=false
sdkman_insecure_ssl=false
sdkman_curl_connect_timeout=7
sdkman_curl_max_time=120
sdkman_beta_channel=false
sdkman_debug_mode=false
sdkman_colour_enable=false
sdkman_auto_env=false
sdkman_auto_complete=false
sdkman_checksum_enable=true
sdkman_healthcheck_enable=true
sdkman_native_enable=false
EOF
  local probe
  probe="$(curl -fsS "$api/candidates/default/java" || true)"
  [[ -n "$probe" ]] || return 1
  SDKMAN_DIR="$dir" SDKMAN_CANDIDATES_API="$api" SDKMAN_BROKER_API="$api/broker" \
    bash -c '
      set -o pipefail
      export SDKMAN_DIR SDKMAN_CANDIDATES_API SDKMAN_BROKER_API
      # shellcheck disable=SC1090
      source "$SDKMAN_DIR/bin/sdkman-init.sh"
      sdk install java "$1"
    ' _ "$probe"
  return $?
}

# ── The three forges — mise, and `~/.netrc` ─────────────────────────────────
#
# mise carries a `netrc` setting and it defaults to `true` (`mise settings
# --all`), so a stanza under a redirected `$HOME` is read without any further
# configuration. One runner for all three backends, because only the spec and
# the rewrite differ.
live_run_mise_forge() {
  local suffix="$1" login="$2" token="$3" backend="$4" spec="$5" version="$6" rewrite="$7"
  local root="$HEAVY_WORK/live-$backend-$suffix"
  mkdir -p "$root"/{data,cache,config,state,home}
  authz_live_netrc "$root/home" "$login" "$token"
  cat >"$root/config/config.toml" <<EOF
[settings]
github_attestations = false

[settings.url_replacements]
$rewrite
EOF
  # From $root, not the repo: the repo's mise.lock demands attestation
  # provenance this config switches off, and mise then fails after the install.
  (cd "$root" && HOME="$root/home" \
  MISE_DATA_DIR="$root/data" MISE_CACHE_DIR="$root/cache" \
  MISE_CONFIG_DIR="$root/config" MISE_STATE_DIR="$root/state" MISE_YES=1 \
    mise install "$backend:$spec@$version")
  return $?
}

live_run_github() {
  local suffix="$1" login="$2" token="$3"
  local p="$HEAVY_TAP_BASE/proxy/$LIVE_GH"
  live_run_mise_forge "$suffix" "$login" "$token" github "$LIVE_MISE_TOOL" "$LIVE_MISE_VERSION" \
    "\"regex:^https://api\\\\.github\\\\.com/repos/(.+)\" = \"$p/\$1\""
  return $?
}

live_run_forgejo() {
  local suffix="$1" login="$2" token="$3"
  local p="$HEAVY_TAP_BASE/proxy/$LIVE_FJ"
  live_run_mise_forge "$suffix" "$login" "$token" forgejo "$LIVE_FORGEJO_TOOL" "$LIVE_FORGEJO_VERSION" \
    "\"regex:^https://codeberg\\\\.org/api/v1/repos/(.+)\" = \"$p/\$1\""
  return $?
}

live_run_gitlab() {
  local suffix="$1" login="$2" token="$3"
  local p="$HEAVY_TAP_BASE/proxy/$LIVE_GL"
  live_run_mise_forge "$suffix" "$login" "$token" gitlab "$LIVE_GITLAB_TOOL" "$LIVE_GITLAB_VERSION" \
    "\"regex:^https://gitlab\\\\.com/api/v4/projects/([^/]+)/releases(.*)\" = \"$p/\$1/-/releases\$2\""
  return $?
}

# ── mise-versions — mise, and `~/.netrc` ────────────────────────────────────
#
# The forges' mechanism, one host over: mise sends a netrc stanza on any URL a
# rule rewrote (RFC 0043 §4.1). `jq` is a registry tool, so mise lists it
# through the versions host first. A refused list is not the end for mise — it
# falls back to the backend's own listing on GitHub — so the fallback's egress
# is closed here, or the denied arm would succeed by going around the instance.
# `grep` makes "exited 0 and listed nothing" a failure as well.
live_run_mise_versions() {
  local suffix="$1" login="$2" token="$3"
  local root="$HEAVY_WORK/live-mise-versions-$suffix"
  mkdir -p "$root"/{data,cache,config,state,home}
  authz_live_netrc "$root/home" "$login" "$token"
  cat >"$root/config/config.toml" <<EOF
[settings.url_replacements]
"regex:^https://mise-versions\\\\.jdx\\\\.dev/(.+)" = "$HEAVY_TAP_BASE/proxy/$LIVE_MV/mise-versions/\$1"
EOF
  HOME="$root/home" \
  MISE_DATA_DIR="$root/data" MISE_CACHE_DIR="$root/cache" \
  MISE_CONFIG_DIR="$root/config" MISE_STATE_DIR="$root/state" MISE_YES=1 \
  HTTPS_PROXY="$AUTHZ_NO_EGRESS" HTTP_PROXY="$AUTHZ_NO_EGRESS" \
  https_proxy="$AUTHZ_NO_EGRESS" http_proxy="$AUTHZ_NO_EGRESS" \
  NO_PROXY="127.0.0.1,localhost" no_proxy="127.0.0.1,localhost" \
    bash -c 'set -o pipefail; mise ls-remote jq | tee /dev/stderr | grep -qE "^1[.][0-9]"'
  return $?
}

# ── mise-auto-wire — one rule, the target registry's grants (RFC 0045) ──────
#
# Not a kind: the wire is the `mise-versions` kind's route, and this target is
# its §6.P case 5 — the wire adds no access. One rule sends api.github.com and
# github.com to `live-mise-versions`'s `_wire/`, which rewrites them onto
# `live-github` before authentication, so the reader (grants on both) installs
# and the caller holding nothing is refused, with egress closed so a fallback
# cannot go around the instance.
live_run_mise_auto_wire() {
  local suffix="$1" login="$2" token="$3"
  local root="$HEAVY_WORK/live-mise-auto-wire-$suffix"
  mkdir -p "$root"/{data,cache,config,state,home}
  authz_live_netrc "$root/home" "$login" "$token"
  cat >"$root/config/config.toml" <<EOF
[settings]
github_attestations = false

[settings.url_replacements]
"regex:^https://(api\\\\.github\\\\.com|github\\\\.com)/(.*)" = "$HEAVY_TAP_BASE/proxy/$LIVE_MV/mise-versions/_wire/\$1/\$2"
EOF
  HOME="$root/home" \
  MISE_DATA_DIR="$root/data" MISE_CACHE_DIR="$root/cache" \
  MISE_CONFIG_DIR="$root/config" MISE_STATE_DIR="$root/state" MISE_YES=1 \
  HTTPS_PROXY="$AUTHZ_NO_EGRESS" HTTP_PROXY="$AUTHZ_NO_EGRESS" \
  https_proxy="$AUTHZ_NO_EGRESS" http_proxy="$AUTHZ_NO_EGRESS" \
  NO_PROXY="127.0.0.1,localhost" no_proxy="127.0.0.1,localhost" \
    bash -c 'cd "$1" && mise install "$2"' _ "$root" "github:$LIVE_MISE_TOOL@$LIVE_MISE_VERSION"
  return $?
}

# ── generic — curl, which is this kind's whole client ───────────────────────
#
# A path proxy has no protocol for a package manager to speak, so the client is
# whatever fetches by path. `--fail` is what turns the `403` into a non-zero
# exit; without it curl writes the refusal body to the output file and reports
# success, which would make the denied arm pass for the wrong reason.
live_run_generic() {
  local suffix="$1" login="$2" token="$3"
  local out="$HEAVY_WORK/live-generic-$suffix.tar.gz"
  curl -fsS --max-time 300 -u "$(authz_live_cred "$login" "$token")" \
    "$HEAVY_TAP_BASE/proxy/$LIVE_GENERIC/generic/helm-v$LIVE_HELM_VERSION-linux-amd64.tar.gz" \
    -o "$out"
  return $?
}

# ── deb — /etc/apt/auth.conf.d, redirected into the run ─────────────────────
#
# apt reads a netrc-shaped file from `Dir::Etc::netrcparts`, which is the one
# `Dir::` this suite has to set that `pathproxy.sh` does not: everything else is
# state, this is the credential. The `sources.list` line is unchanged, which is
# the property the documentation claims and this asserts.
#
# The `machine` line carries the scheme: for a plain-http source apt matches a
# bare host but then withholds the credential ("Credentials for 127.0.0.1
# match, but the protocol is not encrypted. Annotate with http:// to use
# them"), so the reader arm arrived anonymous and the deny arm was refused for
# the wrong reason.
live_run_deb() {
  local suffix="$1" login="$2" token="$3"
  local root="$HEAVY_WORK/live-deb-$suffix" arch
  arch="$(dpkg --print-architecture)"
  mkdir -p "$root/state/lists/partial" "$root/cache/archives/partial" "$root/out" "$root/auth.conf.d"
  echo "deb [arch=$arch signed-by=$LIVE_APT_KEYRING] $HEAVY_TAP_BASE/proxy/$LIVE_DEB/deb $LIVE_APT_SUITE main" \
    >"$root/sources.list"
  printf 'machine http://127.0.0.1\nlogin %s\npassword %s\n' "$login" "$token" \
    >"$root/auth.conf.d/batlehub.conf"
  chmod 600 "$root/auth.conf.d/batlehub.conf"
  (cd "$root/out" && apt-get -q \
    -o "Dir::State=$root/state" -o "Dir::Cache=$root/cache" \
    -o "Dir::Etc::SourceList=$root/sources.list" -o "Dir::Etc::SourceParts=/dev/null" \
    -o "Dir::Etc::netrcparts=$root/auth.conf.d" \
    -o "Dir::Etc::Preferences=/dev/null" -o "Dir::Etc::PreferencesParts=/dev/null" \
    -o "Dir::Etc::Main=/dev/null" -o "Dir::Etc::Parts=/dev/null" \
    -o "Acquire::Languages=none" -o "Debug::NoLocking=true" \
    update) || return 1
  (cd "$root/out" && apt-get -q \
    -o "Dir::State=$root/state" -o "Dir::Cache=$root/cache" \
    -o "Dir::Etc::SourceList=$root/sources.list" -o "Dir::Etc::SourceParts=/dev/null" \
    -o "Dir::Etc::netrcparts=$root/auth.conf.d" \
    -o "Dir::Etc::Preferences=/dev/null" -o "Dir::Etc::PreferencesParts=/dev/null" \
    -o "Dir::Etc::Main=/dev/null" -o "Dir::Etc::Parts=/dev/null" \
    -o "Acquire::Languages=none" -o "Debug::NoLocking=true" \
    download "$LIVE_APT_PACKAGE")
  return $?
}

# ── rpm — username=/password= in the .repo, inside AlmaLinux 9 ──────────────
#
# The client runs in its own distribution's image for the reason
# `closed_world.sh` spells out: an EPEL build is linked against that userland.
# `--network host` keeps `127.0.0.1:<tap>` meaning the same thing inside.
live_run_rpm() {  # <suffix> <login> <token> — the suffix is unused: the
  # container is the isolation here, so the arm needs no distinct work directory.
  local login="$2" token="$3"
  local script
  script="$(cat <<'SH'
set -eu
base="$1"; user="$2"; pass="$3"; pkg="$4"
rm -f /etc/yum.repos.d/*.repo
cat >/etc/yum.repos.d/authz-live.repo <<EOF
[authz-live]
name=authz-live
baseurl=$base
enabled=1
gpgcheck=0
username=$user
password=$pass
EOF
dnf -y --disablerepo='*' --enablerepo=authz-live \
    --setopt=install_weak_deps=False install "$pkg"
SH
)"
  "${CW_ENGINE[@]}" run --rm --network host "$LIVE_RPM_IMAGE" \
    bash -c "$script" _ "$HEAVY_TAP_BASE/proxy/$LIVE_RPM/rpm" "$login" "$token" "$LIVE_RPM_PACKAGE"
  return $?
}

# ── pacman — XferCommand, because pacman has no credential of its own ───────
#
# `pacman.conf(5)` documents **no directive for HTTP credentials**: there is no
# username, no password, no token, and userinfo in a `Server =` URL is not
# mentioned at all — so building on it would be building on an assumption. What
# the manual does document is `XferCommand`: "If set, an external program will
# be used to download all remote files. All instances of %u will be replaced
# with the download URL... instances of %o will be replaced with the local
# filename, plus a `.part` extension".
#
# That is the mechanism an operator with an authenticated mirror actually uses,
# so it is the one this phase asserts. pacman still resolves the databases and
# decides what to fetch; only the transfer is delegated. `-f` is what makes the
# denied arm fail: without it curl writes the refusal body into the package file
# and exits zero, and pacman would fail later on a corrupt archive — a red for
# the wrong reason.
#
# The client runs in Arch's own image, for the reason `closed_world.sh` spells
# out: a distribution package is linked against its own libraries.
live_run_pacman() {  # <suffix> <login> <token> — <suffix> unused, as for rpm
  local login="$2" token="$3" script
  script="$(cat <<'SH'
set -eu
base="$1"; arch="$2"; user="$3"; pass="$4"; pkg="$5"
command -v curl >/dev/null 2>&1 || { echo "no curl in the image" >&2; exit 96; }
# Replaced, not edited: the stock file carries an `Include` of the mirrorlist,
# and a registry that is merely first in a list still containing the internet
# is not what this phase is measuring.
cat >/etc/pacman.conf <<EOF
[options]
Architecture = $arch
SigLevel = Never
XferCommand = /usr/bin/curl -fsS -u $user:$pass -o %o %u

[core]
Server = $base/core/os/$arch

[extra]
Server = $base/extra/os/$arch
EOF
pacman -Sy --noconfirm "$pkg"
SH
)"
  "${CW_ENGINE[@]}" run --rm --network host "$LIVE_PACMAN_IMAGE" \
    bash -c "$script" _ "$HEAVY_TAP_BASE/proxy/$LIVE_PACMAN/pacman" "$(uname -m)" \
    "$login" "$token" "$LIVE_PACMAN_PACKAGE"
  return $?
}

# ── rustup — userinfo in RUSTUP_DIST_SERVER ─────────────────────────────────
#
# rustup has no token flag, reads no `~/.netrc` and has no credential file. What
# it does do — measured on the wire against a server that logs its headers — is
# send `Authorization: Basic` from the URL's userinfo, so the credential rides
# in the one variable rustup already takes.
#
# `--no-self-update` keeps this to that one variable: rustup updating *itself*
# would go to `RUSTUP_UPDATE_ROOT`, which is a second thing to point here and
# not what the pull boundary is about.
live_run_rustup() {
  local suffix="$1" login="$2" token="$3"
  local home="$HEAVY_WORK/live-rustup-$suffix"
  rm -rf "$home"
  mkdir -p "$home/rustup" "$home/cargo"
  RUSTUP_HOME="$home/rustup" CARGO_HOME="$home/cargo" \
  RUSTUP_DIST_SERVER="http://$(authz_live_cred "$login" "$token")@127.0.0.1:$HEAVY_TAP_PORT/proxy/$LIVE_RUSTUP/rustup" \
    rustup toolchain install "$LIVE_RUSTUP_TOOLCHAIN" --profile minimal --no-self-update
  return $?
}

# ── huggingface — the instance's token in HF_TOKEN ──────────────────────────
#
# `huggingface_hub` sends `HF_TOKEN` as `Bearer` to whatever `HF_ENDPOINT`
# names, which is the shape no normalisation is needed for. The token is this
# instance's, not an `hf_…` one: a Hub token is refused with an instruction
# before any provider reads it (RFC 0058 §4.2), and the closed-world phase's
# case 30 is where that is asserted.
live_hf_venv() {
  local venv="$HEAVY_WORK/live-hf-venv"
  [[ -x "$venv/bin/hf" ]] && return 0
  uv venv --quiet "$venv" && uv pip install --quiet --python "$venv/bin/python" "huggingface_hub==$LIVE_HF_HUB"
  return $?
}
live_run_huggingface() {
  # $2, the login, is the pair's argument every live runner takes; hf sends the token only.
  local suffix="$1" token="$3"
  local home="$HEAVY_WORK/live-hf-$suffix"
  rm -rf "$home"
  mkdir -p "$home"
  HF_ENDPOINT="$HEAVY_TAP_BASE/proxy/$LIVE_HF" HF_TOKEN="$token" HF_HOME="$home" \
  HF_HUB_DISABLE_TELEMETRY=1 HF_HUB_DOWNLOAD_TIMEOUT=60 \
    "$HEAVY_WORK/live-hf-venv/bin/hf" download "$LIVE_HF_REPO" config.json
  return $?
}

# ── git — a credential helper, after the 401 challenge ──────────────────────
#
# git sends nothing on its first request and asks its credential helper only
# after a `401` with `WWW-Authenticate: Basic`, so a denial is only evidence
# if the *retried* request carried the credential and was the one refused:
# `phase_live` asserts that on the transcript, or an anonymous refusal would
# read as the denied identity's. The `store` helper holds the token as the
# password; the login is ignored by the server. No askpass from the IDE, no
# prompt, no user configuration (signing, helpers): git as a CI job runs it.
live_run_git() {  # <suffix> <login> <token> [repo]
  local suffix="$1" login="$2" token="$3" repo="${4:-$LIVE_GIT_REPO}"
  local root="$HEAVY_WORK/live-git-$suffix"
  rm -rf "$root"
  mkdir -p "$root/home"
  printf '[credential "%s"]\n\thelper = store --file=%s\n' "$HEAVY_TAP_BASE" "$root/credentials" \
    > "$root/gitconfig"
  printf 'http://%s@127.0.0.1:%s\n' "$(authz_live_cred "$login" "$token")" "$HEAVY_TAP_PORT" \
    > "$root/credentials"
  chmod 600 "$root/credentials"
  env -u GIT_ASKPASS -u SSH_ASKPASS -u VSCODE_GIT_ASKPASS_MAIN -u VSCODE_GIT_ASKPASS_NODE \
    HOME="$root/home" GIT_CONFIG_GLOBAL="$root/gitconfig" GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 \
    git clone -q "$HEAVY_TAP_BASE/proxy/$LIVE_GIT/$repo" "$root/clone" || return $?
  git -C "$root/clone" rev-parse --verify -q HEAD
  return $?
}

# live_git_wire <mark> <repo> <status> — git's info/refs on the transcript after
# <mark>: anonymous first and challenged, then retried with `Basic` and
# answered <status>.
live_git_wire() {
  local mark="$1" repo="$2" status="$3"
  local route="GET /proxy/$LIVE_GIT/$repo/info/refs[?]service=git-upload-pack"
  heavy_wire_re_after "$mark" "$route -> 401" "git: the first request of $mark was not challenged"
  heavy_wire_re_after "$mark" "$route -> $status .*Authorization: Basic" \
    "git: no request of $mark carried the helper's credential and was answered $status — \
an anonymous refusal is not the denied identity's"
  return 0
}

# live_git_namespace — §14 q16: a namespace grant on `asdf-vm` clones
# asdf-vm/*, and is refused rbenv/ruby-build after authenticating.
live_git_namespace() {
  local rc=0
  heavy_mark live-git-ns-allow
  live_run_git ns-allow authz-git-ns authz-git-ns-token >"$HEAVY_WORK/live-git-ns-allow.log" 2>&1 \
    || { cat "$HEAVY_WORK/live-git-ns-allow.log" >&2; heavy_fail "git: the namespace reader could not clone $LIVE_GIT_REPO"; }
  live_git_wire live-git-ns-allow "$LIVE_GIT_REPO" 200
  heavy_mark live-git-ns-deny
  live_run_git ns-deny authz-git-ns authz-git-ns-token "$LIVE_GIT_OTHER" \
    >"$HEAVY_WORK/live-git-ns-deny.log" 2>&1 || rc=$?
  (( rc != 0 )) || heavy_fail "git: a namespace grant on asdf-vm cloned $LIVE_GIT_OTHER"
  heavy_client_must_say "$HEAVY_WORK/live-git-ns-deny.log" "403" "git: the namespace reader was not refused with a 403"
  live_git_wire live-git-ns-deny "$LIVE_GIT_OTHER" 403
  AUTHZ_CHECKS=$((AUTHZ_CHECKS + 2))
  heavy_log "LIVE-GIT-NAMESPACE-OK"
  return 0
}

phase_live() {
  local kind="$1"
  case "$kind" in
    goproxy)
      heavy_need go "the Go toolchain"
      authz_live_pair goproxy "go mod download through the proxy" live_run_goproxy ;;
    nodedist)
      authz_live_pair nodedist "nvm install, credential in NVM_AUTH_HEADER" live_run_nodedist ;;
    mise-java)
      heavy_runner_for mise "$AUTHZ_MISE"
      authz_live_pair mise-java "mise install java@…, credential in ~/.netrc" live_run_mise_java ;;
    godist)
      heavy_runner_for mise "$AUTHZ_MISE"
      heavy_need git "git"
      authz_live_pair godist "mise ls-remote + install go@…, credential in ~/.netrc" live_run_godist
      live_godist_anonymous ;;
    sdkman)
      authz_live_pair sdkman "sdk install java, credential in the API URLs" live_run_sdkman ;;
    github)
      heavy_runner_for mise "$AUTHZ_MISE"
      authz_live_pair github "mise install github:…, credential in ~/.netrc" live_run_github ;;
    forgejo)
      heavy_runner_for mise "$AUTHZ_MISE"
      authz_live_pair forgejo "mise install forgejo:…, credential in ~/.netrc" live_run_forgejo ;;
    gitlab)
      heavy_runner_for mise "$AUTHZ_MISE"
      authz_live_pair gitlab "mise install gitlab:…, credential in ~/.netrc" live_run_gitlab ;;
    generic)
      heavy_need curl "curl"
      authz_live_pair generic "curl -u, a file by path" live_run_generic ;;
    deb)
      heavy_need apt-get "apt"
      heavy_need dpkg "dpkg"
      [[ -r "$LIVE_APT_KEYRING" ]] || heavy_fail "deb: no archive keyring at $LIVE_APT_KEYRING"
      authz_live_pair deb "apt-get download, credential in auth.conf.d" live_run_deb ;;
    rpm)
      heavy_container_engine
      "${CW_ENGINE[@]}" pull "$LIVE_RPM_IMAGE" >/dev/null 2>&1 \
        || heavy_fail "rpm: could not pull $LIVE_RPM_IMAGE"
      authz_live_pair rpm "dnf install, credential in the .repo" live_run_rpm ;;
    pacman)
      heavy_container_engine
      "${CW_ENGINE[@]}" pull "$LIVE_PACMAN_IMAGE" >/dev/null 2>&1 \
        || heavy_fail "pacman: could not pull $LIVE_PACMAN_IMAGE"
      authz_live_pair pacman "pacman -Sy, credential in XferCommand" live_run_pacman ;;
    mise-versions)
      heavy_runner_for mise "$AUTHZ_MISE"
      authz_live_pair mise-versions "mise ls-remote of a registry tool, credential in ~/.netrc" \
        live_run_mise_versions ;;
    mise-auto-wire)
      heavy_runner_for mise "$AUTHZ_MISE"
      authz_live_pair mise-auto-wire "mise install github:… through one auto-wire rule, credential in ~/.netrc" \
        live_run_mise_auto_wire ;;
    git)
      heavy_need git "git"
      authz_live_pair git "git clone, credential from a store helper after the 401" live_run_git
      live_git_wire live-git-deny "$LIVE_GIT_REPO" 403
      live_git_wire live-git-allow "$LIVE_GIT_REPO" 200
      heavy_wire_re_after live-git-allow "POST /proxy/$LIVE_GIT/$LIVE_GIT_REPO/git-upload-pack -> 200" \
        "git: the reader's clone sent no upload-pack POST"
      live_git_namespace ;;
    huggingface)
      heavy_need uv "uv (https://docs.astral.sh/uv/)"
      live_hf_venv >"$HEAVY_WORK/live-hf-venv.log" 2>&1 \
        || { cat "$HEAVY_WORK/live-hf-venv.log" >&2; heavy_fail "huggingface: installing huggingface_hub==$LIVE_HF_HUB failed"; }
      authz_live_pair huggingface "hf download, the instance's token in HF_TOKEN" live_run_huggingface
      heavy_wire_re_after live-huggingface-allow "GET /proxy/$LIVE_HF/$LIVE_HF_REPO/resolve/[^ ]+/config[.]json -> 200" \
        "huggingface: the reader's download was not served by this instance" ;;
    rustup)
      heavy_need rustup "the Rust toolchain installer"
      authz_live_pair rustup "rustup toolchain install, credential in RUSTUP_DIST_SERVER" \
        live_run_rustup ;;
    *)
      heavy_fail "unknown live kind '$kind' — one of: ${AUTHZ_LIVE_KINDS[*]}" ;;
  esac
  return 0
}

# ── Run ──────────────────────────────────────────────────────────────────────

# The `signing` target rewrites its server's signing block mid-run, so it gets a
# copy: the checked-in config is not a scratch file, and a run that edited it
# would leave the tree dirty and the next run reading whichever stage the last
# one died in.
if [[ "$TARGET" == "signing" ]]; then
  HEAVY_AUTHZ_SIGNING_CONFIG="$HEAVY_WORK/config.signing.toml"
  # The staging copy is a *different* file, and that is the point — see
  # `signing_reload`. `pending/apply` persists what it applied to the watched
  # path, which fires the watcher; nothing here depends on the watcher, so that
  # is harmless.
  HEAVY_AUTHZ_SIGNING_STAGE="$HEAVY_WORK/config.stage.toml"
  cp tests/heavy/config.authz.toml "$HEAVY_AUTHZ_SIGNING_CONFIG"
  cp tests/heavy/config.authz.toml "$HEAVY_AUTHZ_SIGNING_STAGE"
  signing_config "$HEAVY_AUTHZ_SIGNING_CONFIG" 300 "$SECRET_A"
  heavy_start_server "$HEAVY_AUTHZ_SIGNING_CONFIG"
elif [[ "$TARGET" == live:* ]]; then
  # The one config in this suite that reaches the public internet, and the one
  # target family that needs to. `heavy_forge_auth_config` authenticates the
  # forge registries' *upstreams* when a token is set — an unrelated credential
  # to the ones the phases carry, which are this instance's.
  heavy_forge_auth_config tests/heavy/config.authz-live.toml
  heavy_start_server "$HEAVY_CONFIG"
elif [[ "$TARGET" == "orgs" ]]; then
  # RFC 0015-bis §6.P: its own roster, reloaded twice mid-run from a copy
  # (`orgs_reload`), so the checked-in file is never edited.
  HEAVY_AUTHZ_ORGS_BASE="$HEAVY_WORK/config.orgs.base.toml"
  HEAVY_AUTHZ_ORGS_STAGE="$HEAVY_WORK/config.orgs.stage.toml"
  cp tests/heavy/config.authz-orgs.toml "$HEAVY_AUTHZ_ORGS_BASE"
  cp tests/heavy/config.authz-orgs.toml "$HEAVY_WORK/config.orgs.toml"
  heavy_start_server "$HEAVY_WORK/config.orgs.toml"
elif [[ "$TARGET" == "audit" ]]; then
  # The same roster with the audit stream on (RFC 0036 §6.7). Appended rather
  # than a second file: everything else about the server must be identical.
  HEAVY_AUTHZ_AUDIT_CONFIG="$HEAVY_WORK/config.audit.toml"
  cp tests/heavy/config.authz.toml "$HEAVY_AUTHZ_AUDIT_CONFIG"
  printf '\n[logging]\nformat = "json"\n' >> "$HEAVY_AUTHZ_AUDIT_CONFIG"
  # Cases 4 and 5 need a sealed trail. Five seconds, so a window closes and is
  # sealed within the phase; a fixed test seed, so a rerun against the same
  # database still verifies the chain an earlier run left.
  printf '\n[audit]\nseal_interval_secs = 5\nseal_signing_key = "%s"\n' \
    "9d61b19deffeba00aa3f3b6e3b0fe6a3f3a76b08e2c0a3f3b6e3b0fe6a3f3a76" >> "$HEAVY_AUTHZ_AUDIT_CONFIG"
  heavy_start_server "$HEAVY_AUTHZ_AUDIT_CONFIG"
else
  heavy_start_server tests/heavy/config.authz.toml
fi

if [[ "$TARGET" == "terraform" || "$TARGET" == "live:goproxy" ]]; then
  HEAVY_AUTHZ_CERT="$(heavy_self_signed "$HEAVY_TAP_HOST")"
  heavy_start_tap "$HEAVY_AUTHZ_CERT" "$HEAVY_WORK/tls-key.pem"
else
  heavy_start_tap
fi

# ── The read boundary, on every kind no client drives ────────────────────────
#
# Eight ecosystems have a client phase above. Sixteen registry kinds had no
# authenticated coverage of any sort — `closed_world.sh` proved an *anonymous*
# client can reach them, and nothing anywhere asked whether a caller who may not
# read is refused. This target closes that for the kinds it can, with the same
# paired assertion the rest of this file is built on.
#
# ── Why nothing is published, and no upstream is reached ─────────────────────
#
# Both halves rest on one property: **authorization is decided before any
# fetch.**
#
#   - Local kinds. `read_gates` fetches the version's row and, finding none,
#     still calls `authorize_unheld_read` — so a caller holding no read verb
#     meets `403` *before* the `404`. The deb/rpm/pacman handler does the same
#     one layer up, calling `authorize_read` before it touches storage. The
#     boundary is observable with nothing published.
#   - Proxy-only kinds. `handle_resolved` evaluates grants in step 1 and
#     resolves upstream metadata in step 2, so a registry pointed at
#     `example.invalid` still answers `403` to the denied caller — the refusal
#     happens before anything is dialled — while the reader gets the upstream's
#     failure, which is not a refusal and therefore a pass.
#
# `authz_allowed` asserting "not a refusal" rather than `200` is what lets both
# arms work against a registry that can serve nothing.
#
# **The proxy rows are also the regression test for that ordering.** Grants used
# to be evaluated *after* the resolve: both callers then got the same upstream
# error, there was no boundary to observe, and these eight kinds had no
# authenticated coverage anywhere as a direct result — besides which every
# refused request first fetched metadata from upstream and cached it. Swap the
# two steps back and all eight rows below go red.
#
# ── What this target is not ──────────────────────────────────────────────────
#
# It is route-level. RFC 0009 §5.2's distinction holds: "the route answers
# correctly" and "the client is stopped" are different claims, and only the
# client phases above make the second. Two kinds are the exception, and get
# both from one row: `jetbrains` and `generic` have no protocol for a package
# manager to speak, so their client *is* curl — which is what this sweep drives.

# authz_read_row <verb> <label> <method> <path> [curl args…]
#
# The three identities that matter for a read, in one call: nobody, somebody
# who holds no read verb, and somebody who holds one. The third is the positive
# control §13.17 exists for — without it, a handler whose guard names a verb no
# principal can hold passes the first two and is refused to everybody.
authz_read_row() {
  local verb="$1" label="$2" method="$3" path="$4"
  shift 4
  authz_refused_anonymous "$verb" "$label — anonymous" "$method" "$path" "$@"
  authz_denied "$verb" "$label — holding no read verb" "$method" "$T_DENIED" "$path" "$@"
  authz_allowed "$verb" "$label — the reader" "$method" "$T_READER" "$path" "$@"
  return $?
}

# authz_read_rows — the sweep's rows, `kind|verb|method|path|label` per line.
#
# **A table, and not a list of calls, so the coverage check cannot drift from
# what actually ran.** `authz_check_kinds_covered` reads the kind column of the
# very rows this phase executes; a row added here is covered, and a kind with no
# row is reported. A second hand-maintained list of "kinds we cover" would be
# exactly the thing that let `jetbrains-marketplace` sit in this suite's config
# with no assertion against it at all.
#
# Artifact routes throughout, never listings: these all reach the funnel through
# `proxy_stream` or `get_artifact`, which is where the grants check sits. A
# listing takes `authorize_listing`, a different question, and mixing the two
# would make a failure ambiguous.
authz_read_rows() {
  cat <<EOF
goproxy|source:read|GET|/proxy/$GO_R/example.com/probe/@v/v1.0.0.zip|the module zip
goproxy|releases:read|GET|/proxy/$GO_R/example.com/probe/@v/v1.0.0.mod|the module's go.mod
maven|releases:read|GET|/proxy/$MVN_R/maven2/com/example/probe/1.0.0/probe-1.0.0.jar|the jar
cargo|source:read|GET|/proxy/$CARGO_R/probe/1.0.0/download|the crate download
vscode-marketplace|source:read|GET|/proxy/$VSCODE_R/vscode/asset/probe-publisher/probe/1.0.0/Microsoft.VisualStudio.Services.VSIXPackage|the VSIX asset
jetbrains-marketplace|releases:read|GET|/proxy/$JB/plugin/download?pluginId=com.example.probe&version=1.0.0|the plugin download
deb|releases:read|GET|/proxy/$DEB_R/deb/dists/stable/InRelease|the signed release index
rpm|releases:read|GET|/proxy/$RPM_R/rpm/repodata/repomd.xml|the repository metadata
pacman|releases:read|GET|/proxy/$PACMAN_R/pacman/core/os/x86_64/core.db|the core database
apk|releases:read|GET|/proxy/$APK_R/apk/v3.22/main/x86_64/probe-1.0.0-r0.apk|a package, checked on its own coordinate and not on the synthetic one
github|releases:read|GET|/proxy/$GH_R/probe-owner/probe-repo/releases/download/v1.0.0/probe.bin|a release asset
forgejo|releases:read|GET|/proxy/$FJ_R/probe-owner/probe-repo/releases/download/v1.0.0/probe.bin|a release asset
gitlab|releases:read|GET|/proxy/$GL_R/probe-group/probe-project/-/releases/v1.0.0/downloads/probe.bin|a release download link
nodedist|releases:read|GET|/proxy/$NODEDIST_R/nodedist/v1.0.0/node-v1.0.0-linux-x64.tar.gz|a Node tarball
godist|releases:read|GET|/proxy/$GODIST_R/godist/go1.0.0.linux-amd64.tar.gz|a Go archive, its version read from the file name
mise-java|releases:read|GET|/proxy/$MISE_JAVA_R/mise-java/dl/github.com/adoptium/probe.tar.gz|a JDK by its vendor URL, refused before the URL is looked up
mise-versions|releases:list|GET|/proxy/$MV_R/mise-versions/t?tool=probe|the install beacon. This kind has no artifact (RFC 0043), and the beacon is the one route that answers without an upstream: 204 for the reader, a refusal for the rest
nix|releases:read|GET|/proxy/$NIX_R/nix/nar/0001npbf2n4z3pjy6vm2mw8ywkqixxs6/075lhsj33mkk02xn3lf59xn9glvh02wkw9xislbcj1jgjlpcn79x.nar.zst|a NAR under its coordinate. Two gates, not one: the store hash is resolved to a package through its narinfo (releases:list) before the bytes are read (releases:read), so a caller holding neither is refused at the first
sdkman|releases:read|GET|/proxy/$SDKMAN_R/sdkman/broker/download/java/1.0.0/linuxx64|a candidate through the broker
rustup|releases:read|GET|/proxy/$RUSTUP_R/rustup/dist/2026-01-01/rust-std-1.0.0-x86_64-unknown-linux-gnu.tar.gz|a dated dist component
jetbrains|releases:read|GET|/proxy/$JETBRAINS_R/jetbrains/idea/probe.tar.gz|an archive by path
generic|releases:read|GET|/proxy/$GENERIC_R/generic/probe.tar.gz|a file by path
devfile|releases:read|GET|/proxy/$DEVFILE_R/devfiles/probe/1.0.0|one version's devfile. Route level and not live:devfile, because no client can carry the credential: registry-library sends its OCI requests with no Authorization whatever URL it is given (it builds the reference from the host alone), so a reader's pull cannot succeed against a registry closed to anonymous callers — the positive arm a live pair needs (RFC 0035 §5.1). The route resolves its version through the index listing first, so a refused caller is stopped there
EOF
  return $?
}

# authz_check_kinds_covered — every `RegistryKind` is claimed by some target.
#
# The sibling of `authz_check_vocabulary_covered`, and deliberately a *static*
# check where that one is dynamic. No single run can exercise every kind: each
# target starts its own server and drives one client, so "did this run touch
# every kind" is a question no target can answer. What one run *can* assert is
# that every kind in `RegistryKind::ALL` is claimed either by a `reads` row or
# by a client target — and a kind added tomorrow is in neither list.
#
# This is the check that was missing. `jetbrains-marketplace` had a registry in
# `config.authz.toml`, looked covered, and had no assertion against it at all;
# the config block is what made it invisible. Nothing structural would have said
# so, which is the same failure RFC 0015 §13.16 records for the verb vocabulary
# and which the check above exists to prevent.
authz_check_kinds_covered() {
  local -a all missing=()
  mapfile -t all < <(sed -n '/pub fn as_str(&self)/,/^    }/p' \
    crates/core/src/entities/registry_kind.rs \
    | grep -oE '=> "[a-z][a-z-]*"' | sed 's/.*"\(.*\)"/\1/' | sort -u)
  # The same guard the verb scan carries: a `sed` range that stops matching the
  # file reads as "nothing to check" and passes, which is worse than red.
  [[ ${#all[@]} -ge 24 ]] || heavy_fail \
    "read ${#all[@]} kinds out of registry_kind.rs, which cannot be right — the scan has \
drifted from the file and this check is no longer checking anything"

  local kind claimed
  for kind in "${all[@]}"; do
    if [[ -n "${AUTHZ_KIND_SEEN[$kind]:-}" ]]; then
      continue
    fi
    claimed=0
    local client
    for client in "${AUTHZ_CLIENT_KINDS[@]}"; do
      if [[ "$client" == "$kind" ]]; then
        claimed=1
        break
      fi
    done
    [[ "$claimed" == 1 ]] || missing+=("$kind")
  done

  if [[ ${#missing[@]} -gt 0 ]]; then
    heavy_fail "these registry kinds are claimed by no target: ${missing[*]} — add a row to \
\`authz_read_rows\` (route level) or a client phase and its name to \`AUTHZ_CLIENT_KINDS\`. \
A kind with a registry in config.authz.toml and no assertion against it is not covered, it \
only looks covered."
  fi
  heavy_log "Kind coverage: ${#all[@]} kinds, every one claimed by a target"
  return 0
}

# ── RFC 0036 §6.7: the audit stream, as a real client produces it ────────────
#
# The server runs with `[logging] format = "json"`, so every audit row is also a
# line on its stdout. What this target proves is that the *stream* — the thing a
# SIEM reads — says what happened on the wire, and that the table agrees with it:
#
#   1. an allowed `npm install` is one `download` / `allowed` line naming the
#      reader;
#   2. a lockfile still naming a blocked version: `npm ci` is refused the
#      tarball, and the stream has a `download` / `denied` line carrying the
#      block's reason (a plain install never asks — see the case);
#   3. a credential no provider accepts falls back to anonymous — npm meets the
#      closed registry's `403` — and leaves one `credential_rejected` line;
#      twenty more in the same minute leave none, and the next row after the
#      minute carries the count it held back;
#   4. once the run's windows are sealed, `batlehub-cli audit verify`
#      exits 0; one row altered with SQL makes it exit 1 naming the window
#      that holds it, and putting the row back makes it pass again;
#   5. a purge removes the access rows and nothing else — the purge's own row
#      and the credential rows stay, a second purge does not remove the
#      first's row — and, the windows being sealed, goes through `expire`
#      records, so the trail still verifies;
#   5b. a sealed row altered and its seal records deleted, so the sealer
#      re-seals the window over the altered row: the chain verifies on its
#      own — that is the attack — and fails against the head the SIEM last
#      received (RFC 0036 §5.3);
#   6. the recorded stream, replayed through the shipped Sigma rules, makes
#      `credential_rejected_burst.yml`, `audit_purge.yml` and
#      `audit_chain_gap.yml` fire and leaves `bulk_pull.yml` quiet.
#
# Case 3 uses a `bh_pat_` token that was never minted rather than a
# revoked one: minting needs an OIDC session, which no heavy suite has, and the
# path the middleware takes is the same — `token_revoke` itself is proven by
# `crates/web/tests/tokens_and_pagination.rs`.

# audit_lines — every audit line the server has written so far. `cargo run`
# puts its own stderr in the same file, so only JSON lines are kept.
audit_lines() {
  # Access events are written in 100 ms batches (TD-0004 §2) and their stream
  # line is printed when the batch lands, so a count read the instant the
  # client exits misses the last one.
  sleep 0.5
  grep -F '"event.dataset":"batlehub.audit"' "$HEAVY_WORK/server.log" || true
  return 0
}

# audit_count <action> [key=value]... — how many stream lines carry that
# action and every one of the given fields.
audit_count() {
  local action="$1"
  shift
  audit_lines | python3 -c '
import json, sys
action, wanted = sys.argv[1], dict(a.split("=", 1) for a in sys.argv[2:])
n = 0
for line in sys.stdin:
    e = json.loads(line)
    if e.get("event.action") == action and all(str(e.get(k)) == v for k, v in wanted.items()):
        n += 1
print(n)' "$action" "$@"
  return 0
}

# audit_sql <python> [arg]... — run a snippet against the server's database,
# with `db` an autocommit psycopg connection and `args` the arguments. The
# tampering cases change rows behind the server's back, which is the point:
# nothing but the database can do that, so nothing but SQL can test for it.
audit_sql() {
  local code="$1"
  shift
  uv run --quiet --with "psycopg[binary]==3.2.10" python -c "
import sys, psycopg
db = psycopg.connect(sys.argv[1], autocommit=True)
args = sys.argv[2:]
$code" "$DATABASE_URL" "$@"
  return 0
}

# audit_wait_sealed <rfc3339> — wait until a window ending after that instant
# is sealed. A window is sealed one window after it closes, so 5 s windows
# take up to ~15 s; 60 s is a stalled sealer, not a slow one.
audit_wait_sealed() {
  local t="$1" i
  for i in $(seq 1 60); do
    if audit_lines | python3 -c '
import json, sys
from datetime import datetime
t = datetime.fromisoformat(sys.argv[1].replace("Z", "+00:00"))
ends = [datetime.fromisoformat(json.loads(l)["batlehub.audit.seal.window_end"])
        for l in sys.stdin if "\"event.action\":\"audit_seal\"" in l]
sys.exit(0 if any(e > t for e in ends) else 1)' "$t"; then
      return 0
    fi
    sleep 1
  done
  heavy_fail "no window ending after $t was sealed within 60 s — the sealer is not running"
}

# audit_verify <out> [flag]... — `batlehub-cli audit verify` over this
# run's windows; returns the CLI's exit code, output in <out>.
audit_verify() {
  local out="$1"
  shift
  set +e
  "$AUDIT_CLI" --json audit verify --from "$AUDIT_FROM" "$@" >"$out" 2>"$out.err"
  local rc=$?
  set -e
  return $rc
}

phase_audit() {
  heavy_need npm "nodejs"
  heavy_need uv "uv"
  heavy_log "npm $(npm --version)"
  export NPM_CONFIG_FUND=false NPM_CONFIG_AUDIT=false NPM_CONFIG_UPDATE_NOTIFIER=false

  local base="$HEAVY_TAP_BASE/proxy/$NPM/"
  local host_key="//127.0.0.1:$HEAVY_TAP_PORT/proxy/$NPM/"
  audit_npmrc() {  # token, suffix -> echoes the file path
    local token="$1" suffix="$2"
    local file="$HEAVY_WORK/npmrc-audit-$suffix"
    printf 'registry=%s\n%s:_authToken=%s\n' "$base" "$host_key" "$token" > "$file"
    echo "$file"
    return 0
  }
  audit_pkg() {  # dir, version
    local dir="$1" version="$2"
    mkdir -p "$dir"
    printf '{ "name": "%s", "version": "%s", "license": "MIT", "main": "index.js" }\n' \
      "$PKG" "$version" > "$dir/package.json"
    echo "module.exports = 1;" > "$dir/index.js"
    return 0
  }

  [[ "$(audit_count download)" == 0 ]] \
    || heavy_fail "the stream carried download lines before any download — the assertions below would count them"

  # Cases 4 and 5 verify only this run's windows: a database an earlier run
  # left behind holds windows this run did not write, and one of them may
  # still carry case 4's alteration.
  AUDIT_FROM="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  cargo build --quiet -p batlehub-cli >"$HEAVY_WORK/cli-build.txt" 2>&1 \
    || { cat "$HEAVY_WORK/cli-build.txt" >&2; heavy_fail "the CLI did not build"; }
  AUDIT_CLI="$(cargo metadata --format-version 1 --no-deps \
    | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')/debug/batlehub-cli"
  [[ -x "$AUDIT_CLI" ]] || heavy_fail "no batlehub-cli binary at $AUDIT_CLI"
  export BATLEHUB_SERVER="$HEAVY_BASE" BATLEHUB_TOKEN="$T_ADMIN"

  heavy_mark "audit-seed"
  local v
  for v in 1.0.0 1.0.1; do
    audit_pkg "$HEAVY_WORK/audit-pkg-$v" "$v"
    NPM_CONFIG_USERCONFIG="$(audit_npmrc "$T_ADMIN" admin)" \
      NPM_CONFIG_CACHE="$HEAVY_WORK/npm-audit-seed-cache" \
      bash -c "cd '$HEAVY_WORK/audit-pkg-$v' && npm publish --registry '$base'" \
      >>"$HEAVY_WORK/npm-audit-seed.log" 2>&1 \
      || { tail -20 "$HEAVY_WORK/npm-audit-seed.log" >&2; heavy_fail "seeding $PKG@$v failed"; }
  done
  # A project whose lockfile pins 1.0.1, resolved while it was still allowed —
  # case 2's client. See there for why a lockfile and not a plain install.
  NPM_CONFIG_USERCONFIG="$(audit_npmrc "$T_READER" locker)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-audit-lock-cache" \
    npm install --prefix "$HEAVY_WORK/audit-locked" "$PKG@1.0.1" \
    >"$HEAVY_WORK/npm-audit-lock.log" 2>&1 \
    || { cat "$HEAVY_WORK/npm-audit-lock.log" >&2; heavy_fail "locking $PKG@1.0.1 before the block failed"; }
  [[ -f "$HEAVY_WORK/audit-locked/package-lock.json" ]] || heavy_fail "npm wrote no lockfile"
  heavy_block "$NPM" "$PKG" 1.0.1

  # ── 1. an allowed install is one allowed download line ──
  heavy_mark "audit-allowed"
  NPM_CONFIG_USERCONFIG="$(audit_npmrc "$T_READER" reader)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-audit-allow-cache" \
    npm install --prefix "$HEAVY_WORK/audit-allow" --no-save "$PKG@1.0.0" \
    >"$HEAVY_WORK/npm-audit-allow.log" 2>&1 \
    || { cat "$HEAVY_WORK/npm-audit-allow.log" >&2; heavy_fail "npm install failed for the reader — the positive control"; }
  heavy_wire_re_after "audit-allowed" "GET /proxy/$NPM/.*/tarball -> 200" \
    "npm succeeded without the tarball crossing the tap — the stream line below would not be about this install"
  local n
  n="$(audit_count download package.name="$PKG" package.version=1.0.0 \
    event.outcome=allowed user.id=authz-reader)"
  [[ "$n" == 1 ]] || heavy_fail "expected exactly one allowed download line for the reader's install, found $n"
  audit_lines | python3 -c '
import json, sys
for line in sys.stdin:
    e = json.loads(line)
    if e.get("event.action") == "download" and e.get("event.outcome") == "allowed":
        assert e.get("span", {}).get("request_id"), f"no request id on {line}"
        assert e["event.category"] == "package" and e["event.kind"] == "event", line
        assert e["batlehub.audit.persisted"] is True, line
' || heavy_fail "an allowed download line is missing a field a SIEM keys on"

  # ── 2. a blocked version is a denied line with its reason ──
  #
  # **Through a lockfile.** `npm install pkg@1.0.1` never asks for the tarball:
  # RFC 0006 hides a blocked version from the packument, npm stops on ETARGET,
  # and the only request is an allowed listing — no download, so no download
  # row. The request that *does* reach the download gate, and that
  # `blocked_package_pulled.yml` is about, is a lockfile still naming the
  # version: `npm ci` goes straight to the tarball it resolved before the block.
  heavy_mark "audit-blocked"
  rm -rf "$HEAVY_WORK/audit-locked/node_modules"
  set +e
  NPM_CONFIG_USERCONFIG="$(audit_npmrc "$T_READER" reader2)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-audit-block-cache" \
    npm ci --prefix "$HEAVY_WORK/audit-locked" \
    >"$HEAVY_WORK/npm-audit-block.log" 2>&1
  local rc=$?
  set -e
  [[ $rc -ne 0 ]] || heavy_fail "npm ci installed a blocked version from the lockfile"
  heavy_wire_re_after "audit-blocked" "GET /proxy/$NPM/.*tarball -> 403" \
    "npm ci failed without the tarball being refused — the denial below would not be about it"
  n="$(audit_count download package.name="$PKG" package.version=1.0.1 event.outcome=denied)"
  [[ "$n" -ge 1 ]] || heavy_fail "npm was refused the blocked version and the stream has no denied download line for it"
  audit_lines | python3 -c '
import json, sys
reasons = [json.loads(l)["event.reason"] for l in sys.stdin
           if "\"package.version\":\"1.0.1\"" in l and "\"event.outcome\":\"denied\"" in l]
assert reasons and all(reasons), f"a denied line with no reason: {reasons}"
' || heavy_fail "the denied download line does not say why"

  # ── 3. a refused credential: one row a minute, the rest counted ──
  heavy_mark "audit-rejected"
  local bogus="bh_pat_0000000000000000000000000000000000000000000000000000000000000000"
  set +e
  NPM_CONFIG_USERCONFIG="$(audit_npmrc "$bogus" bogus)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/npm-audit-bogus-cache" \
    npm install --prefix "$HEAVY_WORK/audit-bogus" --no-save "$PKG@1.0.0" \
    >"$HEAVY_WORK/npm-audit-bogus.log" 2>&1
  rc=$?
  set -e
  [[ $rc -ne 0 ]] || heavy_fail "npm installed from a closed registry with a credential nobody accepts"
  # The refused credential falls back to anonymous, which the closed registry
  # challenges: 401, not 403 (RFC 0015 §13.19).
  heavy_wire_after "audit-rejected" "-> 401" \
    "npm was stopped, but not by the closed registry's 401 — the fallback to anonymous is not what refused it"
  local first_at
  first_at="$(date +%s)"
  n="$(audit_count credential_rejected)"
  [[ "$n" == 1 ]] || heavy_fail "expected one credential_rejected line for the refused credential, found $n"

  local i
  for i in $(seq 1 20); do
    curl -s -o /dev/null -H "Authorization: Bearer $bogus" "$HEAVY_TAP_BASE/proxy/$NPM/$PKG"
  done
  n="$(audit_count credential_rejected)"
  [[ "$n" == 1 ]] || heavy_fail "twenty further attempts in the same minute wrote $((n - 1)) more rows — the throttle is not holding"

  heavy_log "waiting out the throttle window"
  sleep $(( 62 - ($(date +%s) - first_at) ))
  curl -s -o /dev/null -H "Authorization: Bearer $bogus" "$HEAVY_TAP_BASE/proxy/$NPM/$PKG"
  # Two rows or three: the held-back twenty ride the next attempt's row, unless
  # the 10 s flusher (`CredentialRejectionAudit::flush_held`) wrote them first
  # on a row of their own. Which one wins depends on where its tick falls, so
  # the invariant is the sum: every attempt is counted once, as 1 + throttled.
  n="$(audit_count credential_rejected)"
  [[ "$n" == 2 || "$n" == 3 ]] || heavy_fail "after the window the next attempt should write one more row (two with the flusher's), found $n rows"
  audit_lines | python3 -c '
import json, sys
rows = [json.loads(l) for l in sys.stdin if "\"event.action\":\"credential_rejected\"" in l]
total = sum(1 + (r.get("batlehub.audit.throttled_count") or 0) for r in rows)
assert total >= 22, f"the rows count {total} attempts, not the twenty-two (and more) made"
' || heavy_fail "the attempts the throttle held back are not counted"

  # The table says the same as the stream.
  local table
  table="$(curl -fsS "$HEAVY_BASE/api/v1/admin/audit-log?action=credential_rejected&per_page=10" \
    -H "Authorization: Bearer $T_ADMIN" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)["items"]))')"
  [[ "$table" == "$n" ]] || heavy_fail "the stream has $n credential_rejected rows and the table has $table"

  # ── 4. the sealed trail verifies, and an altered row breaks its window ──
  heavy_mark "audit-verify"
  audit_wait_sealed "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  local vout="$HEAVY_WORK/audit-verify.json"
  audit_verify "$vout" || { cat "$vout" >&2; heavy_fail "the run's own audit trail does not verify"; }
  python3 -c '
import json, sys
r = json.load(open(sys.argv[1]))
assert r["ok"] and r["windows_checked"] > 0, r
' "$vout" || heavy_fail "verify passed without checking a single window — it proves nothing"

  # The first credential_rejected row: security class, so case 5's purge
  # leaves it, and sealed long ago (case 3 waited out a minute after it).
  local tampered
  tampered="$(audit_sql '
row = db.execute("SELECT id, user_agent, created_at FROM access_events "
                 "WHERE action = %s AND created_at >= %s ORDER BY created_at LIMIT 1",
                 ("credential_rejected", args[0])).fetchone()
assert row, "no credential_rejected row to alter"
db.execute("UPDATE access_events SET user_agent = %s WHERE id = %s", ("tampered/1.0", row[0]))
print(row[0], row[2].isoformat(), row[1] or "")' "$AUDIT_FROM")" \
    || heavy_fail "could not alter a row for case 4"
  local t_id t_at t_ua
  read -r t_id t_at t_ua <<<"$tampered"
  if audit_verify "$vout"; then
    heavy_fail "a row was altered with SQL and verify still exits 0"
  fi
  python3 -c '
import json, sys
from datetime import datetime
r = json.load(open(sys.argv[1]))
at = datetime.fromisoformat(sys.argv[2])
hit = [f for f in r["failures"] if f["window_start"]
       and datetime.fromisoformat(f["window_start"].replace("Z", "+00:00")) <= at
       < datetime.fromisoformat(f["window_end"].replace("Z", "+00:00"))]
fails = r["failures"]
assert hit, f"no failure names the window holding {at}: {fails}"
' "$vout" "$t_at" || heavy_fail "verify failed, but not on the window holding the altered row"
  audit_sql 'db.execute("UPDATE access_events SET user_agent = %s WHERE id = %s", (args[1] or None, args[0]))' \
    "$t_id" "$t_ua"
  audit_verify "$vout" || { cat "$vout" >&2; heavy_fail "the row was put back and verify still fails"; }

  # ── 5. a purge removes access rows only, and keeps the chain whole ──
  heavy_mark "audit-purge"
  local purged
  purged="$(curl -fsS -X DELETE \
    "$HEAVY_BASE/api/v1/admin/audit-log?before=$(date -u -d '+1 second' +%Y-%m-%dT%H:%M:%SZ)" \
    -H "Authorization: Bearer $T_ADMIN" | python3 -c 'import json,sys; print(json.load(sys.stdin)["deleted"])')" \
    || heavy_fail "the audit purge request failed"
  [[ "$purged" -ge 3 ]] || heavy_fail "the purge deleted $purged rows; the run wrote at least three downloads"
  audit_rows() {  # action -> rows the table still lists
    local action="$1"
    curl -fsS "$HEAVY_BASE/api/v1/admin/audit-log?action=$action&per_page=100" \
      -H "Authorization: Bearer $T_ADMIN" | python3 -c 'import json,sys; print(len(json.load(sys.stdin)["items"]))'
    return $?
  }
  [[ "$(audit_rows download)" == 0 ]] || heavy_fail "download rows survived a purge past them"
  [[ "$(audit_rows credential_rejected)" == "$n" ]] \
    || heavy_fail "the purge removed credential_rejected rows — security rows are not the purge's to remove"
  [[ "$(audit_rows audit_purge)" -ge 1 ]] || heavy_fail "the purge left no row of itself"
  local purges
  purges="$(audit_rows audit_purge)"
  curl -fsS -X DELETE -o /dev/null \
    "$HEAVY_BASE/api/v1/admin/audit-log?before=$(date -u -d '+1 second' +%Y-%m-%dT%H:%M:%SZ)" \
    -H "Authorization: Bearer $T_ADMIN" || heavy_fail "the second purge request failed"
  [[ "$(audit_rows audit_purge)" == $((purges + 1)) ]] \
    || heavy_fail "a second purge removed the first purge's row — a purge could erase the record of itself"
  [[ "$(audit_count audit_seal batlehub.audit.seal.kind=expire)" -ge 1 ]] \
    || heavy_fail "rows were deleted from sealed windows and the chain has no expire record of it"
  audit_verify "$vout" || { cat "$vout" >&2; heavy_fail "a purge through the API broke the chain"; }

  # ── 5b. a re-sealed alteration verifies alone and fails against the SIEM ──
  #
  # The attack §5.3 is written against: alter a sealed row, delete the seal
  # records from its window on, and let the sealer extend the chain again over
  # the altered row. Every record then chains and signs — the trail is
  # self-consistent — and only the copy of the head that left the host says
  # otherwise. A block makes the fresh row; any security row would.
  heavy_mark "audit-truncate"
  curl -fsS -X POST -o /dev/null "$HEAVY_BASE/api/v1/admin/ip-blocks" \
    -H "Authorization: Bearer $T_ADMIN" -H 'Content-Type: application/json' \
    -d '{"ip": "192.0.2.77", "reason": "heavy: audit truncation", "duration_secs": 60}' \
    || heavy_fail "the block that makes case 5b's row failed"
  audit_wait_sealed "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  local siem_head
  siem_head="$(audit_lines | python3 -c '
import json, sys
seals = [json.loads(l) for l in sys.stdin if "\"event.action\":\"audit_seal\"" in l]
print(max(seals, key=lambda e: e["batlehub.audit.seal.seq"])["batlehub.audit.seal.digest"])')"
  local cut
  cut="$(audit_sql '
row = db.execute("SELECT id, created_at FROM access_events WHERE action = %s "
                 "ORDER BY created_at DESC LIMIT 1", ("block_ip",)).fetchone()
db.execute("UPDATE access_events SET user_agent = %s WHERE id = %s", ("tampered/1.0", row[0]))
seq = db.execute("SELECT min(seq) FROM audit_seals WHERE window_end > %s", (row[1],)).fetchone()[0]
assert seq, "the block row is in no sealed window"
db.execute("DELETE FROM audit_seals WHERE seq >= %s", (seq,))
print(seq)')" || heavy_fail "could not truncate the chain for case 5b"
  # Re-sealed when the stream carries the cut position a second time.
  local i resealed=0
  for i in $(seq 1 60); do
    if [[ "$(audit_count audit_seal batlehub.audit.seal.seq="$cut")" -ge 2 ]]; then
      resealed=1
      break
    fi
    sleep 1
  done
  [[ "$resealed" == 1 ]] || heavy_fail "the sealer did not re-seal from record $cut within 60 s"
  audit_verify "$vout" \
    || { cat "$vout" >&2; heavy_fail "a re-sealed chain should verify on its own — the attack is that it does"; }
  if audit_verify "$vout" --head "$siem_head"; then
    heavy_fail "the chain was cut and re-sealed and verify accepts the head the SIEM holds"
  fi
  grep -q "truncated or rewritten" "$vout" \
    || { cat "$vout" >&2; heavy_fail "verify failed against the SIEM's head, but not for the truncation"; }

  # ── 6. the recorded stream through the shipped rules ──
  heavy_mark "audit-replay"
  [[ "$(audit_count audit_purge)" == 2 ]] || heavy_fail "the two purges left $(audit_count audit_purge) audit_purge lines in the stream"
  # replay.py takes no paths: the stream on stdin, the expectations inline.
  audit_lines | uv run --quiet --with pyyaml==6.0.3 python "$HEAVY_ROOT/deploy/siem/replay.py" --stdin \
    --expect-json '{"audit_purge.yml": true, "credential_rejected_burst.yml": true, "audit_chain_gap.yml": true, "bulk_pull.yml": false}' \
    || heavy_fail "the shipped rules do not fire on the stream this run recorded"

  heavy_log "AUDIT-STREAM-OK ($(audit_lines | wc -l) audit lines)"
  return 0
}

phase_reads() {
  heavy_log "The read boundary, on the kinds no client phase drives"
  heavy_mark "reads"

  local kind verb method path label
  while IFS='|' read -r kind verb method path label; do
    [[ -n "$kind" ]] || continue
    AUTHZ_KIND_SEEN["$kind"]=1
    authz_read_row "$verb" "$kind, $label" "$method" "$path"
  done < <(authz_read_rows)

  authz_check_kinds_covered
  heavy_log "READ-BOUNDARY-OK — $AUTHZ_CHECKS checks, ${#AUTHZ_KIND_SEEN[@]} kinds at route level"
  return 0
}

# ── RFC 0051: the package allowlist, through npm ─────────────────────────────
#
# Hermetic: the local registry holds the run's own fixture, and the proxy
# registry's upstream does not resolve, so a `403` there proves the name was
# refused before anything was dialled (§6.P observations 1, 2 and 4). The live
# halves — a real upstream, a version range, pip's spellings — are
# `closed_world.sh allowlist`.
phase_allowlist() {
  heavy_need npm "nodejs"
  heavy_log "npm $(npm --version)"
  local lreg="authz-npm-allow-$HEAVY_RUN" preg="authz-npm-allowpx-$HEAVY_RUN"
  local lbase="$HEAVY_TAP_BASE/proxy/$lreg/" pbase="$HEAVY_TAP_BASE/proxy/$preg/"
  export NPM_CONFIG_FUND=false NPM_CONFIG_AUDIT=false NPM_CONFIG_UPDATE_NOTIFIER=false

  said() {  # file, ere, explanation — fails, unlike heavy_client_said
    local file="$1" ere="$2" why="$3"
    grep -qiE -- "$ere" "$file" 2>/dev/null && return 0
    tail -n 40 "$file" >&2
    heavy_fail "$why (nothing matching /$ere/)"
  }
  npmrc_allow() {  # token, base, suffix -> echoes the file path
    local token="$1" base="$2" suffix="$3" key
    key="${base#http:}"
    local file="$HEAVY_WORK/npmrc-allow-$suffix"
    { echo "registry=$base"; echo "${key}:_authToken=$token"; } > "$file"
    echo "$file"
  }
  upstream_samples() {  # registry -> the upstream histogram's sample count
    local registry="$1"
    curl -fsS "$HEAVY_BASE/metrics" \
      | awk -v r="registry=\"$registry\"" '/^batlehub_upstream_request_duration_seconds_count/ && index($0, r) { n += $NF } END { print n + 0 }'
  }

  # ── seed: both names publish ──
  heavy_mark "allowlist-seed"
  local name
  for name in authz-listed authz-unlisted; do
    mkdir -p "$HEAVY_WORK/allow-$name"
    printf '{ "name": "%s", "version": "1.0.0", "license": "MIT", "main": "index.js" }\n' "$name" \
      > "$HEAVY_WORK/allow-$name/package.json"
    echo "module.exports = '$name';" > "$HEAVY_WORK/allow-$name/index.js"
    NPM_CONFIG_USERCONFIG="$(npmrc_allow "$T_ADMIN" "$lbase" admin)" \
      NPM_CONFIG_CACHE="$HEAVY_WORK/allow-seed-cache" \
      bash -c "cd '$HEAVY_WORK/allow-$name' && npm publish --registry '$lbase'" \
      >>"$HEAVY_WORK/allow-seed.log" 2>&1 \
      || { tail -20 "$HEAVY_WORK/allow-seed.log" >&2; heavy_fail \
        "publishing $name failed — publish is a grant, and the allowlist must not refuse it"; }
  done

  # ── 1. a listed local package installs ──
  heavy_mark "allowlist-listed"
  NPM_CONFIG_USERCONFIG="$(npmrc_allow "$T_READER" "$lbase" reader)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/allow-listed-cache" \
    npm install --prefix "$HEAVY_WORK/allow-consumer-ok" --no-save authz-listed@1.0.0 \
    >"$HEAVY_WORK/allow-listed.log" 2>&1 \
    || { cat "$HEAVY_WORK/allow-listed.log" >&2; heavy_fail "npm install of the listed package failed — the positive control"; }
  [[ -d "$HEAVY_WORK/allow-consumer-ok/node_modules/authz-listed" ]] \
    || heavy_fail "npm reported success and installed nothing"

  # ── 2. an unlisted local package is refused, with the reason relayed ──
  heavy_mark "allowlist-unlisted"
  set +e
  NPM_CONFIG_USERCONFIG="$(npmrc_allow "$T_READER" "$lbase" reader)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/allow-unlisted-cache" \
    npm install --prefix "$HEAVY_WORK/allow-consumer-no" --no-save authz-unlisted@1.0.0 \
    >"$HEAVY_WORK/allow-unlisted.log" 2>&1
  local rc=$?
  set -e
  [[ $rc -ne 0 ]] || { cat "$HEAVY_WORK/allow-unlisted.log" >&2; heavy_fail \
    "npm installed a local package the allowlist does not list"; }
  heavy_wire_after "allowlist-unlisted" "$WIRE_403" \
    "npm failed, but no 403 crossed the tap — a failure for another reason proves nothing"
  # npm prints `body.error`, which carries the refusal on a 403 (RFC 0051
  # §15 decision 22): the person running npm reads why.
  heavy_log "npm's line, as captured: $(grep -m1 'npm error 403' "$HEAVY_WORK/allow-unlisted.log")"
  said "$HEAVY_WORK/allow-unlisted.log" "package allowlist: 'authz-unlisted' is not listed" \
    "npm did not print the allowlist's reason"
  [[ -d "$HEAVY_WORK/allow-consumer-no/node_modules/authz-unlisted" ]] \
    && heavy_fail "npm exited non-zero and installed the package anyway"

  # ── 3. proxy: an unlisted name is refused before the upstream is dialled ──
  heavy_mark "allowlist-proxy"
  local before after code
  before="$(upstream_samples "$preg")"
  set +e
  NPM_CONFIG_USERCONFIG="$(npmrc_allow "$T_READER" "$pbase" preader)" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/allow-proxy-cache" \
    npm install --prefix "$HEAVY_WORK/allow-consumer-px" --no-save left-pad \
    >"$HEAVY_WORK/allow-proxy.log" 2>&1
  rc=$?
  set -e
  after="$(upstream_samples "$preg")"
  [[ $rc -ne 0 ]] || heavy_fail "npm installed left-pad through an allowlist that does not list it"
  heavy_wire_after "allowlist-proxy" "$WIRE_403" \
    "no 403 for the unlisted name — on an upstream that does not resolve, only a refusal made before the dial can be a 403"
  said "$HEAVY_WORK/allow-proxy.log" "package allowlist: 'left-pad' is not listed" \
    "npm did not print the allowlist's reason"
  [[ "$before" == "$after" ]] || heavy_fail \
    "the upstream histogram moved ($before -> $after) for a name the allowlist refuses"
  # The contrast: a listed name on the same registry is dialled, and fails as an
  # upstream failure — not as a 403.
  code="$(curl -s -o "$HEAVY_WORK/allow-react.body" -w "$CURL_STATUS" \
    -H "Authorization: Bearer $T_READER" "${pbase}react")"
  heavy_log "a listed name on the unreachable upstream answers $code"
  [[ "$code" != 403 ]] || { cat "$HEAVY_WORK/allow-react.body" >&2; heavy_fail \
    "a listed name was refused — the allowlist is refusing more than it lists"; }

  # ── 4. a whole-registry document keeps working ──
  code="$(curl -s -o "$HEAVY_WORK/allow-search.body" -w "$CURL_STATUS" \
    -H "Authorization: Bearer $T_READER" "${lbase}-/v1/search?text=authz")"
  [[ "$code" == 200 ]] || { cat "$HEAVY_WORK/allow-search.body" >&2; heavy_fail \
    "npm search answered $code under an allowlist; a whole-registry document is not judged by it"; }

  # ── 5. why names the allowlist, and asks the upstream nothing ──
  heavy_mark "allowlist-why"
  cargo build --quiet -p batlehub-cli >"$HEAVY_WORK/cli-build.txt" 2>&1 \
    || { cat "$HEAVY_WORK/cli-build.txt" >&2; heavy_fail "the CLI did not build"; }
  local cli
  cli="$(cargo metadata --format-version 1 --no-deps \
    | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')/debug/batlehub-cli"
  before="$(upstream_samples "$preg")"
  set +e
  BATLEHUB_SERVER="$HEAVY_TAP_BASE" BATLEHUB_TOKEN="$T_READER" \
    "$cli" why "$preg/reqeusts@1.0.0" >"$HEAVY_WORK/allow-why.out" 2>&1
  rc=$?
  BATLEHUB_SERVER="$HEAVY_TAP_BASE" BATLEHUB_TOKEN="$T_READER" \
    "$cli" why "$preg/reqeusts" >"$HEAVY_WORK/allow-why-noversion.out" 2>&1
  local rc2=$?
  set -e
  after="$(upstream_samples "$preg")"
  [[ $rc -eq 4 ]] || { cat "$HEAVY_WORK/allow-why.out" >&2; heavy_fail "why exited $rc; expected 4 (refused)"; }
  [[ $rc2 -eq 4 ]] || { cat "$HEAVY_WORK/allow-why-noversion.out" >&2; heavy_fail "why without a version exited $rc2; expected 4"; }
  said "$HEAVY_WORK/allow-why.out" "PACKAGE_NOT_ALLOWED" "why did not name the allowlist"
  said "$HEAVY_WORK/allow-why-noversion.out" "PACKAGE_NOT_ALLOWED" "why without a version did not name the allowlist"
  [[ "$before" == "$after" ]] || heavy_fail "why reached the upstream ($before -> $after) for a refused name"

  heavy_log "ALLOWLIST-OK — listed served, unlisted refused locally and before the dial, search served, why names it"
  return 0
}

# ═════════════════════════════════════════════════════════════════════════════
# RFC 0015-bis §6.P — organisations, through npm, mvn and batlehub-cli
# ═════════════════════════════════════════════════════════════════════════════
#
# Cases 1–12 of §6.P, in the RFC's order except that case 12 runs right after
# case 7 (as the RFC asks) and before case 8. Each case is an observation: the
# command the client ran, the line the tap recorded, and — for a refusal — that
# the refused bytes were never served or stored. Its own config
# (`config.authz-orgs.toml`): five `role:user` people and a release bot, two
# local registries that hand `role:user` every verb the cases use at registry
# tier, so every refusal is the organisation's.

ORGS_NPM="orgs-npm-$HEAVY_RUN"
ORGS_MVN="orgs-mvn-$HEAVY_RUN"
T_ALICE="orgs-alice-token"
T_BOB="orgs-bob-token"
T_CAROL="orgs-carol-token"
T_MALLORY="orgs-mallory-token"
T_BOT="orgs-release-bot-token"
# A static token's principal, as a member subject is spelled (§4.4).
orgs_subject() { printf 'user:static-token:%s' "$1"; }

# orgs_reload <what> <python-edit> — post an edited copy of the running config
# and apply it, the way `signing_reload` does and for its reasons.
orgs_reload() {
  local what="$1" edit="$2" staged created status
  python3 - "$HEAVY_AUTHZ_ORGS_BASE" "$HEAVY_AUTHZ_ORGS_STAGE" "$edit" <<'PY'
import sys
src, dst, edit = sys.argv[1:4]
s = open(src).read()
if edit == "orgs-create":
    s += '\n[grants]\n"role:user" = ["orgs:create"]\n'
elif edit == "seal":
    s += '\n[grants]\n"role:user" = ["orgs:create"]\n'
    line = '"user:release-bot" = ["releases:publish"]\n'
    assert line in s, "the @acme grant line moved"
    s = s.replace(line, "")
else:
    raise SystemExit(f"unknown edit {edit}")
open(dst, "w").write(s)
PY
  python3 -c 'import json,sys;print(json.dumps({"content":open(sys.argv[1]).read()}))' \
    "$HEAVY_AUTHZ_ORGS_STAGE" >"$HEAVY_WORK/from-content.json"
  staged="$(authz_body POST "$T_ADMIN" "/api/v1/admin/config/from-content" \
    -H "$HDR_JSON" --data-binary @"$HEAVY_WORK/from-content.json")"
  created="$(python3 -c 'import json,sys
try: print(json.load(sys.stdin).get("pending_created"))
except Exception: print("unparseable")' <<<"$staged")"
  [[ "$created" == "True" ]] || heavy_fail "staging '$what' created no pending: $staged"
  status="$(authz_status POST "$T_ADMIN" "/api/v1/admin/config/pending/apply")"
  [[ "$status" == 2* ]] || heavy_fail "applying '$what' answered $status"
  heavy_log "reloaded: $what"
}

# orgs_must <file> <ere> <why> — the file must match; unlike heavy_client_said.
orgs_must() { heavy_client_must_say "$@"; }

# orgs_npmrc <token> <suffix> — echoes a userconfig for that token.
orgs_npmrc() {
  local token="$1" suffix="$2"
  local file="$HEAVY_WORK/orgs-npmrc-$suffix"
  {
    echo "registry=$HEAVY_TAP_BASE/proxy/$ORGS_NPM/"
    echo "//127.0.0.1:$HEAVY_TAP_PORT/proxy/$ORGS_NPM/:_authToken=$token"
  } >"$file"
  echo "$file"
}

# orgs_npm_publish <token> <who> <name> <version> — `npm publish` of a fresh
# package dir; sets ORGS_RC and ORGS_OUT (the client's own output).
orgs_npm_publish() {
  local token="$1" who="$2" name="$3" version="$4"
  local dir="$HEAVY_WORK/orgs-pkg-${name//[@\/]/_}-$version"
  mkdir -p "$dir"
  printf '{ "name": "%s", "version": "%s", "license": "MIT", "main": "index.js" }\n' \
    "$name" "$version" >"$dir/package.json"
  echo "module.exports = '$name@$version';" >"$dir/index.js"
  ORGS_OUT="$HEAVY_WORK/orgs-publish-$who-${name//[@\/]/_}-$version.log"
  ORGS_RC=0
  (cd "$dir" && NPM_CONFIG_USERCONFIG="$(orgs_npmrc "$token" "$who")" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/orgs-cache-pub-$who-$version-${name//[@\/]/_}" \
    npm publish --access public) >"$ORGS_OUT" 2>&1 || ORGS_RC=$?
}

# orgs_npm_install <token> <who> <spec> <tag> — `npm install` from a cold cache
# into its own prefix; sets ORGS_RC, ORGS_OUT, ORGS_PREFIX.
orgs_npm_install() {
  local token="$1" who="$2" spec="$3" tag="$4"
  ORGS_PREFIX="$HEAVY_WORK/orgs-consumer-$tag"
  ORGS_OUT="$HEAVY_WORK/orgs-install-$tag.log"
  ORGS_RC=0
  NPM_CONFIG_USERCONFIG="$(orgs_npmrc "$token" "$who")" \
    NPM_CONFIG_CACHE="$HEAVY_WORK/orgs-cache-install-$tag" \
    npm install --prefix "$ORGS_PREFIX" --no-save "$spec" >"$ORGS_OUT" 2>&1 || ORGS_RC=$?
}

orgs_put_line() {  # <name> → the tap's spelling of npm's publish request
  printf 'PUT /proxy/%s/%s -> ' "$ORGS_NPM" "${1//\//%2f}"
}

phase_orgs() {
  heavy_need npm "nodejs (CI: Node 24)"
  heavy_log "npm $(npm --version), node $(node --version)"
  export NPM_CONFIG_FUND=false NPM_CONFIG_AUDIT=false NPM_CONFIG_UPDATE_NOTIFIER=false
  local acme="acme" ui="@acme/ui" code body

  # ── 1. orgs:create decides who founds an organisation ──
  heavy_mark "orgs-1-refused"
  heavy_cli "$T_ALICE" org create "$acme"
  [[ "$HEAVY_CLI_CODE" != 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail \
    "case 1: org create exited 0 for a caller holding no orgs:create"; }
  heavy_wire_after "orgs-1-refused" "POST /api/v1/orgs -> 403" \
    "case 1: the CLI failed but the tap shows no POST /api/v1/orgs -> 403"
  heavy_log "case 1 refused (exit $HEAVY_CLI_CODE): $(head -c 300 "$HEAVY_CLI_OUT")"
  orgs_reload "role:user gets orgs:create" orgs-create
  heavy_mark "orgs-1-allowed"
  heavy_cli "$T_ALICE" org create "$acme"
  [[ "$HEAVY_CLI_CODE" == 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail \
    "case 1: org create exited $HEAVY_CLI_CODE once orgs:create was reloaded in"; }
  heavy_wire_after "orgs-1-allowed" "POST /api/v1/orgs -> 201" "case 1: no POST /api/v1/orgs -> 201"
  heavy_log "ORGS-1-OK"

  # ── 2. attach on two registries; an overlap names nothing it cannot see ──
  heavy_mark "orgs-2"
  heavy_cli "$T_ALICE" org namespace attach "$acme" "$ORGS_NPM" "@acme"
  [[ "$HEAVY_CLI_CODE" == 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 2: attaching @acme failed"; }
  heavy_cli "$T_ALICE" org namespace attach "$acme" "$ORGS_MVN" "fr.acme"
  [[ "$HEAVY_CLI_CODE" == 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 2: attaching fr.acme failed"; }
  [[ "$(heavy_wire_count_after "orgs-2" "^POST /api/v1/orgs/$acme/namespaces -> 201")" == 2 ]] \
    || heavy_fail "case 2: expected two POST /api/v1/orgs/acme/namespaces -> 201"
  heavy_cli "$T_MALLORY" org create evil
  [[ "$HEAVY_CLI_CODE" == 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 2: mallory could not create evil"; }
  heavy_mark "orgs-2-overlap"
  code="$(curl -s -o "$HEAVY_WORK/orgs-overlap.json" -w "$CURL_STATUS" -X POST \
    -H "Authorization: Bearer $T_MALLORY" -H "$HDR_JSON" \
    -d "{\"registry\":\"$ORGS_NPM\",\"prefix\":\"@acme/tools\"}" \
    "$HEAVY_TAP_BASE/api/v1/orgs/evil/namespaces")"
  [[ "$code" == 409 ]] || { cat "$HEAVY_WORK/orgs-overlap.json" >&2; heavy_fail \
    "case 2: mallory's overlapping attach answered $code, expected 409"; }
  body="$(sed 's#@acme/tools#PREFIX#g' "$HEAVY_WORK/orgs-overlap.json")"
  [[ "$body" != *acme* ]] || heavy_fail "case 2: the 409 names the organisation mallory cannot see: $body"
  heavy_log "case 2 overlap body: $(cat "$HEAVY_WORK/orgs-overlap.json")"
  heavy_log "ORGS-2-OK"

  # ── 3. a maintainer publishes the next version of a package an owner started ──
  heavy_mark "orgs-3"
  heavy_cli "$T_ALICE" org member add "$acme" "$(orgs_subject bob)" --role maintainer
  [[ "$HEAVY_CLI_CODE" == 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 3: adding bob failed"; }
  orgs_npm_publish "$T_ALICE" alice "$ui" 1.0.0
  [[ $ORGS_RC == 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail "case 3: alice's npm publish @acme/ui@1.0.0 failed"; }
  orgs_npm_publish "$T_BOB" bob "$ui" 1.0.1
  [[ $ORGS_RC == 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail \
    "case 3: bob's npm publish @acme/ui@1.0.1 failed — motivation 1 is not met"; }
  [[ "$(heavy_wire_count_after "orgs-3" "^$(orgs_put_line "$ui")200")" == 2 ]] \
    || heavy_fail "case 3: expected two $(orgs_put_line "$ui")200 (the npm publish route answers 200)"
  heavy_log "ORGS-3-OK"

  # ── 4. a non-member holding releases:publish is refused by the org gate ──
  heavy_mark "orgs-4"
  orgs_npm_publish "$T_CAROL" carol "$ui" 1.0.2
  [[ $ORGS_RC != 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail "case 4: carol's publish succeeded"; }
  orgs_must "$ORGS_OUT" "E403" "case 4: npm did not report E403"
  heavy_wire_after "orgs-4" "$(orgs_put_line "$ui")403" "case 4: no PUT -> 403 on the tap"
  # npm 11 reads the packument first; nothing may follow the refused PUT.
  [[ "$(awk '/^### orgs-4$/{s=1;next} s && /^[A-Z]+ /{l=$0} END{print l}' "$HEAVY_LOG")" == "$(orgs_put_line "$ui")403"* ]] \
    || heavy_fail "case 4: npm made a request after the refused PUT"
  heavy_log "case 4, npm said: $(grep -m3 -E 'npm error' "$ORGS_OUT" | tr '\n' '|')"
  code="$(authz_status GET "$T_ADMIN" "/proxy/$ORGS_NPM/@acme%2fui/1.0.2/tarball")"
  [[ "$code" == 404 ]] || heavy_fail "case 4: the refused 1.0.2 tarball answers $code to the admin — it was stored"
  heavy_log "ORGS-4-OK"

  # ── 5. membership takes effect on the next request, no reload ──
  heavy_mark "orgs-5"
  code="$(authz_status PUT "$T_ALICE" "/api/v1/orgs/$acme/members/$(orgs_subject carol)" \
    -H "$HDR_JSON" -d '{"role":"maintainer"}')"
  [[ "$code" == 204 ]] || heavy_fail "case 5: adding carol answered $code"
  orgs_npm_publish "$T_CAROL" carol "$ui" 1.0.2
  [[ $ORGS_RC == 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail "case 5: carol's publish after joining failed"; }
  heavy_wire_after "orgs-5" "$(orgs_put_line "$ui")200" "case 5: no PUT -> 200"
  ! heavy_wire_seen_after "orgs-5" "/api/v1/admin/config/" \
    || heavy_fail "case 5: a config reload ran between the two requests"
  heavy_log "ORGS-5-OK"

  # ── 6. a TOML grant on the namespace node passes the gate (P2) ──
  heavy_mark "orgs-6"
  orgs_npm_publish "$T_BOT" bot "@acme/cli" 0.1.0
  [[ $ORGS_RC == 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail "case 6: the release bot's publish failed"; }
  heavy_wire_after "orgs-6" "$(orgs_put_line @acme/cli)200" "case 6: no PUT -> 200"
  heavy_log "ORGS-6-OK"

  # ── 7. the org default visibility ──
  heavy_mark "orgs-7"
  heavy_cli "$T_ALICE" org edit "$acme" --default-visibility team
  [[ "$HEAVY_CLI_CODE" == 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "case 7: setting the default failed"; }
  orgs_npm_publish "$T_ALICE" alice "@acme/secret" 1.0.0
  [[ $ORGS_RC == 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail "case 7: publishing @acme/secret failed"; }
  heavy_mark "orgs-7-mallory"
  orgs_npm_install "$T_MALLORY" mallory "@acme/secret@1.0.0" mallory-secret
  [[ $ORGS_RC != 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail "case 7: mallory installed a team package"; }
  # 403, not the 404 §6.P first wrote: the visibility gate refuses as it has
  # for `team` since before organisations (`check_visibility`), with a reason
  # that names no organisation.
  heavy_wire_after "orgs-7-mallory" "GET /proxy/$ORGS_NPM/@acme%2fsecret -> 403" \
    "case 7: mallory's packument request was not refused"
  [[ "$(heavy_wire_count_after "orgs-7-mallory" "tarball|[.]tgz")" == 0 ]] \
    || heavy_fail "case 7: mallory's install asked for a tarball"
  [[ ! -d "$ORGS_PREFIX/node_modules/@acme/secret" ]] || heavy_fail "case 7: mallory got the files anyway"
  heavy_log "case 7, npm said to mallory: $(grep -m2 'npm error' "$ORGS_OUT" | tr '\n' '|')"
  heavy_mark "orgs-7-carol"
  orgs_npm_install "$T_CAROL" carol "@acme/secret@1.0.0" carol-secret
  [[ $ORGS_RC == 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail "case 7: carol (a member) could not install @acme/secret"; }
  heavy_wire_re_after "orgs-7-carol" "^GET [^ ]*secret[^ ]*(tarball|[.]tgz)[^ ]* -> 200" \
    "case 7: carol's tarball request was not a 200"
  [[ -f "$ORGS_PREFIX/node_modules/@acme/secret/index.js" ]] || heavy_fail "case 7: carol's install left no files"
  heavy_mark "orgs-7-ui-before"
  orgs_npm_install "$T_MALLORY" mallory "@acme/ui@1.0.2" mallory-ui-before
  [[ $ORGS_RC == 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail \
    "case 7: @acme/ui, published before the default changed, is not installable by mallory"; }
  heavy_mark "orgs-7-apply"
  code="$(authz_status POST "$T_ALICE" "/api/v1/orgs/$acme/visibility/apply")"
  [[ "$code" == 200 ]] || heavy_fail "case 7: Apply to existing packages answered $code"
  orgs_npm_install "$T_MALLORY" mallory "@acme/ui@1.0.2" mallory-ui-after
  [[ $ORGS_RC != 0 ]] || heavy_fail "case 7: mallory still installs @acme/ui after Apply"
  heavy_wire_after "orgs-7-apply" "GET /proxy/$ORGS_NPM/@acme%2fui -> 403" \
    "case 7: mallory's packument request after Apply was not refused"
  heavy_log "ORGS-7-OK"

  # ── 12. a hidden organisation is an unknown one ──
  heavy_mark "orgs-12"
  code="$(curl -s -o "$HEAVY_WORK/orgs-hidden.json" -w "$CURL_STATUS" \
    -H "Authorization: Bearer $T_MALLORY" "$HEAVY_TAP_BASE/api/v1/orgs/$acme")"
  [[ "$code" == 404 ]] || { cat "$HEAVY_WORK/orgs-hidden.json" >&2; heavy_fail "case 12: answered $code"; }
  code="$(curl -s -o "$HEAVY_WORK/orgs-unknown.json" -w "$CURL_STATUS" \
    -H "Authorization: Bearer $T_MALLORY" "$HEAVY_TAP_BASE/api/v1/orgs/no-such-org")"
  [[ "$code" == 404 ]] || heavy_fail "case 12: an unknown slug answered $code"
  cmp -s "$HEAVY_WORK/orgs-hidden.json" "$HEAVY_WORK/orgs-unknown.json" || heavy_fail \
    "case 12: the hidden and the unknown 404 differ: $(cat "$HEAVY_WORK/orgs-hidden.json") vs $(cat "$HEAVY_WORK/orgs-unknown.json")"
  heavy_log "ORGS-12-OK ($(cat "$HEAVY_WORK/orgs-hidden.json"))"

  # ── 8. one organisation across two registries ──
  heavy_runner_for mvn maven@3.9.16 java@temurin-21.0.11+10.0.LTS
  local mvn=("${HEAVY_RUNNER[@]}" mvn -Daether.connector.http.preemptiveAuth=true
    -Daether.transport.http.preemptiveAuth=true)
  local work="$HEAVY_WORK/orgs-mvn"
  mkdir -p "$work"
  authz_mvn_settings_warm "$work/settings-warm.xml"
  authz_mvn_warm "$work" "$work/settings-warm.xml"
  # The warm settings (plugins from the warmed repository, under the id they
  # were resolved with — a different mirror URL makes Maven 3.9 re-resolve
  # them through the registry, which holds none) plus a server entry for the
  # deploy alone: its own id, so bob's token goes to the deploy URL only.
  sed 's#</settings>#  <servers><server><id>orgsdeploy</id><username>bob</username><password>'"$T_BOB"'</password></server></servers>\n</settings>#' \
    "$work/settings-warm.xml" >"$work/settings-bob.xml"
  echo "orgs heavy fixture" >"$work/payload.txt"
  (cd "$work" && "${HEAVY_RUNNER[@]}" jar cf lib.jar payload.txt 2>/dev/null) \
    || (cd "$work" && zip -q lib.jar payload.txt) || heavy_fail "case 8: no jar"
  heavy_mark "orgs-8"
  (cd "$work" && "${mvn[@]}" -B -s "$work/settings-bob.xml" -Dmaven.repo.local="$work/warm" \
    "$AUTHZ_MVN_DEPLOY_PLUGIN:deploy-file" -DrepositoryId=orgsdeploy \
    -Durl="$HEAVY_TAP_BASE/proxy/$ORGS_MVN/maven2" \
    -Dfile="$work/lib.jar" -DgroupId=fr.acme -DartifactId=lib -Dversion=1.0.0 \
    -Dpackaging=jar -DgeneratePom=true) >"$work/deploy.log" 2>&1 \
    || { tail -40 "$work/deploy.log" >&2; heavy_fail "case 8: bob's mvn deploy failed"; }
  heavy_wire_re_after "orgs-8" "^PUT /proxy/$ORGS_MVN/maven2/fr/acme/lib/1[.]0[.]0/lib-1[.]0[.]0[.]jar -> 2" \
    "case 8: no PUT of the jar -> 2xx"
  authz_body GET "$T_ALICE" "/api/v1/orgs/$acme/packages" >"$HEAVY_WORK/orgs-packages.json"
  python3 - "$HEAVY_WORK/orgs-packages.json" "$ORGS_NPM" "$ORGS_MVN" "$ui" <<'PY' \
    || { cat "$HEAVY_WORK/orgs-packages.json" >&2; heavy_fail "case 8: the org's packages do not span both registries"; }
import json, sys
doc, npm, mvn, ui = json.load(open(sys.argv[1])), sys.argv[2], sys.argv[3], sys.argv[4]
seen = {(i["registry"], i["name"]) for i in doc["items"]}
assert (npm, ui) in seen, seen
assert any(r == mvn and "fr.acme" in n and "lib" in n for r, n in seen), seen
print(sorted(seen))
PY
  heavy_log "ORGS-8-OK"

  # ── 9. the operator's seal ──
  orgs_reload "@acme sealed (grants = {})" seal
  heavy_mark "orgs-9"
  orgs_npm_publish "$T_BOB" bob "$ui" 1.0.3
  [[ $ORGS_RC != 0 ]] || heavy_fail "case 9: bob published into a sealed namespace"
  heavy_wire_after "orgs-9" "$(orgs_put_line "$ui")403" "case 9: bob's PUT was not a 403"
  authz_body GET "$T_ALICE" "/api/v1/orgs/$acme/namespaces" >"$HEAVY_WORK/orgs-ns.json"
  python3 - "$HEAVY_WORK/orgs-ns.json" "$ORGS_NPM" <<'PY' \
    || { cat "$HEAVY_WORK/orgs-ns.json" >&2; heavy_fail "case 9: the namespace list does not mark @acme sealed"; }
import json, sys
ns = [n for n in json.load(open(sys.argv[1])) if n["registry"] == sys.argv[2] and n["prefix"] == "@acme"]
assert ns and ns[0]["operator"]["sealed"] is True, ns
PY
  code="$(authz_status GET "$T_ADMIN" "/api/v1/admin/registries/$ORGS_NPM/grants?package=%40acme%2Fui")"
  [[ "$code" == 200 ]] || heavy_fail "case 9: the admin cannot read grants on the sealed node ($code)"
  heavy_mark "orgs-9-admin"
  orgs_npm_publish "$T_ADMIN" admin "$ui" 1.0.3
  [[ $ORGS_RC != 0 ]] || heavy_fail "case 9: the admin published into a sealed namespace"
  heavy_wire_after "orgs-9-admin" "$(orgs_put_line "$ui")403" "case 9: the admin's PUT was not a 403"
  orgs_reload "seal lifted" orgs-create
  heavy_log "ORGS-9-OK"

  # ── 10. the last owner cannot leave ──
  heavy_mark "orgs-10"
  code="$(authz_status DELETE "$T_ALICE" "/api/v1/orgs/$acme/members/$(orgs_subject alice)")"
  [[ "$code" == 409 ]] || heavy_fail "case 10: the last owner removing herself answered $code"
  heavy_log "ORGS-10-OK"

  # ── 11. detaching is the admin's once packages exist, and moves nothing ──
  heavy_mark "orgs-11"
  code="$(authz_status DELETE "$T_ALICE" "/api/v1/orgs/$acme/namespaces/$ORGS_NPM/@acme")"
  [[ "$code" == 409 ]] || heavy_fail "case 11: the owner's detach answered $code, expected 409"
  code="$(authz_status DELETE "$T_ADMIN" "/api/v1/orgs/$acme/namespaces/$ORGS_NPM/@acme")"
  [[ "$code" == 204 ]] || heavy_fail "case 11: the admin's detach answered $code, expected 204"
  code="$(authz_status GET "$T_ADMIN" "/proxy/$ORGS_NPM/@acme%2fui")"
  [[ "$code" == 200 ]] || heavy_fail "case 11: @acme/ui's packument answers $code after the detach"
  code="$(authz_status GET "$T_MALLORY" "/proxy/$ORGS_NPM/@acme%2fui")"
  [[ "$code" == 403 ]] || heavy_fail "case 11: the detach widened @acme/ui to mallory ($code)"
  heavy_mark "orgs-11-bob"
  orgs_npm_publish "$T_BOB" bob "$ui" 1.0.5
  [[ $ORGS_RC == 0 ]] || { cat "$ORGS_OUT" >&2; heavy_fail "case 11: bob's publish on the registry grant alone failed"; }
  heavy_wire_after "orgs-11-bob" "$(orgs_put_line "$ui")200" "case 11: bob's PUT was not a 200"
  heavy_log "ORGS-11-OK"

  heavy_log "ORGS-AUTHZ-OK (§6.P cases 1–12)"
}

case "$TARGET" in
  matrix)
    phase_matrix
    authz_check_vocabulary_covered
    heavy_done "AUTHZ-HEAVY-MATRIX-OK"
    ;;
  signing)   phase_signing;   heavy_done "AUTHZ-HEAVY-SIGNING-OK" ;;
  reads)     phase_reads;     heavy_done "AUTHZ-HEAVY-READS-OK" ;;
  maven)     phase_maven;     heavy_done "AUTHZ-HEAVY-MAVEN-OK" ;;
  cargo)     phase_cargo;     heavy_done "AUTHZ-HEAVY-CARGO-OK" ;;
  live:*)
    phase_live "${TARGET#live:}"
    heavy_done "AUTHZ-HEAVY-LIVE-${TARGET#live:}-OK"
    ;;
  npm)       phase_npm;       heavy_done "AUTHZ-HEAVY-NPM-OK" ;;
  audit)     phase_audit;     heavy_done "AUTHZ-HEAVY-AUDIT-OK" ;;
  pypi)      phase_pypi;      heavy_done "AUTHZ-HEAVY-PYPI-OK" ;;
  nuget)     phase_nuget;     heavy_done "AUTHZ-HEAVY-NUGET-OK" ;;
  conda)     phase_conda;     heavy_done "AUTHZ-HEAVY-CONDA-OK" ;;
  openvsx)   phase_openvsx;   heavy_done "AUTHZ-HEAVY-OPENVSX-OK" ;;
  rubygems)  phase_rubygems;  heavy_done "AUTHZ-HEAVY-RUBYGEMS-OK" ;;
  terraform) phase_terraform; heavy_done "AUTHZ-HEAVY-TERRAFORM-OK" ;;
  composer)  phase_composer;  heavy_done "AUTHZ-HEAVY-COMPOSER-OK" ;;
  galaxy)    phase_galaxy;    heavy_done "AUTHZ-HEAVY-GALAXY-OK" ;;
  helm)      phase_helm;      heavy_done "AUTHZ-HEAVY-HELM-OK" ;;
  caffeine)  phase_caffeine;  heavy_done "AUTHZ-HEAVY-CAFFEINE-OK" ;;
  huggingface) phase_huggingface; heavy_done "AUTHZ-HEAVY-HUGGINGFACE-OK" ;;
  allowlist) phase_allowlist; heavy_done "AUTHZ-HEAVY-ALLOWLIST-OK" ;;
  orgs)      phase_orgs;      heavy_done "AUTHZ-HEAVY-ORGS-OK" ;;
  *)
    heavy_fail "unknown target '$TARGET' — one of: matrix signing reads audit npm pypi nuget \
composer conda openvsx rubygems terraform maven cargo galaxy helm caffeine huggingface allowlist orgs, or live:<kind> for one of: ${AUTHZ_LIVE_KINDS[*]}"
    ;;
esac
