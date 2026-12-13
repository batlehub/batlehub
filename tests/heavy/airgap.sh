#!/usr/bin/env bash
# Heavy air-gap suite — npm, pip and mise against a disconnected BatleHub
# that holds one version of what they ask for, before and after RFC
# 0008-bis.
#
# RFC 0008 §14.8 measured one client (mise) and found that a lock resolves
# nothing and a version string resolves through a *listing*, which is the one
# thing a bundle does not carry. RFC 0008-bis phase 0 made that a
# measurement on all three clients (its §2); phase 1 answers the listing
# from what the instance holds. This suite is both halves on one
# disconnected instance, every row read off the wire (the tap sits between
# the client and the disconnected instance) and off the client's own output.
#
# With `synthesise_listings = false` — RFC 0008's refusal, kept as the
# phase-0 measurement:
#
#   1. `npm install left-pad@1.3.0` from a clean cache: the packument is
#      asked for first, it is a 503, and npm never reaches the tarball it
#      could have had.
#   2. `npm ci` from a lockfile naming the tarball: the tarball, and nothing
#      else — the install completes with no route off the host.
#   3. `pip install six==1.17.0`: the simple page first, a 503, retried, and
#      the wheel never asked for.
#   4. `pip install` of a PEP 508 direct reference to the held wheel: the
#      wheel, and nothing else.
#   5. `mise install github:cli/cli@2.60.0` with no lock: the release *by
#      tag* first, then the listing, both 503 and both retried, and the
#      install stops there (the locked install is `mise.sh` §4's).
#
# Then the miss log is purged and `synthesise_listings` flipped to `true`
# by a hot reload, and the same commands run again (0008-bis §10):
#
#   6. `npm install left-pad@1.3.0` completes: the packument answers 200
#      with `X-BatleHub-Listing: synthesised`, then the tarball 200.
#   7. `npm install left-pad@1.2.0` — a version the instance does not hold
#      — fails in npm with ETARGET off the same synthesised packument, and
#      never asks for a tarball: the listing named only what is held.
#   8. `pip install six==1.17.0` completes: the JSON simple page 200,
#      synthesised, then the wheel 200.
#   9. `mise install github:cli/cli@2.60.0` with no lock completes: the
#      release by tag 200, synthesised, then the asset 200, and the
#      installed `gh --version` answers.
#  10. `mise install github:cli/cli@2.59.0` — a tag the instance does not
#      hold — is refused at the release by tag, filed as a *document* miss
#      naming v2.59.0 as requested and v2.60.0 as held, which `air-gap
#      missing` prints as two columns (0008-bis §4.4, phase 2).
#  11. The miss log after the second half names none of the served listings
#      and nothing the bundle carried. What it does name: that one unheld tag;
#      `go get`'s probes of the parent module paths; Maven's `.sha1`/`.md5`
#      beside every file; and, when pip happens to run it, pip's own
#      `/simple/pip/` self-check — which is weekly and cache-keyed, so it is
#      tolerated rather than expected.
#
# The elapsed time of each failing install is recorded too: a client that
# treats a 503 index as an outage retries, and how long it retries is part
# of what an operator sees (0008-bis §2 item 2).
#
# As in `mise.sh` §4, egress is denied to the processes under test (the
# server by `[air_gap]`, the clients by a proxy pointed at a closed port),
# not to the host: the connected side has to reach the three upstreams to
# have anything to carry across.
#
# Run via `task test:airgap-heavy` or directly. Needs network for the seed
# (registry.npmjs.org, pypi.org, and api.github.com — about three API
# requests, anonymous unless HEAVY_FORGE_TOKEN names one, in which case the
# github registry is authenticated with it: the sixty anonymous requests an
# hour are per source IP, and a shared runner's is regularly already spent). Environment knobs: DATABASE_URL
# (required), HEAVY_PORT (8110, the connected instance), HEAVY_TAP_PORT
# (8119, in front of the disconnected instance), HEAVY_TF_TAP_PORT (8121, a
# TLS tap in front of the same instance, for Terraform's host-routed
# discovery), HEAVY_AIRGAP_PORT (8120,
# the disconnected instance), HEAVY_NPM_PKG (left-pad), HEAVY_NPM_VERSION
# (1.3.0), HEAVY_NPM_UNHELD_VERSION (1.2.0), HEAVY_PIP_PKG (six), HEAVY_PIP_VERSION (1.17.0), HEAVY_PIP_WHEEL
# (six-1.17.0-py2.py3-none-any.whl), HEAVY_MISE_TOOL (github:cli/cli),
# HEAVY_MISE_VERSION (2.60.0), HEAVY_MISE_UNHELD_VERSION (2.59.0).
#
# `airgap.sh git` runs only the git-mirror phase (tests/heavy/airgap_git.sh):
# a mirror warmed and exported on one instance, imported and cloned on the
# other, the forge stopped in between. Its knob: HEAVY_AG_GIT_FORGE_PORT (8124).
set -euo pipefail

# shellcheck source=tests/heavy/lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
HTTP_CODE_FMT='%{http_code}'

heavy_init airgap 8110 8119
heavy_need curl "curl"
# `airgap.sh git`: the git-mirror phase alone (RFC 0056 §6.9), its own two
# servers and forge; none of the clients below is needed for it.
if [[ "${1:-}" == git ]]; then
  # shellcheck source=tests/heavy/airgap_git.sh
  source "$(dirname "${BASH_SOURCE[0]}")/airgap_git.sh"
fi
heavy_need npm "nodejs"
heavy_need python3 "python3 with venv (the tap, and pip)"
heavy_runner_for mise "mise@latest"
MISE=("${HEAVY_RUNNER[@]}" mise)
# Phase 3's four clients, found the way their own suites find them.
heavy_need cargo "the Rust toolchain"
heavy_need go "the Go toolchain"
# mvn and dotnet are resolved to their binaries *now*, before this suite
# redirects mise's home and rewrite rules at the disconnected instance for
# its own rows: a `mise x maven@…` prefix evaluated later would try to
# install Maven through an instance that holds no Maven, with egress denied.
heavy_runner_for mvn maven@3.9.16 java@temurin-21.0.11+10.0.LTS
MVN_BIN="$("${HEAVY_RUNNER[@]}" bash -c 'command -v mvn')"
MVN_JAVA_HOME="$("${HEAVY_RUNNER[@]}" bash -c 'printf %s "${JAVA_HOME:-}"')"
MVN=(env JAVA_HOME="$MVN_JAVA_HOME" "$MVN_BIN")
DOTNET_VERSION="${DOTNET_VERSION:-10}"
heavy_runner_for dotnet "dotnet@$DOTNET_VERSION"
DOTNET_BIN="$("${HEAVY_RUNNER[@]}" bash -c 'command -v dotnet')"
DOTNET=("$DOTNET_BIN")
heavy_log "mvn at $MVN_BIN (JAVA_HOME=$MVN_JAVA_HOME), dotnet at $DOTNET_BIN"
# Ruby and Bundler, the way bundler.sh finds them; resolved to a binary for
# the same reason as mvn.
RUBY_VERSION="${RUBY_VERSION:-3.3}"
BUNDLER_VERSION="${BUNDLER_VERSION:-4.0.17}"
heavy_runner_for ruby "ruby@$RUBY_VERSION"
RUBY_BIN_DIR="$(dirname "$("${HEAVY_RUNNER[@]}" bash -c 'command -v ruby')")"
# Install into a work-local GEM_HOME rather than the interpreter's own. A
# distribution ruby — which is what a CI runner resolves to — keeps its gems in
# a root-owned directory (/var/lib/gems/<abi> on Ubuntu), so `gem install`
# there is a `Gem::FilePermissionError` and the suite dies at its first step,
# before it has proved anything. A private prefix also keeps this run from
# writing to a developer's machine, which it has no business doing.
export GEM_HOME="$HEAVY_WORK/gems"
export GEM_PATH="$GEM_HOME"
mkdir -p "$GEM_HOME"
if ! "$RUBY_BIN_DIR/gem" list -i bundler -v "$BUNDLER_VERSION" >/dev/null 2>&1; then
  heavy_log "Installing bundler $BUNDLER_VERSION into $GEM_HOME"
  "$RUBY_BIN_DIR/gem" install bundler -v "$BUNDLER_VERSION" --no-document >/dev/null
fi
# `bundle` is in the prefix it was installed into, not beside the interpreter,
# and it is run *by* that interpreter rather than executed. RubyGems writes its
# binstubs as an sh/ruby polyglot whose sh half is `exec "${0%/*}/ruby"` — the
# interpreter is expected to sit beside the binstub, which is true in a
# ruby's own GEM_HOME and false in the private prefix above: executing it
# directly is `exec: …/gems/bin/ruby: not found`, exit 127 before bundler
# starts. Naming the interpreter skips the sh half entirely (the polyglot's
# `=begin`/`=end` hides it from ruby), and no PATH can fix it, because the
# path the sh half computes is the binstub's own directory.
BUNDLE=("$RUBY_BIN_DIR/ruby" "$GEM_HOME/bin/bundle" "_${BUNDLER_VERSION}_")
# micromamba, as conda.sh gets it: one archive, cached across runs.
MICROMAMBA_VERSION="${MICROMAMBA_VERSION:-2.9.0}"
MM_DIR="$(heavy_cached_dir "micromamba-$MICROMAMBA_VERSION" \
  "https://micro.mamba.pm/api/micromamba/linux-64/$MICROMAMBA_VERSION" tar.bz2)"
MM="$MM_DIR/bin/micromamba"
[[ -x "$MM" ]] || heavy_fail "micromamba was not where the archive was expected to put it ($MM)"
# Terraform, as terraform.sh gets it.
TERRAFORM_VERSION="${TERRAFORM_VERSION:-1.16.2}"
heavy_runner_for terraform "terraform@$TERRAFORM_VERSION"
TF=("${HEAVY_RUNNER[@]}" terraform)
TF_TAP_PORT="${HEAVY_TF_TAP_PORT:-8121}"

GH_REG="github-$HEAVY_RUN"
NPM_REG="npm-$HEAVY_RUN"
PIP_REG="pypi-$HEAVY_RUN"
CARGO_REG="cargo-$HEAVY_RUN"
GO_REG="go-$HEAVY_RUN"
MVN_REG="mvn-$HEAVY_RUN"
NUGET_REG="nuget-$HEAVY_RUN"
GEMS_REG="gems-$HEAVY_RUN"
CONDA_REG="conda-$HEAVY_RUN"
TF_REG="tf-$HEAVY_RUN"
# One dependency-free version of each, so the client's resolution is the
# listing and the artifact, nothing else.
CRATE="${HEAVY_CARGO_CRATE:-unicode-xid}"
CRATE_VERSION="${HEAVY_CARGO_VERSION:-0.2.5}"
GO_MODULE="${HEAVY_GO_MODULE:-github.com/google/uuid}"
GO_VERSION="${HEAVY_GO_VERSION:-v1.5.0}"
MVN_GROUP="${HEAVY_MAVEN_GROUP:-org.apache.commons}"
MVN_ARTIFACT="${HEAVY_MAVEN_ARTIFACT:-commons-lang3}"
MVN_VERSION="${HEAVY_MAVEN_VERSION:-3.12.0}"
MVN_GROUP_PATH="${MVN_GROUP//.//}"
NUGET_PKG="${HEAVY_NUGET_PKG:-newtonsoft.json}"
NUGET_VERSION="${HEAVY_NUGET_VERSION:-13.0.3}"
GEM="${HEAVY_GEM:-rake}"
GEM_VERSION="${HEAVY_GEM_VERSION:-13.2.1}"
CONDA_PKG="${HEAVY_CONDA_PKG:-_libgcc_mutex}"
CONDA_FILE="${HEAVY_CONDA_FILE:-_libgcc_mutex-0.1-conda_forge.tar.bz2}"
CONDA_SUBDIR="${HEAVY_CONDA_SUBDIR:-linux-64}"
TF_PROVIDER="${HEAVY_TF_PROVIDER:-hashicorp/null}"
TF_PROVIDER_VERSION="${HEAVY_TF_PROVIDER_VERSION:-3.2.2}"
TF_NS="${TF_PROVIDER%%/*}"
TF_TYPE="${TF_PROVIDER##*/}"

NPM_PKG="${HEAVY_NPM_PKG:-left-pad}"
NPM_VERSION="${HEAVY_NPM_VERSION:-1.3.0}"
# A version upstream has and this instance does not: what a synthesised
# listing must *not* name.
NPM_UNHELD_VERSION="${HEAVY_NPM_UNHELD_VERSION:-1.2.0}"
PIP_PKG="${HEAVY_PIP_PKG:-six}"
PIP_VERSION="${HEAVY_PIP_VERSION:-1.17.0}"
PIP_WHEEL="${HEAVY_PIP_WHEEL:-six-1.17.0-py2.py3-none-any.whl}"
TOOL="${HEAVY_MISE_TOOL:-github:cli/cli}"
TOOL_VERSION="${HEAVY_MISE_VERSION:-2.60.0}"
# A tag upstream has and this instance does not.
TOOL_UNHELD_VERSION="${HEAVY_MISE_UNHELD_VERSION:-2.59.0}"
OWNER_REPO="${TOOL#github:}"
AIRGAP_PORT="${HEAVY_AIRGAP_PORT:-8120}"
# RFC 0048 §6.P obs. 9: a Temurin JRE (52 MB, github.com → release-assets),
# locked by URL as `mise lock` writes it; probed in the GA linux/x86_64
# document on 2026-11-14.
MJ_REG="mise-java-$HEAVY_RUN"
MJ_JRE="${HEAVY_MJ_JRE:-temurin-jre-21.0.6+7.0.LTS}"
MJ_URL="${HEAVY_MJ_URL:-https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.6%2B7/OpenJDK21U-jre_x64_linux_hotspot_21.0.6_7.tar.gz}"
MJ_SHA="${HEAVY_MJ_SHA:-7fc9d6837da5fa1f12e0f41901fd70a73154914b8c8ecbbcad2d44176a989937}"

# apk: the kind whose *listing* the estate can compose and sign (RFC 0026
# §6.10). The coordinate is the file name, so the held package and the one the
# bundle does not carry are two real versions of the same name on one branch.
APK_REG="apk-$HEAVY_RUN"
APK_BRANCH="${HEAVY_APK_BRANCH:-v3.22}"
APK_ARCH="x86_64"
APK_DIR="$APK_BRANCH/main/$APK_ARCH"
APK_PKG="${HEAVY_APK_PKG:-busybox}"
APK_VERSION="${HEAVY_APK_VERSION:-1.37.0-r20}"
# A package upstream has and this instance does not: what a composed index
# must *not* name.
APK_UNHELD="${HEAVY_APK_UNHELD:-musl-utils}"
APK_KEY_NAME="estate-$HEAVY_RUN@batlehub.test-5f3a1c2e.rsa.pub"

# devfile (RFC 0035 §6.8): one stack version, carried as its two files — the
# OCI manifest and the devfile layer — and pulled on the far side by the real
# `registry-library`, through the indexes the disconnected instance composes.
# The client asks for `/v2/…` at the host root, so the disconnected config
# binds the registry to `devfile.localhost`.
DEVFILE_REG="devfile-$HEAVY_RUN"
DEVFILE_STACK="${HEAVY_DEVFILE_STACK:-nodejs}"
DEVFILE_VERSION="${HEAVY_DEVFILE_VERSION:-2.2.1}"

# helm (RFC 0029 §6.11): one chart version, carried as its archive and its
# `.prov`, and pulled on the far side by the real `helm` through an
# `index.yaml` composed from the archive's own `Chart.yaml` — `--verify`
# included, so the provenance file is proven byte-exact across the gap.
HELM_REG="helm-$HEAVY_RUN"
HELM_CHART="${HEAVY_HELM_CHART:-cert-manager}"
HELM_VERSION="${HEAVY_HELM_VERSION:-v1.21.2}"
# A version upstream has and the bundle does not: what the index must not name.
HELM_UNHELD="${HEAVY_HELM_UNHELD:-v1.20.0}"
HELM_KEYRING_URL="https://cert-manager.io/public-keys/cert-manager-keyring-2021-09-20-1020CF3C033D4F35BAE1C19E1226061C665DF13E.gpg"

# The estate's own index-signing key, generated per run. `\n` escapes rather
# than newlines: the loader expands `${VAR}` into the TOML *source*, where a
# raw newline inside a basic string is a parse error.
heavy_need openssl "openssl (the estate's apk index signing key)"
APK_SIGNING_KEY_PEM="$(openssl genrsa 2048 2>/dev/null | sed ':a;N;$!ba;s/\n/\\n/g')"
[[ -n "$APK_SIGNING_KEY_PEM" ]] || heavy_fail "openssl genrsa produced nothing"
export APK_SIGNING_KEY_PEM

# The measurement rows, printed at the end and copied into 0008-bis §13.1.
MEASURE_FILE="$HEAVY_WORK/measure.txt"
: > "$MEASURE_FILE"
measure() { printf '%s\n' "$*" | tee -a "$MEASURE_FILE"; }

# The client-side egress denial, as in mise.sh §4: a proxy on a closed port,
# with the loopback exempted so the tap is reachable. Named once because all
# four variables have to name the *same* closed port — a typo in one of them
# leaves that scheme reaching the real internet, and the phase still passes.
CLOSED_PROXY="http://127.0.0.1:1"
LOOPBACK_DIRECT="127.0.0.1,localhost"
DENY=(env HTTP_PROXY="$CLOSED_PROXY" HTTPS_PROXY="$CLOSED_PROXY"
      http_proxy="$CLOSED_PROXY" https_proxy="$CLOSED_PROXY"
      NO_PROXY="$LOOPBACK_DIRECT" no_proxy="$LOOPBACK_DIRECT")

# The phase marks. Each names a `heavy_mark`, the client's output file, and
# every `heavy_wire_*_after` assertion about that phase — the three have to
# agree, and a mark spelled one way at the top of a phase and another way in
# its assertions is an assertion that quietly matches nothing.
MARK_MISE_NOLOCK="mise-nolock"
MARK_CARGO_SYNTH="cargo-synth"
MARK_GO_SYNTH="go-synth"
MARK_MVN_SYNTH="mvn-synth"
MARK_BUNDLE_SYNTH="bundle-synth"
MARK_CONDA_SYNTH="conda-synth"
MARK_TERRAFORM_SYNTH="terraform-synth"
MARK_APK_REFUSED="apk-refused"
MARK_APK_SYNTH="apk-synth"

# ── 0. The connected side: seed one version of each, export a bundle ────────

heavy_forge_auth_config tests/heavy/config.airgap.toml
heavy_start_server "$HEAVY_CONFIG"

cargo build --quiet -p batlehub-cli >"$HEAVY_WORK/cli-build.txt" 2>&1 \
  || { cat "$HEAVY_WORK/cli-build.txt" >&2; heavy_fail "the CLI did not build"; }
CLI="$(cargo metadata --format-version 1 --no-deps \
  | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')/debug/batlehub-cli"
[[ -x "$CLI" ]] || heavy_fail "no batlehub-cli binary at $CLI"
export BATLEHUB_SERVER="$HEAVY_BASE"
export BATLEHUB_TOKEN="$ADMIN_TOKEN"

# The forge entry comes from a lock, the way RFC 0008 §4.2 means it to. The
# npm and PyPI entries are appended by hand: a plan is a list of proxy paths
# and `mise plan` only reads a mise.lock, so the two package registries have
# no planner yet — which is itself a row for 0008-bis (its §6.4 CLI item).
ASSET_URL="https://github.com/$OWNER_REPO/releases/download/v$TOOL_VERSION/gh_${TOOL_VERSION}_linux_amd64.tar.gz"
cat > "$HEAVY_WORK/mise.lock" <<EOF
[[tools."$TOOL"]]
version = "$TOOL_VERSION"
backend = "$TOOL"

[tools."$TOOL"."platforms.linux-x64"]
url = "$ASSET_URL"

[[tools.java]]
version = "$MJ_JRE"
backend = "core:java"

[tools.java."platforms.linux-x64"]
checksum = "sha256:$MJ_SHA"
url = "$MJ_URL"
EOF
"$CLI" mise plan --lock "$HEAVY_WORK/mise.lock" --platform linux-x64 \
  -o "$HEAVY_WORK/plan.json" >"$HEAVY_WORK/plan.txt" 2>"$HEAVY_WORK/plan.err" \
  || { cat "$HEAVY_WORK/plan.txt" "$HEAVY_WORK/plan.err" >&2; heavy_fail "mise plan failed"; }
python3 - "$HEAVY_WORK/plan.json" "$NPM_REG" "$NPM_PKG" "$NPM_VERSION" "$PIP_REG" "$PIP_PKG" "$PIP_VERSION" "$PIP_WHEEL" \
  "$CARGO_REG" "$CRATE" "$CRATE_VERSION" "$GO_REG" "$GO_MODULE" "$GO_VERSION" \
  "$MVN_REG" "$MVN_GROUP" "$MVN_ARTIFACT" "$MVN_VERSION" "$NUGET_REG" "$NUGET_PKG" "$NUGET_VERSION" \
  "$GEMS_REG" "$GEM" "$GEM_VERSION" "$CONDA_REG" "$CONDA_PKG" "$CONDA_FILE" "$CONDA_SUBDIR" \
  "$TF_REG" "$TF_NS" "$TF_TYPE" "$TF_PROVIDER_VERSION" <<'PY'
import json, sys
(path, npm_reg, npm_pkg, npm_v, pip_reg, pip_pkg, pip_v, wheel,
 cargo_reg, crate, crate_v, go_reg, module, go_v,
 mvn_reg, group, artifact, mvn_v, nuget_reg, nuget_pkg, nuget_v,
 gems_reg, gem, gem_v, conda_reg, conda_pkg, conda_file, conda_subdir,
 tf_reg, tf_ns, tf_type, tf_v) = sys.argv[1:]
plan = json.load(open(path))
assert any(e.get("proxy_path") for e in plan["entries"]), plan
group_path = group.replace(".", "/")
def entry(tool, version, reg, kind, key, proxy_path, url):
    return {"tool": tool, "version": version, "platform": "any", "url": url,
            "registry": {"name": reg, "type": kind}, "key": key, "proxy_path": proxy_path}
plan["entries"] += [
    entry(f"cargo:{crate}", crate_v, cargo_reg, "cargo", f"{cargo_reg}/{crate}/{crate_v}",
          f"/proxy/{cargo_reg}/{crate}/{crate_v}/download",
          f"https://static.crates.io/crates/{crate}/{crate}-{crate_v}.crate"),
    entry(f"go:{module}", go_v, go_reg, "goproxy", f"{go_reg}/{module}/{go_v}",
          f"/proxy/{go_reg}/{module}/@v/{go_v}.zip", f"https://proxy.golang.org/{module}/@v/{go_v}.zip"),
    entry(f"go:{module} (mod)", go_v, go_reg, "goproxy", f"{go_reg}/{module}/{go_v}",
          f"/proxy/{go_reg}/{module}/@v/{go_v}.mod", f"https://proxy.golang.org/{module}/@v/{go_v}.mod"),
    entry(f"maven:{group}:{artifact}", mvn_v, mvn_reg, "maven", f"{mvn_reg}/{group}:{artifact}/{mvn_v}",
          f"/proxy/{mvn_reg}/maven2/{group_path}/{artifact}/{mvn_v}/{artifact}-{mvn_v}.jar",
          f"https://repo1.maven.org/maven2/{group_path}/{artifact}/{mvn_v}/{artifact}-{mvn_v}.jar"),
    entry(f"maven:{group}:{artifact} (pom)", mvn_v, mvn_reg, "maven", f"{mvn_reg}/{group}:{artifact}/{mvn_v}",
          f"/proxy/{mvn_reg}/maven2/{group_path}/{artifact}/{mvn_v}/{artifact}-{mvn_v}.pom",
          f"https://repo1.maven.org/maven2/{group_path}/{artifact}/{mvn_v}/{artifact}-{mvn_v}.pom"),
    entry(f"nuget:{nuget_pkg}", nuget_v, nuget_reg, "nuget", f"{nuget_reg}/{nuget_pkg}/{nuget_v}",
          f"/proxy/{nuget_reg}/nuget/v3/flat/{nuget_pkg}/{nuget_v}/{nuget_pkg}.{nuget_v}.nupkg",
          f"https://api.nuget.org/v3-flatcontainer/{nuget_pkg}/{nuget_v}/{nuget_pkg}.{nuget_v}.nupkg"),
    entry(f"gem:{gem}", gem_v, gems_reg, "rubygems", f"{gems_reg}/{gem}/{gem_v}",
          f"/proxy/{gems_reg}/gems/{gem}-{gem_v}.gem", f"https://rubygems.org/gems/{gem}-{gem_v}.gem"),
    entry(f"conda:{conda_pkg}", "0.1", conda_reg, "conda", f"{conda_reg}/{conda_pkg}/0.1",
          f"/proxy/{conda_reg}/{conda_subdir}/{conda_file}",
          f"https://conda.anaconda.org/conda-forge/{conda_subdir}/{conda_file}"),
]
# A provider is three artifacts (0008-bis §13.7): the archive, and the
# checksum list and its signature that Terraform verifies it against.
tf_prefix = f"/proxy/{tf_reg}/v1/providers/{tf_ns}/{tf_type}/{tf_v}"
tf_key = f"{tf_reg}/providers/{tf_ns}/{tf_type}/{tf_v}"
tf_release = f"https://releases.hashicorp.com/terraform-provider-{tf_type}/{tf_v}/terraform-provider-{tf_type}_{tf_v}"
plan["entries"] += [
    entry(f"terraform:{tf_ns}/{tf_type}", tf_v, tf_reg, "terraform", tf_key,
          f"{tf_prefix}/artifact/linux/amd64", f"{tf_release}_linux_amd64.zip"),
    entry(f"terraform:{tf_ns}/{tf_type} (shasums)", tf_v, tf_reg, "terraform", tf_key,
          f"{tf_prefix}/shasums", f"{tf_release}_SHA256SUMS"),
    entry(f"terraform:{tf_ns}/{tf_type} (shasums.sig)", tf_v, tf_reg, "terraform", tf_key,
          f"{tf_prefix}/shasums.sig", f"{tf_release}_SHA256SUMS.sig"),
]
plan["entries"] += [
    {
        "tool": f"npm:{npm_pkg}", "version": npm_v, "platform": "any",
        "url": f"https://registry.npmjs.org/{npm_pkg}/-/{npm_pkg}-{npm_v}.tgz",
        "registry": {"name": npm_reg, "type": "npm"},
        "key": f"{npm_reg}/{npm_pkg}/{npm_v}",
        "proxy_path": f"/proxy/{npm_reg}/{npm_pkg}/{npm_v}/tarball",
    },
    {
        "tool": f"pypi:{pip_pkg}", "version": pip_v, "platform": "any",
        "url": f"https://files.pythonhosted.org/packages/{wheel}",
        "registry": {"name": pip_reg, "type": "pypi"},
        "key": f"{pip_reg}/{pip_pkg}/{pip_v}",
        "proxy_path": f"/proxy/{pip_reg}/packages/{wheel}",
    },
]
json.dump(plan, open(path, "w"), indent=2)
print(f"plan: {len(plan['entries'])} entries")
PY
# The `.apk`, appended on its own because its coordinate is read out of the
# file name rather than declared: the plan entry, the cache key and the line the
# composed index will carry all have to agree on `{name}-{version}` (RFC 0026
# §4.3), so it is spelled once here and derived everywhere else.
APK_ENTRY_PATH="$APK_DIR/$APK_PKG-$APK_VERSION.apk"
APK_REG="$APK_REG" APK_ENTRY_PATH="$APK_ENTRY_PATH" APK_PKG="$APK_PKG" \
APK_VERSION="$APK_VERSION" python3 - "$HEAVY_WORK/plan.json" <<'PY' \
  || heavy_fail "could not add the apk entry to the plan"
import json, os, sys
path = sys.argv[1]
reg, entry_path = os.environ["APK_REG"], os.environ["APK_ENTRY_PATH"]
pkg, version = os.environ["APK_PKG"], os.environ["APK_VERSION"]
plan = json.load(open(path))
plan["entries"].append({
    "tool": f"apk:{pkg}", "version": version, "platform": "any",
    "url": f"https://dl-cdn.alpinelinux.org/alpine/{entry_path}",
    "registry": {"name": reg, "type": "apk"},
    "key": f"{reg}/{pkg}/{version}",
    "proxy_path": f"/proxy/{reg}/apk/{entry_path}",
})
json.dump(plan, open(path, "w"), indent=2)
PY
# The two files of one devfile stack version. The manifest by tag, and the
# devfile through the REST route — the same layer the OCI route serves by
# digest, filed under the same key (`layer/devfile.yaml`).
DEVFILE_REG="$DEVFILE_REG" DEVFILE_STACK="$DEVFILE_STACK" DEVFILE_VERSION="$DEVFILE_VERSION" \
  python3 - "$HEAVY_WORK/plan.json" <<'PY' || heavy_fail "could not add the devfile entries to the plan"
import json, os, sys
path = sys.argv[1]
reg, stack, v = os.environ["DEVFILE_REG"], os.environ["DEVFILE_STACK"], os.environ["DEVFILE_VERSION"]
plan = json.load(open(path))
plan["entries"] += [
    {"tool": f"devfile:{stack} (manifest)", "version": v, "platform": "any",
     "url": f"https://registry.devfile.io/v2/devfile-catalog/{stack}/manifests/{v}",
     "registry": {"name": reg, "type": "devfile"}, "key": f"{reg}/{stack}/{v}/manifest",
     "proxy_path": f"/proxy/{reg}/v2/devfile-catalog/{stack}/manifests/{v}"},
    {"tool": f"devfile:{stack}", "version": v, "platform": "any",
     "url": f"https://registry.devfile.io/devfiles/{stack}/{v}",
     "registry": {"name": reg, "type": "devfile"}, "key": f"{reg}/{stack}/{v}/layer/devfile.yaml",
     "proxy_path": f"/proxy/{reg}/devfiles/{stack}/{v}"},
]
json.dump(plan, open(path, "w"), indent=2)
PY
# The chart archive and its provenance file: two artifacts of one version.
HELM_REG="$HELM_REG" HELM_CHART="$HELM_CHART" HELM_VERSION="$HELM_VERSION" \
  python3 - "$HEAVY_WORK/plan.json" <<'PY' || heavy_fail "could not add the helm entries to the plan"
import json, os, sys
path = sys.argv[1]
reg, chart, v = os.environ["HELM_REG"], os.environ["HELM_CHART"], os.environ["HELM_VERSION"]
plan = json.load(open(path))
for artifact, suffix in (("chart", ""), ("prov", ".prov")):
    plan["entries"].append({
        "tool": f"helm:{chart}{' (prov)' if suffix else ''}", "version": v, "platform": "any",
        "url": f"https://charts.jetstack.io/charts/{chart}-{v}.tgz{suffix}",
        "registry": {"name": reg, "type": "helm"}, "key": f"{reg}/{chart}/{v}/{artifact}",
        "proxy_path": f"/proxy/{reg}/helm/charts/{chart}-{v}.tgz{suffix}",
    })
json.dump(plan, open(path, "w"), indent=2)
PY
heavy_log "AIRGAP-PLAN-OK ($(grep -c '"proxy_path"' "$HEAVY_WORK/plan.json") planned paths)"

"$CLI" mise seed --plan "$HEAVY_WORK/plan.json" >"$HEAVY_WORK/seed.txt" 2>"$HEAVY_WORK/seed.err" \
  || { cat "$HEAVY_WORK/seed.txt" "$HEAVY_WORK/seed.err" >&2; heavy_fail "mise seed failed — a planned path the server does not answer"; }
heavy_log "AIRGAP-SEED-OK ($(head -1 "$HEAVY_WORK/seed.txt"))"

head -c 32 /dev/urandom | od -An -tx1 | tr -d " \n" > "$HEAVY_WORK/estate.key"
"$CLI" --json mise export --plan "$HEAVY_WORK/plan.json" \
  --sign-key "$HEAVY_WORK/estate.key" -o "$HEAVY_WORK/estate.bhub" --include-mise-registry \
  --bundle-id "heavy-airgap-$HEAVY_RUN" >"$HEAVY_WORK/export.json" 2>"$HEAVY_WORK/export.err" \
  || { cat "$HEAVY_WORK/export.json" "$HEAVY_WORK/export.err" >&2; heavy_fail "mise export failed"; }
BLOBS="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["blobs"])' "$HEAVY_WORK/export.json")"
[[ "$BLOBS" -eq 21 ]] || { cat "$HEAVY_WORK/export.json" "$HEAVY_WORK/export.err" >&2; heavy_fail "the bundle carried $BLOBS blob(s), expected 21 (asset, the JRE, tarball, wheel, crate, zip, mod, jar, pom, nupkg, gem, conda package, provider archive, its checksum list and signature, the .apk, a devfile stack's manifest and devfile, a chart archive and its .prov, and mise's raw registry archive — RFC 0045 §15 Q3)"; }
# `-L` follows a redirect, and the CDN redirects; `--proto-redir` pins the
# redirect chain to HTTPS so a downgrade cannot slip a plain-HTTP hop into a
# download that goes straight into `tar`. A wrapper rather than the flags
# spliced in at each call site, for the reason `marketplace.sh` records: an
# array splat is opaque to the rule that checks for this, and a call site that
# names the wrapper cannot omit half of the pair.
fetch_https() {
  curl -fsSL --proto '=https' --proto-redir '=https' "$@"
  return $?
}

# The keyring `helm pull --verify` checks the carried .prov against, fetched
# while there is still a network to fetch it from.
fetch_https -o "$HEAVY_WORK/helm-keyring.gpg" "$HELM_KEYRING_URL" \
  || heavy_fail "could not fetch cert-manager's keyring"
# The export read the provider's download document and carried its facts.
python3 - "$HEAVY_WORK/estate.bhub" "$TF_REG" <<'PY' || heavy_fail "the manifest does not carry the provider's signing keys (0008-bis §13.7)"
import json, sys, tarfile
bundle, tf_reg = sys.argv[1:]
with tarfile.open(bundle) as t:
    entries = json.load(t.extractfile("manifest.json"))["entries"]
archives = [e for e in entries if e["registry"] == tf_reg and e["key"].endswith("/linux/amd64")]
assert len(archives) == 1, [e["key"] for e in entries if e["registry"] == tf_reg]
facts = archives[0].get("facts", {}).get("terraform", {})
keys = facts.get("signing_keys", {}).get("gpg_public_keys", [])
assert keys and all(k.get("key_id") and k.get("ascii_armor") for k in keys), facts
print(f"provider facts: protocols={facts.get('protocols')} keys={[k['key_id'] for k in keys]}")
PY
# …and read the JRE's row off the mise-java document, so the disconnected side
# can list what it holds (RFC 0048 §6.5).
python3 - "$HEAVY_WORK/estate.bhub" "$MJ_REG" "$MJ_URL" <<'PY' || heavy_fail "the manifest does not carry the JRE's mise-java row"
import json, sys, tarfile
bundle, reg, url = sys.argv[1:]
with tarfile.open(bundle) as t:
    entries = json.load(t.extractfile("manifest.json"))["entries"]
jres = [e for e in entries if e["registry"] == reg]
assert len(jres) == 1, [e["key"] for e in jres]
facts = jres[0].get("facts", {}).get("mise-java", {})
assert facts.get("row", {}).get("url") == url, facts
assert facts.get("platforms") == ["ga/linux/x86_64"], facts
print(f"mise-java facts: {jres[0]['version']} on {facts['platforms']}")
PY
export HEAVY_BUNDLE_PUBKEY="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["signer_key"])' "$HEAVY_WORK/export.json")"
heavy_log "AIRGAP-EXPORT-OK ($BLOBS blobs, signed by ${HEAVY_BUNDLE_PUBKEY:0:8}…)"

# Maven needs its plugins to resolve anything, and a disconnected instance
# holds none of them: the local repository is warmed against the *connected*
# instance first, the way `maven.sh` does, and copied for the disconnected
# run with the artifact under test removed. What the disconnected run then
# needs is exactly the listing and the two files the bundle carried.
heavy_log "Warming a Maven local repository against the connected instance (plugins and $MVN_ARTIFACT $MVN_VERSION)"
mkdir -p "$HEAVY_WORK/mvn-warm-project"
cat >"$HEAVY_WORK/settings-connected.xml" <<EOF
<settings>
  <mirrors>
    <mirror>
      <!-- The same id as the disconnected settings: Maven records which
           repository each cached file came from (_remote.repositories) and
           re-verifies a file against a repository it does not know. -->
      <id>airgap</id>
      <mirrorOf>*</mirrorOf>
      <url>$HEAVY_BASE/proxy/$MVN_REG/maven2</url>
    </mirror>
  </mirrors>
</settings>
EOF
cat >"$HEAVY_WORK/mvn-warm-project/pom.xml" <<EOF
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>example</groupId>
  <artifactId>warm</artifactId>
  <version>0.0.0</version>
  <dependencies>
    <dependency>
      <groupId>$MVN_GROUP</groupId>
      <artifactId>$MVN_ARTIFACT</artifactId>
      <version>$MVN_VERSION</version>
    </dependency>
  </dependencies>
</project>
EOF
(cd "$HEAVY_WORK/mvn-warm-project" && "${MVN[@]}" -B -q -s "$HEAVY_WORK/settings-connected.xml" \
  -Dmaven.repo.local="$HEAVY_WORK/mvn-warm" dependency:resolve) >"$HEAVY_WORK/mvn-warm.txt" 2>&1 \
  || { tail -30 "$HEAVY_WORK/mvn-warm.txt" >&2; heavy_fail "mvn dependency:resolve through the connected instance failed"; }
heavy_log "MVN-WARM-OK"

# ── 1. The disconnected side, behind the tap ────────────────────────────────

# On a copy: the second half flips `synthesise_listings` and reloads, and
# the checked-in file must not change under a run.
AG_CONFIG="$HEAVY_WORK/config.airgap-disconnected.toml"
cp tests/heavy/config.airgap-disconnected.toml "$AG_CONFIG"
heavy_start_second_server "$AG_CONFIG" "$AIRGAP_PORT"
AG_BASE="$HEAVY_BASE2"

# The tap in front of the *disconnected* instance: every client below is
# pointed at it, so the transcript is what they asked a server with no
# route out.
python3 tests/heavy/http_tap.py "$HEAVY_LOG" "$HEAVY_TAP_PORT" "$AIRGAP_PORT" >"$HEAVY_WORK/tap.err" 2>&1 &
HEAVY_TAP_PID=$!
for _ in $(seq 1 30); do
  curl -s -o /dev/null "$HEAVY_TAP_BASE/healthz" && break
  sleep 1
done
curl -s -o /dev/null "$HEAVY_TAP_BASE/healthz" \
  || { cat "$HEAVY_WORK/tap.err" >&2; heavy_fail "the tap never came up on $HEAVY_TAP_PORT"; }
heavy_log "Tap listening on $HEAVY_TAP_PORT -> $AIRGAP_PORT (the disconnected instance)"

# A second tap, TLS, in front of the same instance: Terraform reaches a
# registry only on a host of its own and only over https (terraform.sh),
# and `localhost` is bound to the Terraform registry in the disconnected
# config. Self-signed, trusted for this run through SSL_CERT_FILE.
export HEAVY_TAP_HOST=localhost
TF_CERT="$(heavy_self_signed localhost)"
python3 tests/heavy/http_tap.py "$HEAVY_LOG" "$TF_TAP_PORT" "$AIRGAP_PORT" "$TF_CERT" "$HEAVY_WORK/tls-key.pem" \
  >"$HEAVY_WORK/tf-tap.err" 2>&1 &
HEAVY_EXTRA_PIDS+=($!)
TF_HOST="localhost:$TF_TAP_PORT"
for _ in $(seq 1 30); do
  curl -s -o /dev/null --cacert "$TF_CERT" "https://$TF_HOST/healthz" && break
  sleep 1
done
curl -s -o /dev/null --cacert "$TF_CERT" "https://$TF_HOST/healthz" \
  || { cat "$HEAVY_WORK/tf-tap.err" >&2; heavy_fail "the TLS tap never came up on $TF_TAP_PORT"; }
heavy_log "TLS tap listening on $TF_TAP_PORT -> $AIRGAP_PORT (Terraform's host)"

BATLEHUB_SERVER="$AG_BASE" "$CLI" mise import "$HEAVY_WORK/estate.bhub" \
  >"$HEAVY_WORK/import.txt" 2>"$HEAVY_WORK/import.err" \
  || { cat "$HEAVY_WORK/import.txt" "$HEAVY_WORK/import.err" >&2; heavy_fail "mise import failed"; }
grep -q "signature ok" "$HEAVY_WORK/import.txt" \
  || { cat "$HEAVY_WORK/import.txt" >&2; heavy_fail "the import did not verify the signature"; }
heavy_log "AIRGAP-IMPORT-OK ($(head -1 "$HEAVY_WORK/import.txt"))"

# Held, by the read path: the three artifacts answer 200 from an instance
# that cannot dial. This is the premise of every row below.
for p in "/proxy/$NPM_REG/$NPM_PKG/$NPM_VERSION/tarball" \
         "/proxy/$PIP_REG/packages/$PIP_WHEEL" \
         "/proxy/$APK_REG/apk/$APK_DIR/$APK_PKG-$APK_VERSION.apk" \
         "/proxy/$GH_REG/$OWNER_REPO/releases/download/v$TOOL_VERSION/gh_${TOOL_VERSION}_linux_amd64.tar.gz" \
         "/proxy/$CARGO_REG/$CRATE/$CRATE_VERSION/download" \
         "/proxy/$GO_REG/$GO_MODULE/@v/$GO_VERSION.zip" \
         "/proxy/$GO_REG/$GO_MODULE/@v/$GO_VERSION.mod" \
         "/proxy/$MVN_REG/maven2/$MVN_GROUP_PATH/$MVN_ARTIFACT/$MVN_VERSION/$MVN_ARTIFACT-$MVN_VERSION.jar" \
         "/proxy/$MVN_REG/maven2/$MVN_GROUP_PATH/$MVN_ARTIFACT/$MVN_VERSION/$MVN_ARTIFACT-$MVN_VERSION.pom" \
         "/proxy/$NUGET_REG/nuget/v3/flat/$NUGET_PKG/$NUGET_VERSION/$NUGET_PKG.$NUGET_VERSION.nupkg" \
         "/proxy/$GEMS_REG/gems/$GEM-$GEM_VERSION.gem" \
         "/proxy/$CONDA_REG/$CONDA_SUBDIR/$CONDA_FILE" \
         "/proxy/$MJ_REG/mise-java/dl/${MJ_URL#https://}"; do
  # (the devfile stack is asserted in §7f, where the listing its routes read
  # through exists — both of them resolve the version through the index)
  code="$(curl -s -o /dev/null -w "$HTTP_CODE_FMT" -H "Authorization: Bearer $ADMIN_TOKEN" "$AG_BASE$p")"
  [[ "$code" == "200" ]] || heavy_fail "the disconnected instance answered $code on $p, which the bundle carried"
done
heavy_log "AIRGAP-HELD-OK (all thirteen artifacts 200 on the disconnected instance)"

NPM_URL="$HEAVY_TAP_BASE/proxy/$NPM_REG/"
PIP_SIMPLE="$HEAVY_TAP_BASE/proxy/$PIP_REG/simple/"
PIP_WHEEL_URL="$HEAVY_TAP_BASE/proxy/$PIP_REG/packages/$PIP_WHEEL"
GH_PROXY="$HEAVY_TAP_BASE/proxy/$GH_REG"

# npm: anonymous reads are allowed by the config, so no token; its cache
# inside the run, one per row, so nothing answers from memory.
export NPM_CONFIG_USERCONFIG="$HEAVY_WORK/npmrc"
cat > "$NPM_CONFIG_USERCONFIG" <<EOF
registry=$NPM_URL
update-notifier=false
fund=false
audit=false
EOF

# run_client <label> <log> <cmd...> — run under egress denial, keep the
# output and the exit code, and time it.
run_client() {
  local label="$1" log="$2"
  shift 2
  local t0 t1
  t0=$(date +%s)
  set +e
  "${DENY[@]}" "$@" >"$log" 2>&1
  CLIENT_RC=$?
  set -e
  t1=$(date +%s)
  CLIENT_SECS=$((t1 - t0))
  heavy_log "$label: exit $CLIENT_RC after ${CLIENT_SECS}s"
}

# ── 1b. RFC 0015-bis §6.P case 13: an organisation, disconnected ───────────
#
# The admin creates `acme` on this side, attaches `@acme` on a local registry
# and makes bob a maintainer; bob publishes `@acme/offline` with npm and a
# cold-cache `npm install` of it succeeds — both clients under egress denial,
# and nothing in the transcript or in the miss log reaches an upstream.
heavy_mark "orgs-offline"
ORG_REG="npm-orgs-$HEAVY_RUN"
org_call() {  # <expected> <token> <method> <path> [json]
  local want="$1" token="$2" method="$3" path="$4" data="${5:-}" got
  got="$(curl -s -o "$HEAVY_WORK/org-call.json" -w "$HTTP_CODE_FMT" -X "$method" \
    -H "Authorization: Bearer $token" ${data:+-H "Content-Type: application/json" -d "$data"} \
    "$HEAVY_TAP_BASE$path")"
  [[ "$got" == "$want" ]] || { cat "$HEAVY_WORK/org-call.json" >&2; heavy_fail "case 13: $method $path answered $got, expected $want"; }
}
org_call 201 "$ADMIN_TOKEN" POST /api/v1/orgs '{"slug":"acme"}'
org_call 201 "$ADMIN_TOKEN" POST /api/v1/orgs/acme/namespaces "{\"registry\":\"$ORG_REG\",\"prefix\":\"@acme\"}"
org_call 204 "$ADMIN_TOKEN" PUT /api/v1/orgs/acme/members/user:static-token:bob '{"role":"maintainer"}'
ORG_NPMRC="$HEAVY_WORK/npmrc-orgs"
printf 'registry=%s\n//127.0.0.1:%s/proxy/%s/:_authToken=heavy-bob-token\nupdate-notifier=false\nfund=false\naudit=false\n' \
  "$HEAVY_TAP_BASE/proxy/$ORG_REG/" "$HEAVY_TAP_PORT" "$ORG_REG" >"$ORG_NPMRC"
mkdir -p "$HEAVY_WORK/orgs-offline-pkg"
printf '{ "name": "@acme/offline", "version": "1.0.0", "license": "MIT", "main": "index.js" }\n' \
  >"$HEAVY_WORK/orgs-offline-pkg/package.json"
echo "module.exports = 'offline';" >"$HEAVY_WORK/orgs-offline-pkg/index.js"
run_client "npm publish @acme/offline (bob)" "$HEAVY_WORK/orgs-publish.txt" \
  env NPM_CONFIG_USERCONFIG="$ORG_NPMRC" NPM_CONFIG_CACHE="$HEAVY_WORK/orgs-cache-pub" \
  bash -c "cd '$HEAVY_WORK/orgs-offline-pkg' && npm publish --access public"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/orgs-publish.txt" >&2; heavy_fail "case 13: bob's npm publish failed"; }
heavy_wire_after "orgs-offline" "PUT /proxy/$ORG_REG/@acme%2foffline -> 200" "case 13: no PUT -> 200 for the publish"
run_client "npm install @acme/offline (bob)" "$HEAVY_WORK/orgs-install.txt" \
  env NPM_CONFIG_USERCONFIG="$ORG_NPMRC" NPM_CONFIG_CACHE="$HEAVY_WORK/orgs-cache-install" \
  npm install --prefix "$HEAVY_WORK/orgs-consumer" --no-save "@acme/offline@1.0.0"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/orgs-install.txt" >&2; heavy_fail "case 13: npm install of @acme/offline failed"; }
[[ -f "$HEAVY_WORK/orgs-consumer/node_modules/@acme/offline/index.js" ]] || heavy_fail "case 13: the install left no files"
heavy_wire_re_after "orgs-offline" "^GET /proxy/$ORG_REG/@acme%2[fF]offline/1[.]0[.]0/tarball -> 200" \
  "case 13: no tarball -> 200"
# Every request of the case went to this instance's own org API or its local
# registry; and the server recorded no miss for the registry, i.e. it asked no
# upstream for anything.
stray="$(awk '/^### orgs-offline$/{s=1;next} s && /^[A-Z]+ /' "$HEAVY_LOG" \
  | grep -vE "^[A-Z]+ (/api/v1/orgs|/proxy/$ORG_REG/)" || true)"
[[ -z "$stray" ]] || heavy_fail "case 13: a request outside the org API and the local registry: $stray"
curl -fsS -H "Authorization: Bearer $ADMIN_TOKEN" "$AG_BASE/api/v1/admin/air-gap/missing?registry=$ORG_REG&per_page=100" \
  -o "$HEAVY_WORK/orgs-missing.json" || heavy_fail "case 13: the miss log did not answer"
python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["total"] == 0, d' "$HEAVY_WORK/orgs-missing.json" \
  || { cat "$HEAVY_WORK/orgs-missing.json" >&2; heavy_fail "case 13: the instance recorded a miss for the org's registry"; }
org_call 200 "$ADMIN_TOKEN" GET /api/v1/orgs/acme/packages
python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert [i["name"] for i in d["items"]] == ["@acme/offline"], d' \
  "$HEAVY_WORK/org-call.json" || { cat "$HEAVY_WORK/org-call.json" >&2; heavy_fail "case 13: the org does not list @acme/offline"; }
heavy_log "AIRGAP-ORGS-OK (§6.P case 13: org created, attached, published to and installed from with no route off the host)"

# ── 2. npm: a version string resolves through the packument ─────────────────

heavy_mark "npm-fresh"
FRESH="$HEAVY_WORK/npm-fresh"
mkdir -p "$FRESH"
heavy_log "npm install $NPM_PKG@$NPM_VERSION from a clean cache, against the disconnected instance"
run_client "npm install" "$HEAVY_WORK/npm-fresh.txt" \
  env npm_config_cache="$FRESH/cache" npm --prefix "$FRESH" install "$NPM_PKG@$NPM_VERSION"
[[ $CLIENT_RC -ne 0 ]] || heavy_fail "npm install $NPM_PKG@$NPM_VERSION succeeded against an instance that holds no packument — a listing was answered from somewhere"
heavy_wire_re_after "npm-fresh" "GET /proxy/$NPM_REG/$NPM_PKG -> 503" \
  "npm did not ask for the packument, or it was not the 503 an air-gapped miss promises"
if heavy_wire_seen_after "npm-fresh" "GET /proxy/$NPM_REG/$NPM_PKG/$NPM_VERSION/tarball"; then
  heavy_fail "npm asked for the tarball after a 503 on the packument — the version string did not need the listing after all"
fi
NPM_PACKUMENT_TRIES="$(heavy_wire_count_after npm-fresh "GET /proxy/$NPM_REG/$NPM_PKG -> 503")"
NPM_SAID="$(grep -E 'npm (error|ERR!) (code|[0-9]{3})' "$HEAVY_WORK/npm-fresh.txt" | head -2 | sed 's/^npm \(error\|ERR!\) //' | tr '\n' ';' || true)"
measure "npm  | install $NPM_PKG@$NPM_VERSION, clean cache | GET /$NPM_PKG -> 503 x$NPM_PACKUMENT_TRIES, tarball never asked | exit $CLIENT_RC after ${CLIENT_SECS}s | $NPM_SAID"
heavy_log "NPM-FRESH-MEASURED"

# ── 3. npm: a lock resolves nothing ─────────────────────────────────────────

heavy_mark "npm-lock"
LOCKED="$HEAVY_WORK/npm-lock"
mkdir -p "$LOCKED"
cat > "$LOCKED/package.json" <<EOF
{ "name": "consumer", "version": "1.0.0", "private": true, "dependencies": { "$NPM_PKG": "$NPM_VERSION" } }
EOF
cat > "$LOCKED/package-lock.json" <<EOF
{
  "name": "consumer", "version": "1.0.0", "lockfileVersion": 3, "requires": true,
  "packages": {
    "": { "name": "consumer", "version": "1.0.0", "dependencies": { "$NPM_PKG": "$NPM_VERSION" } },
    "node_modules/$NPM_PKG": { "version": "$NPM_VERSION", "resolved": "$NPM_URL$NPM_PKG/$NPM_VERSION/tarball", "license": "MIT" }
  }
}
EOF
heavy_log "npm ci from a lockfile naming the held tarball"
run_client "npm ci" "$HEAVY_WORK/npm-lock.txt" \
  env npm_config_cache="$LOCKED/cache" npm --prefix "$LOCKED" ci
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/npm-lock.txt" >&2; heavy_fail "npm ci from a lock naming the held tarball failed against the disconnected instance"; }
heavy_wire_re_after "npm-lock" "GET /proxy/$NPM_REG/$NPM_PKG/$NPM_VERSION/tarball -> 200" \
  "the locked install did not fetch the tarball from the disconnected instance"
if heavy_wire_seen_after "npm-lock" "GET /proxy/$NPM_REG/$NPM_PKG "; then
  heavy_fail "npm ci asked for the packument — the lock did not resolve nothing"
fi
[[ -f "$LOCKED/node_modules/$NPM_PKG/package.json" ]] || heavy_fail "npm ci left no $NPM_PKG in node_modules"
measure "npm  | ci from a lock naming the tarball | GET /$NPM_PKG/$NPM_VERSION/tarball -> 200, nothing else | exit 0 after ${CLIENT_SECS}s | installed"
heavy_log "NPM-LOCK-OK (the tarball, and nothing else)"

# ── 4. pip: a version string resolves through the simple page ───────────────

heavy_log "Creating the pip virtualenv ($(python3 --version))"
python3 -m venv "$HEAVY_WORK/venv" || heavy_fail "python3 -m venv failed (python3-venv missing?)"
PY="$HEAVY_WORK/venv/bin/python"
PIP_VERSION_STR="$("$PY" -m pip --version | cut -d' ' -f2)"

heavy_mark "pip-fresh"
heavy_log "pip install $PIP_PKG==$PIP_VERSION against the disconnected instance's simple index"
run_client "pip install" "$HEAVY_WORK/pip-fresh.txt" \
  "$PY" -m pip install --no-cache-dir --index-url "$PIP_SIMPLE" "$PIP_PKG==$PIP_VERSION"
[[ $CLIENT_RC -ne 0 ]] || heavy_fail "pip install $PIP_PKG==$PIP_VERSION succeeded against an instance that holds no simple page"
heavy_wire_re_after "pip-fresh" "GET /proxy/$PIP_REG/simple/$PIP_PKG/ -> 503" \
  "pip did not ask for the simple page, or it was not a 503"
if heavy_wire_seen_after "pip-fresh" "GET /proxy/$PIP_REG/packages/$PIP_WHEEL"; then
  heavy_fail "pip asked for the wheel after a 503 on the simple page"
fi
PIP_SIMPLE_TRIES="$(heavy_wire_count_after pip-fresh "GET /proxy/$PIP_REG/simple/$PIP_PKG/ -> 503")"
PIP_SAID="$(grep -E '^(ERROR|WARNING): ' "$HEAVY_WORK/pip-fresh.txt" | sed 's/ *$//' | sort | uniq -c | sort -rn | head -3 | sed 's/^ *//' | tr '\n' ';' || true)"
measure "pip  | install $PIP_PKG==$PIP_VERSION, no cache | GET /simple/$PIP_PKG/ -> 503 x$PIP_SIMPLE_TRIES, wheel never asked | exit $CLIENT_RC after ${CLIENT_SECS}s | $PIP_SAID"
heavy_log "PIP-FRESH-MEASURED"

# ── 5. pip: a direct reference resolves nothing ─────────────────────────────

heavy_mark "pip-direct"
heavy_log "pip install '$PIP_PKG @ <held wheel URL>' — PEP 508's lock"
run_client "pip install (direct)" "$HEAVY_WORK/pip-direct.txt" \
  "$PY" -m pip install --no-cache-dir --index-url "$PIP_SIMPLE" "$PIP_PKG @ $PIP_WHEEL_URL"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/pip-direct.txt" >&2; heavy_fail "pip install of a direct reference to the held wheel failed against the disconnected instance"; }
heavy_wire_re_after "pip-direct" "GET /proxy/$PIP_REG/packages/$PIP_WHEEL -> 200" \
  "the direct install did not fetch the wheel from the disconnected instance"
PIP_DIRECT_INDEX="$(heavy_wire_count_after pip-direct "GET /proxy/$PIP_REG/simple/$PIP_PKG/")"
# pip's own version self-check (`/simple/pip/`) is a request on the index
# that has nothing to do with the install and is ignored when it fails; it
# is counted apart so the row above is about the package.
PIP_SELFCHECK="$(heavy_wire_count_after pip-direct "GET /proxy/$PIP_REG/simple/pip/")"
"$PY" -c "import $PIP_PKG; print($PIP_PKG.__version__)" | grep -qx "$PIP_VERSION" \
  || heavy_fail "$PIP_PKG did not import at $PIP_VERSION after the direct install"
measure "pip  | install '$PIP_PKG @ <wheel URL>' | GET /packages/$PIP_WHEEL -> 200, /simple/$PIP_PKG/ asked $PIP_DIRECT_INDEX time(s), /simple/pip/ (the self-check) $PIP_SELFCHECK time(s) | exit 0 after ${CLIENT_SECS}s | installed"
heavy_log "PIP-DIRECT-OK (the wheel; /simple/$PIP_PKG/ asked $PIP_DIRECT_INDEX time(s))"

# ── 6. mise: a version string resolves through the release listing ──────────

export MISE_DATA_DIR="$HEAVY_WORK/mise/data"
export MISE_CACHE_DIR="$HEAVY_WORK/mise/cache"
export MISE_CONFIG_DIR="$HEAVY_WORK/mise/config"
export MISE_STATE_DIR="$HEAVY_WORK/mise/state"
export MISE_YES=1
export MISE_TRUSTED_CONFIG_PATHS="$HEAVY_WORK"
unset GITHUB_TOKEN GH_TOKEN MISE_GITHUB_TOKEN
mkdir -p "$MISE_DATA_DIR" "$MISE_CACHE_DIR" "$MISE_CONFIG_DIR" "$MISE_STATE_DIR"
# Four backslashes, for the reason mise.sh §4 gives: the heredoc eats one
# pair and TOML needs `\\.`; two reach mise as a TOML error it reports and
# then ignores, dropping the whole settings block.
cat > "$MISE_CONFIG_DIR/config.toml" <<EOF
[settings]
github_attestations = false

[settings.github]
slsa = false

[settings.aqua]
cosign = false
slsa = false
minisign = false

[settings.url_replacements]
"regex:^https://api\\\\.github\\\\.com/repos/(.+)" = "$GH_PROXY/\$1"
"regex:^https://github\\\\.com/([^/]+)/([^/]+)/releases/download/([^/]+)/(.+)" = "$GH_PROXY/\$1/\$2/releases/download/\$3/\$4"
"regex:^https://codeload\\\\.github\\\\.com/([^/]+)/([^/]+)/tar\\\\.gz/(?:refs/tags/)?(.+)" = "$GH_PROXY/\$1/\$2/tarball/\$3"
EOF

heavy_mark "${MARK_MISE_NOLOCK}"
NOLOCK="$HEAVY_WORK/${MARK_MISE_NOLOCK}"
mkdir -p "$NOLOCK"
cat > "$NOLOCK/mise.toml" <<EOF
[tools]
"$TOOL" = "$TOOL_VERSION"
EOF
heavy_log "mise install $TOOL@$TOOL_VERSION with no lock, against the disconnected instance"
run_client "mise install" "$HEAVY_WORK/${MARK_MISE_NOLOCK}.txt" \
  bash -c "cd '$NOLOCK' && ${MISE[*]} install"
[[ $CLIENT_RC -ne 0 ]] || heavy_fail "mise install with no lock succeeded against an instance that holds no release listing"
heavy_wire_re_after "${MARK_MISE_NOLOCK}" "GET /proxy/$GH_REG/$OWNER_REPO/releases/tags/v$TOOL_VERSION -> 503" \
  "mise did not ask for the release by tag, or it was not a 503"
# `[?]` rather than `\?` for the query separator. The regex reaches awk through
# `-v`, which runs its own escape processing first: gawk turns `\?` into a bare
# `?` (with a warning) and the ERE then reads it as "the previous character is
# optional", so this line matched nothing on a gawk host. mawk leaves `\?`
# alone, which is why it passed on a developer's machine and failed on CI. A
# character class survives both layers unchanged.
heavy_wire_re_after "${MARK_MISE_NOLOCK}" "GET /proxy/$GH_REG/$OWNER_REPO/releases[?]per_page=100 -> 503" \
  "mise did not fall back to the release listing, or it was not a 503"
if heavy_wire_seen_after "${MARK_MISE_NOLOCK}" "/releases/download/v$TOOL_VERSION/"; then
  heavy_fail "mise asked for the asset after a 503 on the listing — the version string did not need the listing after all"
fi
MISE_FIRST="$(awk -v mark="### ${MARK_MISE_NOLOCK}" 'index($0, mark) == 1 { seen = 1; next } seen && /GET \/proxy/ { print; exit }' "$HEAVY_LOG" | sed -E 's/ -> .*//')"
MISE_BYTAG="$(heavy_wire_count_after "${MARK_MISE_NOLOCK}" "GET /proxy/$GH_REG/$OWNER_REPO/releases/tags/v$TOOL_VERSION -> 503")"
MISE_LIST="$(heavy_wire_count_after "${MARK_MISE_NOLOCK}" "GET /proxy/$GH_REG/$OWNER_REPO/releases[?]per_page=100 -> 503")"
MISE_SAID="$(grep -E 'mise ERROR' "$HEAVY_WORK/${MARK_MISE_NOLOCK}.txt" | tail -3 | sed -E 's/^mise ERROR +//' | cut -c1-160 | tr '\n' ';' || true)"
measure "mise | install $TOOL@$TOOL_VERSION, no lock | first $MISE_FIRST -> 503; by-tag x$MISE_BYTAG, listing x$MISE_LIST, asset never asked | exit $CLIENT_RC after ${CLIENT_SECS}s | $MISE_SAID"
heavy_log "MISE-NOLOCK-MEASURED"

# ── 6b. apk: with no index, the client stops before naming a package ────────
#
# The shape RFC 0026 §6.10 names: an `apk` repository resolves *through*
# `APKINDEX.tar.gz` and has no second way to ask, so a missing listing is not a
# package that cannot be found — it is a repository that does not exist as far
# as the client is concerned. This is the phase-0 observation the composed index
# below is measured against.

CDN="https://dl-cdn.alpinelinux.org/alpine"

APK_ROOT="$HEAVY_WORK/apk-client"
mkdir -p "$APK_ROOT"
APK_FILE="$(fetch_https "$CDN/$APK_BRANCH/main/$APK_ARCH/" \
  | grep -oE 'apk-tools-static-[0-9][^"]*\.apk' | sort -u | head -1)"
[[ -n "$APK_FILE" ]] || heavy_fail "no apk-tools-static on the CDN"
fetch_https "$CDN/$APK_BRANCH/main/$APK_ARCH/$APK_FILE" -o "$APK_ROOT/apk-tools-static.apk" \
  || heavy_fail "could not download $APK_FILE"
( cd "$APK_ROOT" && tar -xzf apk-tools-static.apk 2>/dev/null ) || true
APK_BIN="$APK_ROOT/sbin/apk.static"
[[ -x "$APK_BIN" ]] || heavy_fail "apk.static was not in $APK_FILE"
heavy_log "apk client: $("$APK_BIN" --version 2>&1 | head -1)"

APK_KEYS="$HEAVY_WORK/apk-keys"
mkdir -p "$APK_KEYS"
# The estate's key, and nothing else: an index that verifies here verifies
# against *this instance's* signature and not against Alpine's.
curl -fsS "$AG_BASE/proxy/$APK_REG/apk/keys/$APK_KEY_NAME" -o "$APK_KEYS/$APK_KEY_NAME" \
  || heavy_fail "the disconnected instance did not serve its apk signing key"
grep -q "BEGIN PUBLIC KEY" "$APK_KEYS/$APK_KEY_NAME" \
  || heavy_fail "the key route served something that is not a public key"

# run_apk <root> <args...> — apk against its own root, with the estate's key.
APK_OUT=""
run_apk() {
  local root="$1"; shift
  mkdir -p "$root/etc/apk" "$root/cache"
  printf '%s\n' "$HEAVY_TAP_BASE/proxy/$APK_REG/apk/$APK_BRANCH/main" > "$root/repositories"
  local -a common=(--root "$root" --arch "$APK_ARCH" --keys-dir "$APK_KEYS"
                   --repositories-file "$root/repositories" --cache-dir "$root/cache")
  # `add --initdb` is the only applet that creates a database; both generations
  # refuse to open a `--root` without one (RFC 0026 §13).
  [[ -e "$root/lib/apk/db/installed" ]] \
    || "$APK_BIN" "${common[@]}" add --initdb >/dev/null 2>&1 || true
  APK_OUT="$HEAVY_WORK/apk-out.$RANDOM"
  "$APK_BIN" "${common[@]}" "$@" >"$APK_OUT" 2>&1
  return $?
}

heavy_mark "$MARK_APK_REFUSED"
heavy_log "apk update against the disconnected instance, synthesis off"
run_apk "$HEAVY_WORK/apk-refused" update || true
if grep -qE '[1-9][0-9]* distinct packages available' "$APK_OUT"; then
  cat "$APK_OUT" >&2
  heavy_fail "apk resolved packages with no index — synthesis is off"
fi
heavy_wire_re_after "$MARK_APK_REFUSED" \
  "GET /proxy/$APK_REG/apk/$APK_DIR/APKINDEX[.]tar[.]gz -> 503" \
  "the index request was not the 503 of RFC 0008"
# The client stopped at the listing: it never named a package, so nothing under
# the directory was asked for.
if [[ "$(heavy_wire_count_after "$MARK_APK_REFUSED" "GET /proxy/$APK_REG/apk/$APK_DIR/[^ ]*[.]apk")" != "0" ]]; then
  heavy_fail "apk asked for a package after failing to read the index"
fi
measure "apk  | apk update, synthesis off | GET APKINDEX.tar.gz -> 503, no package requested | resolved nothing"
heavy_log "APK-REFUSED-OK (no listing, so the client never names a package)"

# ── 7. Synthesis on: the same commands, answered ────────────────────────────
#
# RFC 0008-bis phase 1. The miss log is purged first so what it says at the
# end is about this half alone, then the copy of the config is rewritten —
# beside and renamed over, one change event for the watcher — and reloaded.

# `before` is required for a purge that means "everything": without it the
# endpoint forgets only rows older than the retention, which is nothing.
for r in "$NPM_REG" "$PIP_REG" "$GH_REG" "$CARGO_REG" "$GO_REG" "$MVN_REG" "$NUGET_REG" "$GEMS_REG" "$CONDA_REG" "$TF_REG" "$APK_REG" "$DEVFILE_REG" "$HELM_REG"; do
  curl -fsS -o /dev/null -X DELETE -H "Authorization: Bearer $ADMIN_TOKEN" \
    "$AG_BASE/api/v1/admin/air-gap/missing?registry=$r&before=2099-01-01T00:00:00Z" \
    || heavy_fail "could not purge the miss log for $r"
done
heavy_log "Flipping synthesise_listings to true and reloading the disconnected instance"
python3 - "$AG_CONFIG" <<'PY' || heavy_fail "could not rewrite the config copy"
import os, sys
path = sys.argv[1]
text = open(path).read()
assert "synthesise_listings = false" in text, "nothing to flip"
open(path + ".next", "w").write(text.replace("synthesise_listings = false", "synthesise_listings = true", 1))
os.replace(path + ".next", path)
PY
sleep 2
RELOAD_CODE="$(curl -sS -o "$HEAVY_WORK/reload.json" -w "$HTTP_CODE_FMT" -X POST \
  "$AG_BASE/api/v1/admin/config/reload" -H "Authorization: Bearer $ADMIN_TOKEN")"
[[ "$RELOAD_CODE" == "200" ]] \
  || { cat "$HEAVY_WORK/reload.json" >&2; heavy_fail "config reload answered $RELOAD_CODE"; }
# The reload took when the packument answers: polled, because the watcher
# and the explicit reload race and the second one to run answers 400.
code=""
for _ in $(seq 1 15); do
  code="$(curl -s -o /dev/null -w "$HTTP_CODE_FMT" "$AG_BASE/proxy/$NPM_REG/$NPM_PKG")"
  [[ "$code" == "200" ]] && break
  sleep 1
done
[[ "$code" == "200" ]] \
  || heavy_fail "after the reload the packument still answers $code — synthesise_listings did not take"
heavy_log "AIRGAP-RELOAD-OK (the disconnected instance now synthesises listings)"

heavy_mark "npm-synth"
SYNTH="$HEAVY_WORK/npm-synth"
mkdir -p "$SYNTH"
heavy_log "npm install $NPM_PKG@$NPM_VERSION from a clean cache, against the synthesised packument"
run_client "npm install (synthesised)" "$HEAVY_WORK/npm-synth.txt" \
  env npm_config_cache="$SYNTH/cache" npm --prefix "$SYNTH" install "$NPM_PKG@$NPM_VERSION"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/npm-synth.txt" >&2; heavy_fail "npm install $NPM_PKG@$NPM_VERSION failed against the synthesised packument"; }
heavy_wire_re_after "npm-synth" "GET /proxy/$NPM_REG/$NPM_PKG -> 200 .*X-BatleHub-Listing: synthesised" \
  "the packument was not answered as synthesised"
heavy_wire_re_after "npm-synth" "GET /proxy/$NPM_REG/$NPM_PKG/$NPM_VERSION/tarball -> 200" \
  "npm did not fetch the tarball the synthesised packument named"
[[ -f "$SYNTH/node_modules/$NPM_PKG/package.json" ]] || heavy_fail "npm install left no $NPM_PKG in node_modules"
measure "npm  | install $NPM_PKG@$NPM_VERSION, clean cache, synthesis on | GET /$NPM_PKG -> 200 synthesised, then the tarball -> 200 | exit 0 after ${CLIENT_SECS}s | installed"
heavy_log "NPM-SYNTH-OK (the version string resolved through a listing this instance composed)"

# A version the instance does not hold: the synthesised packument does not
# name it, so npm stops by itself — ETARGET — and asks for no tarball. The
# listing named only what is held, which is the invariant of 0008-bis §5.1.
heavy_mark "npm-unheld"
UNHELD="$HEAVY_WORK/npm-unheld"
mkdir -p "$UNHELD"
heavy_log "npm install $NPM_PKG@$NPM_UNHELD_VERSION — a version the instance does not hold"
run_client "npm install (unheld)" "$HEAVY_WORK/npm-unheld.txt" \
  env npm_config_cache="$UNHELD/cache" npm --prefix "$UNHELD" install "$NPM_PKG@$NPM_UNHELD_VERSION"
[[ $CLIENT_RC -ne 0 ]] || heavy_fail "npm install $NPM_PKG@$NPM_UNHELD_VERSION succeeded — the synthesised packument named a version the instance does not hold"
grep -q "ETARGET" "$HEAVY_WORK/npm-unheld.txt" \
  || { cat "$HEAVY_WORK/npm-unheld.txt" >&2; heavy_fail "npm did not fail with ETARGET on the unheld version"; }
if heavy_wire_seen_after "npm-unheld" "GET /proxy/$NPM_REG/$NPM_PKG/$NPM_UNHELD_VERSION/tarball"; then
  heavy_fail "npm asked for the unheld tarball — the synthesised packument named it"
fi
measure "npm  | install $NPM_PKG@$NPM_UNHELD_VERSION (unheld), synthesis on | GET /$NPM_PKG -> 200 synthesised, no tarball asked | exit $CLIENT_RC after ${CLIENT_SECS}s | ETARGET"
heavy_log "NPM-UNHELD-OK (ETARGET off the synthesised packument, no request for the missing tarball)"

heavy_mark "pip-synth"
python3 -m venv "$HEAVY_WORK/venv-synth" || heavy_fail "python3 -m venv failed"
PY2="$HEAVY_WORK/venv-synth/bin/python"
heavy_log "pip install $PIP_PKG==$PIP_VERSION against the synthesised simple page"
run_client "pip install (synthesised)" "$HEAVY_WORK/pip-synth.txt" \
  "$PY2" -m pip install --no-cache-dir --index-url "$PIP_SIMPLE" "$PIP_PKG==$PIP_VERSION"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/pip-synth.txt" >&2; heavy_fail "pip install $PIP_PKG==$PIP_VERSION failed against the synthesised simple page"; }
heavy_wire_re_after "pip-synth" "GET /proxy/$PIP_REG/simple/$PIP_PKG/ -> 200 .*X-BatleHub-Listing: synthesised" \
  "the simple page was not answered as synthesised"
heavy_wire_re_after "pip-synth" "GET /proxy/$PIP_REG/packages/$PIP_WHEEL -> 200" \
  "pip did not fetch the wheel the synthesised page named"
"$PY2" -c "import $PIP_PKG; print($PIP_PKG.__version__)" | grep -qx "$PIP_VERSION" \
  || heavy_fail "$PIP_PKG did not import at $PIP_VERSION after the synthesised install"
measure "pip  | install $PIP_PKG==$PIP_VERSION, no cache, synthesis on | GET /simple/$PIP_PKG/ -> 200 synthesised, then the wheel -> 200 | exit 0 after ${CLIENT_SECS}s | installed"
heavy_log "PIP-SYNTH-OK (the version string resolved through a listing this instance composed)"

heavy_mark "mise-synth"
SYNTHTOOL="$HEAVY_WORK/mise-synth"
mkdir -p "$SYNTHTOOL"
cp "$NOLOCK/mise.toml" "$SYNTHTOOL/mise.toml"
heavy_log "mise install $TOOL@$TOOL_VERSION with no lock, against the synthesised release"
run_client "mise install (synthesised)" "$HEAVY_WORK/mise-synth.txt" \
  bash -c "cd '$SYNTHTOOL' && ${MISE[*]} install"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/mise-synth.txt" >&2; heavy_fail "mise install with no lock failed against the synthesised release — read the log above: an asset address the composed release does not answer is the finding"; }
heavy_wire_re_after "mise-synth" "GET /proxy/$GH_REG/$OWNER_REPO/releases/tags/v$TOOL_VERSION -> 200 .*X-BatleHub-Listing: synthesised" \
  "the release by tag was not answered as synthesised"
heavy_wire_re_after "mise-synth" "GET /proxy/$GH_REG/$OWNER_REPO/releases/download/v$TOOL_VERSION/[^ ]* -> 200" \
  "mise did not fetch the asset the composed release named"
MISE_INSTALLED="$(cd "$SYNTHTOOL" && "${DENY[@]}" "${MISE[@]}" exec -- gh --version 2>/dev/null | head -1 || true)"
[[ "$MISE_INSTALLED" == *"$TOOL_VERSION"* ]] \
  || heavy_fail "gh --version answered '$MISE_INSTALLED' after the synthesised install, expected $TOOL_VERSION"
MISE_ASKED="$(awk -v mark="### mise-synth" 'index($0, mark) == 1 { seen = 1; next } seen && /GET \/proxy/ { sub(/ -> .*/, ""); print }' "$HEAVY_LOG" | sed "s|GET /proxy/$GH_REG/$OWNER_REPO||" | tr '\n' ' ')"
measure "mise | install $TOOL@$TOOL_VERSION, no lock, synthesis on | asked:$MISE_ASKED| exit 0 after ${CLIENT_SECS}s | $MISE_INSTALLED"
heavy_log "MISE-SYNTH-OK ($MISE_INSTALLED, with no lock and no route off the host)"

# ── 6c. mise-java: a JRE from the lock, and the document composed ──────────
#
# RFC 0048 §6.P obs. 9. mise installs a locked Java by its URL and never reads
# the document (java.rs:615-634), so the one request is the archive — the row's
# own URL, rewritten onto `dl/` — answered from what the bundle carried. Then
# the document, composed from the held rows for this platform only.
MJ_PROJECT="$HEAVY_WORK/mise-java"
mkdir -p "$MJ_PROJECT/config"
cat > "$MJ_PROJECT/config/config.toml" <<EOF
[settings.url_replacements]
"regex:^https://mise-java\\\\.jdx\\\\.dev/(.+)" = "$HEAVY_TAP_BASE/proxy/$MJ_REG/mise-java/\$1"
"regex:^https://github\\\\.com/adoptium/(.+)" = "$HEAVY_TAP_BASE/proxy/$MJ_REG/mise-java/dl/github.com/adoptium/\$1"
EOF
cat > "$MJ_PROJECT/mise.toml" <<EOF
[settings]
lockfile = true

[tools]
java = "$MJ_JRE"
EOF
cat > "$MJ_PROJECT/mise.lock" <<EOF
[[tools.java]]
version = "$MJ_JRE"
backend = "core:java"

[tools.java."platforms.linux-x64"]
checksum = "sha256:$MJ_SHA"
url = "$MJ_URL"
EOF
heavy_mark "mise-java-lock"
heavy_log "mise install java@$MJ_JRE from the lock, against the disconnected instance"
run_client "mise install java (lock)" "$HEAVY_WORK/mise-java-lock.txt" \
  bash -c "cd '$MJ_PROJECT' && MISE_CONFIG_DIR='$MJ_PROJECT/config' ${MISE[*]} install"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/mise-java-lock.txt" >&2; heavy_fail "mise install java from the lock failed against the disconnected instance"; }
heavy_wire_re_after "mise-java-lock" "GET /proxy/$MJ_REG/mise-java/dl/github[.]com/adoptium/[^ ]+jre_x64_linux[^ ]* -> 200" \
  "the locked JRE did not come from the held archive"
[[ "$(heavy_wire_count_after "mise-java-lock" "/proxy/$MJ_REG/mise-java/")" == 1 ]] \
  || heavy_fail "mise asked the mise-java registry for more than the one locked archive"
MJ_RAN="$(cd "$MJ_PROJECT" && MISE_CONFIG_DIR="$MJ_PROJECT/config" "${DENY[@]}" "${MISE[@]}" exec -- java -version 2>&1 | head -1 || true)"
[[ "$MJ_RAN" == *21.0.6* ]] || heavy_fail "java -version answered '$MJ_RAN' after the locked install, expected 21.0.6"
MJ_DOC="$(curl -s -D - -H "Authorization: Bearer $ADMIN_TOKEN" "$AG_BASE/proxy/$MJ_REG/mise-java/jvm/ga/linux/x86_64.json")"
grep -qi '^X-BatleHub-Listing: synthesised' <<<"$MJ_DOC" \
  || heavy_fail "the mise-java document was not composed from the held set"
grep -qF "\"$MJ_URL\"" <<<"$MJ_DOC" || heavy_fail "the composed mise-java document does not list the held JRE"
measure "mise | install java@$MJ_JRE from the lock, synthesis on | the archive -> 200, nothing else | exit 0 after ${CLIENT_SECS}s | $MJ_RAN"
heavy_log "MISE-JAVA-LOCK-OK ($MJ_RAN, one archive, the document composed)"

# RFC 0045 §6.P (air gap): the same install through `--mise-catch-all`'s one
# rule, every host to the wire. The project file carries the rule, so it
# replaces the global block whole, as mise does. A host nothing mirrors is
# the sink's `501` and lands in the missing list under its host.
heavy_mark "mise-auto-wire"
AW_REG="mise-versions-$HEAVY_RUN"
AWTOOL="$HEAVY_WORK/mise-auto-wire"
mkdir -p "$AWTOOL"
cat > "$AWTOOL/mise.toml" <<EOF
[settings]
github_attestations = false

[settings.url_replacements]
"regex:^https?://([^/]+)/(.*)" = "$HEAVY_TAP_BASE/proxy/$AW_REG/mise-versions/_wire/\$1/\$2"

[tools]
"$TOOL" = "$TOOL_VERSION"
EOF
heavy_log "mise install $TOOL@$TOOL_VERSION through the auto-wire catch-all, against the disconnected instance"
run_client "mise install (auto-wire)" "$HEAVY_WORK/mise-auto-wire.txt" \
  bash -c "cd '$AWTOOL' && MISE_TRUSTED_CONFIG_PATHS='$AWTOOL' MISE_DATA_DIR='$AWTOOL/data' \
    MISE_CACHE_DIR='$AWTOOL/cache' MISE_STATE_DIR='$AWTOOL/state' ${MISE[*]} install"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/mise-auto-wire.txt" >&2; heavy_fail "mise install through the auto-wire catch-all failed against the disconnected instance"; }
heavy_log "mise said:"
sed 's/^/    /' "$HEAVY_WORK/mise-auto-wire.txt" | tail -15
heavy_wire_re_after "mise-auto-wire" "GET /proxy/$AW_REG/mise-versions/_wire/api[.]github[.]com/repos/$OWNER_REPO/releases/tags/v$TOOL_VERSION -> 200" \
  "the release did not go through the wire"
AW_CODE="$(curl -sS -o "$HEAVY_WORK/aw-sink.json" -w "$HTTP_CODE_FMT" -H "Authorization: Bearer $ADMIN_TOKEN" \
  "$AG_BASE/proxy/$AW_REG/mise-versions/_wire/unmirrored.example.com/tool.tgz")"
[[ "$AW_CODE" == 501 ]] || { cat "$HEAVY_WORK/aw-sink.json" >&2; heavy_fail "an unwired host through the wire answered $AW_CODE, not the sink's 501"; }
curl -sS -H "Authorization: Bearer $ADMIN_TOKEN" \
  "$AG_BASE/api/v1/admin/air-gap/missing?kind=unmirrored_host&per_page=100" >"$HEAVY_WORK/aw-missing.json"
grep -q 'unmirrored.example.com' "$HEAVY_WORK/aw-missing.json" \
  || { cat "$HEAVY_WORK/aw-missing.json" >&2; heavy_fail "the wired sink did not record unmirrored.example.com"; }
heavy_log "MISE-AUTO-WIRE-AIRGAP-OK (one rule; an unmirrored host recorded under its name)"

# RFC 0047 §6.P case 7: a vendor host no registry on this side mirrors.
# `sentinel` downloads from releases.hashicorp.com, which the bundle does not
# hold, so the catch-all `registry suggest --mise-catch-all` appends (the same
# pattern, `MISE_CATCH_ALL_PATTERN`) sinks every request for it: a `501` that
# names the host, recorded under `unmirrored_host`, and nothing leaves.
heavy_mark "mise-http-sink"
SINKTOOL="$HEAVY_WORK/mise-http-sink"
mkdir -p "$SINKTOOL"
cat > "$SINKTOOL/mise.toml" <<EOF
[settings]
github_attestations = false

[settings.url_replacements]
"regex:^https://([^/]+)/(.*)" = "$HEAVY_TAP_BASE/_air-gap/unmirrored/\$1/\$2"

[tools]
sentinel = "0.30.0"
EOF
heavy_log "mise install sentinel@0.30.0 through the catch-all, its host unmirrored"
run_client "mise install (unmirrored vendor host)" "$HEAVY_WORK/mise-http-sink.txt" \
  bash -c "cd '$SINKTOOL' && MISE_TRUSTED_CONFIG_PATHS='$SINKTOOL' MISE_DATA_DIR='$SINKTOOL/data' \
    MISE_CACHE_DIR='$SINKTOOL/cache' MISE_STATE_DIR='$SINKTOOL/state' ${MISE[*]} install"
[[ $CLIENT_RC -ne 0 ]] || { cat "$HEAVY_WORK/mise-http-sink.txt" >&2; heavy_fail "sentinel installed with its host unmirrored on the disconnected side"; }
heavy_wire_re_after "mise-http-sink" "GET /_air-gap/unmirrored/releases[.]hashicorp[.]com/sentinel/[^ ]* -> 501" \
  "mise's sentinel request did not reach the catch-all sink as a 501"
[[ "$(heavy_wire_count_after "mise-http-sink" "/_air-gap/unmirrored/releases[.]hashicorp[.]com/[^ ]* -> 200")" == 0 ]] \
  || heavy_fail "the sink served a releases.hashicorp.com path"
curl -sS -H "Authorization: Bearer $ADMIN_TOKEN" \
  "$AG_BASE/api/v1/admin/air-gap/missing?kind=unmirrored_host&per_page=100" >"$HEAVY_WORK/sink-missing.json"
grep -q 'releases.hashicorp.com' "$HEAVY_WORK/sink-missing.json" \
  || { cat "$HEAVY_WORK/sink-missing.json" >&2; heavy_fail "the sink did not record releases.hashicorp.com under unmirrored_host"; }
measure "mise | install sentinel@0.30.0, host unmirrored, catch-all | $(heavy_wire_count_after "mise-http-sink" '/_air-gap/unmirrored/releases[.]hashicorp[.]com/') request(s) -> 501, recorded | exit $CLIENT_RC after ${CLIENT_SECS}s"
heavy_log "MISE-HTTP-SINK-OK (releases.hashicorp.com sunk and recorded; the client egress stayed denied)"

# RFC 0045 §15 Q3: an *overlay* name, with egress denied. The bundle carried
# the raw registry archive (`mise export --include-mise-registry`), and this
# instance serves it merged with its own overlay, so `acme-gh` — a name only
# this instance knows — resolves through `registry_floating` with nothing
# cached and no route out. The block is what `registry suggest --mise
# --auto-wire --mise-catch-all` prints with the overlay on.
heavy_mark "mise-auto-wire-overlay"
AWOTOOL="$HEAVY_WORK/mise-auto-wire-overlay"
AWOENV=(MISE_TRUSTED_CONFIG_PATHS="$AWOTOOL" MISE_DATA_DIR="$AWOTOOL/data"
        MISE_CACHE_DIR="$AWOTOOL/cache" MISE_STATE_DIR="$AWOTOOL/state")
mkdir -p "$AWOTOOL"
cat > "$AWOTOOL/mise.toml" <<EOF
[settings]
github_attestations = false
registry_floating = true

[settings.url_replacements]
"regex:^https?://([^/]+)/(.*)" = "$HEAVY_TAP_BASE/proxy/$AW_REG/mise-versions/_wire/\$1/\$2"

[tools]
acme-gh = "$TOOL_VERSION"
EOF
heavy_log "mise install acme-gh@$TOOL_VERSION — an overlay name — through the archive the bundle carried"
run_client "mise install (overlay name)" "$HEAVY_WORK/mise-auto-wire-overlay.txt" \
  bash -c "cd '$AWOTOOL' && ${AWOENV[*]} ${MISE[*]} install"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/mise-auto-wire-overlay.txt" >&2; heavy_fail "mise install of the overlay name acme-gh failed against the disconnected instance"; }
heavy_log "mise said:"
sed 's/^/    /' "$HEAVY_WORK/mise-auto-wire-overlay.txt" | tail -15
heavy_wire_re_after "mise-auto-wire-overlay" "GET /proxy/$AW_REG/mise-versions/_wire/mise[.]jdx[.]dev/registry/latest[.]tar[.]zst -> 200" \
  "mise did not take its registry archive from the wire"
heavy_wire_re_after "mise-auto-wire-overlay" "GET /proxy/$AW_REG/mise-versions/_wire/api[.]github[.]com/repos/$OWNER_REPO/releases/tags/v$TOOL_VERSION -> 200" \
  "the overlay name did not resolve to its backend's release through the wire"
AWO_INSTALLED="$(cd "$AWOTOOL" && env "${AWOENV[@]}" "${DENY[@]}" "${MISE[@]}" exec -- gh --version 2>/dev/null | head -1 || true)"
[[ "$AWO_INSTALLED" == *"$TOOL_VERSION"* ]] \
  || heavy_fail "gh --version answered '$AWO_INSTALLED' after installing acme-gh, expected $TOOL_VERSION"
measure "mise | install acme-gh@$TOOL_VERSION (overlay name), air gap, held raw archive | registry archive -> 200 through the wire, the release -> 200 | exit 0 after ${CLIENT_SECS}s | $AWO_INSTALLED"
heavy_log "MISE-AUTO-WIRE-OVERLAY-AIRGAP-OK (an overlay name resolved from the archive the bundle carried)"

# A tag the instance does not hold (RFC 0008-bis §4.4, phase 2): the release
# by tag is a 503 filed as a *document* miss that names the tag asked for and
# the tags held — the next plan's diff — and `air-gap missing` prints
# both columns. mise then pages the listing, which names only what is held,
# and stops.
heavy_mark "mise-unheld"
UNHELDTOOL="$HEAVY_WORK/mise-unheld"
mkdir -p "$UNHELDTOOL"
cat > "$UNHELDTOOL/mise.toml" <<EOF
[tools]
"$TOOL" = "$TOOL_UNHELD_VERSION"
EOF
heavy_log "mise install $TOOL@$TOOL_UNHELD_VERSION — a tag the instance does not hold"
run_client "mise install (unheld tag)" "$HEAVY_WORK/mise-unheld.txt" \
  bash -c "cd '$UNHELDTOOL' && ${MISE[*]} install"
[[ $CLIENT_RC -ne 0 ]] || heavy_fail "mise install $TOOL@$TOOL_UNHELD_VERSION succeeded — a listing named a tag the instance does not hold"
heavy_wire_re_after "mise-unheld" "GET /proxy/$GH_REG/$OWNER_REPO/releases/tags/v$TOOL_UNHELD_VERSION -> 503" \
  "the unheld release by tag was not the 503 of RFC 0008"
if heavy_wire_seen_after "mise-unheld" "/releases/download/v$TOOL_UNHELD_VERSION/"; then
  heavy_fail "mise asked for an asset of the unheld tag — something named it"
fi
BATLEHUB_SERVER="$AG_BASE" "$CLI" air-gap missing --registry "$GH_REG" \
  >"$HEAVY_WORK/missing-cli.txt" 2>&1 \
  || { cat "$HEAVY_WORK/missing-cli.txt" >&2; heavy_fail "air-gap missing failed"; }
grep -q "v$TOOL_UNHELD_VERSION" "$HEAVY_WORK/missing-cli.txt" \
  || { cat "$HEAVY_WORK/missing-cli.txt" >&2; heavy_fail "the CLI listing does not name the tag that was asked for"; }
grep -q "v$TOOL_VERSION" "$HEAVY_WORK/missing-cli.txt" \
  || { cat "$HEAVY_WORK/missing-cli.txt" >&2; heavy_fail "the CLI listing does not name the tag that is held"; }
grep -q "Requested" "$HEAVY_WORK/missing-cli.txt" && grep -q "Held" "$HEAVY_WORK/missing-cli.txt" \
  || { cat "$HEAVY_WORK/missing-cli.txt" >&2; heavy_fail "the CLI listing lacks the Requested/Held columns"; }
measure "mise | install $TOOL@$TOOL_UNHELD_VERSION (unheld tag), synthesis on | GET /releases/tags/v$TOOL_UNHELD_VERSION -> 503 (document miss: requested v$TOOL_UNHELD_VERSION, held v$TOOL_VERSION), no asset asked | exit $CLIENT_RC after ${CLIENT_SECS}s | $(grep -E 'mise ERROR Failed' "$HEAVY_WORK/mise-unheld.txt" | head -1 | cut -c1-140)"
heavy_log "MISE-UNHELD-OK (the miss names v$TOOL_UNHELD_VERSION as requested and v$TOOL_VERSION as held)"


# ── 7b. Phase 3: cargo, go, mvn and dotnet resolve through composed listings ─
#
# Each client has its own listing document, composed from the one held
# version (RFC 0008-bis §4.3), and each resolves a *range* or an unpinned
# request against it — the case a lock does not cover.

heavy_mark "${MARK_CARGO_SYNTH}"
CARGO_DIR="$HEAVY_WORK/cargo-consumer"
mkdir -p "$CARGO_DIR/src" "$CARGO_DIR/.cargo" "$HEAVY_WORK/cargo-home"
cat >"$CARGO_DIR/Cargo.toml" <<EOF
[package]
name = "heavy-consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
$CRATE = "${CRATE_VERSION%.*}"
EOF
echo 'fn main() {}' >"$CARGO_DIR/src/main.rs"
cat >"$CARGO_DIR/.cargo/config.toml" <<EOF
[source.crates-io]
replace-with = "airgap"

[source.airgap]
registry = "sparse+$HEAVY_TAP_BASE/proxy/$CARGO_REG/registry/"
EOF
heavy_log "cargo generate-lockfile + fetch of $CRATE ${CRATE_VERSION%.*} against the composed sparse index"
run_client "cargo" "$HEAVY_WORK/${MARK_CARGO_SYNTH}.txt" \
  bash -c "cd '$CARGO_DIR' && CARGO_HOME='$HEAVY_WORK/cargo-home' CARGO_NET_RETRY=0 cargo generate-lockfile && CARGO_HOME='$HEAVY_WORK/cargo-home' cargo fetch"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/${MARK_CARGO_SYNTH}.txt" >&2; heavy_fail "cargo could not resolve $CRATE through the composed sparse index"; }
heavy_wire_re_after "${MARK_CARGO_SYNTH}" "GET /proxy/$CARGO_REG/registry/[a-z0-9/]*$CRATE -> 200 .*X-BatleHub-Listing: synthesised" \
  "the sparse index line was not answered as synthesised"
heavy_wire_re_after "${MARK_CARGO_SYNTH}" "GET /proxy/$CARGO_REG/$CRATE/$CRATE_VERSION/download -> 200" \
  "cargo did not fetch the crate the composed index named"
grep -q "name = \"$CRATE\"" "$CARGO_DIR/Cargo.lock" && grep -q "version = \"$CRATE_VERSION\"" "$CARGO_DIR/Cargo.lock" \
  || { cat "$CARGO_DIR/Cargo.lock" >&2; heavy_fail "Cargo.lock does not pin $CRATE $CRATE_VERSION"; }
measure "cargo | generate-lockfile + fetch, $CRATE = \"${CRATE_VERSION%.*}\", synthesis on | sparse index -> 200 synthesised (deps from the crate's manifest, read at import), then the crate -> 200 | exit 0 after ${CLIENT_SECS}s | Cargo.lock pins $CRATE_VERSION"
heavy_log "CARGO-SYNTH-OK (a range resolved through a sparse index this instance composed)"

heavy_mark "${MARK_GO_SYNTH}"
GO_DIR="$HEAVY_WORK/go-consumer"
mkdir -p "$GO_DIR" "$HEAVY_WORK/go-cache" "$HEAVY_WORK/go-modcache"
cat >"$GO_DIR/go.mod" <<EOF
module example.com/heavy

go 1.22
EOF
heavy_log "go get $GO_MODULE (no version) against the composed @v/list"
# GOSUMDB=off: a checksum database is a service off the site, and an
# air-gapped estate turns it off or mirrors it (RFC 0008 §2). GOFLAGS=-mod=mod
# so the module cache is written, not just read.
run_client "go get" "$HEAVY_WORK/${MARK_GO_SYNTH}.txt" \
  env GOPROXY="$HEAVY_TAP_BASE/proxy/$GO_REG" GOSUMDB=off GONOSUMDB="*" GOFLAGS="-mod=mod -modcacherw" \
      GOTOOLCHAIN=local GOCACHE="$HEAVY_WORK/go-cache" GOMODCACHE="$HEAVY_WORK/go-modcache" GOPATH="$HEAVY_WORK/gopath" \
      bash -c "cd '$GO_DIR' && go get $GO_MODULE"
[[ $CLIENT_RC -eq 0 ]] || { cat "$HEAVY_WORK/${MARK_GO_SYNTH}.txt" >&2; heavy_fail "go get could not resolve $GO_MODULE through the composed @v/list"; }
heavy_wire_re_after "${MARK_GO_SYNTH}" "GET /proxy/$GO_REG/$GO_MODULE/@v/list -> 200 .*X-BatleHub-Listing: synthesised" \
  "@v/list was not answered as synthesised"
heavy_wire_re_after "${MARK_GO_SYNTH}" "GET /proxy/$GO_REG/$GO_MODULE/@v/$GO_VERSION.info -> 200 .*X-BatleHub-Listing: synthesised" \
  "the .info was not composed"
heavy_wire_re_after "${MARK_GO_SYNTH}" "GET /proxy/$GO_REG/$GO_MODULE/@v/$GO_VERSION.zip -> 200" \
  "go did not fetch the zip the composed list named"
grep -q "$GO_MODULE $GO_VERSION" "$GO_DIR/go.mod" || { cat "$GO_DIR/go.mod" >&2; heavy_fail "go.mod does not require $GO_MODULE $GO_VERSION"; }
measure "go   | go get $GO_MODULE (unpinned), synthesis on | @v/list -> 200 synthesised, .info -> 200 synthesised, then .mod and .zip -> 200 | exit 0 after ${CLIENT_SECS}s | go.mod requires $GO_VERSION"
heavy_log "GO-SYNTH-OK (an unpinned get resolved through a list this instance composed)"

heavy_mark "${MARK_MVN_SYNTH}"
MVN_DIR="$HEAVY_WORK/mvn-consumer"
mkdir -p "$MVN_DIR"
cp -r "$HEAVY_WORK/mvn-warm" "$HEAVY_WORK/mvn-repo"
# Only the version under test and the artifact's own metadata go: the
# dependency plugin depends on other versions of this very artifact, and
# those stay warm — the range must be resolved from the composed metadata,
# not from a cached one.
rm -rf "$HEAVY_WORK/mvn-repo/$MVN_GROUP_PATH/$MVN_ARTIFACT/$MVN_VERSION"
rm -f "$HEAVY_WORK/mvn-repo/$MVN_GROUP_PATH/$MVN_ARTIFACT"/maven-metadata* \
      "$HEAVY_WORK/mvn-repo/$MVN_GROUP_PATH/$MVN_ARTIFACT"/resolver-status.properties
cat >"$HEAVY_WORK/settings-disconnected.xml" <<EOF
<settings>
  <mirrors>
    <mirror>
      <id>airgap</id>
      <mirrorOf>*</mirrorOf>
      <url>$HEAVY_TAP_BASE/proxy/$MVN_REG/maven2</url>
    </mirror>
  </mirrors>
</settings>
EOF
cat >"$MVN_DIR/pom.xml" <<EOF
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>example</groupId>
  <artifactId>consumer</artifactId>
  <version>0.0.0</version>
  <dependencies>
    <dependency>
      <groupId>$MVN_GROUP</groupId>
      <artifactId>$MVN_ARTIFACT</artifactId>
      <version>[${MVN_VERSION%.*},)</version>
    </dependency>
  </dependencies>
</project>
EOF
heavy_log "mvn dependency:resolve of $MVN_ARTIFACT [${MVN_VERSION%.*},) against the composed maven-metadata.xml"
run_client "mvn" "$HEAVY_WORK/${MARK_MVN_SYNTH}.txt" \
  env -u MISE_DATA_DIR -u MISE_CACHE_DIR -u MISE_CONFIG_DIR -u MISE_STATE_DIR \
      bash -c "cd '$MVN_DIR' && ${MVN[*]} -B -s '$HEAVY_WORK/settings-disconnected.xml' -Dmaven.repo.local='$HEAVY_WORK/mvn-repo' dependency:resolve"
[[ $CLIENT_RC -eq 0 ]] || { tail -40 "$HEAVY_WORK/${MARK_MVN_SYNTH}.txt" >&2; heavy_fail "mvn could not resolve the range through the composed metadata"; }
heavy_wire_re_after "${MARK_MVN_SYNTH}" "GET /proxy/$MVN_REG/maven2/$MVN_GROUP_PATH/$MVN_ARTIFACT/maven-metadata.xml -> 200 .*X-BatleHub-Listing: synthesised" \
  "maven-metadata.xml was not answered as synthesised"
heavy_wire_re_after "${MARK_MVN_SYNTH}" "GET /proxy/$MVN_REG/maven2/$MVN_GROUP_PATH/$MVN_ARTIFACT/$MVN_VERSION/$MVN_ARTIFACT-$MVN_VERSION.jar -> 200" \
  "mvn did not fetch the jar the composed metadata named"
# The checksum Maven asks for beside the composed document answers (RFC
# 0008-bis §13.5): one request, not minutes of retried 503s.
heavy_wire_re_after "${MARK_MVN_SYNTH}" "GET /proxy/$MVN_REG/maven2/$MVN_GROUP_PATH/$MVN_ARTIFACT/maven-metadata.xml.sha1 -> 200" \
  "the composed metadata's .sha1 was not answered"
measure "mvn  | dependency:resolve, [${MVN_VERSION%.*},), synthesis on | maven-metadata.xml -> 200 synthesised, then the pom and jar -> 200 | exit 0 after ${CLIENT_SECS}s | resolved $MVN_VERSION"
heavy_log "MVN-SYNTH-OK (a range resolved through metadata this instance composed)"

heavy_mark "dotnet-synth"
DOTNET_SDK="$("${DOTNET[@]}" --version 2>/dev/null | head -1)"
TFM="net${DOTNET_SDK%%.*}.0"
NET_DIR="$HEAVY_WORK/dotnet-consumer"
mkdir -p "$NET_DIR"
# NuGet refuses a plain-http source unless the config says so (NU1302); the
# tap is http, as it is in nuget.sh.
cat >"$NET_DIR/nuget.config" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <add key="airgap" value="$HEAVY_TAP_BASE/proxy/$NUGET_REG/nuget/v3/index.json" allowInsecureConnections="true" />
  </packageSources>
</configuration>
EOF
cat >"$NET_DIR/consumer.csproj" <<EOF
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>$TFM</TargetFramework>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="$NUGET_PKG" Version="${NUGET_VERSION%%.*}.*" />
  </ItemGroup>
</Project>
EOF
heavy_log "dotnet restore of $NUGET_PKG ${NUGET_VERSION%%.*}.* against the composed flat index"
run_client "dotnet restore" "$HEAVY_WORK/dotnet-synth.txt" \
  env -u MISE_DATA_DIR -u MISE_CACHE_DIR -u MISE_CONFIG_DIR -u MISE_STATE_DIR \
      NUGET_PACKAGES="$HEAVY_WORK/nuget-packages" DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 DOTNET_CLI_HOME="$HEAVY_WORK/dotnet-home" \
      bash -c "cd '$NET_DIR' && ${DOTNET[*]} restore"
[[ $CLIENT_RC -eq 0 ]] || { tail -40 "$HEAVY_WORK/dotnet-synth.txt" >&2; heavy_fail "dotnet restore could not resolve the floating version through the composed flat index"; }
heavy_wire_re_after "dotnet-synth" "GET /proxy/$NUGET_REG/nuget/v3/flat/$NUGET_PKG/index.json -> 200 .*X-BatleHub-Listing: synthesised" \
  "the flat index was not answered as synthesised"
heavy_wire_re_after "dotnet-synth" "GET /proxy/$NUGET_REG/nuget/v3/flat/$NUGET_PKG/$NUGET_VERSION/$NUGET_PKG.$NUGET_VERSION.nupkg -> 200" \
  "dotnet did not fetch the package the composed index named"
measure "dotnet | restore, $NUGET_PKG ${NUGET_VERSION%%.*}.*, synthesis on | flat index -> 200 synthesised, then the nupkg -> 200 | exit 0 after ${CLIENT_SECS}s | restored $NUGET_VERSION"
heavy_log "DOTNET-SYNTH-OK (a floating version resolved through a flat index this instance composed)"


# ── 7c. The renderers that open the artifact at import (0008-bis §13.6) ─────
#
# Bundler resolves from the compact index, whose per-gem lines carry the
# dependencies read off the gemspec inside the `.gem`; micromamba resolves
# from `repodata.json`, whose entries are each package's `info/index.json`.
# Both were read at import and are composed here.

heavy_mark "${MARK_BUNDLE_SYNTH}"
GEM_DIR="$HEAVY_WORK/gem-consumer"
mkdir -p "$GEM_DIR"
cat >"$GEM_DIR/Gemfile" <<EOF
source "$HEAVY_TAP_BASE/proxy/$GEMS_REG"
gem "$GEM"
EOF
heavy_log "bundle install of $GEM against the composed compact index"
run_client "bundle install" "$HEAVY_WORK/${MARK_BUNDLE_SYNTH}.txt" \
  env -u MISE_DATA_DIR -u MISE_CACHE_DIR -u MISE_CONFIG_DIR -u MISE_STATE_DIR \
      GEM_HOME="$GEM_HOME" GEM_PATH="$GEM_PATH" \
      BUNDLE_USER_HOME="$HEAVY_WORK/bundle-home" BUNDLE_PATH="$GEM_DIR/vendor" BUNDLE_DISABLE_VERSION_CHECK=1 \
      bash -c "cd '$GEM_DIR' && ${BUNDLE[*]} install"
[[ $CLIENT_RC -eq 0 ]] || { tail -40 "$HEAVY_WORK/${MARK_BUNDLE_SYNTH}.txt" >&2; heavy_fail "bundle install could not resolve $GEM through the composed compact index"; }
heavy_wire_re_after "${MARK_BUNDLE_SYNTH}" "GET /proxy/$GEMS_REG/versions -> 200 .*X-BatleHub-Listing: synthesised" \
  "the compact /versions was not answered as synthesised"
heavy_wire_re_after "${MARK_BUNDLE_SYNTH}" "GET /proxy/$GEMS_REG/info/$GEM -> 200 .*X-BatleHub-Listing: synthesised" \
  "the compact /info/$GEM was not answered as synthesised"
heavy_wire_re_after "${MARK_BUNDLE_SYNTH}" "GET /proxy/$GEMS_REG/gems/$GEM-$GEM_VERSION.gem -> 200" \
  "bundler did not fetch the gem the composed index named"
grep -q "$GEM ($GEM_VERSION)" "$GEM_DIR/Gemfile.lock" || { cat "$GEM_DIR/Gemfile.lock" >&2; heavy_fail "Gemfile.lock does not pin $GEM $GEM_VERSION"; }
measure "bundle | install, gem \"$GEM\", synthesis on | /versions and /info/$GEM -> 200 synthesised (deps from the gemspec, read at import), then the gem -> 200 | exit 0 after ${CLIENT_SECS}s | Gemfile.lock pins $GEM_VERSION"
heavy_log "BUNDLE-SYNTH-OK (an unpinned gem resolved through a compact index this instance composed)"

heavy_mark "${MARK_CONDA_SYNTH}"
CONDA_ROOT="$HEAVY_WORK/mamba-root"
mkdir -p "$CONDA_ROOT"
heavy_log "micromamba create with $CONDA_PKG against the composed repodata.json"
run_client "micromamba create" "$HEAVY_WORK/${MARK_CONDA_SYNTH}.txt" \
  env MAMBA_ROOT_PREFIX="$CONDA_ROOT" "$MM" create -y --no-rc --override-channels \
      -c "$HEAVY_TAP_BASE/proxy/$CONDA_REG" --platform "$CONDA_SUBDIR" -n probe "$CONDA_PKG"
[[ $CLIENT_RC -eq 0 ]] || { tail -40 "$HEAVY_WORK/${MARK_CONDA_SYNTH}.txt" >&2; heavy_fail "micromamba could not install $CONDA_PKG through the composed repodata"; }
heavy_wire_re_after "${MARK_CONDA_SYNTH}" "GET /proxy/$CONDA_REG/$CONDA_SUBDIR/repodata.json[^ ]* -> 200 .*X-BatleHub-Listing: synthesised" \
  "the subdir's repodata was not answered as synthesised"
heavy_wire_re_after "${MARK_CONDA_SYNTH}" "GET /proxy/$CONDA_REG/noarch/repodata.json[^ ]* -> 200 .*X-BatleHub-Listing: synthesised" \
  "the empty noarch repodata was not answered as synthesised"
heavy_wire_re_after "${MARK_CONDA_SYNTH}" "GET /proxy/$CONDA_REG/$CONDA_SUBDIR/$CONDA_FILE -> 200" \
  "micromamba did not fetch the package the composed repodata named"
measure "conda | micromamba create $CONDA_PKG, synthesis on | $CONDA_SUBDIR and noarch repodata -> 200 synthesised (entries from info/index.json, read at import), then the package -> 200 | exit 0 after ${CLIENT_SECS}s | installed"
heavy_log "CONDA-SYNTH-OK (a package resolved through a repodata this instance composed)"

# ── 7d. Terraform: the download document, composed and verifiable (§13.7) ──
#
# `terraform init` resolves through the `versions` listing, reads the
# download document for its platform, fetches the archive, the checksum
# list and the list's signature the document names, verifies the signature
# against the document's keys and the archive against the list. Every one
# of those is composed or served here: the keys crossed the gap as facts
# on the manifest, the list and the signature as artifacts, and this
# instance signed nothing.

heavy_mark "${MARK_TERRAFORM_SYNTH}"
TF_PROJECT="$HEAVY_WORK/tf-project"
mkdir -p "$TF_PROJECT" "$HEAVY_WORK/tf-plugin-cache"
cat >"$TF_PROJECT/main.tf" <<EOF
terraform {
  required_providers {
    probe = {
      source  = "$TF_HOST/$TF_NS/$TF_TYPE"
      version = "$TF_PROVIDER_VERSION"
    }
  }
}
EOF
cat >"$HEAVY_WORK/terraformrc" <<EOF
plugin_cache_dir = "$HEAVY_WORK/tf-plugin-cache"
disable_checkpoint = true
EOF
heavy_log "terraform init ($TF_PROVIDER $TF_PROVIDER_VERSION through $TF_HOST, composed listing and download document)"
run_client "terraform init" "$HEAVY_WORK/${MARK_TERRAFORM_SYNTH}.txt" \
  env -u MISE_DATA_DIR -u MISE_CACHE_DIR -u MISE_CONFIG_DIR -u MISE_STATE_DIR \
      SSL_CERT_FILE="$TF_CERT" TF_CLI_CONFIG_FILE="$HEAVY_WORK/terraformrc" TF_IN_AUTOMATION=1 CHECKPOINT_DISABLE=1 \
      bash -c "cd '$TF_PROJECT' && ${TF[*]} init -no-color"
[[ $CLIENT_RC -eq 0 ]] || { tail -40 "$HEAVY_WORK/${MARK_TERRAFORM_SYNTH}.txt" >&2; heavy_fail "terraform init could not install $TF_PROVIDER through the composed download document"; }
grep -q "Terraform has been successfully initialized" "$HEAVY_WORK/${MARK_TERRAFORM_SYNTH}.txt" \
  || heavy_fail "terraform init reported no success line"
grep -qi "signed by" "$HEAVY_WORK/${MARK_TERRAFORM_SYNTH}.txt" \
  || { tail -20 "$HEAVY_WORK/${MARK_TERRAFORM_SYNTH}.txt" >&2; heavy_fail "Terraform did not report a signature verification — the carried keys, the held list and its signature are what make that possible"; }
TF_BASE="/v1/providers/$TF_NS/$TF_TYPE"
heavy_wire_after "${MARK_TERRAFORM_SYNTH}" "GET /.well-known/terraform.json -> 200" \
  "discovery did not answer on Terraform's host"
heavy_wire_re_after "${MARK_TERRAFORM_SYNTH}" "GET $TF_BASE/versions -> 200 .*X-BatleHub-Listing: synthesised" \
  "the versions listing was not answered as synthesised"
heavy_wire_re_after "${MARK_TERRAFORM_SYNTH}" "GET $TF_BASE/$TF_PROVIDER_VERSION/download/linux/amd64 -> 200 .*X-BatleHub-Listing: synthesised" \
  "the download document was not answered as synthesised"
heavy_wire_after "${MARK_TERRAFORM_SYNTH}" "$TF_BASE/$TF_PROVIDER_VERSION/shasums -> 200" \
  "the checksum list was not served from the held set"
heavy_wire_after "${MARK_TERRAFORM_SYNTH}" "$TF_BASE/$TF_PROVIDER_VERSION/shasums.sig -> 200" \
  "the signature was not served from the held set"
heavy_wire_after "${MARK_TERRAFORM_SYNTH}" "$TF_BASE/$TF_PROVIDER_VERSION/artifact/linux/amd64 -> 200" \
  "the archive was not served from the held set"
measure "terraform | init, $TF_PROVIDER $TF_PROVIDER_VERSION, synthesis on | versions and download document -> 200 synthesised (keys carried on the manifest), then shasums, shasums.sig and the archive -> 200 | exit 0 after ${CLIENT_SECS}s | initialized, $(grep -i "signed by" "$HEAVY_WORK/${MARK_TERRAFORM_SYNTH}.txt" | head -1 | sed 's/^ *//')"
heavy_log "TERRAFORM-SYNTH-OK (a provider installed and verified through a download document this instance composed)"

# ── 7e. apk: the index composed over the held set, signed by the estate ─────
#
# The row RFC 0008-bis §4 gives `pacman` as "cannot be re-signed here", answered
# for the one OS kind that can: the bundle carried a `.apk`, and the index that
# names it is this instance's own document to write and sign (RFC 0026 §6.10,
# decision 8). Two halves, and the second is what makes the first mean
# something — a listing that named everything would also let the client through.

heavy_mark "$MARK_APK_SYNTH"
heavy_log "apk update against the composed index, then a fetch of the held package"
run_apk "$HEAVY_WORK/apk-synth" update \
  || { cat "$APK_OUT" >&2; heavy_fail "apk update failed against the composed index — the estate's signature did not verify"; }
grep -qE '[1-9][0-9]* distinct packages available' "$APK_OUT" \
  || { cat "$APK_OUT" >&2; heavy_fail "the composed index verified but named nothing"; }
heavy_client_said "$APK_OUT" '[0-9]+ distinct packages available'
heavy_wire_re_after "$MARK_APK_SYNTH" \
  "GET /proxy/$APK_REG/apk/$APK_DIR/APKINDEX[.]tar[.]gz -> 200 .*X-BatleHub-Listing: synthesised" \
  "the index was not answered as synthesised"

run_apk "$HEAVY_WORK/apk-synth" fetch --stdout "$APK_PKG" \
  || { cat "$APK_OUT" >&2; heavy_fail "apk could not fetch the package the composed index named"; }
heavy_wire_re_after "$MARK_APK_SYNTH" \
  "GET /proxy/$APK_REG/apk/$APK_DIR/$APK_PKG-$APK_VERSION[.]apk -> 200" \
  "the held package was not served"
measure "apk  | apk update + fetch $APK_PKG, synthesis on | GET APKINDEX.tar.gz -> 200 synthesised, then the .apk -> 200 | fetched"
heavy_log "APK-SYNTH-OK (the estate composed and signed a listing apk verified)"

# A package the bundle does not carry: absent from the *listing*, so apk stops
# in its own solver and never asks for a file. That is the distinction RFC
# 0008-bis draws — a missing listing and a missing artifact fail differently.
heavy_mark "apk-unheld"
if run_apk "$HEAVY_WORK/apk-synth" fetch --stdout "$APK_UNHELD"; then
  cat "$APK_OUT" >&2
  heavy_fail "apk fetched $APK_UNHELD — the composed index named a package the instance does not hold"
fi
heavy_client_said "$APK_OUT" '(unable to select|not found|no such package|ERROR)'
if [[ "$(heavy_wire_count_after "apk-unheld" "GET /proxy/$APK_REG/apk/$APK_DIR/$APK_UNHELD-[^ ]*[.]apk")" != "0" ]]; then
  heavy_fail "apk asked for $APK_UNHELD — it was listed, and the listing must name only what is held"
fi
measure "apk  | apk fetch $APK_UNHELD (not held) | absent from the composed listing | stopped in the solver, no request"
heavy_log "APK-UNHELD-OK (the listing named only what the bundle carried)"

# ── 7f. devfile: the indexes composed over the held stack (RFC 0035 §6.8) ───
#
# The real `registry-library` against the disconnected instance, egress
# denied: its index read resolves through a v2 index composed from the held
# facts, and the manifest and the layer it then asks for by digest are the
# bundle's bytes. The devfile it writes must hash to the layer the carried
# manifest names — the check `registry-library` itself does not enforce.
heavy_devfile_client
DEVFILE_MARK="devfile-synth"
DEVFILE_OUT="$HEAVY_WORK/$DEVFILE_MARK"
mkdir -p "$DEVFILE_OUT/ctx"
heavy_mark "$DEVFILE_MARK"
"${DENY[@]}" HOME="$DEVFILE_OUT" "$HEAVY_DEVFILE_CLIENT" pull \
  "http://devfile.localhost:$HEAVY_TAP_PORT/" "$DEVFILE_STACK:$DEVFILE_VERSION" \
  --new-index-schema --context "$DEVFILE_OUT/ctx" >"$DEVFILE_OUT.txt" 2>&1 || true
grep -q "Failed" "$DEVFILE_OUT.txt" && { cat "$DEVFILE_OUT.txt" >&2; heavy_fail "registry-library reported a failure against the disconnected instance"; }
heavy_wire_re_after "$DEVFILE_MARK" '^GET /v2index -> 200' \
  "the composed v2 index did not answer"
heavy_wire_re_after "$DEVFILE_MARK" "^HEAD /v2/devfile-catalog/$DEVFILE_STACK/manifests/$DEVFILE_VERSION -> 200" \
  "the held manifest did not answer by tag"
heavy_wire_re_after "$DEVFILE_MARK" "^GET /v2/devfile-catalog/$DEVFILE_STACK/blobs/sha256:[0-9a-f]{64} -> 200" \
  "the held layer did not answer by digest"
[[ -s "$DEVFILE_OUT/ctx/devfile.yaml" ]] || { cat "$DEVFILE_OUT.txt" >&2; heavy_fail "the pull wrote no devfile"; }
WANT="$(curl -fsS "$AG_BASE/proxy/$DEVFILE_REG/v2/devfile-catalog/$DEVFILE_STACK/manifests/$DEVFILE_VERSION" \
  | python3 -c 'import json,sys; m=json.load(sys.stdin); print([l["digest"] for l in m["layers"] if l.get("annotations",{}).get("org.opencontainers.image.title")=="devfile.yaml"][0])')"
GOT="sha256:$(sha256sum "$DEVFILE_OUT/ctx/devfile.yaml" | cut -d' ' -f1)"
[[ "$GOT" == "$WANT" ]] || heavy_fail "the devfile pulled from the air gap ($GOT) is not the layer its manifest names ($WANT)"
measure "devfile | registry-library pull $DEVFILE_STACK:$DEVFILE_VERSION | composed v2 index, held manifest and layer | pulled, digest verified"
heavy_log "DEVFILE-SYNTH-OK (a stack pulled through indexes composed from the held facts)"

# ── 7g. helm: index.yaml composed over the held chart (RFC 0029 §6.11) ──────
#
# The real `helm`, egress denied, against a disconnected instance that holds
# one chart archive and its `.prov`. `helm repo add` reads an index composed
# from the archive's own `Chart.yaml` — an entry without `apiVersion` is one
# helm drops as invalid, so the pull below is also the proof the import read
# it. `--verify` checks the carried `.prov` against cert-manager's key, and a
# version the bundle does not carry fails on helm's own not-found with no
# archive requested.
heavy_need helm "helm (https://helm.sh)"
HELM_HOME="$HEAVY_WORK/helm-airgap"
mkdir -p "$HELM_HOME/pulled" "$HELM_HOME/unheld"
HELM_ENV=(HELM_CONFIG_HOME="$HELM_HOME/config" HELM_CACHE_HOME="$HELM_HOME/cache"
          HELM_DATA_HOME="$HELM_HOME/data")
HELM_MARK="helm-synth"
heavy_mark "$HELM_MARK"
"${DENY[@]}" "${HELM_ENV[@]}" helm repo add airgap "$HEAVY_TAP_BASE/proxy/$HELM_REG/helm" \
  >"$HEAVY_WORK/$HELM_MARK-add.txt" 2>&1 \
  || { cat "$HEAVY_WORK/$HELM_MARK-add.txt" >&2; heavy_fail "helm repo add failed against the disconnected instance"; }
"${DENY[@]}" "${HELM_ENV[@]}" helm pull "airgap/$HELM_CHART" --version "$HELM_VERSION" \
  --verify --keyring "$HEAVY_WORK/helm-keyring.gpg" -d "$HELM_HOME/pulled" \
  >"$HEAVY_WORK/$HELM_MARK.txt" 2>&1 \
  || { cat "$HEAVY_WORK/$HELM_MARK.txt" >&2; heavy_fail "helm pull --verify of the held chart failed against the disconnected instance"; }
grep -qE "Signed by|Using Key|Chart Hash Verified" "$HEAVY_WORK/$HELM_MARK.txt" \
  || { cat "$HEAVY_WORK/$HELM_MARK.txt" >&2; heavy_fail "helm did not report the carried .prov verified"; }
heavy_wire_re_after "$HELM_MARK" "^GET /proxy/$HELM_REG/helm/index.yaml -> 200" \
  "the composed index did not answer"
heavy_wire_re_after "$HELM_MARK" "^GET /proxy/$HELM_REG/helm/charts/$HELM_CHART-$HELM_VERSION[.]tgz -> 200" \
  "the held archive did not answer"
heavy_wire_re_after "$HELM_MARK" "^GET /proxy/$HELM_REG/helm/charts/$HELM_CHART-$HELM_VERSION[.]tgz[.]prov -> 200" \
  "the held .prov did not answer"
HELM_SYNTH="$(curl -fsS -o /dev/null -D - "$AG_BASE/proxy/$HELM_REG/helm/index.yaml" | tr -d '\r' \
  | awk -F': ' 'tolower($1) == "x-batlehub-listing" { print $2 }')"
[[ "$HELM_SYNTH" == synthesised ]] || heavy_fail "index.yaml was not synthesised (X-BatleHub-Listing: '$HELM_SYNTH')"

HELM_UNHELD_MARK="helm-unheld"
heavy_mark "$HELM_UNHELD_MARK"
if "${DENY[@]}" "${HELM_ENV[@]}" helm pull "airgap/$HELM_CHART" --version "$HELM_UNHELD" \
    -d "$HELM_HOME/unheld" >"$HEAVY_WORK/$HELM_UNHELD_MARK.txt" 2>&1; then
  heavy_fail "helm pulled $HELM_CHART $HELM_UNHELD, a version the bundle does not carry"
fi
grep -qE "not found|no chart version found" "$HEAVY_WORK/$HELM_UNHELD_MARK.txt" \
  || { cat "$HEAVY_WORK/$HELM_UNHELD_MARK.txt" >&2; heavy_fail "helm did not fail on its own not-found path for an unheld version"; }
HELM_UNHELD_HITS="$(heavy_wire_count_after "$HELM_UNHELD_MARK" "/proxy/$HELM_REG/helm/charts/")"
[[ "$HELM_UNHELD_HITS" == 0 ]] || heavy_fail "an unheld chart version still caused $HELM_UNHELD_HITS archive request(s)"
# The index was composed, not missed, and the unheld version asked for nothing.
HELM_MISSES="$(curl -fsS -H "Authorization: Bearer $ADMIN_TOKEN" \
  "$AG_BASE/api/v1/admin/air-gap/missing?registry=$HELM_REG&per_page=100")"
python3 -c 'import json,sys; d=json.loads(sys.argv[1]); assert not d["items"], d["items"]' "$HELM_MISSES" \
  || heavy_fail "the helm registry recorded a miss: $HELM_MISSES"
measure "helm | pull $HELM_CHART $HELM_VERSION --verify | composed index.yaml, held .tgz and .prov | pulled, signature verified; $HELM_UNHELD not in the index, no archive asked"
heavy_log "HELM-SYNTH-OK (a chart pulled and verified through an index composed from its own Chart.yaml)"

# ── 8. The miss log, after the second half ──────────────────────────────────
#
# Purged before the flip, so this is what the synthesised half left: none of
# the three listings, nothing the bundle carried, and pip's self-check.
# Scoped to this run's registries: the heavy suites share one database, so
# the unfiltered list is every run's. The carried keys are read off the
# bundle's own manifest, so "nothing the bundle carried is missing" is exact.
for r in "$NPM_REG" "$PIP_REG" "$GH_REG" "$CARGO_REG" "$GO_REG" "$MVN_REG" "$NUGET_REG" "$GEMS_REG" "$CONDA_REG" "$TF_REG"; do
  curl -s -H "Authorization: Bearer $ADMIN_TOKEN" "$AG_BASE/api/v1/admin/air-gap/missing?registry=$r&per_page=100" \
    > "$HEAVY_WORK/missing-$r.json"
done
python3 - "$HEAVY_WORK" "$HEAVY_WORK/estate.bhub" "$NPM_REG" "$NPM_PKG" "$PIP_REG" "$PIP_PKG" "$GH_REG" "$OWNER_REPO" "$TOOL_VERSION" "$TOOL_UNHELD_VERSION" "$MEASURE_FILE" "$CARGO_REG" "$GO_REG" "$MVN_REG" "$NUGET_REG" "$GO_MODULE" "$GEMS_REG" "$CONDA_REG" "$TF_REG" <<'PY' || heavy_fail "the miss log does not say what the clients asked for"
import json, sys, tarfile
work, bundle, npm_reg, npm_pkg, pip_reg, pip_pkg, gh_reg, repo, tool_v, tool_unheld, measure, cargo_reg, go_reg, mvn_reg, nuget_reg, go_module, gems_reg, conda_reg, tf_reg = sys.argv[1:]
with tarfile.open(bundle) as t:
    carried = {(e["registry"], e["key"]) for e in json.load(t.extractfile("manifest.json"))["entries"]}
rows = {}
for r in (npm_reg, pip_reg, gh_reg, cargo_reg, go_reg, mvn_reg, nuget_reg, gems_reg, conda_reg, tf_reg):
    d = json.load(open(f"{work}/missing-{r}.json"))
    assert d["air_gapped"] is True, d
    for i in d["items"]:
        rows[(i["registry"], i["kind"], i["storage_key"])] = i
print("miss log:", len(rows), "row(s):", sorted(f"{r}:{kind}:{k}" for (r, kind, k) in rows))
docs = {(r, k) for (r, kind, k) in rows if kind == "document"}
assert not any(r == npm_reg and k.startswith(npm_pkg) for (r, k) in docs), f"the synthesised packument was recorded as a miss: {docs}"
assert not any(r == pip_reg and k.startswith(pip_pkg) for (r, k) in docs), f"the synthesised simple page was recorded as a miss: {docs}"
gh_docs = {k for (r, k) in docs if r == gh_reg}
assert gh_docs == {f"{repo} (release)"}, f"the forge's document misses should be the one unheld release by tag: {gh_docs}"
unheld = rows[(gh_reg, "document", f"{repo} (release)")]
assert unheld.get("requested_version") == f"v{tool_unheld}", unheld
assert f"v{tool_v}" in unheld.get("held_versions", []), unheld
# pip's own "a new release of pip is available" check asks for `/simple/pip/`,
# which this instance does not hold, so it lands here as a document miss when it
# happens. **Allowed, not required.** pip performs that check at most once a
# week and keys it on a file in its cache directory rather than in the venv, so
# on a runner whose image already ran it the request never happens at all —
# measured on CI as `/simple/pip/ (the self-check) 0 time(s)`, which failed this
# assertion on a run where every other phase passed. What it was there to prove
# — that an unheld document is recorded as a miss, with what was asked for and
# what is held — is proven exactly by the forge assertion above, which does not
# depend on a client's bookkeeping. So the direction is inverted: pip may leave
# its self-check and nothing else.
pip_docs = {k for (r, k) in docs if r == pip_reg}
assert pip_docs <= {"pip (simple-json)"}, f"the only document miss pip may leave is its own self-check: {pip_docs}"
# What the four clients asked for beyond their composed listings, all of it
# measured and all of it honest (0008-bis §13.4): `go get` probes the
# parent module paths (`github.com`, `github.com/google`) before it settles
# on the module, and Maven asks for `.sha1`/`.md5` beside every file, the
# composed metadata included. Nothing else of theirs may be missing.
def expected_phase3(r, kind, k):
    if r == go_reg and kind == "document":
        return any(k == f"{p} (versions)" for p in ("/".join(module_parts[:i]) for i in range(1, len(module_parts))))
    if r == mvn_reg and kind == "artifact":
        return k.endswith(".sha1") or k.endswith(".md5")
    return False
module_parts = go_module.split("/")
phase3 = sorted(f"{r}:{kind}:{k}" for (r, kind, k) in rows
                if r in (cargo_reg, go_reg, mvn_reg, nuget_reg, gems_reg, conda_reg, tf_reg) and not expected_phase3(r, kind, k))
print("misses of the artifact-parsed kinds:", sorted(f"{r}:{kind}:{k}" for (r, kind, k) in rows if r in (gems_reg, conda_reg, tf_reg)))
assert not phase3, f"cargo, go, mvn, dotnet, bundler, micromamba and terraform resolved through composed listings, so nothing of theirs is missing but the probes and checksum files: {phase3}"
assert not any(r == gh_reg and k.endswith(f"{repo}/v{tool_v}") for (r, kind, k) in rows), f"the composed release by tag was recorded as a miss: {list(rows)}"
missing_carried = [(r, k) for (r, kind, k) in rows if (r, k) in carried]
assert not missing_carried, f"a key the bundle carried was recorded as missing: {missing_carried}"
with open(measure, "a") as f:
    for (r, kind, k), i in sorted(rows.items()):
        f.write(f"miss | {r} | {kind} | {k} | requested={i.get('requested_version') or '-'} held={','.join(i.get('held_versions') or []) or '-'} | requests={i.get('count')}\n")
PY
heavy_log "AIRGAP-MISSLOG-OK (after the synthesised half: no listing missing, nothing carried missing, pip's self-check the one row)"

heavy_log "Measurement (RFC 0008-bis phase 0), npm $(npm --version), pip $PIP_VERSION_STR, $("${MISE[@]}" --version 2>/dev/null | head -1), $("${TF[@]}" version 2>/dev/null | head -1)"
cat "$MEASURE_FILE"

heavy_stop_second_server
heavy_done AIRGAP-HEAVY-OK
