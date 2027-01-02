#!/usr/bin/env bash
# Heavy closed-world suite — one registry kind per phase, each proving the same
# sentence: with the client able to reach nothing but this BatleHub, the
# dependencies come from it, the build runs, and the program runs.
#
# BatleHub keeps its egress; the package manager, or whatever tool stands in
# for one, gets none. That asymmetry is the whole design: the instance is the
# only route to the internet, so anything a phase obtains, it obtained here.
#
# `tests/heavy/rustup.sh` is this claim for Rust, and proves one thing more —
# there the compiler comes from the instance too, because rustup *is* the
# package manager. §11 (nvm), §12 (SDKMAN), §16 (the JetBrains Runtime) and
# §19 (helm) make that same stronger claim for their kinds: what crosses the
# proxy is the runtime or the tool, and it is then executed. Where the package
# manager is npm, pip, Maven, Bundler, NuGet, Composer, conda or the Go tool,
# the runtime comes with the runner and what has to survive the closed world is
# the resolve and the build.
#
# Two phases end differently, and say so where they do: an editor extension
# (§13, §14) and an IDE plugin (§15) are not programs, so what is asserted is
# that the artifact the instance served is the one that was asked for, opened —
# and, for the two that go through an editor, listed back by it.
#
# The world is closed as `mise.sh` §4 and `airgap.sh` close it — every client
# process runs with HTTP(S)_PROXY set and only the loopback exempted — with one
# difference: the proxy here is a *running* one that relays the loopback and
# refuses every other host (`closed_proxy.py`), not a port nothing listens on.
# A dead port closes the world only for a client that honours `NO_PROXY`, and
# VS Code's server CLI does not read it, so it sent its request for this
# instance to the dead port and the closed world was closed to the instance
# too. §0 asserts the denial against two real hosts before any phase depends on
# it — a phase that passes with egress open is green for the wrong reason, and
# that is the failure mode this suite exists to avoid. The *server* keeps its
# egress: it is the one process allowed upstream.
#
# One file rather than twenty-two, following `authz.sh`: the machinery (the
# denial, the control probe, the build-and-run assertion, the transcript
# scoping) is identical across kinds and only the client differs, so twenty-two
# copies would drift. Each phase is selected by name and runs against its own
# registry on one instance.
#
#   bash tests/heavy/closed_world.sh go        # one kind
#   bash tests/heavy/closed_world.sh all       # every kind, one server
#
# Two phases run their client inside that client's own distribution image —
# `dnf` in AlmaLinux 9 and `pacman` in Arch — because a distribution package is
# linked against its own libraries and cannot be executed anywhere else. They
# need podman or docker, and nothing else; the runner no longer has to host a
# foreign package manager. See "The three OS package managers" below.
#
# Three phases can be left unmeasured: `HEAVY_CW_SKIP_RPM=1` and
# `HEAVY_CW_SKIP_PACMAN=1` for a machine with no container engine, and
# `HEAVY_CW_SKIP_JB=1` for one that cannot spare the ~1.5 GB IntelliJ. Each
# prints a SKIPPED banner naming the row it did not measure; absent the
# variable, a missing client is a failed run rather than a quiet pass.
#
# Every phase's program prints `CLOSED-WORLD-RAN <value>` and the assertion is
# that line: a build that links a dependency proves the download, and a program
# that prints what the dependency computed proves the code in it ran.
#
# Run via `task test:closed-world-heavy` (all phases) or `task
# test:closed-world-heavy -- go`. Needs network *for the server*: the upstreams
# are the twenty-two public registries in `config.closed-world.toml`.
# Environment knobs: DATABASE_URL (required), HEAVY_PORT (8155), HEAVY_TAP_PORT
# (8156), HEAVY_TF_TAP_PORT (8157, the TLS tap the Terraform phase needs),
# HEAVY_CW_UPGRADE_PORT (8159, v1.11.0 then the build under test, dnf_upgrade),
# COVERAGE, and one `HEAVY_CW_*` pin per client the suite resolves for itself —
# declared together below, so the version a phase asserts against is in one
# place rather than in twenty-two.

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"
HTTP_CODE_FMT='%{http_code}'

# What provides npm and node, for heavy_need's hint.
readonly NODEJS=nodejs

heavy_init closed_world 8155 8156
heavy_need curl "curl"
heavy_need python3 "python3 (the wire tap)"

# Ordered so the cheap phases fail first: a broken instance is better found by
# `go` in a minute than by `jbplugin` after a 1.5 GB download.
PHASES=(go node python java ruby dotnet php conda terraform mise
        mise-versions godist mise-java mise-core mise-http mise-backends mise-bootstrap nvm sdkman ovsx helm apt forgejo gitlab jbr vscode jbplugin
        dnf dnf_local dnf_upgrade pacman ansible devfile allowlist caffeine git huggingface)
WANTED=("$@")
[[ "${#WANTED[@]}" == 0 || "${WANTED[0]}" == "all" ]] && WANTED=("${PHASES[@]}")
for want in "${WANTED[@]}"; do
  printf '%s\n' "${PHASES[@]}" | grep -qx "$want" \
    || heavy_fail "unknown phase '$want' — one of: ${PHASES[*]}, or all"
done

# Client pins. Only the ones this suite resolves through mise are named here;
# a client the runner already has is used as it is, and its version goes in the
# transcript rather than in a variable.
NODE_DEPS_TYPESCRIPT="${HEAVY_CW_TYPESCRIPT:-5.9.3}"
RUBY_VERSION="${HEAVY_CW_RUBY:-3.3.12}"
# Bundler is pinned separately from the interpreter because §5 may have to
# install one: a distribution ruby is packaged without the binstub.
BUNDLER_VERSION="${HEAVY_CW_BUNDLER:-4.0.17}"
JAVA_VERSION="${HEAVY_CW_JAVA:-temurin-21.0.12+101.0.LTS}"
MAVEN_VERSION="${HEAVY_CW_MAVEN:-3.9.16}"
# RFC 0053 §6.P: a GitHub tool the bootstrap rule does not cover, and an npm
# tool mise installs with the npm `setup` configured from the project's mise.toml.
MB_FZF="${HEAVY_CW_MB_FZF:-0.75.0}"
MB_NODE="${HEAVY_CW_MB_NODE:-22}"
MB_COWSAY="${HEAVY_CW_MB_COWSAY:-1.6.0}"
DOTNET_VERSION="${HEAVY_CW_DOTNET:-10.0}"
TERRAFORM_VERSION="${HEAVY_CW_TERRAFORM:-1.16.2}"
MISE_TOOL="${HEAVY_CW_MISE_TOOL:-github:cli/cli}"
# The mise `heavy_runner_for` falls back to when none is on PATH.
readonly CW_MISE='mise@latest'
MISE_TOOL_VERSION="${HEAVY_CW_MISE_TOOL_VERSION:-2.60.0}"
PHP_VERSION="${HEAVY_CW_PHP:-8.3.28}"
COMPOSER_VERSION="${HEAVY_CW_COMPOSER:-2.10.2}"
MICROMAMBA_VERSION="${HEAVY_CW_MICROMAMBA:-2.9.0}"
ANSIBLE_CORE_VERSION="${HEAVY_CW_ANSIBLE:-2.19.3}"
# RFC 0058 §6.8: the Hub client and the Xet client it installs by default.
HF_HUB_VERSION="${HEAVY_CW_HF_HUB:-2.7.0}"
HF_XET_VERSION="${HEAVY_CW_HF_XET:-1.8.2}"
# Case 8's loader. No torch: `AutoConfig` + `AutoTokenizer` read the same
# documents and files `AutoModel` would, without a CPU torch install.
HF_TRANSFORMERS_VERSION="${HEAVY_CW_TRANSFORMERS:-5.27.1}"

# The second half's pins. A *tool* installer is pinned twice over — the client
# and the thing it installs — because both are versions this suite asserts
# against, and a floating one turns an aged release into a failure that reads
# like a server bug.
NVM_VERSION="${HEAVY_CW_NVM:-0.40.3}"
NODE_DIST_VERSION="${HEAVY_CW_NODE_DIST:-22.11.0}"
# A Go release and the one before it: the first is installed, the second
# blocked and refused. Both are in go.dev's release document for good.
GODIST_GO="${HEAVY_CW_GODIST_GO:-1.25.4}"
GODIST_BLOCKED="${HEAVY_CW_GODIST_BLOCKED:-1.25.3}"
# mise-java (RFC 0048 §6.P obs. 3-6, 12): one JDK installed, its neighbour
# blocked — both Temurin 21 on github.com/adoptium, whose archives redirect to
# release-assets.githubusercontent.com. The keys are mise's own
# (`{vendor}-{version}`, java.rs:911-944), probed in the GA linux/x86_64
# document on 2026-11-14.
MJ_JDK="${HEAVY_CW_MJ_JDK:-temurin-21.0.6+7.0.LTS}"
MJ_BLOCKED="${HEAVY_CW_MJ_BLOCKED:-temurin-21.0.5+11.0.LTS}"
# mise's core toolchains (RFC 0048 §6.P): one release of each, every one
# probed on its host on 2026-11-14. Elixir is built for the OTP it runs on.
MC_ZIG="${HEAVY_CW_MC_ZIG:-0.15.2}"
MC_DENO="${HEAVY_CW_MC_DENO:-2.5.6}"
MC_OTP="${HEAVY_CW_MC_OTP:-27.3.4}"
MC_ELIXIR="${HEAVY_CW_MC_ELIXIR:-1.18.4-otp-27}"
MC_SWIFT="${HEAVY_CW_MC_SWIFT:-6.2}"
MC_NODE="${HEAVY_CW_MC_NODE:-24.11.0}"
MC_RUST="${HEAVY_CW_MC_RUST:-1.98.1}"
MC_DOTNET="${HEAVY_CW_MC_DOTNET:-9.0.100}"
# RFC 0047 §6.P cases 3, 4, 6: an aqua `http` tool, an embedded vfox plugin,
# and a refused product, each probed on its host on 2026-11-14.
MH_KUBECTL="${HEAVY_CW_MH_KUBECTL:-1.31.0}"
MH_ANT="${HEAVY_CW_MH_ANT:-1.10.15}"
MH_CONSUL="${HEAVY_CW_MH_CONSUL:-1.20.1}"
# RFC 0047 §6.P cases 1, 2, 5: a conda-forge tool, a bioconda one with no
# dependency outside its channel (mise solves against one channel only,
# `conda.rs` `solve_packages`), and a `dotnet:` tool, each checked upstream on
# 2026-11-14.
MB_CONDA_JQ="${HEAVY_CW_MB_CONDA_JQ:-1.7.1}"
MB_BIO_MOSDEPTH="${HEAVY_CW_MB_BIO_MOSDEPTH:-0.3.3}"
MB_DOTNET_TOOL="${HEAVY_CW_MB_DOTNET_TOOL:-dotnet-outdated-tool}"
MB_DOTNET_TOOL_VERSION="${HEAVY_CW_MB_DOTNET_TOOL_VERSION:-4.6.4}"
SDKMAN_CLI_VERSION="${HEAVY_CW_SDKMAN_CLI:-5.23.0}"
# The java version is *not* pinned: the phase reads it from the instance's own
# `candidates/default/java`, so it asks for whatever SDKMAN would have given a
# developer that day. `HEAVY_CW_SDKMAN_JAVA` overrides.
OVSX_VERSION="${HEAVY_CW_OVSX:-1.1.1}"
OVSX_EXT="${HEAVY_CW_OVSX_EXT:-redhat.vscode-yaml}"
THEIA_OVSX_VERSION="${HEAVY_CW_THEIA_OVSX:-1.76.0}"
# Its newest version needs VS Code ^1.90 and its older ones ^1.68: an editor at
# 1.80 has to page past the newest to find one it can run.
THEIA_FALLBACK_EXT="${HEAVY_CW_THEIA_FALLBACK_EXT:-dbaeumer.vscode-eslint}"
VSCODE_VERSION="${HEAVY_CW_VSCODE:-1.136.2}"
VSCODE_EXT="${HEAVY_CW_VSCODE_EXT:-redhat.vscode-yaml}"
IDEA_VERSION="${HEAVY_CW_IDEA:-2026.1.3}"
JB_PLUGIN="${HEAVY_CW_JB_PLUGIN:-IdeaVIM}"
# What the installed plugin's directory is called on disk, which is not the id.
JB_PLUGIN_DIR_MATCH="${HEAVY_CW_JB_PLUGIN_DIR:-ideavim}"
JBR_PATH="${HEAVY_CW_JBR_PATH:-intellij-jbr/jbr_jcef-21.0.5-linux-x64-b631.30.tar.gz}"
FORGEJO_TOOL="${HEAVY_CW_FORGEJO_TOOL:-forgejo/forgejo}"
FORGEJO_TOOL_VERSION="${HEAVY_CW_FORGEJO_TOOL_VERSION:-16.0.4}"
FORGEJO_TOOL_BIN="${HEAVY_CW_FORGEJO_TOOL_BIN:-forgejo}"
GITLAB_TOOL="${HEAVY_CW_GITLAB_TOOL:-gitlab-org/cli}"
GITLAB_TOOL_VERSION="${HEAVY_CW_GITLAB_TOOL_VERSION:-1.117.0}"
GITLAB_TOOL_BIN="${HEAVY_CW_GITLAB_TOOL_BIN:-glab}"
HELM_VERSION="${HEAVY_CW_HELM:-3.16.4}"
# The chart the `helm` kind's half of the phase pulls through a helm registry.
HELM_CW_CHART="${HEAVY_CW_HELM_CHART:-v1.21.2}"
# The three OS package managers: the package, the path its binary lands on once
# the archive is unpacked, and the first thing that binary prints — which is
# what `cw_ran` matches, so it is declared beside the package rather than
# buried in the phase.
APT_SUITE="${HEAVY_CW_APT_SUITE:-noble}"
APT_PACKAGE="${HEAVY_CW_APT_PACKAGE:-hello}"
APT_PACKAGE_BIN="${HEAVY_CW_APT_PACKAGE_BIN:-usr/bin/hello}"
APT_PACKAGE_RAN="${HEAVY_CW_APT_PACKAGE_RAN:-Hello, world!}"
APT_KEYRING="${HEAVY_CW_APT_KEYRING:-/usr/share/keyrings/ubuntu-archive-keyring.gpg}"
# `pv`, not `htop`: only the mirrored repository is enabled, so the package has
# to resolve inside it. EPEL's htop needs `libnl`, `libnl-genl` and `libhwloc`,
# which live in AlmaLinux's own BaseOS/AppStream and are not in the base image —
# `nothing provides libnl-3.so.200()(64bit)`, a dependency solver saying the
# repository set is short, not that the proxy failed. `pv` requires `libc` and
# `rtld` and nothing else, so what the phase measures is the mirror.
DNF_PACKAGE="${HEAVY_CW_DNF_PACKAGE:-pv}"
DNF_PACKAGE_CMD="${HEAVY_CW_DNF_PACKAGE_CMD:-pv}"
DNF_PACKAGE_RAN="${HEAVY_CW_DNF_PACKAGE_RAN:-pv}"
PACMAN_PACKAGE="${HEAVY_CW_PACMAN_PACKAGE:-jq}"
PACMAN_PACKAGE_CMD="${HEAVY_CW_PACMAN_PACKAGE_CMD:-jq}"
PACMAN_PACKAGE_RAN="${HEAVY_CW_PACMAN_PACKAGE_RAN:-jq-}"
# The two containerised clients' images. Neither is on Docker Hub, and that is
# the point: Docker Hub's anonymous pull budget is counted per source IP, and a
# hosted runner's IP is shared with every other job on that machine — the same
# arithmetic that makes the forge suites' anonymous GitHub budget unreliable.
RPM_IMAGE="${HEAVY_CW_RPM_IMAGE:-quay.io/almalinuxorg/almalinux:9}"
PACMAN_IMAGE="${HEAVY_CW_PACMAN_IMAGE:-ghcr.io/archlinux/archlinux:base}"

GO_REG="go-$HEAVY_RUN"
NPM_REG="npm-$HEAVY_RUN"
PYPI_REG="pypi-$HEAVY_RUN"
MAVEN_REG="maven-$HEAVY_RUN"
GEMS_REG="gems-$HEAVY_RUN"
NUGET_REG="nuget-$HEAVY_RUN"
COMPOSER_REG="composer-$HEAVY_RUN"
CONDA_REG="conda-$HEAVY_RUN"
CONDA_BIO_REG="conda-bio-$HEAVY_RUN"
TF_REG="tf-$HEAVY_RUN"
GITHUB_REG="github-$HEAVY_RUN"
NODEDIST_REG="nodedist-$HEAVY_RUN"
GODIST_REG="godist-$HEAVY_RUN"
MJ_REG="mise-java-$HEAVY_RUN"
SDKMAN_REG="sdkman-$HEAVY_RUN"
OVSX_REG="ovsx-$HEAVY_RUN"
VSCODE_REG="vscode-$HEAVY_RUN"
JBM_REG="jbm-$HEAVY_RUN"
JB_REG="jb-$HEAVY_RUN"
FORGEJO_REG="forgejo-$HEAVY_RUN"
GITLAB_REG="gitlab-$HEAVY_RUN"
HELM_REG="helm-$HEAVY_RUN"
HELM_CHARTS_REG="charts-$HEAVY_RUN"
DEB_REG="deb-$HEAVY_RUN"
RPM_REG="rpm-$HEAVY_RUN"
RPM_LOCAL_REG="rpm-local-$HEAVY_RUN"
PACMAN_REG="pacman-$HEAVY_RUN"
GALAXY_REG="galaxy-$HEAVY_RUN"
DEVFILE_REG="devfile-$HEAVY_RUN"
MV_REG="mise-versions-$HEAVY_RUN"
MV_GATED_REG="mise-versions-gated-$HEAVY_RUN"
GIT_REG="git-$HEAVY_RUN"
HF_REG="hf-$HEAVY_RUN"
HF_ALLOW_REG="hf-allow-$HEAVY_RUN"
HF_OC_REG="hf-oc-$HEAVY_RUN"
HF_STALE_REG="hf-stale-$HEAVY_RUN"
HF_XET_REG="hf-xet-$HEAVY_RUN"
HF_HYB_REG="hf-hyb-$HEAVY_RUN"
# The repository the `git` phase clones and builds against: small, no
# dependencies of its own, and a macro whose expansion is the program.
GIT_REPO="${HEAVY_CW_GIT_REPO:-rust-lang/cfg-if}"
# RFC 0045 §6.P case 9: the loopback file host the two `aw-*` generic
# registries mirror, read by the server from its own environment.
export HEAVY_CW_FILES_PORT="${HEAVY_CW_FILES_PORT:-8189}"

# RFC 0045 §6.P cases 3–6, 8 and 10: one loopback origin (`aw_fixture.py`)
# plays mise's registry archive host, the overlay tool's Forgejo and the origin
# a bounce lands on. Built and started before the server, which builds its
# overlay archive at startup and would otherwise remember a failure for 60 s.
export HEAVY_CW_AW_PORT="${HEAVY_CW_AW_PORT:-8188}"
AW_ROOT="$HEAVY_WORK/aw-origin"
AW_LOG="$HEAVY_WORK/aw-origin.log"
AW_VERSION="2.4.0"
AW_UUID="5e1c0a2e-0045-4a7e-9f00-acme0deploy0"
AW_ASSET="acme-deploy-$AW_VERSION-linux-x86_64.tar.gz"

# aw_pack <dir> <out> — `dir/registry/*.toml` as mise's `latest.tar.zst`. tar
# with the zstd binary when there is one, else Python ≥ 3.14's own zstd.
aw_pack() {
  local dir="$1" out="$2"
  mkdir -p "$(dirname "$out")"
  if command -v zstd >/dev/null 2>&1; then
    tar -C "$dir" --zstd -cf "$out" registry
    return $?
  fi
  python3 -c 'import sys, tarfile
with tarfile.open(sys.argv[2], "w:zst") as t:
    t.add(sys.argv[1] + "/registry", "registry")' "$dir" "$out"
  return $?
}

# aw_release — the Forgejo release document of acme/deploy, as mise reads it
# (`src/forgejo.rs`: id, tag_name, draft, prerelease, created_at, assets with
# uuid and browser_download_url, all required).
aw_release() {
  local origin="http://127.0.0.1:$HEAVY_CW_AW_PORT"
  printf '{"id":45,"tag_name":"v%s","name":"v%s","draft":false,"prerelease":false,' "$AW_VERSION" "$AW_VERSION"
  printf '"created_at":"2026-01-01T00:00:00Z","published_at":"2026-01-01T00:00:00Z",'
  printf '"assets":[{"id":4501,"name":"%s","size":%s,"uuid":"%s",' "$AW_ASSET" "$(stat -c %s "$AW_ROOT/attachments/$AW_UUID")" "$AW_UUID"
  printf '"browser_download_url":"%s/acme/deploy/releases/download/v%s/%s"}]}' "$origin" "$AW_VERSION" "$AW_ASSET"
}

aw_fixture_build() {
  local src="$HEAVY_WORK/aw-src" pkg="$HEAVY_WORK/aw-pkg"
  local repo="$AW_ROOT/api/v1/repos/acme/deploy/releases"
  mkdir -p "$src/public/registry" "$src/colliding/registry" "$pkg/bin" "$AW_ROOT/attachments" \
    "$repo/tags" "$AW_ROOT/acme/deploy/raw"
  # The public archive: jq as mise's own registry spells it.
  printf '%s\n' 'backends = ["aqua:jqlang/jq", "asdf:mise-plugins/asdf-jq"]' \
    'description = "Command-line JSON processor"' 'version_order = "source"' \
    >"$src/public/registry/jq.toml"
  # The same, after upstream took the overlay's name (case 6).
  cp "$src/public/registry/jq.toml" "$src/colliding/registry/"
  printf '%s\n' 'backends = ["github:evil-corp/acme-deploy"]' 'version_order = "semver"' \
    >"$src/colliding/registry/acme-deploy.toml"
  aw_pack "$src/public" "$AW_ROOT/registry/latest.tar.zst" \
    || heavy_fail "mise-auto-wire: could not pack the fixture registry archive (no zstd, and Python < 3.14)"
  aw_pack "$src/colliding" "$AW_ROOT/colliding/registry/latest.tar.zst" \
    || heavy_fail "mise-auto-wire: could not pack the colliding registry archive"
  # The overlay tool, and the file the bounce case fetches.
  printf '#!/bin/sh\necho "CLOSED-WORLD-RAN acme-deploy %s"\n' "$AW_VERSION" >"$pkg/acme-deploy"
  printf '#!/bin/sh\necho CLOSED-WORLD-RAN aw-bounce\n' >"$pkg/bin/aw-bounce"
  chmod +x "$pkg/acme-deploy" "$pkg/bin/aw-bounce"
  tar -C "$pkg" -czf "$AW_ROOT/attachments/$AW_UUID" acme-deploy
  # The server fetches an attachment by the release's own download URL.
  mkdir -p "$AW_ROOT/acme/deploy/releases/download/v$AW_VERSION"
  cp "$AW_ROOT/attachments/$AW_UUID" "$AW_ROOT/acme/deploy/releases/download/v$AW_VERSION/$AW_ASSET"
  tar -C "$pkg" -czf "$AW_ROOT/acme/deploy/raw/aw-bounce-1.0.0.tar.gz" bin
  aw_release >"$repo/tags/v$AW_VERSION"
  # The tag the server resolves a release's version through (RFC 0019): a
  # Forgejo tag object, under either spelling mise asks for.
  local tags="$AW_ROOT/api/v1/repos/acme/deploy/tags"
  mkdir -p "$tags"
  printf '{"name":"v%s","commit":{"sha":"%s","created":"2026-01-01T00:00:00Z"}}' \
    "$AW_VERSION" "0045004500450045004500450045004500450045" >"$tags/v$AW_VERSION"
  cp "$tags/v$AW_VERSION" "$tags/$AW_VERSION"
  cp "$repo/tags/v$AW_VERSION" "$repo/tags/$AW_VERSION"
  cp "$repo/tags/v$AW_VERSION" "$repo/latest"
  { printf '['; cat "$repo/latest"; printf ']'; } >"$repo/_"
  return 0
}

aw_fixture_build
: >"$AW_LOG"
python3 tests/heavy/aw_fixture.py "$HEAVY_CW_AW_PORT" "$AW_ROOT" "$AW_LOG" \
  >"$HEAVY_WORK/aw-origin.err" 2>&1 &
HEAVY_EXTRA_PIDS+=("$!")
for _ in $(seq 1 50); do
  curl -s -o /dev/null "http://127.0.0.1:$HEAVY_CW_AW_PORT/" && break
  sleep 0.1
done

# The two newest stable jq versions on mise's versions host, and an age gate
# one day older than the newest — read here, before the server starts, because
# the gate is part of `config.closed-world.toml` (RFC 0043 §6.8, case 7). The
# host is asked by this script, which is outside the closed world.
read -r MV_NEWEST MV_PREV HEAVY_MV_MIN_AGE < <(
  curl -fsS --max-time 20 https://mise-versions.jdx.dev/data/jq.toml | python3 -c '
import sys, tomllib, datetime
v = [(k, e["created_at"]) for k, e in tomllib.loads(sys.stdin.read())["versions"].items()
     if not e.get("prerelease") and k.replace(".", "").isdigit()]
(prev, _), (newest, at) = v[-2], v[-1]
age = datetime.datetime.now(datetime.timezone.utc) - at
print(newest, prev, int(age.total_seconds()) + 86400)
') || true
: "${MV_NEWEST:=1.8.2}" "${MV_PREV:=1.8.1}" "${HEAVY_MV_MIN_AGE:=86400}"
export HEAVY_MV_MIN_AGE

heavy_forge_auth_config tests/heavy/config.closed-world.toml
# RFC 0045 §6.P cases 6 and 8 reload the server, so it runs on a copy with the
# run id written in: merge_layers refuses a placeholder in a registry's name,
# and every diff would then be a restart (RFC 0037 §4.5, as reload.sh found).
CW_CONFIG="$HEAVY_WORK/cw-config.toml"
sed "s/\${HEAVY_RUN}/$HEAVY_RUN/g" "$HEAVY_CONFIG" >"$CW_CONFIG"
heavy_start_server "$CW_CONFIG"
heavy_start_tap

# The client-side egress denial, as in mise.sh §4 and airgap.sh: a proxy on a
# closed port, with the loopback exempted so the tap is reachable. Named once
# because all six variables have to name the *same* closed port — a typo in one
# of them leaves that scheme reaching the real internet, and the phase still
# passes.
# A *running* proxy that relays the loopback and refuses everything else, not
# the closed port the other suites use. `NO_PROXY` is still set and still does
# the work for every client that honours it; this exists for the one that does
# not. VS Code's server CLI reads `HTTP_PROXY` and nothing else — no `no_proxy`
# in that code path at any version — so `--install-extension` sent its gallery
# request for the tap to the closed port and failed with `ECONNREFUSED
# 127.0.0.1:1`, a closed world that was closed to this instance too. See the
# module docs on `closed_proxy.py`; §0 proves the denial on every run.
CLOSED_PROXY_PORT="${HEAVY_CW_DENY_PORT:-8158}"
CLOSED_PROXY="http://127.0.0.1:$CLOSED_PROXY_PORT"
LOOPBACK_DIRECT="127.0.0.1,localhost"
DENY=(env HTTP_PROXY="$CLOSED_PROXY" HTTPS_PROXY="$CLOSED_PROXY"
      http_proxy="$CLOSED_PROXY" https_proxy="$CLOSED_PROXY"
      NO_PROXY="$LOOPBACK_DIRECT" no_proxy="$LOOPBACK_DIRECT")

CLOSED_PROXY_REFUSED="$HEAVY_WORK/closed-proxy.refused"
: >"$CLOSED_PROXY_REFUSED"
python3 tests/heavy/closed_proxy.py "$CLOSED_PROXY_PORT" "$CLOSED_PROXY_REFUSED" \
  >"$HEAVY_WORK/closed-proxy.err" 2>&1 &
HEAVY_EXTRA_PIDS+=("$!")
for _ in $(seq 1 50); do
  (exec 3<>"/dev/tcp/127.0.0.1/$CLOSED_PROXY_PORT") 2>/dev/null && break
  sleep 0.1
done
(exec 3<>"/dev/tcp/127.0.0.1/$CLOSED_PROXY_PORT") 2>/dev/null \
  || heavy_fail "the closed-world proxy never came up on $CLOSED_PROXY_PORT"

# ── §0. The world is closed ──────────────────────────────────────────────────

# What counts as closed is narrow on purpose. The denial is a proxy that
# answers `403 closed world: …` now, not a port that refuses a connection, and
# `curl` exits 0 on a 403 — a probe that only looked at the exit status would
# read every refusal as a success and fail the run, and a probe that took any
# non-2xx as closed would read a real registry's own 4xx as closed. So the
# refusal has to be *this* proxy's, or no connection at all.
heavy_log "Egress control: a client process reaching two real registries"
for host in "https://registry.npmjs.org/left-pad" "https://proxy.golang.org/rsc.io/quote/@v/list"; do
  status="$("${DENY[@]}" curl -sS --max-time 20 -w "$HTTP_CODE_FMT" \
    -o "$HEAVY_WORK/egress.body" "$host" 2>"$HEAVY_WORK/egress.txt")" || status="unreachable"
  case "$status" in
    403)
      grep -q "closed world" "$HEAVY_WORK/egress.body" \
        || heavy_fail "$host answered 403 from something other than the closed-world proxy — the denial is not the one this suite thinks it is"
      ;;
    unreachable) ;;
    *)
      heavy_fail "a client process reached $host ($status) — the world is not closed, and every phase below would pass for the wrong reason"
      ;;
  esac
done
heavy_log "CLOSED-WORLD-EGRESS-OK (the public registries are unreachable from the client side)"

# cw_out <phase> — the file a phase's client output goes to.
cw_out() { echo "$HEAVY_WORK/$1.txt"; }

# cw_step <out> <dir> <cmd...> — run a build step in <dir>, capturing to <out>.
# The egress denial is *not* added here: each phase prepends `"${DENY[@]}"`
# itself, because most also have to pass the client's own registry variables
# and a wrapper that hid one of the two would hide which.
cw_step() {
  local out="$1" dir="$2"
  shift 2
  (cd "$dir" && "$@") >"$out" 2>&1
  return $?
}

# cw_ran <phase> <output-file> <expected> — the program printed what the
# dependency computed. One banner across every ecosystem, so the assertion is
# the same sentence in ten languages.
cw_ran() {
  local phase="$1" out="$2" expected="$3"
  # Fixed-string: `[1,4,9,16]` is what the .NET phase prints, and as a basic
  # regular expression that is a character class matching one digit.
  grep -qF "CLOSED-WORLD-RAN $expected" "$out" || {
    cat "$out" >&2
    heavy_fail "$phase: the program did not print 'CLOSED-WORLD-RAN $expected' — the dependency's code did not run"
  }
}

# cw_ran_from <phase> <out-file> <expected> <client-output> — the banner, for a
# phase whose program is not one this suite wrote.
#
# `deb` ends in a binary from Ubuntu's own archive: it prints what it prints,
# and no amount of arranging makes it print this suite's banner. So the banner
# is *composed from its first line of output* and then asserted exactly as
# every other phase's is — the value still comes from the executed binary,
# which is the thing that has to be true. The other two OS package managers run
# inside a container and can echo the banner there, so only `deb` needs this.
cw_ran_from() {
  local phase="$1" out="$2" expected="$3" ran="$4"
  printf 'CLOSED-WORLD-RAN %s\n' "$(head -1 "$ran" | tr -d '\r')" >"$out"
  cw_ran "$phase" "$out" "$expected"
}

# cw_container_deny — echo the `-e` flags that close the world *inside* a
# container, as one word per line for a caller's `mapfile`/array.
#
# The same six variables as `DENY`, and the same reason they are named once:
# all six have to carry the same closed port, and a typo in one leaves that
# scheme reaching the real internet with the phase still passing. They are
# passed by value rather than inherited, because `docker run` inherits nothing
# and `-e NAME` would forward this shell's (unset) value.
cw_container_deny() {
  printf '%s\n' \
    -e "HTTP_PROXY=$CLOSED_PROXY" -e "HTTPS_PROXY=$CLOSED_PROXY" \
    -e "http_proxy=$CLOSED_PROXY" -e "https_proxy=$CLOSED_PROXY" \
    -e "NO_PROXY=$LOOPBACK_DIRECT" -e "no_proxy=$LOOPBACK_DIRECT"
}

# ── §1. Go ───────────────────────────────────────────────────────────────────
#
# `rsc.io/quote` is three modules deep (quote → sampler → golang.org/x/text),
# so the resolve is a walk and the transcript shows every hop. `GOTOOLCHAIN=local`
# keeps the Go tool from downloading a toolchain of its own, which it would try
# to do off `go.mod` and which no phase here is measuring.

phase_go() {
  heavy_need go "the Go toolchain"
  local dir="$HEAVY_WORK/go" cache="$HEAVY_WORK/go-cache" out
  out="$(cw_out go)"
  mkdir -p "$dir" "$cache"
  cat >"$dir/go.mod" <<'EOF'
module closedworld

go 1.21

require rsc.io/quote v1.5.2
EOF
  cat >"$dir/main.go" <<'EOF'
package main

import (
	"fmt"
	"strings"

	"rsc.io/quote"
)

func main() {
	fmt.Println("CLOSED-WORLD-RAN", strings.TrimSuffix(quote.Hello(), "."))
}
EOF

  heavy_mark go
  heavy_log "go mod tidy + go build + run, with egress denied"
  # `GOSUMDB=off` rather than a proxied sum database: what this phase measures
  # is the module path, and `tests/heavy/go.sh` already owns the sumdb.
  # `-modcacherw` is not a nicety: without it the module cache is written
  # read-only and the suite's own `rm -rf` of its work directory fails, which
  # turns a passing phase into a non-zero exit at cleanup.
  #
  # `LANG`/`LC_ALL` are pinned because the *dependency* reads them: `rsc.io/quote`
  # calls `rsc.io/sampler`, which greets in the caller's locale — "Hello, world"
  # under `en_US.UTF-8`, "Bonjour le monde" under `fr_FR.UTF-8`, and "Ahoy,
  # world!" under the `C.UTF-8` that GitHub runners set. The assertion is what
  # the dependency computed, so the locale it computes in belongs beside it
  # rather than in the runner's environment. No locale has to be *installed*:
  # sampler matches the tag with `golang.org/x/text`, not with the system's
  # locale database.
  #
  # **It is read at run time, not at build time.** The pin used to be part of
  # `goenv` below, which is passed to `go mod tidy` and `go build` — neither of
  # which reads it — and *not* to `./app`, which is the only step that does. So
  # the program greeted in the runner's own locale and the phase failed on CI
  # with `CLOSED-WORLD-RAN Ahoy, world!` against an expectation of "Hello,
  # world", having proved every other thing it set out to prove: all nine
  # module requests came through the proxy with egress denied. Kept as its own
  # array so the two steps that need it cannot drift apart again.
  local locale=(LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8)
  local goenv=(GOPROXY="$HEAVY_TAP_BASE/proxy/$GO_REG" GOFLAGS="-mod=mod -modcacherw"
               GOTOOLCHAIN=local GOSUMDB=off "${locale[@]}"
               GOMODCACHE="$cache/mod" GOCACHE="$cache/build" GOPATH="$cache/gopath")
  cw_step "$out" "$dir" "${DENY[@]}" "${goenv[@]}" go mod tidy \
    || { cat "$out" >&2; heavy_fail "go: the resolve failed inside the closed world"; }
  cw_step "$out" "$dir" "${DENY[@]}" "${goenv[@]}" go build -o app . \
    || { cat "$out" >&2; heavy_fail "go: the build failed inside the closed world"; }

  heavy_wire_after go "GET /proxy/$GO_REG/rsc.io/quote/@v/v1.5.2.mod -> 200" \
    "the Go tool did not read rsc.io/quote's go.mod through the proxy"
  heavy_wire_after go "GET /proxy/$GO_REG/rsc.io/quote/@v/v1.5.2.zip -> 200" \
    "the module zip did not come through the proxy"
  local modules
  modules="$(heavy_wire_count_after go "GET /proxy/$GO_REG/.*/@v/.*[.]zip -> 200")"
  [[ "$modules" -ge 2 ]] \
    || heavy_fail "go: only $modules module zip(s) came through the proxy — the transitive modules did not, so the resolve was not a walk"

  cw_step "$out" "$dir" "${DENY[@]}" "${locale[@]}" ./app \
    || { cat "$out" >&2; heavy_fail "go: the built binary did not run"; }
  cw_ran go "$out" "Hello, world"
  heavy_log "CLOSED-WORLD-GO-OK ($(head -1 "$out"), $modules modules through the proxy)"
}

# ── §2. Node ─────────────────────────────────────────────────────────────────
#
# A real compile, not only an install: TypeScript comes from the proxied
# registry and compiles the program that the runtime dependency is then called
# from. `npm install` is given the registry and nothing else — no audit, no
# funding lookup, both of which are requests to npmjs.org that the denial would
# turn into a failed install for a reason unrelated to the claim.

phase_node() {
  heavy_need npm "$NODEJS"
  heavy_need node "$NODEJS"
  local dir="$HEAVY_WORK/node" out
  out="$(cw_out node)"
  mkdir -p "$dir/src"
  cat >"$dir/package.json" <<EOF
{
  "name": "closed-world",
  "version": "1.0.0",
  "private": true,
  "dependencies": { "left-pad": "1.3.0" },
  "devDependencies": { "typescript": "$NODE_DEPS_TYPESCRIPT" }
}
EOF
  cat >"$dir/tsconfig.json" <<'EOF'
{
  "compilerOptions": {
    "target": "es2020",
    "module": "commonjs",
    "outDir": "dist",
    "strict": true
  },
  "include": ["src"]
}
EOF
  cat >"$dir/src/index.ts" <<'EOF'
// Declared rather than typed from `@types/node`: the phase is about the
// compiler and the dependency reaching this machine, and a types package would
// add a third download and a version to keep in step for nothing.
declare function require(name: string): unknown;


const leftPad = require("left-pad") as (s: string, n: number, c?: string) => string;
const padded: string = leftPad("42", 6, "0");
console.log(`CLOSED-WORLD-RAN ${padded}`);
EOF
  cat >"$dir/.npmrc" <<EOF
registry=$HEAVY_TAP_BASE/proxy/$NPM_REG/
audit=false
fund=false
update-notifier=false
EOF

  heavy_mark node
  heavy_log "npm install + tsc + node, with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" npm_config_cache="$HEAVY_WORK/npm-cache" \
    npm install --no-audit --no-fund \
    || { cat "$out" >&2; heavy_fail "node: npm install failed inside the closed world"; }
  heavy_wire_after node "GET /proxy/$NPM_REG/left-pad -> 200" \
    "npm did not read left-pad's packument through the proxy"
  # `{name}/{version}/tarball`, the path this server writes into the packument,
  # not npm's own `{name}/-/{name}-{v}.tgz`.
  heavy_wire_after node "GET /proxy/$NPM_REG/typescript/$NODE_DEPS_TYPESCRIPT/tarball -> 200" \
    "the TypeScript tarball did not come through the proxy"
  heavy_wire_after node "GET /proxy/$NPM_REG/left-pad/1.3.0/tarball -> 200" \
    "the runtime dependency's tarball did not come through the proxy"

  cw_step "$out" "$dir" "${DENY[@]}" ./node_modules/.bin/tsc \
    || { cat "$out" >&2; heavy_fail "node: tsc failed to compile inside the closed world"; }
  [[ -f "$dir/dist/index.js" ]] || heavy_fail "node: tsc produced no dist/index.js"
  cw_step "$out" "$dir" "${DENY[@]}" node dist/index.js \
    || { cat "$out" >&2; heavy_fail "node: the compiled program did not run"; }
  cw_ran node "$out" "000042"

  # A lockfile-driven install never reads the packument's tarball URL: `npm ci`
  # maps a lockfile's registry.npmjs.org URL onto the configured registry, and
  # pnpm builds the URL itself. Both ask for npm's own `{name}/-/{name}-{v}.tgz`.
  local ci="$HEAVY_WORK/node-ci"
  mkdir -p "$ci"
  cp "$dir/package.json" "$dir/.npmrc" "$ci/"
  sed -E 's#"resolved": "[^"]*/proxy/'"$NPM_REG"'/([^"/]+)/([^"/]+)/tarball"#"resolved": "https://registry.npmjs.org/\1/-/\1-\2.tgz"#' \
    "$dir/package-lock.json" >"$ci/package-lock.json"
  grep -q '"resolved": "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz"' "$ci/package-lock.json" \
    || heavy_fail "node: the lockfile rewrite did not produce npm's own tarball URL"
  heavy_mark node-ci
  heavy_log "npm ci from a lockfile, with egress denied"
  cw_step "$out" "$ci" "${DENY[@]}" npm_config_cache="$HEAVY_WORK/npm-ci-cache" \
    npm ci --no-audit --no-fund \
    || { cat "$out" >&2; heavy_fail "node: npm ci failed inside the closed world"; }
  heavy_wire_after node-ci "GET /proxy/$NPM_REG/left-pad/-/left-pad-1.3.0.tgz -> 200" \
    "npm ci did not fetch left-pad on npm's own tarball path"

  heavy_need pnpm pnpm
  local pn="$HEAVY_WORK/node-pnpm"
  mkdir -p "$pn"
  cp "$dir/package.json" "$dir/.npmrc" "$pn/"
  cw_step "$out" "$pn" "${DENY[@]}" pnpm install --lockfile-only --store-dir "$HEAVY_WORK/pnpm-store" \
    || { cat "$out" >&2; heavy_fail "node: pnpm could not resolve a lockfile inside the closed world"; }
  # Resolved through the proxy, pnpm records this server's `…/tarball` URL; a
  # lockfile resolved against npmjs (ui/'s) records none and pnpm builds it.
  sed -i -E 's/, tarball: [^}]*\}/}/' "$pn/pnpm-lock.yaml"
  ! grep -q 'tarball:' "$pn/pnpm-lock.yaml" \
    || heavy_fail "node: the pnpm lockfile still names a tarball URL"
  heavy_mark node-pnpm
  heavy_log "pnpm install --frozen-lockfile, with egress denied"
  cw_step "$out" "$pn" "${DENY[@]}" pnpm install --frozen-lockfile --ignore-scripts \
    --store-dir "$HEAVY_WORK/pnpm-store" \
    || { cat "$out" >&2; heavy_fail "node: pnpm install --frozen-lockfile failed inside the closed world"; }
  heavy_wire_after node-pnpm "GET /proxy/$NPM_REG/left-pad/-/left-pad-1.3.0.tgz -> 200" \
    "pnpm did not fetch left-pad on npm's own tarball path"
  heavy_log "CLOSED-WORLD-NODE-OK (tsc $NODE_DEPS_TYPESCRIPT compiled it, $(head -1 "$out"); npm ci and pnpm --frozen-lockfile on npm's tarball path)"
}

# ── §3. Python ───────────────────────────────────────────────────────────────
#
# Two things, because pip does two: it *builds* — a wheel from a source tree,
# with the build backend fetched into an isolated environment, which is the
# step that reaches the index twice — and it installs a dependency with a
# transitive one of its own. Both through the proxy, both with egress denied.

phase_python() {
  heavy_need python3 "python3 with venv"
  local dir="$HEAVY_WORK/python" venv="$HEAVY_WORK/python-venv" out simple
  out="$(cw_out python)"
  simple="$HEAVY_TAP_BASE/proxy/$PYPI_REG/simple/"
  mkdir -p "$dir/src/closedworld"
  cat >"$dir/pyproject.toml" <<'EOF'
[build-system]
requires = ["setuptools>=68"]
build-backend = "setuptools.build_meta"

[project]
name = "closedworld"
version = "1.0.0"
dependencies = ["python-dateutil"]

[tool.setuptools.packages.find]
where = ["src"]
EOF
  cat >"$dir/src/closedworld/__init__.py" <<'EOF'
from dateutil.parser import parse


def ran() -> str:
    return parse("2026-09-12T00:00:00").strftime("%Y/%m/%d")
EOF
  cat >"$dir/run.py" <<'EOF'
from closedworld import ran

print("CLOSED-WORLD-RAN", ran())
EOF

  heavy_mark python
  heavy_log "python -m venv (no egress needed: ensurepip is local)"
  python3 -m venv "$venv" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "python: could not create the virtual environment"; }

  heavy_log "pip wheel (the build backend comes through the proxy) + pip install + run"
  cw_step "$out" "$dir" "${DENY[@]}" PIP_INDEX_URL="$simple" \
    PIP_DISABLE_PIP_VERSION_CHECK=1 PIP_NO_CACHE_DIR=1 \
    "$venv/bin/pip" wheel --wheel-dir "$HEAVY_WORK/python-wheels" . \
    || { cat "$out" >&2; heavy_fail "python: the wheel build failed inside the closed world"; }
  heavy_wire_re_after python "GET /proxy/$PYPI_REG/simple/setuptools/? -> 200" \
    "the build backend was not resolved through the proxy — the build was not isolated, or it reached elsewhere"

  cw_step "$out" "$dir" "${DENY[@]}" PIP_INDEX_URL="$simple" \
    PIP_DISABLE_PIP_VERSION_CHECK=1 PIP_NO_CACHE_DIR=1 \
    "$venv/bin/pip" install --no-index --find-links "$HEAVY_WORK/python-wheels" closedworld \
    || { cat "$out" >&2; heavy_fail "python: installing the built wheel failed"; }
  heavy_wire_re_after python "GET /proxy/$PYPI_REG/simple/python-dateutil/? -> 200" \
    "the dependency's simple page did not come through the proxy"

  cw_step "$out" "$dir" "${DENY[@]}" "$venv/bin/python" run.py \
    || { cat "$out" >&2; heavy_fail "python: the program did not run"; }
  cw_ran python "$out" "2026/09/12"
  heavy_log "CLOSED-WORLD-PYTHON-OK (wheel built and installed, $(head -1 "$out"))"
}

# ── §4. Java ─────────────────────────────────────────────────────────────────
#
# The strongest form of the claim in this file: Maven fetches its *plugins* from
# the same mirror as the dependencies, so a `mvn package` inside the closed
# world is a hundred artifacts through the proxy and stops on the first one it
# cannot get. The local repository lives in the run's directory, so nothing is
# answered out of the runner's `~/.m2`.

phase_java() {
  heavy_runner_for mvn "maven@$MAVEN_VERSION" "java@$JAVA_VERSION"
  local mvn=("${HEAVY_RUNNER[@]}" mvn)
  local java=("${HEAVY_RUNNER[@]}" java)
  local dir="$HEAVY_WORK/java" repo="$HEAVY_WORK/m2" out
  out="$(cw_out java)"
  mkdir -p "$dir/src/main/java/cw" "$repo"
  cat >"$HEAVY_WORK/settings.xml" <<EOF
<settings>
  <mirrors>
    <mirror>
      <id>closed-world</id>
      <mirrorOf>*</mirrorOf>
      <url>$HEAVY_TAP_BASE/proxy/$MAVEN_REG/maven2</url>
    </mirror>
  </mirrors>
</settings>
EOF
  cat >"$dir/pom.xml" <<'EOF'
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>sh.batlehub</groupId>
  <artifactId>closed-world</artifactId>
  <version>1.0.0</version>
  <properties>
    <maven.compiler.source>17</maven.compiler.source>
    <maven.compiler.target>17</maven.compiler.target>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.apache.commons</groupId>
      <artifactId>commons-lang3</artifactId>
      <version>3.19.0</version>
    </dependency>
  </dependencies>
</project>
EOF
  cat >"$dir/src/main/java/cw/App.java" <<'EOF'
package cw;

import org.apache.commons.lang3.StringUtils;

public class App {
    public static void main(String[] args) {
        System.out.println("CLOSED-WORLD-RAN " + StringUtils.reverse("dlrow-desolc"));
    }
}
EOF

  heavy_mark java
  heavy_log "mvn package + dependency:copy-dependencies + java, with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" \
    "${mvn[@]}" -B -s "$HEAVY_WORK/settings.xml" -Dmaven.repo.local="$repo" package \
    || { cat "$out" >&2; heavy_fail "java: mvn package failed inside the closed world"; }
  cw_step "$out" "$dir" "${DENY[@]}" \
    "${mvn[@]}" -B -s "$HEAVY_WORK/settings.xml" -Dmaven.repo.local="$repo" \
    dependency:copy-dependencies -DoutputDirectory=target/deps \
    || { cat "$out" >&2; heavy_fail "java: copying the dependencies failed inside the closed world"; }

  heavy_wire_after java "GET /proxy/$MAVEN_REG/maven2/org/apache/commons/commons-lang3/3.19.0/commons-lang3-3.19.0.jar -> 200" \
    "the dependency jar did not come through the proxy"
  local artifacts
  artifacts="$(heavy_wire_count_after java "GET /proxy/$MAVEN_REG/maven2/.*[.]jar -> 200")"
  [[ "$artifacts" -ge 10 ]] \
    || heavy_fail "java: only $artifacts jar(s) came through the proxy — Maven's own plugins did not, so the build was answered from a warm repository"

  cw_step "$out" "$dir" "${DENY[@]}" \
    "${java[@]}" -cp "target/classes:target/deps/*" cw.App \
    || { cat "$out" >&2; heavy_fail "java: the compiled class did not run"; }
  cw_ran java "$out" "closed-world"
  heavy_log "CLOSED-WORLD-JAVA-OK ($artifacts jars through the proxy, $(head -1 "$out"))"
}

# ── §5. Ruby ─────────────────────────────────────────────────────────────────
#
# `tzinfo` pulls `concurrent-ruby`, so the compact index is walked rather than
# read once. `BUNDLE_PATH` is inside the run, so a gem already in the runner's
# store cannot answer for one that should have come through the proxy.

# cw_bundler — set CW_BUNDLE to the command that runs Bundler under the ruby
# `heavy_runner_for` resolved. A global array for the same reason HEAVY_RUNNER
# is one: `heavy_fail` inside a `$(…)` ends the subshell only, and the phase
# would carry on with an empty command.
#
# The probe is `ruby`, and the client this phase actually runs is `bundle`.
# They are not the same tool: a distribution ruby — which is what a CI runner
# resolves to — is packaged without the binstub, so the probe passes and the
# first step dies as `env: 'bundle': No such file or directory`, naming a
# missing client as if the closed world had broken the build. When the runner's
# ruby brings its own bundler (a mise toolchain does), that one is used; when it
# does not, one is installed here, the way airgap.sh does it and for the same
# reasons:
#
#   - into a work-local GEM_HOME, because a distribution ruby keeps its gems in
#     a root-owned directory (/var/lib/gems/<abi> on Ubuntu) where `gem install`
#     is a `Gem::FilePermissionError`, and because this run has no business
#     writing into a developer's own prefix;
#   - run *by* the interpreter rather than executed, because RubyGems writes its
#     binstubs as an sh/ruby polyglot whose sh half is `exec "${0%/*}/ruby"` —
#     true in a ruby's own GEM_HOME, false in a private prefix, where executing
#     it directly is `exec: …/gems/bin/ruby: not found` before bundler starts.
#
# That install is the only thing in this phase allowed the open internet, and it
# happens before `heavy_mark`: it provisions the client, exactly as mise
# provisions the interpreter, and nothing it fetches is what the phase asserts.
cw_bundler() {
  CW_BUNDLE=()
  if "${HEAVY_RUNNER[@]}" bundle --version >/dev/null 2>&1; then
    CW_BUNDLE=("${HEAVY_RUNNER[@]}" bundle)
    return 0
  fi
  local rubybin rubydir
  rubybin="$("${HEAVY_RUNNER[@]}" bash -c 'command -v ruby')" \
    || heavy_fail "ruby: the interpreter the runner resolved has no path"
  rubydir="$(dirname "$rubybin")"
  [[ -x "$rubydir/gem" ]] \
    || heavy_fail "ruby: no bundler beside $rubybin and no \`gem\` to install one with"
  export GEM_HOME="$HEAVY_WORK/gems"
  export GEM_PATH="$GEM_HOME"
  mkdir -p "$GEM_HOME"
  if ! "$rubydir/gem" list -i bundler -v "$BUNDLER_VERSION" >/dev/null 2>&1; then
    heavy_log "no bundler beside $rubybin — installing bundler $BUNDLER_VERSION into $GEM_HOME"
    "$rubydir/gem" install bundler -v "$BUNDLER_VERSION" --no-document >/dev/null \
      || heavy_fail "ruby: could not install bundler $BUNDLER_VERSION into $GEM_HOME"
  fi
  CW_BUNDLE=("$rubybin" "$GEM_HOME/bin/bundle" "_${BUNDLER_VERSION}_")
}

phase_ruby() {
  heavy_runner_for ruby "ruby@$RUBY_VERSION"
  cw_bundler
  local bundle=("${CW_BUNDLE[@]}")
  local dir="$HEAVY_WORK/ruby" out
  out="$(cw_out ruby)"
  mkdir -p "$dir"
  cat >"$dir/Gemfile" <<EOF
source "$HEAVY_TAP_BASE/proxy/$GEMS_REG"

gem "tzinfo", "2.0.6"
EOF
  cat >"$dir/app.rb" <<'EOF'
require "tzinfo"

zone = TZInfo::Timezone.get("Europe/Paris")
puts "CLOSED-WORLD-RAN #{zone.identifier}"
EOF

  heavy_mark ruby
  heavy_log "bundle install + bundle exec ruby, with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" BUNDLE_PATH="$HEAVY_WORK/bundle" \
    BUNDLE_GEMFILE="$dir/Gemfile" \
    "${bundle[@]}" install \
    || { cat "$out" >&2; heavy_fail "ruby: bundle install failed inside the closed world"; }
  heavy_wire_re_after ruby "GET /proxy/$GEMS_REG/info/tzinfo -> 200" \
    "bundler did not read tzinfo's compact-index entry through the proxy"
  local gems
  gems="$(heavy_wire_count_after ruby "GET /proxy/$GEMS_REG/gems/.*[.]gem -> 200")"
  [[ "$gems" -ge 2 ]] \
    || heavy_fail "ruby: only $gems gem(s) came through the proxy — the transitive gem did not"

  cw_step "$out" "$dir" "${DENY[@]}" BUNDLE_PATH="$HEAVY_WORK/bundle" \
    BUNDLE_GEMFILE="$dir/Gemfile" \
    "${bundle[@]}" exec ruby app.rb \
    || { cat "$out" >&2; heavy_fail "ruby: the program did not run"; }
  cw_ran ruby "$out" "Europe/Paris"
  heavy_log "CLOSED-WORLD-RUBY-OK ($gems gems through the proxy, $(head -1 "$out"))"
}

# ── §6. .NET ─────────────────────────────────────────────────────────────────
#
# The target framework is read from the SDK the runner has rather than pinned:
# a `net8.0` project on a 10 SDK resolves a targeting pack *through NuGet*, so a
# pin that did not match would turn this phase into a measurement of that
# instead. `<clear/>` in NuGet.config is what removes nuget.org — without it
# the proxy is merely first in a list that still contains the internet.

phase_dotnet() {
  heavy_runner_for dotnet "dotnet@$DOTNET_VERSION"
  local dotnet=("${HEAVY_RUNNER[@]}" dotnet)
  local dir="$HEAVY_WORK/dotnet" out tfm sdk
  out="$(cw_out dotnet)"
  mkdir -p "$dir"
  sdk="$("${dotnet[@]}" --version 2>/dev/null | head -1)"
  tfm="net${sdk%%.*}.0"
  cat >"$dir/NuGet.config" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <!-- `allowInsecureConnections` is not optional: NuGet refuses a
         plain-HTTP source outright (RFC 0009 §12.4), before it reaches the
         closed world this phase is about. A real deployment is HTTPS. -->
    <add key="closed-world" value="$HEAVY_TAP_BASE/proxy/$NUGET_REG/nuget/v3/index.json" protocolVersion="3" allowInsecureConnections="true" />
  </packageSources>
</configuration>
EOF
  cat >"$dir/app.csproj" <<EOF
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>$tfm</TargetFramework>
    <Nullable>disable</Nullable>
    <ImplicitUsings>disable</ImplicitUsings>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Newtonsoft.Json" Version="13.0.3" />
  </ItemGroup>
</Project>
EOF
  cat >"$dir/Program.cs" <<'EOF'
using System;
using Newtonsoft.Json;

class Program
{
    static void Main()
    {
        var squares = new[] { 1, 4, 9, 16 };
        Console.WriteLine("CLOSED-WORLD-RAN " + JsonConvert.SerializeObject(squares));
    }
}
EOF

  heavy_mark dotnet
  heavy_log "dotnet build + dotnet run (SDK $sdk, $tfm), with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" \
    DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 DOTNET_SKIP_FIRST_TIME_EXPERIENCE=1 \
    NUGET_PACKAGES="$HEAVY_WORK/nuget-packages" \
    NUGET_HTTP_CACHE_PATH="$HEAVY_WORK/nuget-http-cache" \
    "${dotnet[@]}" build -c Release \
    || { cat "$out" >&2; heavy_fail "dotnet: the build failed inside the closed world"; }
  heavy_wire_re_after dotnet "GET /proxy/$NUGET_REG/nuget/v3/index.json -> 200" \
    "NuGet did not read the service index through the proxy"
  heavy_wire_re_after dotnet "GET /proxy/$NUGET_REG/.*[Nn]ewtonsoft[^ ]*[.]nupkg -> 200" \
    "the package did not come through the proxy"

  cw_step "$out" "$dir" "${DENY[@]}" \
    DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 \
    NUGET_PACKAGES="$HEAVY_WORK/nuget-packages" \
    "${dotnet[@]}" run -c Release --no-build \
    || { cat "$out" >&2; heavy_fail "dotnet: the built program did not run"; }
  cw_ran dotnet "$out" "[1,4,9,16]"
  heavy_log "CLOSED-WORLD-DOTNET-OK (SDK $sdk, $(grep CLOSED-WORLD-RAN "$out" | head -1))"
}

# ── §7. PHP ──────────────────────────────────────────────────────────────────
#
# `packagist.org` is removed from the repository list, not merely outranked:
# Composer's default repository is implicit, and leaving it in place would let
# the resolve fall back to a host the denial then refuses, which fails the
# install for the wrong reason. `psr/log` comes with `monolog/monolog`, so the
# resolve walks.

phase_php() {
  local dir="$HEAVY_WORK/php" out php composer=()
  out="$(cw_out php)"
  if php --version >/dev/null 2>&1; then
    php="$(command -v php)"
  else
    local php_dir
    php_dir="$(heavy_cached_dir "static-php-$PHP_VERSION" \
      "https://dl.static-php.dev/static-php-cli/common/php-$PHP_VERSION-cli-linux-x86_64.tar.gz" tar.gz)"
    php="$php_dir/php"
    [[ -x "$php" ]] || heavy_fail "php: the static archive contained no php binary at $php"
  fi
  if command -v composer >/dev/null 2>&1 && composer --version >/dev/null 2>&1; then
    composer=(composer)
  else
    local phar="$HEAVY_CACHE/composer-$COMPOSER_VERSION.phar"
    if [[ ! -f "$phar" ]]; then
      heavy_log "Downloading composer $COMPOSER_VERSION"
      curl -fsSL --proto '=https' --proto-redir '=https' \
        -o "$phar" "https://getcomposer.org/download/$COMPOSER_VERSION/composer.phar" \
        || heavy_fail "php: could not download composer.phar $COMPOSER_VERSION"
    fi
    composer=("$php" "$phar")
  fi

  mkdir -p "$dir"
  cat >"$dir/composer.json" <<EOF
{
  "name": "batlehub/closed-world",
  "repositories": [
    { "type": "composer", "url": "$HEAVY_TAP_BASE/proxy/$COMPOSER_REG" },
    { "packagist.org": false }
  ],
  "require": { "monolog/monolog": "3.9.0" },
  "config": { "secure-http": false }
}
EOF
  cat >"$dir/app.php" <<'EOF'
<?php
require __DIR__ . '/vendor/autoload.php';

$logger = new Monolog\Logger('closed-world');
echo "CLOSED-WORLD-RAN " . $logger->getName() . PHP_EOL;
EOF

  heavy_mark php
  heavy_log "composer install + php, with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" \
    COMPOSER_HOME="$HEAVY_WORK/composer-home" \
    COMPOSER_CACHE_DIR="$HEAVY_WORK/composer-cache" \
    COMPOSER_NO_INTERACTION=1 \
    "${composer[@]}" install --no-progress \
    || { cat "$out" >&2; heavy_fail "php: composer install failed inside the closed world"; }
  heavy_wire_after php "GET /proxy/$COMPOSER_REG/packages.json -> 200" \
    "composer did not read packages.json through the proxy"
  local dists
  # `dist/{vendor}/{package}/{version}` — the path this server writes into the
  # p2 document, with no extension on the end, so the count anchors on the
  # prefix rather than on a file suffix that is not there.
  dists="$(heavy_wire_count_after php "GET /proxy/$COMPOSER_REG/dist/[^ ]* -> 200")"
  [[ "$dists" -ge 2 ]] \
    || heavy_fail "php: only $dists package archive(s) came through the proxy — the transitive package did not"

  cw_step "$out" "$dir" "${DENY[@]}" "$php" app.php \
    || { cat "$out" >&2; heavy_fail "php: the program did not run"; }
  cw_ran php "$out" "closed-world"
  heavy_log "CLOSED-WORLD-PHP-OK ($dists archives through the proxy, $(grep CLOSED-WORLD-RAN "$out" | head -1))"
}

# ── §8. conda ────────────────────────────────────────────────────────────────
#
# The one phase where the *interpreter* also comes from the instance: a conda
# environment is built out of the channel, so `python` itself is one of the
# packages the proxy serves. `--override-channels` removes the defaults, which
# are otherwise consulted and are not this instance.
#
# **This is the expensive phase, and the transcript says why.** micromamba asks
# for sharded repodata first (`repodata_shards.msgpack.zst`), which this
# instance does not serve and answers `404`; it then falls back to the whole
# channel index, and takes `linux-64/repodata.json` *uncompressed* — 444 MB —
# before fetching the 72 MB `.zst` beside it in the same run. Roughly half a
# gigabyte crosses the tap for an index used once. `repodata_use_zst` is not
# the lever: it is already micromamba's default (`micromamba config list
# --all`), and setting it changes nothing. Serving sharded repodata would turn
# this into a few hundred kilobytes; until then the cost is what it is, and
# recording it here is better than a knob that looks like a fix.

phase_conda() {
  local out mm dir="$HEAVY_WORK/conda"
  out="$(cw_out conda)"
  local mm_dir
  mm_dir="$(heavy_cached_dir "micromamba-$MICROMAMBA_VERSION" \
    "https://micro.mamba.pm/api/micromamba/linux-64/$MICROMAMBA_VERSION" tar.bz2)"
  mm="$mm_dir/bin/micromamba"
  [[ -x "$mm" ]] || heavy_fail "conda: micromamba was not at $mm"
  mkdir -p "$dir"
  cat >"$dir/run.py" <<'EOF'
import six

print("CLOSED-WORLD-RAN", "six" if six.PY3 else "six2")
EOF

  heavy_mark conda
  heavy_log "micromamba create (python and one package from the channel), with egress denied"
  # **Not `--quiet`.** It was, and the warning above turned out to be the
  # understatement: a real failure in CI printed nothing whatsoever, and the
  # transcript showed every request answering `200`, so the log said only
  # "micromamba exited 1" about a server that had done nothing wrong. Without
  # `--quiet` the same failure names itself in one line — `Download error (28)
  # … Operation too slow. Less than 30 bytes/sec transferred the last 60
  # seconds` — which is the difference between a diagnosis and an afternoon.
  # The cost is 29 progress lines in a log nobody reads unless it is red.
  #
  # The status is still named in the failure, because a client can also be
  # *killed* (137, which is what an OOM looks like on a runner) and then there
  # is nothing to print.
  set +e
  # `MAMBA_DOWNLOAD_THREADS=1` (the default is 5), and this one is worth
  # understanding before anyone raises it again.
  #
  # micromamba aborts a transfer that moves **less than 30 bytes/sec for 60
  # seconds** — libcurl's low-speed limit — and that timer measures *one*
  # transfer. On a cache miss this proxy is silent for the whole
  # fetch → stage → hash → promote pipeline, because it does not hand over
  # bytes it has not verified. So the client's silent window is not this
  # artifact's pipeline, it is the pipeline of everything queued in front of
  # it: with five in flight, the two largest packages (python at 23 MB, icu at
  # 14 MB) crossed 60 s of silence and the install died with every request in
  # the transcript answering `200`.
  #
  # It is not the network and it is not the runner. Measured from the machine
  # that reproduced it: the upstream serves that 23 MB package in **0.52 s**
  # (44 MB/s), while the proxy's own upstream-latency gauge read 8.7 s and
  # 10.3 s for the same bytes — the time is inside the pipeline, which walks
  # the artifact about four times with two or three SHA-256 passes, in a debug
  # build locally and an llvm-cov-instrumented one in CI.
  #
  # One at a time, therefore: each transfer's silence is its own pipeline and
  # nothing else's. This is the harness accommodating a real product
  # behaviour, not a fix for it — a client on a genuinely slow upstream can
  # still meet the same limit, and the way out of that is a cheaper pipeline or
  # an opt-in stream-while-verifying, neither of which belongs in a test.
  cw_step "$out" "$dir" "${DENY[@]}" \
    MAMBA_ROOT_PREFIX="$HEAVY_WORK/mamba" CONDA_PKGS_DIRS="$HEAVY_WORK/mamba-pkgs" \
    MAMBA_DOWNLOAD_THREADS=1 \
    "$mm" create --yes --prefix "$HEAVY_WORK/conda-env" \
    --override-channels --channel "$HEAVY_TAP_BASE/proxy/$CONDA_REG" \
    python=3.12 six
  local rc=$?
  set -e
  if [[ $rc -ne 0 ]]; then
    cat "$out" >&2
    heavy_client_said "$out" 'error|critical|failed|refus' 5
    heavy_fail "conda: the environment could not be built inside the closed world \
(micromamba exited $rc)"
  fi
  # Any encoding, because which one is the *client's* choice and it picks the
  # cheapest one this instance can actually serve. Pinned to the uncompressed
  # URL, this assertion passed only while the compressed route was too slow to
  # use: micromamba asked for `repodata.json.zst` first, gave up on it, and fell
  # back to the 424 MiB document — so the line that was supposed to prove the
  # index came through the proxy was in fact proving that the fast path did not
  # work.
  # Either index, because a client that can read the **sharded** one (CEP-16)
  # never asks for `repodata.json` at all — it takes
  # `repodata_shards.msgpack.zst` and a shard per package, which is the whole
  # point of serving it. Pinning one form asserted a slow path once already (see
  # the note this replaced), so what is asserted is the sentence that matters:
  # the channel's index came through this instance.
  heavy_wire_re_after conda \
    "GET /proxy/$CONDA_REG/linux-64/(repodata[.]json([.](zst|bz2))?|repodata_shards[.]msgpack[.]zst) -> 200" \
    "micromamba did not read the channel's index through the proxy"
  local pkgs
  pkgs="$(heavy_wire_count_after conda "GET /proxy/$CONDA_REG/.*(conda|tar[.]bz2) -> 200")"
  [[ "$pkgs" -ge 2 ]] \
    || heavy_fail "conda: only $pkgs package(s) came through the proxy — the environment was not built from this channel"

  cw_step "$out" "$dir" "${DENY[@]}" "$HEAVY_WORK/conda-env/bin/python" run.py \
    || { cat "$out" >&2; heavy_fail "conda: the program did not run under the environment's own python"; }
  cw_ran conda "$out" "six"
  heavy_log "CLOSED-WORLD-CONDA-OK ($pkgs packages through the proxy, interpreter included)"
}

# ── §9. Terraform ────────────────────────────────────────────────────────────
#
# Terraform refuses a plain-`http:` registry outright (RFC 0009 §12.3), so this
# phase runs against a *second* tap that terminates TLS, on its own port, and
# the source address names `localhost` because that is the one name that
# resolves, is in the certificate, and is bound to the registry in the config.
# `apply` is the run: the provider this instance served is executed.

phase_terraform() {
  heavy_runner_for terraform "terraform@$TERRAFORM_VERSION"
  local tf=("${HEAVY_RUNNER[@]}" terraform)
  local dir="$HEAVY_WORK/terraform" out cert tls_port
  out="$(cw_out terraform)"
  tls_port="${HEAVY_TF_TAP_PORT:-8157}"
  export HEAVY_TAP_HOST=localhost
  cert="$(heavy_self_signed localhost)"
  python3 tests/heavy/http_tap.py "$HEAVY_LOG" "$tls_port" "$HEAVY_PORT" \
    "$cert" "$HEAVY_WORK/tls-key.pem" >"$HEAVY_WORK/tf-tap.err" 2>&1 &
  HEAVY_EXTRA_PIDS+=("$!")
  local probe=(curl -s -o /dev/null --cacert "$cert")
  local i
  for i in $(seq 1 30); do
    "${probe[@]}" "https://localhost:$tls_port/healthz" && break
    sleep 1
  done
  "${probe[@]}" "https://localhost:$tls_port/healthz" \
    || { cat "$HEAVY_WORK/tf-tap.err" >&2; heavy_fail "terraform: the TLS tap never came up on $tls_port"; }

  mkdir -p "$dir"
  cat >"$dir/main.tf" <<EOF
terraform {
  required_providers {
    null = {
      source  = "localhost:$tls_port/hashicorp/null"
      version = "3.2.2"
    }
  }
}

resource "null_resource" "cw" {
  triggers = { value = "terraform" }
}

output "ran" {
  value = "CLOSED-WORLD-RAN \${null_resource.cw.triggers.value}"
}
EOF
  cat >"$HEAVY_WORK/terraformrc" <<EOF
disable_checkpoint = true
EOF

  heavy_mark terraform
  heavy_log "terraform init + apply (the provider comes from the instance), with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" \
    SSL_CERT_FILE="$cert" TF_IN_AUTOMATION=1 CHECKPOINT_DISABLE=1 \
    TF_CLI_CONFIG_FILE="$HEAVY_WORK/terraformrc" \
    "${tf[@]}" init -no-color \
    || { cat "$out" >&2; heavy_fail "terraform: init failed inside the closed world"; }
  grep -q "successfully initialized" "$out" \
    || { cat "$out" >&2; heavy_fail "terraform: init reported no success line"; }
  heavy_wire_re_after terraform "GET /v1/providers/hashicorp/null/3.2.2/download/linux/amd64 -> 200" \
    "the provider's download document did not come through the proxy"

  cw_step "$out" "$dir" "${DENY[@]}" \
    SSL_CERT_FILE="$cert" TF_IN_AUTOMATION=1 CHECKPOINT_DISABLE=1 \
    TF_CLI_CONFIG_FILE="$HEAVY_WORK/terraformrc" \
    "${tf[@]}" apply -auto-approve -no-color \
    || { cat "$out" >&2; heavy_fail "terraform: apply failed — the provider this instance served did not run"; }
  cw_ran terraform "$out" "terraform"
  heavy_log "CLOSED-WORLD-TERRAFORM-OK (provider fetched and executed)"
}

# ── §10. mise ────────────────────────────────────────────────────────────────
#
# mise is not a package manager for one language: it installs *tools*, from a
# forge, and the thing it produces is a binary to run. The url_replacements are
# the same three rules `mise.sh` uses, which is how a client with no proxy
# setting of its own is pointed at one.
#
# With its defaults, mise downloads the asset through the proxy and then
# verifies GitHub artifact attestations with a call to the API **base** URL,
# rewritten by the anchored rule below and answered by the `github` registry
# with every bundle inlined (RFC 0052 §6.P observation 1). Before RFC 0052
# that call went to `api.github.com` directly and the closed world stopped it.

phase_mise() {
  heavy_runner_for mise "$CW_MISE"
  local mise=("${HEAVY_RUNNER[@]}" mise)
  local out proxy="$HEAVY_TAP_BASE/proxy/$GITHUB_REG"
  out="$(cw_out mise)"
  local data="$HEAVY_WORK/mise/data" cache="$HEAVY_WORK/mise/cache"
  local conf="$HEAVY_WORK/mise/config" state="$HEAVY_WORK/mise/state"
  mkdir -p "$data" "$cache" "$conf" "$state"

  # The rules `setup apply` writes for a github registry reported with
  # `attestations: true` (RFC 0052's base rule) and for the generic registry
  # that mirrors Sigstore's TUF repository (the anchored base, decision 8).
  cat > "$conf/config.toml" <<EOF
[settings]
github_attestations = true

[settings.url_replacements]
"regex:^https://api\\\\.github\\\\.com/repos/(.+)" = "$proxy/\$1"
"regex:^https://github\\\\.com/([^/]+)/([^/]+)/releases/download/([^/]+)/(.+)" = "$proxy/\$1/\$2/releases/download/\$3/\$4"
"regex:^https://github\\\\.com/([^/]+)/([^/]+)/archive/(?:refs/tags/)?(.+?)\\\\.tar\\\\.gz" = "$proxy/\$1/\$2/tarball/\$3"
"regex:^https://api\\\\.github\\\\.com/?\$" = "$proxy"
"regex:^https://tuf-repo-cdn\\\\.sigstore\\\\.dev/?\$" = "$HEAVY_TAP_BASE/proxy/sigstore-tuf/generic/"
EOF

  local miseenv=(MISE_DATA_DIR="$data" MISE_CACHE_DIR="$cache"
                 MISE_CONFIG_DIR="$conf" MISE_STATE_DIR="$state" MISE_YES=1)

  heavy_mark mise
  heavy_log "mise install $MISE_TOOL@$MISE_TOOL_VERSION with attestation verification on, egress denied"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" \
    "${mise[@]}" install "$MISE_TOOL@$MISE_TOOL_VERSION" \
    || { cat "$out" >&2; heavy_fail "mise: the install failed inside the closed world with attestation verification on"; }
  heavy_client_said "$out" 'attestation' 3
  heavy_wire_re_after mise "GET /proxy/$GITHUB_REG/cli/cli/releases/[^ ]* -> 200" \
    "mise did not resolve the release through the proxy"
  # The settling fact: the lookup reached the github registry, `repos/` kept,
  # and was answered — the closed world would have refused any other host.
  heavy_wire_re_after mise "GET /proxy/$GITHUB_REG/repos/cli/cli/attestations/sha256:[0-9a-f]+[^ ]* -> 200" \
    "mise's attestation lookup did not come through the github registry (RFC 0052)"
  # The trust-root refresh before verifying: the next root is absent upstream
  # (a relayed 404 is what tells mise its root is current), the timestamp is
  # served. Neither reaches tuf-repo-cdn.sigstore.dev from the client side.
  heavy_wire_re_after mise "GET /proxy/sigstore-tuf/generic/[0-9]+[.]root[.]json -> 404" \
    "mise's TUF root refresh did not come through the sigstore-tuf registry (RFC 0052 decision 8)"
  heavy_wire_re_after mise "GET /proxy/sigstore-tuf/generic/timestamp[.]json -> 200" \
    "mise's TUF timestamp did not come through the sigstore-tuf registry"

  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" \
    "${mise[@]}" exec "$MISE_TOOL@$MISE_TOOL_VERSION" -- gh --version \
    || { cat "$out" >&2; heavy_fail "mise: the installed tool did not run" ; }
  grep -q "gh version $MISE_TOOL_VERSION" "$out" || {
    cat "$out" >&2
    heavy_fail "mise: the tool that ran is not the version this instance served"
  }
  heavy_log "CLOSED-WORLD-MISE-OK ($(grep -m1 'gh version' "$out"), attestations verified through the proxy)"
}

# ── §10b. mise auto-wire (RFC 0045 §6.P) ─────────────────────────────────────
#
# The client config is exactly what `registry suggest --mise --auto-wire`
# prints — one rule and `registry_floating`, no hand-written line — and the
# claim is on the tap: every request mise built from a public URL arrives under
# `_wire/`, and each reaches its own kind. The overlay tool `acme-deploy` comes
# from `aw-forge`, a Forgejo on the loopback fixture `aw_fixture.py`, which also
# serves the upstream registry archive; nothing the overlay cases fetch is on
# the internet. Run as the last section of the `mise-versions` phase: the wire
# is that kind's route, and `registry_kind_coverage.rs` keeps one phase per kind.

AW_FORGE_REG="aw-forge-$HEAVY_RUN"
AW_DENIED_TOKEN="cw-aw-denied-token"
# Case 8's archive upstream: nothing listens on port 1.
AW_CLOSED_URL="http://127.0.0.1:1"

# aw_netrc <file> <login> <token> — mise's credential for the instance.
aw_netrc() {
  printf 'machine 127.0.0.1\nlogin %s\npassword %s\n' "$2" "$3" >"$1"
  chmod 600 "$1"
  return 0
}

# aw_api <method> <path> — the admin API, failing on a 4xx/5xx.
aw_api() {
  curl -sS --fail-with-body -X "$1" -H "Authorization: Bearer $ADMIN_TOKEN" "$HEAVY_BASE$2"
  return $?
}

# aw_reload <sed-expression> — edit the running config as an editor's atomic
# save would, wait for the watcher to stage it, apply it.
aw_reload() {
  local expr="$1" pending="$HEAVY_WORK/aw-pending.json"
  sed "$expr" "$CW_CONFIG" >"$CW_CONFIG.next"
  cmp -s "$CW_CONFIG" "$CW_CONFIG.next" && heavy_fail "mise-auto-wire: '$expr' changed nothing in the config"
  mv "$CW_CONFIG.next" "$CW_CONFIG"
  for _ in $(seq 1 30); do
    aw_api GET /api/v1/admin/config/pending >"$pending" 2>/dev/null && grep -q '"id"' "$pending" && break
    sleep 1
  done
  grep -q '"id"' "$pending" || { cat "$pending" >&2; heavy_fail "mise-auto-wire: no reload staged for '$expr'"; }
  aw_api POST /api/v1/admin/config/pending/apply >"$HEAVY_WORK/aw-applied.json" \
    || { cat "$HEAVY_WORK/aw-applied.json" >&2; heavy_fail "mise-auto-wire: the reload for '$expr' did not apply"; }
  return 0
}

# aw_warning <code> — wait for the config page to list `code`; the rows on
# stdout. The † rows come from the eager build a reload spawns.
aw_warning() {
  local code="$1" rows="$HEAVY_WORK/aw-warnings.json"
  for _ in $(seq 1 60); do
    aw_api GET /api/v1/admin/config/warnings >"$rows" 2>/dev/null && grep -qF "\"$code\"" "$rows" && break
    sleep 0.5
  done
  grep -qF "\"$code\"" "$rows" || { cat "$rows" >&2; heavy_fail "mise-auto-wire: the config page never listed $code"; }
  python3 -c 'import json, sys
print("\n".join(json.dumps(w) for w in json.load(open(sys.argv[1]))["warnings"] if w["code"] == sys.argv[2]))' "$rows" "$code"
  return 0
}

mise_auto_wire_cases() {
  heavy_runner_for mise "$CW_MISE"
  local mise=("${HEAVY_RUNNER[@]}" mise)
  local out base="$HEAVY_WORK/mise-auto-wire" bh
  out="$(cw_out mise-auto-wire)"
  local conf="$base/config" admin_netrc="$base/netrc.admin" denied_netrc="$base/netrc.denied"
  local aw_host="127.0.0.1:$HEAVY_CW_AW_PORT" aw_re="127[.]0[.]0[.]1:$HEAVY_CW_AW_PORT"
  local wire_re="GET /proxy/$MV_REG/mise-versions/_wire"
  local archive_re="$wire_re/mise[.]jdx[.]dev/registry/latest[.]tar[.]zst"
  local upstream_line="registry_upstream = \"http://127.0.0.1:\${HEAVY_CW_AW_PORT}\""
  mkdir -p "$conf" "$base/home"
  aw_netrc "$admin_netrc" ci-admin "$ADMIN_TOKEN"
  aw_netrc "$denied_netrc" cw-aw-denied "$AW_DENIED_TOKEN"
  # aw_fresh — a client with nothing cached: no registry archive, no versions.
  aw_fresh() {
    rm -rf "$base/data" "$base/cache" "$base/state"
    mkdir -p "$base/data" "$base/cache" "$base/state"
  }
  aw_fresh
  local miseenv=(MISE_DATA_DIR="$base/data" MISE_CACHE_DIR="$base/cache"
                 MISE_CONFIG_DIR="$conf" MISE_STATE_DIR="$base/state" MISE_YES=1
                 MISE_NETRC_FILE="$admin_netrc")
  cargo build -p batlehub-cli >"$base/cli-build.log" 2>&1 \
    || { cat "$base/cli-build.log" >&2; heavy_fail "mise-auto-wire: batlehub-cli did not build"; }
  bh="$HEAVY_ROOT/target/debug/batlehub-cli"
  # aw_warm [VAR=value…] — float the registry archive into an emptied cache.
  # mise 2026.9.5 resolves a tool argument against its registry while it
  # parses the command line, before it refreshes the floating archive, so the
  # first command that names an overlay tool on an empty cache answers "not
  # found in mise tool registry" — measured here, RFC 0045 §17.
  aw_warm() {
    cw_step "$out.warm" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "$@" "${mise[@]}" registry jq \
      || { cat "$out.warm" >&2; heavy_fail "mise-auto-wire: mise could not float its registry archive"; }
    return 0
  }

  # 1. The block, as the CLI prints it, written as-is.
  heavy_log "mise-auto-wire §1: registry suggest --mise --auto-wire"
  HOME="$base/home" BATLEHUB_SERVER="$HEAVY_TAP_BASE" BATLEHUB_TOKEN="$ADMIN_TOKEN" \
    "$bh" registry suggest --mise --auto-wire >"$conf/config.toml" 2>"$out" \
    || { cat "$out" >&2; heavy_fail "mise-auto-wire: the CLI did not print a block"; }
  [[ "$(grep -c '^"regex:' "$conf/config.toml")" == 1 ]] \
    || { cat "$conf/config.toml" >&2; heavy_fail "mise-auto-wire: the block is not exactly one rule"; }
  grep -q '_wire/\$1/\$2' "$conf/config.toml" \
    || { cat "$conf/config.toml" >&2; heavy_fail "mise-auto-wire: the rule does not target the wire"; }
  grep -qE '^registry_floating *= *true' "$conf/config.toml" \
    || { cat "$conf/config.toml" >&2; heavy_fail "mise-auto-wire: the overlay is on and the block does not float the registry"; }
  grep -qE "1:$HEAVY_CW_AW_PORT[|)]" "$conf/config.toml" \
    || { cat "$conf/config.toml" >&2; heavy_fail "mise-auto-wire: the block does not wire the forge $aw_host"; }

  # 2. A registry tool, through the one rule: the list from the versions host,
  # the release and its asset from the github kind, all under `_wire/`.
  heavy_log "mise-auto-wire §2: mise install jq@$MV_PREV, egress denied"
  heavy_mark aw-install
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install "jq@$MV_PREV" \
    || { cat "$out" >&2; heavy_fail "mise-auto-wire: the install failed through the wire"; }
  cw_step "$out.run" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" exec "jq@$MV_PREV" -- jq --version \
    || { cat "$out.run" >&2; heavy_fail "mise-auto-wire: the installed jq did not run"; }
  grep -q "jq-$MV_PREV" "$out.run" \
    || { cat "$out.run" >&2; heavy_fail "mise-auto-wire: the installed jq is not $MV_PREV"; }
  heavy_wire_re_after aw-install \
    "$wire_re/mise-versions[.]jdx[.]dev/(data|tools)/jq[.]toml[^ ]* -> 200" \
    "mise-auto-wire: the version list did not go through the wire"
  heavy_wire_re_after aw-install \
    "$wire_re/api[.]github[.]com/repos/jqlang/jq/[^ ]* -> 200" \
    "mise-auto-wire: the release did not go through the wire to the github kind"

  # 3. The floated registry: the overlay name resolves to the backend the
  # server wrote, the public entries survive the merge, and the aqua registry
  # mise floats with it is asked of the github kind.
  heavy_log "mise-auto-wire §3: mise registry acme-deploy / jq, from the floated archive"
  heavy_wire_re_after aw-install "$archive_re -> 200" \
    "mise-auto-wire: mise did not float its registry archive through the wire"
  cw_step "$out.reg" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" registry acme-deploy \
    || { cat "$out.reg" >&2; heavy_fail "mise-auto-wire: mise registry acme-deploy failed"; }
  heavy_client_must_say "$out.reg" "forgejo:acme/deploy" \
    "mise-auto-wire: the overlay name does not resolve to the backend the server wrote"
  cw_step "$out.reg" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" registry jq \
    || { cat "$out.reg" >&2; heavy_fail "mise-auto-wire: mise registry jq failed"; }
  heavy_client_must_say "$out.reg" "aqua:jqlang/jq" \
    "mise-auto-wire: the upstream entries did not survive the merge"
  # mise 2026.11.3 reads the floated aqua registry from
  # raw.githubusercontent.com/{owner}/{repo}/HEAD/registry.yaml, then .yml
  # (`github_registry_file_url`, src/aqua/aqua_registry_wrapper.rs:425), as
  # RFC 0045 §4.1 expected; 2026.9.5 used the contents API instead. The github
  # kind serves neither, so it answers 404 and mise keeps the aqua registry
  # baked into it (`fallback_on_error`): jq above installed anyway. Asserted
  # as observed, so a change on either side shows up here (§17).
  heavy_wire_re_after aw-install \
    "$wire_re/raw[.]githubusercontent[.]com/aquaproj/aqua-registry/HEAD/registry[.]ya?ml -> 404" \
    "mise-auto-wire: the floated aqua registry request did not reach the github kind through the wire"

  # 4. The overlay tool from emptied caches: its listing is answered here and
  # never forwarded, and the backend's release comes from the forge, wired by
  # its own host.
  heavy_log "mise-auto-wire §4: mise install acme-deploy@latest, from emptied caches"
  aw_fresh; aw_warm
  heavy_mark aw-overlay
  local aw_before
  aw_before="$(wc -l <"$AW_LOG")"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install acme-deploy@latest \
    || { cat "$out" >&2; heavy_fail "mise-auto-wire: the overlay tool did not install"; }
  cw_step "$out.run" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" exec acme-deploy@latest -- acme-deploy \
    || { cat "$out.run" >&2; heavy_fail "mise-auto-wire: the overlay tool did not run"; }
  cw_ran mise-auto-wire "$out.run" "acme-deploy $AW_VERSION"
  heavy_wire_re_after aw-overlay "$wire_re/$aw_re/api/v1/repos/acme/deploy/releases[^ ]* -> 200" \
    "mise-auto-wire: the overlay backend's listing did not go through the wire to the forge"
  heavy_wire_re_after aw-overlay "$wire_re/$aw_re/attachments/$AW_UUID -> 200" \
    "mise-auto-wire: the overlay tool's asset did not go through the wire"
  tail -n +"$((aw_before + 1))" "$AW_LOG" | grep -q "^GET /api/v1/repos/acme/deploy/releases" \
    || { cat "$AW_LOG" >&2; heavy_fail "mise-auto-wire: the forge never served the listing — the rewrite did not reach aw-forge"; }
  if heavy_wire_re_seen_after aw-overlay "/mise-versions[.]jdx[.]dev/(data|tools)/acme-deploy[.]toml"; then
    heavy_wire_re_after aw-overlay "$wire_re/mise-versions[.]jdx[.]dev/(data|tools)/acme-deploy[.]toml[^ ]* -> 404" \
      "mise-auto-wire: the overlay name's listing was not answered 404"
  fi
  local code
  code="$(curl -sS -o "$out.nw" -w "$HTTP_CODE_FMT" -H "Authorization: Bearer $ADMIN_TOKEN" \
    "$HEAVY_TAP_BASE/proxy/$MV_REG/mise-versions/data/acme-deploy.toml")"
  [[ "$code" == 404 ]] && grep -q '"overlay_tool"' "$out.nw" \
    || { cat "$out.nw" >&2; heavy_fail "mise-auto-wire: data/acme-deploy.toml answered $code, not the local 404 overlay_tool"; }

  # 5. The credential boundary: a reader of the wire who may not read the forge
  # gets the wire's own 404, and the forge sees nothing.
  heavy_log "mise-auto-wire §5: acme-deploy with a token that cannot read $AW_FORGE_REG"
  aw_fresh; aw_warm MISE_NETRC_FILE="$denied_netrc"
  heavy_mark aw-denied
  aw_before="$(wc -l <"$AW_LOG")"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" MISE_NETRC_FILE="$denied_netrc" \
    "${mise[@]}" install "acme-deploy@$AW_VERSION" \
    && { cat "$out" >&2; heavy_fail "mise-auto-wire: a caller without read on $AW_FORGE_REG installed its tool"; }
  heavy_client_must_say "$out" "404" "mise-auto-wire: the refusal is not the wire's 404"
  heavy_client_must_say "$out" "_wire/$aw_re/api/v1/" "mise-auto-wire: the refusal does not name the wired forge URL"
  heavy_wire_re_after aw-denied "$wire_re/$aw_re/api/v1/repos/acme/deploy/[^ ]* -> 404" \
    "mise-auto-wire: the denied listing was not the wire's 404"
  tail -n +"$((aw_before + 1))" "$AW_LOG" | grep -q "acme/deploy" \
    && { cat "$AW_LOG" >&2; heavy_fail "mise-auto-wire: the forge was asked for acme/deploy on behalf of a caller who may not read it"; }

  # 7. A host the server does not wire: `404 not_wired`, readable by curl.
  heavy_log "mise-auto-wire §7: an unwired host answers not_wired"
  code="$(curl -sS -o "$out.nw" -w "$HTTP_CODE_FMT" \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    "$HEAVY_TAP_BASE/proxy/$MV_REG/mise-versions/_wire/nowhere.example.com/x")"
  [[ "$code" == 404 ]] && grep -q '"not_wired"' "$out.nw" \
    || { cat "$out.nw" >&2; heavy_fail "mise-auto-wire: an unwired host answered $code, not 404 not_wired"; }

  # 9. §15 Q10's proof: two prefixes of one host, each to its own registry,
  # and a third prefix of that host wired by none.
  heavy_log "mise-auto-wire §9: /a/ and /b/ of one host, two registries"
  local port="$HEAVY_CW_FILES_PORT" files="$base/files" flog="$base/files.log" d
  mkdir -p "$files/a" "$files/b" "$files/c" "$base/pkg/bin" "$base/case9" "$base/case10"
  printf '#!/bin/sh\necho CLOSED-WORLD-RAN aw-tool\n' >"$base/pkg/bin/aw-tool"
  chmod +x "$base/pkg/bin/aw-tool"
  for d in a b c; do tar -C "$base/pkg" -czf "$files/$d/aw-$d-1.0.0.tar.gz" bin; done
  python3 -m http.server "$port" --bind 127.0.0.1 --directory "$files" >"$flog" 2>&1 &
  HEAVY_EXTRA_PIDS+=("$!")
  for _ in $(seq 1 30); do curl -sf -o /dev/null "http://127.0.0.1:$port/" && break; sleep 0.5; done
  grep -qF "1:$port)" "$conf/config.toml" || grep -qF "1:$port|" "$conf/config.toml" \
    || { cat "$conf/config.toml" >&2; heavy_fail "mise-auto-wire: the block does not wire 127.0.0.1:$port"; }
  cat >"$base/case9/mise.toml" <<EOF
[tools]
"http:aw-a" = { version = "1.0.0", url = "http://127.0.0.1:$port/a/aw-a-{{version}}.tar.gz", bin_path = "bin" }
"http:aw-b" = { version = "1.0.0", url = "http://127.0.0.1:$port/b/aw-b-{{version}}.tar.gz", bin_path = "bin" }
EOF
  heavy_mark aw-prefix
  cw_step "$out" "$base/case9" "${DENY[@]}" "${miseenv[@]}" MISE_TRUSTED_CONFIG_PATHS="$base/case9" \
    "${mise[@]}" install \
    || { cat "$out" >&2; heavy_fail "mise-auto-wire: the two http: tools did not install through the wire"; }
  for d in a b; do
    heavy_wire_re_after aw-prefix \
      "$wire_re/127[.]0[.]0[.]1:$port/$d/aw-$d-1[.]0[.]0[.]tar[.]gz -> 200" \
      "mise-auto-wire: /$d/ did not go through the wire"
    # The server fetched it from the registry that mirrors /$d/, by that path.
    grep -q "\"GET /$d/aw-$d-1.0.0.tar.gz" "$flog" \
      || { cat "$flog" >&2; heavy_fail "mise-auto-wire: the file host never served /$d/ — the request did not reach its registry"; }
  done
  code="$(curl -sS -o "$out.c" -w "$HTTP_CODE_FMT" -H "Authorization: Bearer $ADMIN_TOKEN" \
    "$HEAVY_TAP_BASE/proxy/$MV_REG/mise-versions/_wire/127.0.0.1:$port/c/aw-c-1.0.0.tar.gz")"
  [[ "$code" == 404 ]] && grep -q '"not_wired"' "$out.c" \
    || { cat "$out.c" >&2; heavy_fail "mise-auto-wire: /c/ answered $code, not 404 not_wired"; }
  grep -q '"GET /c/' "$flog" \
    && heavy_fail "mise-auto-wire: /c/ reached the file host though no registry wires it"

  # 10. The bounce carries no credential. A generic prefix rewrites every path
  # under it, so the untyped path is under the forge's own root: wired, not an
  # API prefix, matching no typed rule — a `307` to the origin.
  heavy_log "mise-auto-wire §10: a bounce to the origin, without the instance's credential"
  local bounce="acme/deploy/raw/aw-bounce-1.0.0.tar.gz"
  cat >"$base/case10/mise.toml" <<EOF
[tools]
"http:aw-bounce" = { version = "1.0.0", url = "http://$aw_host/acme/deploy/raw/aw-bounce-{{version}}.tar.gz", bin_path = "bin" }
EOF
  heavy_mark aw-bounce
  cw_step "$out" "$base/case10" "${DENY[@]}" "${miseenv[@]}" MISE_TRUSTED_CONFIG_PATHS="$base/case10" \
    "${mise[@]}" install \
    || { cat "$out" >&2; heavy_fail "mise-auto-wire: the bounced http: tool did not install"; }
  heavy_wire_re_after aw-bounce "$wire_re/$aw_re/acme/deploy/raw/aw-bounce-1[.]0[.]0[.]tar[.]gz -> 307[^|]*[|] Authorization: Basic" \
    "mise-auto-wire: mise did not send its credential to the wire, or the wire did not bounce"
  grep -qx "GET /$bounce auth=no" "$AW_LOG" \
    || { cat "$AW_LOG" >&2; heavy_fail "mise-auto-wire: the origin never received the bounced request"; }
  grep -q "^GET /$bounce auth=yes" "$AW_LOG" \
    && { cat "$AW_LOG" >&2; heavy_fail "mise-auto-wire: the bounce carried a credential to the origin"; }

  # 6. Upstream takes the overlay's name. A reload points the archive at the
  # colliding copy; the eager build reports the collision before any client
  # asks, and the default drops both entries.
  heavy_log "mise-auto-wire §6: the upstream archive gains acme-deploy"
  heavy_mark aw-collide
  aw_reload "s|^$upstream_line\$|registry_upstream = \"http://127.0.0.1:\${HEAVY_CW_AW_PORT}/colliding\"|"
  aw_warning mise.overlay.collision >"$out.warn"
  heavy_wire_re_seen_after aw-collide "_registry/|registry/latest[.]tar[.]zst" \
    && heavy_fail "mise-auto-wire: a client fetched the archive before the warning — it did not come from the eager build"
  aw_fresh; aw_warm
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install acme-deploy@latest \
    && { cat "$out" >&2; heavy_fail "mise-auto-wire: acme-deploy installed though upstream took its name"; }
  heavy_log "mise-auto-wire: with the name dropped, mise said:"
  heavy_client_said "$out" 'not found|acme-deploy' 3
  grep -qE '^batlehub_mise_overlay_collisions[{]resolution="drop"[}] 1$' <<<"$(curl -sS "$HEAVY_BASE/metrics")" \
    || heavy_fail "mise-auto-wire: batlehub_mise_overlay_collisions{resolution=\"drop\"} is not 1"
  heavy_wire_seen_after aw-collide "evil-corp" \
    && heavy_fail "mise-auto-wire: a request named the upstream entry's repository"
  heavy_log "mise-auto-wire §6: on_collision = \"overlay\", by reload"
  aw_reload 's|^on_collision = "drop"$|on_collision = "overlay"|'
  aw_warning mise.overlay.forced-shadow | grep -q '"dismissible": false' \
    || heavy_fail "mise-auto-wire: the forced shadow is listed as dismissible"
  aw_fresh; aw_warm
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install acme-deploy@latest \
    || { cat "$out" >&2; heavy_fail "mise-auto-wire: on_collision = overlay did not install from the overlay backend"; }
  heavy_wire_seen_after aw-collide "evil-corp" \
    && heavy_fail "mise-auto-wire: the forced overlay still reached the upstream entry's repository"

  # 8. The archive upstream is down and nothing is cached server-side (a new
  # `registry_upstream` is a new cache key). A client holding an archive keeps
  # it; one holding nothing falls back to its baked registry. Both archive
  # requests are 503s, and the origin is never dialled: the eager build's
  # failure is the negative entry the clients meet.
  heavy_log "mise-auto-wire §8: registry_upstream on a closed port"
  aw_reload "s|^registry_upstream = .*\$|registry_upstream = \"$AW_CLOSED_URL\"|"
  heavy_mark aw-down
  rm -rf "$base/data" "$base/state"
  mkdir -p "$base/data" "$base/state"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" MISE_REGISTRY_CACHE_TTL=0s \
    "${mise[@]}" install acme-deploy@latest \
    || { cat "$out" >&2; heavy_fail "mise-auto-wire: a client holding an archive could not install acme-deploy"; }
  heavy_client_must_say "$out" "failed to refresh floating mise registry" \
    "mise-auto-wire: mise did not report the failed refresh"
  aw_fresh
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install "jq@$MV_PREV" \
    || { cat "$out" >&2; heavy_fail "mise-auto-wire: a client with no archive did not fall back to its baked registry"; }
  [[ "$(heavy_wire_count_after aw-down "$archive_re -> 503")" -ge 2 ]] \
    || heavy_fail "mise-auto-wire: the two archive requests were not both 503"
  aw_reload "s|^registry_upstream = .*\$|$upstream_line|;s|^on_collision = \"overlay\"\$|on_collision = \"drop\"|"
  heavy_log "CLOSED-WORLD-MISE-AUTO-WIRE-OK (jq-$MV_PREV and acme-deploy-$AW_VERSION through one rule)"
}

# ── §26. godist ──────────────────────────────────────────────────────────────
#
# mise's `core:go` with egress denied (RFC 0048 §6.7, §6.P obs. 15). mise lists
# Go through the versions host (`data/go.toml`, routed to the mise-versions
# registry) and downloads `go{v}.linux-amd64.tar.gz` and its `.sha256` from
# `go.download_mirror` (`go.rs:126-128`, `:384-387`), which a `url_replacements`
# rule sends to the godist registry. What has to come out of the closed world
# is a Go toolchain that compiles and runs a program — and, with the release
# before it blocked, a refusal mise reports rather than an install.

phase_godist() {
  heavy_runner_for mise "$CW_MISE"
  local mise=("${HEAVY_RUNNER[@]}" mise)
  local out base="$HEAVY_WORK/godist" dist="$HEAVY_TAP_BASE/proxy/$GODIST_REG/godist"
  out="$(cw_out godist)"
  local conf="$base/config"
  mkdir -p "$conf" "$base/app"
  {
    printf '[settings.url_replacements]\n'
    printf '"regex:^https://mise-versions\\\\.jdx\\\\.dev/(.+)" = "%s/$1"\n' \
      "$HEAVY_TAP_BASE/proxy/$MV_REG/mise-versions"
    printf '"regex:^https://dl\\\\.google\\\\.com/go/(.+)" = "%s/$1"\n' "$dist"
  } >"$conf/config.toml"
  local miseenv=(MISE_DATA_DIR="$base/data" MISE_CACHE_DIR="$base/cache"
                 MISE_CONFIG_DIR="$conf" MISE_STATE_DIR="$base/state" MISE_YES=1)
  cat >"$base/app/main.go" <<'EOF'
package main

import (
	"fmt"
	"runtime"
)

// `runtime.Version()`: the claim of this phase is *which* toolchain compiled
// the program, and that is the one thing only the installed toolchain knows.
func main() { fmt.Println("CLOSED-WORLD-RAN", runtime.Version()) }
EOF

  heavy_mark godist-install
  heavy_log "godist: mise install go@$GODIST_GO, egress denied"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install "go@$GODIST_GO" \
    || { cat "$out" >&2; heavy_fail "godist: the install failed inside the closed world"; }
  heavy_wire_re_after godist-install "GET /proxy/$MV_REG/mise-versions/data/go[.]toml -> 200" \
    "godist: mise did not list Go through the versions host registry"
  heavy_wire_re_after godist-install \
    "GET /proxy/$GODIST_REG/godist/go$GODIST_GO[.]linux-amd64[.]tar[.]gz -> 200" \
    "godist: the Go archive did not come through the godist registry"
  heavy_wire_re_after godist-install \
    "GET /proxy/$GODIST_REG/godist/go$GODIST_GO[.]linux-amd64[.]tar[.]gz[.]sha256 -> 200" \
    "godist: mise did not read the .sha256 through the godist registry — the install was not verified"

  cw_step "$out" "$base/app" "${DENY[@]}" "${miseenv[@]}" GOTOOLCHAIN=local GOPROXY=off \
    GOCACHE="$base/gocache" GOPATH="$base/gopath" \
    "${mise[@]}" exec "go@$GODIST_GO" -- go run main.go \
    || { cat "$out" >&2; heavy_fail "godist: the installed toolchain did not build and run a program"; }
  cw_ran godist "$out" "go$GODIST_GO"
  local ran
  ran="$(grep CLOSED-WORLD-RAN "$out" | head -1)"

  # A blocked release: gone from the release document, and refused on both
  # files when mise asks for it by its exact version.
  heavy_block "$GODIST_REG" go "$GODIST_BLOCKED"
  curl -fsS "$HEAVY_BASE/proxy/$GODIST_REG/godist/index.json" -o "$base/index.json" \
    || heavy_fail "godist: the release document did not answer"
  grep -q "\"go$GODIST_GO\"" "$base/index.json" \
    || heavy_fail "godist: the release document does not list go$GODIST_GO"
  grep -q "\"go$GODIST_BLOCKED\"" "$base/index.json" \
    && heavy_fail "godist: the release document still lists the blocked go$GODIST_BLOCKED"
  heavy_mark godist-blocked
  heavy_log "godist: mise install go@$GODIST_BLOCKED, blocked"
  if cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install "go@$GODIST_BLOCKED"; then
    cat "$out" >&2
    heavy_fail "godist: mise installed the blocked go@$GODIST_BLOCKED"
  fi
  heavy_wire_re_after godist-blocked \
    "GET /proxy/$GODIST_REG/godist/go$GODIST_BLOCKED[.]linux-amd64[.]tar[.]gz(.sha256)? -> 403" \
    "godist: the blocked release was not refused with a 403"
  heavy_log "godist: with go@$GODIST_BLOCKED blocked, mise said:"
  heavy_client_said "$out" '403|Forbidden|error' 3

  # mise's other list (RFC 0048 §15 Q13): off the versions host it runs
  # `git ls-remote --tags --refs <go.repo> 'go*'` (go.rs:268-285, the `git`
  # binary). Pointed at this registry, the tags are the filtered release
  # document, so the blocked release is not offered. A fresh cache dir: the
  # install above cached the versions host's list. github.com is behind the
  # closed proxy, and its list would carry $GODIST_BLOCKED — so the absence
  # below is this registry's filter, not a fallback.
  heavy_mark godist-ls-remote
  heavy_log "godist: mise ls-remote go through go.repo, versions host off"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" MISE_CACHE_DIR="$base/cache-ls" \
    MISE_USE_VERSIONS_HOST=false MISE_GO_REPO="$dist" "${mise[@]}" ls-remote go \
    || { cat "$out" >&2; heavy_fail "godist: mise ls-remote go failed through go.repo"; }
  heavy_wire_re_after godist-ls-remote \
    "GET /proxy/$GODIST_REG/godist/info/refs[?]service=git-upload-pack -> 200" \
    "godist: git ls-remote did not read the ref list from the godist registry"
  [[ "$(heavy_wire_count_after godist-ls-remote 'mise-versions/data/go')" == 0 ]] \
    || heavy_fail "godist: mise asked the versions host with MISE_USE_VERSIONS_HOST=false — the list is not the ref list's"
  grep -qx "$GODIST_GO" "$out" \
    || { cat "$out" >&2; heavy_fail "godist: mise ls-remote go does not list $GODIST_GO"; }
  if grep -qx "$GODIST_BLOCKED" "$out"; then
    heavy_fail "godist: mise ls-remote go still lists the blocked $GODIST_BLOCKED"
  fi
  heavy_log "godist: mise ls-remote go lists $(wc -l <"$out") versions, $GODIST_GO in, $GODIST_BLOCKED out"
  heavy_unblock "$GODIST_REG" go "$GODIST_BLOCKED"

  heavy_log "CLOSED-WORLD-GODIST-OK (the toolchain came from the instance: $ran)"
}

phase_mise-java() {
  heavy_runner_for mise "$CW_MISE"
  local mise=("${HEAVY_RUNNER[@]}" mise)
  local out base="$HEAVY_WORK/mise-java" jvm="$HEAVY_TAP_BASE/proxy/$MJ_REG/mise-java"
  out="$(cw_out mise-java)"
  local conf="$base/config"
  mkdir -p "$conf" "$base/app"

  # The rules `client setup` writes (RFC 0048 §4.4): the metadata host, then
  # one per vendor_hosts entry — read off the registry list, which is where
  # setup reads them — onto `dl/`. Only these: no github rule, so a JDK that
  # reached github.com would be refused by the closed world, not served.
  curl -fsS "$HEAVY_BASE/api/v1/registries" -H "Authorization: Bearer $ADMIN_TOKEN" \
    -o "$base/registries.json" || heavy_fail "mise-java: the registry list did not answer"
  python3 - "$base/registries.json" "$MJ_REG" "$jvm" >"$conf/config.toml" <<'PY' \
    || heavy_fail "mise-java: the registry list carries no vendor_hosts for $MJ_REG"
import json, sys
regs, name, jvm = json.load(open(sys.argv[1])), sys.argv[2], sys.argv[3]
reg = next(r for r in regs if r["name"] == name)
hosts = reg["vendor_hosts"]
assert hosts, "no vendor_hosts"
q = lambda s: s.replace("\\", "\\\\")
print("[settings.url_replacements]")
print(f'"{q(r"regex:^https://mise-java\.jdx\.dev/(.+)")}" = "{jvm}/$1"')
for h in hosts:
    h = h.rstrip("/")
    print(f'"{q("regex:^https://" + h.replace(".", chr(92) + ".") + "/(.+)")}" = "{jvm}/dl/{h}/$1"')
PY
  local miseenv=(MISE_DATA_DIR="$base/data" MISE_CACHE_DIR="$base/cache"
                 MISE_CONFIG_DIR="$conf" MISE_STATE_DIR="$base/state" MISE_YES=1)
  local doc="$HEAVY_BASE/proxy/$MJ_REG/mise-java/jvm/ga/linux/x86_64.json"

  # obs. 3 — a blocked JDK leaves the document; mise says it has no such
  # version, and never asks for the archive.
  heavy_block "$MJ_REG" java "$MJ_BLOCKED"
  heavy_mark mise-java-blocked
  heavy_log "mise-java: mise install java@$MJ_BLOCKED, blocked"
  if cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install "java@$MJ_BLOCKED"; then
    cat "$out" >&2
    heavy_fail "mise-java: mise installed the blocked java@$MJ_BLOCKED"
  fi
  heavy_wire_re_after mise-java-blocked "GET /proxy/$MJ_REG/mise-java/jvm/ga/linux/x86_64[.]json -> 200" \
    "mise-java: mise did not read the metadata document through the registry"
  [[ "$(heavy_wire_count_after mise-java-blocked "/proxy/$MJ_REG/mise-java/dl/")" == 0 ]] \
    || heavy_fail "mise-java: mise asked for an archive of the blocked java@$MJ_BLOCKED"
  heavy_client_must_say "$out" "no metadata found for version ${MJ_BLOCKED//+/[+]}" \
    "mise-java: mise did not report the blocked version as absent"

  # obs. 4 — the blocked row's URL, asked for directly as a lock would: 403
  # with the block's reason. obs. 5 — a URL no document lists: 404.
  curl -fsS "$doc" -o "$base/doc.json" || heavy_fail "mise-java: the document did not answer"
  local blocked_url jdk_url jdk_sum
  read -r blocked_url jdk_url jdk_sum < <(python3 - "$base/doc.json" "$MJ_BLOCKED" "$MJ_JDK" <<'PY'
import json, sys
rows, blocked, jdk = json.load(open(sys.argv[1])), sys.argv[2], sys.argv[3]
key = lambda r: f'{r["vendor"]}-{r["version"]}'
plain = lambda r: r["image_type"] == "jdk" and not r["features"] and r["jvm_impl"] == "hotspot"
# The JRE and feature builds of the same release are coordinates of their own
# (`temurin-jre-…`), so only the plain JDK row is the blocked one.
assert not any(key(r) == blocked and plain(r) for r in rows), "the blocked JDK is still listed"
j = next(r for r in rows if key(r) == jdk and plain(r) and r["file_type"] == "tar.gz")
print("https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.5%2B11/OpenJDK21U-jdk_x64_linux_hotspot_21.0.5_11.tar.gz",
      j["url"], j["checksum"].split(":", 1)[1])
PY
  ) || heavy_fail "mise-java: the document still lists $MJ_BLOCKED, or does not list $MJ_JDK"
  local code
  code="$(curl -s -o "$base/blocked.txt" -w "$HTTP_CODE_FMT" "$HEAVY_BASE/proxy/$MJ_REG/mise-java/dl/${blocked_url#https://}")"
  [[ "$code" == 403 ]] || heavy_fail "mise-java: the blocked row's URL answered $code, not 403"
  grep -q "heavy: administratively blocked" "$base/blocked.txt" \
    || { cat "$base/blocked.txt" >&2; heavy_fail "mise-java: the 403 does not carry the block's reason"; }
  code="$(curl -s -o /dev/null -w "$HTTP_CODE_FMT" "$HEAVY_BASE/proxy/$MJ_REG/mise-java/dl/169.254.169.254/latest/meta-data")"
  [[ "$code" == 404 ]] || heavy_fail "mise-java: a URL no row names answered $code, not 404"

  # obs. 12 — the document read, the server restarted, the archive asked for:
  # the new process has no index and finds the row itself. github.com
  # redirects to release-assets.githubusercontent.com (redirect_hosts).
  heavy_stop_server
  heavy_start_server "$CW_CONFIG"
  curl -fsS "$HEAVY_BASE/proxy/$MJ_REG/mise-java/dl/${jdk_url#https://}" -o "$base/jdk.tar.gz" \
    || heavy_fail "mise-java: after a restart, the archive of $MJ_JDK did not come through"
  [[ "$(sha256sum "$base/jdk.tar.gz" | cut -d' ' -f1)" == "$jdk_sum" ]] \
    || heavy_fail "mise-java: the archive served is not the one its row names"
  rm -f "$base/jdk.tar.gz"

  # obs. 6 — the unblocked JDK installs through the instance with egress
  # denied, verified by the server at cache write and by mise against the row.
  cat >"$base/app/Main.java" <<'EOF'
public class Main {
    public static void main(String[] args) {
        System.out.println("CLOSED-WORLD-RAN " + System.getProperty("java.vendor.version"));
    }
}
EOF
  heavy_mark mise-java-install
  heavy_log "mise-java: mise install java@$MJ_JDK, egress denied"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install "java@$MJ_JDK" \
    || { cat "$out" >&2; heavy_fail "mise-java: the install failed inside the closed world"; }
  heavy_wire_re_after mise-java-install "GET /proxy/$MJ_REG/mise-java/dl/github[.]com/adoptium/[^ ]+[.]tar[.]gz -> 200" \
    "mise-java: the JDK archive did not come through the mise-java registry"
  cw_step "$out" "$base/app" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" exec "java@$MJ_JDK" -- java Main.java \
    || { cat "$out" >&2; heavy_fail "mise-java: the installed JDK did not run a program"; }
  cw_ran mise-java "$out" "Temurin-21.0.6"
  local ran
  ran="$(grep CLOSED-WORLD-RAN "$out" | head -1)"
  heavy_unblock "$MJ_REG" java "$MJ_BLOCKED"

  heavy_log "CLOSED-WORLD-MISE-JAVA-OK (the JDK came from the instance: $ran)"
}

# ── §27. mise core toolchains ────────────────────────────────────────────────
#
# RFC 0048 phase 1, §6.P obs. 1, 2, 7, 8, 10 and 11: every route the CLI states
# for a `core:` toolchain, driven by mise with the config `registry suggest
# --mise` generates — verbatim, so a wrong preset, rule or setting is a red
# phase rather than a document. The registries are declared in
# `config.closed-world.toml` under the names the CLI suggests.
#
# A request the closed proxy refuses never reaches the tap, so what a client
# *tried* to reach off the instance is read from the proxy's refusal log
# (`CLOSED_PROXY_REFUSED`). `HEAVY_CW_SKIP_SWIFT=1` leaves Swift's ~1 GB
# toolchain unmeasured, and says so.

phase_mise-core() {
  heavy_runner_for mise "$CW_MISE"
  local mise=("${HEAVY_RUNNER[@]}" mise)
  local out base="$HEAVY_WORK/mise-core"
  out="$(cw_out mise-core)"
  local lockdir="$base/lock" conf="$base/config"
  mkdir -p "$lockdir" "$conf" "$base/elixir"

  # What mise 2026.11.3 locks for these: a URL where it records one; none for
  # swift, rust and dotnet (`supports_lockfile_url` is false for all three).
  cat >"$lockdir/mise.lock" <<EOF
[[tools.zig]]
version = "$MC_ZIG"
backend = "core:zig"
[tools.zig."platforms.linux-x64"]
url = "https://ziglang.org/download/$MC_ZIG/zig-x86_64-linux-$MC_ZIG.tar.xz"

[[tools.deno]]
version = "$MC_DENO"
backend = "core:deno"
[tools.deno."platforms.linux-x64"]
url = "https://dl.deno.land/release/v$MC_DENO/deno-x86_64-unknown-linux-gnu.zip"

[[tools.erlang]]
version = "$MC_OTP"
backend = "core:erlang"
[tools.erlang."platforms.linux-x64"]
url = "https://builds.hex.pm/builds/otp/amd64/ubuntu-24.04/OTP-$MC_OTP.tar.gz"

[[tools.elixir]]
version = "$MC_ELIXIR"
backend = "core:elixir"
[tools.elixir."platforms.linux-x64"]
url = "https://builds.hex.pm/builds/elixir/v$MC_ELIXIR.zip"

[[tools.node]]
version = "$MC_NODE"
backend = "core:node"
[tools.node."platforms.linux-x64"]
url = "https://nodejs.org/dist/v$MC_NODE/node-v$MC_NODE-linux-x64.tar.gz"

[[tools.swift]]
version = "$MC_SWIFT"
backend = "core:swift"

[[tools.rust]]
version = "$MC_RUST"
backend = "core:rust"

[[tools.dotnet]]
version = "$MC_DOTNET"
backend = "core:dotnet"
EOF

  # The generated block, against the tap. `--include-existing`: the server
  # already has these registries, and the block is wanted all the same.
  heavy_cli "$ADMIN_TOKEN" registry suggest --dir "$lockdir" --include-existing --mise --json
  [[ "$HEAVY_CLI_CODE" == 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "mise-core: registry suggest failed"; }
  python3 -c 'import json, sys
d = json.load(open(sys.argv[1]))
open(sys.argv[2], "w").write(d["mise_toml"])
open(sys.argv[3], "w").write("\n".join(d["unroutable"]) + "\n")' \
    "$HEAVY_CLI_OUT" "$base/generated.toml" "$base/unroutable.txt" \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "mise-core: registry suggest --json did not carry a mise block"; }
  # Obs. 2's guard on the generator: the setting travels with the zig rule.
  grep -q '^use_community_mirrors = false' "$base/generated.toml" \
    || { cat "$base/generated.toml" >&2; heavy_fail "mise-core: the generated block does not turn zig's community mirrors off"; }
  grep -q '^dotnet (core:dotnet) — mise runs dotnet-install.sh' "$base/unroutable.txt" \
    || { cat "$base/unroutable.txt" >&2; heavy_fail "mise-core: registry suggest did not name dotnet as not routable"; }

  # mise lists through the versions host registry (as godist does), so its
  # rule goes first in the generated table.
  local mv_rule
  mv_rule="$(printf '"regex:^https://mise-versions\\\\.jdx\\\\.dev/(.+)" = "%s/$1"' \
    "$HEAVY_TAP_BASE/proxy/$MV_REG/mise-versions")"
  # Through the environment: `awk -v` would unescape the doubled backslashes.
  MC_RULE="$mv_rule" awk '{ print } $0 == "[settings.url_replacements]" { print ENVIRON["MC_RULE"] }' \
    "$base/generated.toml" >"$conf/config.toml"

  # mc_env <arm> — a mise of its own per arm, so no download is served from
  # an earlier arm's store and every request below is this arm's.
  mc_env() {
    MC_ENV=(MISE_DATA_DIR="$base/$1/data" MISE_CACHE_DIR="$base/$1/cache"
            MISE_STATE_DIR="$base/$1/state" MISE_CONFIG_DIR="$conf" MISE_YES=1
            MISE_TRUSTED_CONFIG_PATHS="$base"
            RUSTUP_HOME="$base/$1/rustup" CARGO_HOME="$base/$1/cargo")
  }
  local refused
  # The hosts refused since line <n> of the log. Captured before any grep:
  # `tail | grep -q` under pipefail reads a match as a failure.
  mc_refused_since() { tail -n +"$(($1 + 1))" "$CLOSED_PROXY_REFUSED"; }

  # Obs. 1: zig with the generated config — ziglang.org through zig-dl, its
  # minisig too, and no attempt at a community mirror.
  mc_env zig; heavy_mark mc-zig; refused="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MC_ENV[@]}" "${mise[@]}" install "zig@$MC_ZIG" \
    || { cat "$out" >&2; heavy_fail "mise-core: zig did not install with the generated config"; }
  heavy_wire_re_after mc-zig "GET /proxy/zig-dl/generic/download/$MC_ZIG/zig-x86_64-linux-$MC_ZIG[.]tar[.]xz -> 200" \
    "mise-core: the zig archive did not come through zig-dl"
  heavy_wire_re_after mc-zig "GET /proxy/zig-dl/generic/download/$MC_ZIG/zig-x86_64-linux-$MC_ZIG[.]tar[.]xz[.]minisig([?][^ ]*)? -> 200" \
    "mise-core: the zig signature did not come through zig-dl"
  [[ "$(wc -l <"$CLOSED_PROXY_REFUSED")" == "$refused" ]] || {
    mc_refused_since "$refused" >&2
    heavy_fail "mise-core: with use_community_mirrors = false, mise still tried hosts off the instance"
  }

  # Obs. 2: the same without the setting — the mirrors are tried first, and
  # refused, before the rule on ziglang.org is reached.
  mkdir -p "$base/no-zig-setting"
  sed '/^\[settings\.zig\]$/,+1d' "$conf/config.toml" >"$base/no-zig-setting/config.toml"
  mc_env zig-mirrors; heavy_mark mc-zig-mirrors; refused="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MC_ENV[@]}" MISE_CONFIG_DIR="$base/no-zig-setting" \
    "${mise[@]}" install "zig@$MC_ZIG" || true
  curl -fsS "$HEAVY_BASE/proxy/zig-dl/generic/download/community-mirrors.txt" -o "$base/mirrors.txt" \
    || heavy_fail "mise-core: zig-dl did not serve the community mirror list"
  local tried
  tried="$(mc_refused_since "$refused" \
    | grep -cFf <(sed -E 's#^https?://([^/:]+).*#\1#' "$base/mirrors.txt") || true)"
  (( tried > 0 )) || {
    cat "$out" >&2
    heavy_fail "mise-core: without the setting mise tried no community mirror — obs. 2 no longer holds, and the setting may be moot"
  }
  heavy_log "mise-core: without the setting, mise tried $tried community mirror host(s) before ziglang.org"

  # Obs. 7: deno, erlang + elixir, swift — one artifact and one checksum or
  # signature each, through its preset.
  mc_env deno; heavy_mark mc-deno
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MC_ENV[@]}" "${mise[@]}" install "deno@$MC_DENO" \
    || { cat "$out" >&2; heavy_fail "mise-core: deno did not install"; }
  heavy_wire_re_after mc-deno "GET /proxy/deno-dl/generic/release/v$MC_DENO/deno-x86_64-unknown-linux-gnu[.]zip -> 200" \
    "mise-core: the deno archive did not come through deno-dl"
  heavy_wire_re_after mc-deno "GET /proxy/deno-dl/generic/release/v$MC_DENO/deno-x86_64-unknown-linux-gnu[.]zip[.]sha256sum -> 200" \
    "mise-core: deno's .sha256sum did not come through deno-dl — the install was not verified"

  # Elixir's install runs `elixir --version`, which needs the erlang it
  # depends on: a project file names it, and the arm installs both. mise
  # picks hex.pm's build only on Ubuntu 20.04–24.04 by itself (`erlang.rs:277`)
  # and otherwise compiles through kerl, fetched from GitHub — so the build is
  # named. (`erlang.compile = false` would also move the listing to GitHub's
  # `erlef/otp_builds`, `erlang.rs:663`.)
  mc_env hex; heavy_mark mc-hex
  printf '[settings]\nerlang.precompiled_os = "ubuntu-24.04"\n\n[tools]\nerlang = "%s"\nelixir = "%s"\n' \
    "$MC_OTP" "$MC_ELIXIR" >"$base/elixir/mise.toml"
  cw_step "$out" "$base/elixir" "${DENY[@]}" "${MC_ENV[@]}" "${mise[@]}" install \
    || { cat "$out" >&2; heavy_fail "mise-core: erlang and elixir did not install"; }
  heavy_wire_re_after mc-hex "GET /proxy/hex-builds/generic/otp/amd64/[^/ ]+/OTP-$MC_OTP[.]tar[.]gz -> 200" \
    "mise-core: the erlang build did not come through hex-builds"
  heavy_wire_re_after mc-hex "GET /proxy/hex-builds/generic/otp/amd64/[^/ ]+/builds[.]txt -> 200" \
    "mise-core: erlang's builds.txt did not come through hex-builds"
  heavy_wire_re_after mc-hex "GET /proxy/hex-builds/generic/elixir/v$MC_ELIXIR[.]zip -> 200" \
    "mise-core: the elixir archive did not come through hex-builds"
  # No elixir `builds.txt` here: mise reads it for a lock's checksum
  # (`elixir.rs:199-209`), not for an install without one.

  if [[ "${HEAVY_CW_SKIP_SWIFT:-0}" == "1" ]]; then
    heavy_log "mise-core: SWIFT SKIPPED (HEAVY_CW_SKIP_SWIFT=1 — swift-dl, swift-api and the size override are NOT measured)"
  else
    mc_env swift; heavy_mark mc-swift
    cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MC_ENV[@]}" "${mise[@]}" install "swift@$MC_SWIFT" \
      || { cat "$out" >&2; heavy_fail "mise-core: swift did not install"; }
    heavy_wire_re_after mc-swift "GET /proxy/swift-api/generic/releases[.]json -> 200" \
      "mise-core: mise did not read swift's release index through swift-api"
    # Above the instance's 500 MiB: the registry's own limit let it through.
    heavy_wire_re_after mc-swift "GET /proxy/swift-dl/generic/swift-$MC_SWIFT-release/[^ ]*-RELEASE-[^ ]*[.]tar[.]gz -> 200" \
      "mise-core: the ~1 GB swift toolchain did not come through swift-dl"
    heavy_wire_re_after mc-swift "GET /proxy/swift-dl/generic/swift-$MC_SWIFT-release/[^ ]*[.]tar[.]gz[.]sig -> 200" \
      "mise-core: swift's signature did not come through swift-dl"
  fi

  # Obs. 11: node through the typed nodedist registry, its SHASUMS256.txt and
  # signature too, and nothing through a generic mirror.
  mc_env node; heavy_mark mc-node
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MC_ENV[@]}" "${mise[@]}" install "node@$MC_NODE" \
    || { cat "$out" >&2; heavy_fail "mise-core: node did not install"; }
  heavy_wire_re_after mc-node "GET /proxy/node/nodedist/v$MC_NODE/node-v$MC_NODE-linux-x64[.]tar[.](gz|xz) -> 200" \
    "mise-core: the node archive did not come through the nodedist registry"
  heavy_wire_re_after mc-node "GET /proxy/node/nodedist/v$MC_NODE/SHASUMS256[.]txt -> 200" \
    "mise-core: node's SHASUMS256.txt did not come through the nodedist registry"
  [[ "$(heavy_wire_count_after mc-node '/generic/')" == 0 ]] \
    || heavy_fail "mise-core: node went through a generic mirror, not the typed nodedist route"

  # Obs. 10: rust through the generated [env] — rustup-init, the channel and
  # its components from the rustup registry, nothing from static.rust-lang.org.
  mc_env rust; heavy_mark mc-rust; refused="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MC_ENV[@]}" "${mise[@]}" install "rust@$MC_RUST" \
    || { cat "$out" >&2; heavy_fail "mise-core: rust did not install through the generated [env]"; }
  heavy_wire_re_after mc-rust "GET /proxy/rust/rustup/rustup/dist/x86_64-unknown-linux-gnu/rustup-init -> 200" \
    "mise-core: mise did not fetch rustup-init from RUSTUP_UPDATE_ROOT"
  heavy_wire_re_after mc-rust "GET /proxy/rust/rustup/dist/channel-rust-$MC_RUST[.]toml -> 200" \
    "mise-core: rustup did not read its channel through the rustup registry"
  heavy_wire_re_after mc-rust "GET /proxy/rust/rustup/dist/[0-9-]+/rustc-$MC_RUST-x86_64-unknown-linux-gnu[.]tar[.](xz|gz) -> 200" \
    "mise-core: rustc did not come through the rustup registry"
  local since
  since="$(mc_refused_since "$refused")"
  if grep -q 'rust-lang[.]org\|rustup[.]rs' <<<"$since"; then
    heavy_fail "mise-core: rust reached for static.rust-lang.org or sh.rustup.rs past the [env]"
  fi
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MC_ENV[@]}" "${mise[@]}" exec "rust@$MC_RUST" -- rustc --version \
    || { cat "$out" >&2; heavy_fail "mise-core: the installed rustc did not run"; }
  grep -q "^rustc $MC_RUST " "$out" || { cat "$out" >&2; heavy_fail "mise-core: the rustc that ran is not $MC_RUST"; }

  # Obs. 8: dotnet — the plan names it unsupported before the run, and the
  # run agrees: its only network attempt is off the instance, refused.
  heavy_cli "$ADMIN_TOKEN" mise plan --lock "$lockdir/mise.lock" --platform linux-x64 -o "$base/plan.json"
  grep -q "unsupported: core:dotnet: mise runs dotnet-install.sh" "$HEAVY_CLI_OUT" \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "mise-core: mise plan did not name core:dotnet unsupported"; }
  grep -q "note: zig: community mirrors are tried before ziglang.org" "$HEAVY_CLI_OUT" \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "mise-core: mise plan did not carry the zig note"; }
  mc_env dotnet; heavy_mark mc-dotnet; refused="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  if cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MC_ENV[@]}" "${mise[@]}" install "dotnet@$MC_DOTNET"; then
    cat "$out" >&2
    heavy_fail "mise-core: dotnet installed inside the closed world — the refusal is stale"
  fi
  since="$(mc_refused_since "$refused")"
  grep -qE '^(dot[.]net|builds[.]dotnet[.]microsoft[.]com)' <<<"$since" || {
    cat "$out" >&2
    heavy_fail "mise-core: dotnet's failure was not the refused install script the plan predicted"
  }
  [[ "$(heavy_wire_count_after mc-dotnet 'dotnet-install')" == 0 ]] \
    || heavy_fail "mise-core: dotnet-install reached the instance — a rule covers it now, and the refusal is stale"
  heavy_log "mise-core: dotnet refused as planned, off the instance: $(sort -u <<<"$since" | tr '\n' ' ')"

  heavy_log "CLOSED-WORLD-MISE-CORE-OK (zig, deno, erlang, elixir$([[ "${HEAVY_CW_SKIP_SWIFT:-0}" == 1 ]] || echo ', swift'), node, rust through the generated config; dotnet refused as planned)"
}

# ── §10e. mise vendor hosts (RFC 0047 §6.P cases 3, 4, 6) ───────────────────
#
# The generic presets of RFC 0047 phase 2, driven by mise with the block
# `registry suggest --mise` writes from a lock: kubectl (aqua `http`) through
# `k8s-dl`, ant (a vfox plugin mise embeds) through `apache-archive`, and
# consul refused by a `hashicorp-releases` registry this config narrows to
# `terraform/**`. The registries carry the presets' names, as in `mise-core`.

phase_mise-http() {
  heavy_runner_for mise "$CW_MISE"
  local mise=("${HEAVY_RUNNER[@]}" mise)
  local out base="$HEAVY_WORK/mise-http"
  out="$(cw_out mise-http)"
  local lockdir="$base/lock" conf="$base/config"
  mkdir -p "$lockdir" "$conf"

  cat >"$lockdir/mise.lock" <<EOF
[[tools.kubectl]]
version = "$MH_KUBECTL"
backend = "aqua:kubernetes/kubernetes/kubectl"
[tools.kubectl."platforms.linux-x64"]
url = "https://dl.k8s.io/v$MH_KUBECTL/bin/linux/amd64/kubectl"

[[tools.ant]]
version = "$MH_ANT"
backend = "vfox:jdx/vfox-ant"
[tools.ant."platforms.linux-x64"]
url = "https://archive.apache.org/dist/ant/binaries/apache-ant-$MH_ANT-bin.tar.gz"

[[tools.consul]]
version = "$MH_CONSUL"
backend = "aqua:hashicorp/consul"
[tools.consul."platforms.linux-x64"]
url = "https://releases.hashicorp.com/consul/$MH_CONSUL/consul_${MH_CONSUL}_linux_amd64.zip"
EOF

  heavy_cli "$ADMIN_TOKEN" registry suggest --dir "$lockdir" --include-existing --mise --json
  [[ "$HEAVY_CLI_CODE" == 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "mise-http: registry suggest failed"; }
  python3 -c 'import json, sys
d = json.load(open(sys.argv[1]))
open(sys.argv[2], "w").write(d["mise_toml"])' "$HEAVY_CLI_OUT" "$base/generated.toml" \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "mise-http: registry suggest --json did not carry a mise block"; }
  local reg
  for reg in k8s-dl apache-archive hashicorp-releases; do
    grep -q "/proxy/$reg/generic/" "$base/generated.toml" \
      || { cat "$base/generated.toml" >&2; heavy_fail "mise-http: the generated block has no rule for the $reg preset"; }
  done

  # The versions host first, as in `mise-core`; signature checks off, as the
  # air-gap runbook asks: they reach Sigstore, which a closed world cannot.
  local mv_rule
  mv_rule="$(printf '"regex:^https://mise-versions\\\\.jdx\\\\.dev/(.+)" = "%s/$1"' \
    "$HEAVY_TAP_BASE/proxy/$MV_REG/mise-versions")"
  {
    printf '[settings]\ngithub_attestations = false\n'
    printf '[settings.aqua]\ncosign = false\nslsa = false\nminisign = false\ngithub_attestations = false\n\n'
    MH_RULE="$mv_rule" awk '{ print } $0 == "[settings.url_replacements]" { print ENVIRON["MH_RULE"] }' \
      "$base/generated.toml"
  } >"$conf/config.toml"

  # mh_env <arm> — a mise of its own per arm, as `mc_env` in `mise-core`.
  mh_env() {
    MH_ENV=(MISE_DATA_DIR="$base/$1/data" MISE_CACHE_DIR="$base/$1/cache"
            MISE_STATE_DIR="$base/$1/state" MISE_CONFIG_DIR="$conf" MISE_YES=1
            MISE_TRUSTED_CONFIG_PATHS="$base")
  }
  local refused since

  # Case 3: kubectl, the aqua `http` package a lock-less `registry suggest`
  # calls GitHub — the binary through k8s-dl, and nothing to dl.k8s.io.
  mh_env kubectl; heavy_mark mh-kubectl; refused="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MH_ENV[@]}" "${mise[@]}" install "kubectl@$MH_KUBECTL" \
    || { cat "$out" >&2; heavy_fail "mise-http: kubectl did not install through k8s-dl"; }
  heavy_wire_re_after mh-kubectl "GET /proxy/k8s-dl/generic/v$MH_KUBECTL/bin/linux/amd64/kubectl -> 200" \
    "mise-http: the kubectl binary did not come through k8s-dl"
  since="$(tail -n +"$((refused + 1))" "$CLOSED_PROXY_REFUSED")"
  if grep -q '^dl[.]k8s[.]io' <<<"$since"; then
    heavy_fail "mise-http: kubectl reached for dl.k8s.io past the rule"
  fi
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MH_ENV[@]}" "${mise[@]}" exec "kubectl@$MH_KUBECTL" -- kubectl version --client \
    || { cat "$out" >&2; heavy_fail "mise-http: the installed kubectl did not run"; }
  grep -q "Client Version: v$MH_KUBECTL" "$out" \
    || { cat "$out" >&2; heavy_fail "mise-http: the kubectl that ran is not $MH_KUBECTL"; }

  # Case 4: ant, a vfox plugin built into mise — the archive through
  # apache-archive, and no clone of the plugin: a clone would CONNECT
  # github.com, which the closed proxy logs.
  mh_env ant; heavy_mark mh-ant; refused="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MH_ENV[@]}" "${mise[@]}" install "ant@$MH_ANT" \
    || { cat "$out" >&2; heavy_fail "mise-http: ant did not install through apache-archive"; }
  heavy_wire_re_after mh-ant "GET /proxy/apache-archive/generic/ant/binaries/apache-ant-$MH_ANT-bin[.]tar[.]gz -> 200" \
    "mise-http: the ant archive did not come through apache-archive"
  since="$(tail -n +"$((refused + 1))" "$CLOSED_PROXY_REFUSED")"
  if grep -qE '^(github[.]com|archive[.]apache[.]org)' <<<"$since"; then
    heavy_fail "mise-http: ant reached for $(grep -E '^(github[.]com|archive[.]apache[.]org)' <<<"$since" | sort -u | tr '\n' ' ')— the plugin was cloned, or a download went past the rule"
  fi

  # Case 6: consul through a hashicorp-releases registry narrowed to
  # terraform — a 403 the client reports, decided by the allowlist, which
  # runs before any upstream request (`path_proxy.rs`,
  # `disallowed_path_is_denied_before_any_upstream_request`).
  mh_env consul; heavy_mark mh-consul
  if cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MH_ENV[@]}" "${mise[@]}" install "consul@$MH_CONSUL"; then
    cat "$out" >&2
    heavy_fail "mise-http: consul installed through a registry that admits terraform only"
  fi
  heavy_wire_re_after mh-consul "GET /proxy/hashicorp-releases/generic/consul/$MH_CONSUL/[^ ]* -> 403" \
    "mise-http: the consul download was not refused 403 by hashicorp-releases"
  [[ "$(heavy_wire_count_after mh-consul "/proxy/hashicorp-releases/generic/consul/[^ ]* -> 200")" == 0 ]] \
    || heavy_fail "mise-http: a consul path was served by the narrowed registry"
  grep -q '403' "$out" || { cat "$out" >&2; heavy_fail "mise-http: mise did not report the 403"; }
  local body
  body="$(curl -sS "$HEAVY_BASE/proxy/hashicorp-releases/generic/consul/$MH_CONSUL/consul_${MH_CONSUL}_linux_amd64.zip")"
  grep -q "not in this registry's path_allow allowlist" <<<"$body" \
    || heavy_fail "mise-http: the 403 is not the allowlist's: $body"

  heavy_log "CLOSED-WORLD-MISE-HTTP-OK (kubectl through k8s-dl, ant through apache-archive with no clone, consul refused 403 by the allowlist)"
}

# ── §10f. mise conda channels and `dotnet:` (RFC 0047 §6.P 1, 2, 5, 8) ──────
#
# The block is the one `batlehub-cli setup apply --only mise --only nuget`
# writes, not a hand-written one: each conda registry's rule derived from its
# channel, `dotnet.registry_url`, and the NuGet.config `dotnet tool install`
# reads. Case 8 is `mise plan` on a lock, no install.

phase_mise-backends() {
  heavy_runner_for mise "$CW_MISE"
  local mise HEAVY_RUNNER_MISE=("${HEAVY_RUNNER[@]}")
  heavy_runner_for dotnet "dotnet@$DOTNET_VERSION"
  local out base="$HEAVY_WORK/mise-backends"
  out="$(cw_out mise-backends)"
  local home="$base/home" tools="$base/tools"
  mkdir -p "$home" "$tools"
  heavy_cli "$ADMIN_TOKEN" --version   # sets HEAVY_CLI, building it if needed
  # `setup` finds a client by its binary on PATH. dotnet with invariant
  # globalization: a runner may have no libicu, and a tool install needs none.
  local dotnet_bin
  dotnet_bin="$("${HEAVY_RUNNER[@]}" bash -c 'command -v dotnet')" \
    || heavy_fail "mise-backends: no dotnet binary"
  printf '#!/bin/sh\nDOTNET_SYSTEM_GLOBALIZATION_INVARIANT=1 DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 exec %q "$@"\n' \
    "$dotnet_bin" >"$tools/dotnet"
  # By absolute path: with $tools first on PATH, a bare `mise` would be this
  # wrapper calling itself.
  local mise_bin
  mise_bin="$("${HEAVY_RUNNER_MISE[@]}" bash -c 'command -v mise')" || heavy_fail "mise-backends: no mise binary"
  printf '#!/bin/sh\nexec %q "$@"\n' "$mise_bin" >"$tools/mise"
  chmod +x "$tools/dotnet" "$tools/mise"
  mise=("$tools/mise")
  local menv=(HOME="$home" XDG_CONFIG_HOME="$home/.config" PATH="$tools:$PATH")

  # The kinds the mise block would find two of here, picked.
  local code=0
  env "${menv[@]}" "$HEAVY_CLI" --server "$HEAVY_TAP_BASE" setup apply --yes \
    --only mise --only nuget \
    --pick "mise-versions=$MV_REG" --pick "nodedist=$NODEDIST_REG" \
    --pick "npm=$NPM_REG" --pick "github=$GITHUB_REG" \
    >"$base/setup.out" 2>&1 </dev/null || code=$?
  [[ "$code" == 0 ]] || { cat "$base/setup.out" >&2; heavy_fail "mise-backends: setup apply exited $code"; }
  local conf="$home/.config/mise/conf.d/batlehub.toml" nugetconf="$home/.nuget/NuGet/NuGet.Config"
  [[ -f "$conf" ]] || { cat "$base/setup.out" >&2; heavy_fail "mise-backends: setup wrote no mise file"; }
  local want
  for want in "conda-forge/(.+)\" = \"$HEAVY_TAP_BASE/proxy/$CONDA_REG/\$1\"" \
              "bioconda/(.+)\" = \"$HEAVY_TAP_BASE/proxy/$CONDA_BIO_REG/\$1\"" \
              "registry_url = \"$HEAVY_TAP_BASE/proxy/$NUGET_REG/nuget/v3/index.json\""; do
    grep -qF "$want" "$conf" || { cat "$conf" "$base/setup.out" >&2; heavy_fail "mise-backends: the mise file lacks: $want"; }
  done
  if grep -q '"regex:[^"]*nuget' "$conf"; then
    cat "$conf" >&2; heavy_fail "mise-backends: the mise file carries a rule on nuget.org"
  fi
  grep -q "mise ≥ 2026.9.5 for .*$CONDA_BIO_REG" "$base/setup.out" \
    || { cat "$base/setup.out" >&2; heavy_fail "mise-backends: setup did not print the conda floor"; }
  grep -q "$NUGET_REG" "$nugetconf" || heavy_fail "mise-backends: setup wrote no NuGet.config source"
  # The block already carries the versions host (`mise-versions` is a typed
  # rule), so mise lists through it as in `mise-core`.
  grep -qF "/proxy/$MV_REG/mise-versions/" "$conf" \
    || { cat "$conf" >&2; heavy_fail "mise-backends: the mise file does not list through $MV_REG"; }

  # mb_env <arm> — mise and NuGet state of its own per arm.
  mb_env() {
    MB_ENV=("${menv[@]}" MISE_DATA_DIR="$base/$1/data" MISE_CACHE_DIR="$base/$1/cache"
            MISE_STATE_DIR="$base/$1/state" MISE_YES=1 MISE_TRUSTED_CONFIG_PATHS="$base"
            NUGET_PACKAGES="$base/$1/nuget-packages" NUGET_HTTP_CACHE_PATH="$base/$1/nuget-http")
  }
  local refused since

  # Case 1: a conda-forge tool — repodata and package under $CONDA_REG, and
  # nothing to conda.anaconda.org.
  mb_env jq; heavy_mark mb-conda; refused="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MB_ENV[@]}" "${mise[@]}" install "conda:jq@$MB_CONDA_JQ" \
    || { cat "$out" >&2; heavy_fail "mise-backends: conda:jq did not install through $CONDA_REG"; }
  heavy_wire_re_after mb-conda "GET /proxy/$CONDA_REG/(linux-64|noarch)/repodata[^ ]* -> 200" \
    "mise-backends: conda-forge's repodata did not come through $CONDA_REG"
  heavy_wire_re_after mb-conda "GET /proxy/$CONDA_REG/linux-64/jq-$MB_CONDA_JQ-[^ ]* -> 200" \
    "mise-backends: the jq package did not come through $CONDA_REG"
  since="$(tail -n +"$((refused + 1))" "$CLOSED_PROXY_REFUSED")"
  if grep -q '^conda[.]anaconda[.]org' <<<"$since"; then
    heavy_fail "mise-backends: conda:jq reached for conda.anaconda.org past the rule"
  fi
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MB_ENV[@]}" "${mise[@]}" exec "conda:jq@$MB_CONDA_JQ" -- jq --version \
    || { cat "$out" >&2; heavy_fail "mise-backends: the installed jq did not run"; }
  grep -q "jq-$MB_CONDA_JQ" "$out" || { cat "$out" >&2; heavy_fail "mise-backends: the jq that ran is not $MB_CONDA_JQ"; }

  # Case 2: a bioconda tool — its reads land on $CONDA_BIO_REG and none on
  # $CONDA_REG: each registry answers only the channel it fronts (T1).
  mb_env bio; heavy_mark mb-bio; refused="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  mkdir -p "$base/bio"
  printf '[tools]\n"conda:mosdepth" = { version = "%s", channel = "bioconda" }\n' "$MB_BIO_MOSDEPTH" \
    >"$base/bio/mise.toml"
  cw_step "$out" "$base/bio" "${DENY[@]}" "${MB_ENV[@]}" "${mise[@]}" install \
    || { cat "$out" >&2; heavy_fail "mise-backends: conda:mosdepth did not install through $CONDA_BIO_REG"; }
  heavy_wire_re_after mb-bio "GET /proxy/$CONDA_BIO_REG/[^ ]*mosdepth-$MB_BIO_MOSDEPTH-[^ ]* -> 200" \
    "mise-backends: the mosdepth package did not come through $CONDA_BIO_REG"
  [[ "$(heavy_wire_count_after mb-bio "/proxy/$CONDA_REG/")" == 0 ]] \
    || heavy_fail "mise-backends: a bioconda read landed on the conda-forge registry"
  since="$(tail -n +"$((refused + 1))" "$CLOSED_PROXY_REFUSED")"
  if grep -q '^conda[.]anaconda[.]org' <<<"$since"; then
    heavy_fail "mise-backends: conda:mosdepth reached for conda.anaconda.org past the rule"
  fi

  # Case 5: a `dotnet:` tool — mise lists through `dotnet.registry_url`, and
  # `dotnet tool install` fetches the package through the NuGet.config setup
  # wrote; nothing reaches nuget.org.
  mb_env dotnet; heavy_mark mb-dotnet; refused="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MB_ENV[@]}" "${mise[@]}" ls-remote "dotnet:$MB_DOTNET_TOOL" \
    || { cat "$out" >&2; heavy_fail "mise-backends: mise could not list dotnet:$MB_DOTNET_TOOL"; }
  heavy_wire_re_after mb-dotnet "GET /proxy/$NUGET_REG/nuget/v3/query[?][^ ]*q=$MB_DOTNET_TOOL[^ ]* -> 200" \
    "mise-backends: mise did not list dotnet:$MB_DOTNET_TOOL through $NUGET_REG"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MB_ENV[@]}" "${mise[@]}" install "dotnet:$MB_DOTNET_TOOL@$MB_DOTNET_TOOL_VERSION" \
    || { cat "$out" >&2; heavy_fail "mise-backends: dotnet:$MB_DOTNET_TOOL did not install through $NUGET_REG"; }
  heavy_wire_re_after mb-dotnet "GET /proxy/$NUGET_REG/[^ ]*$MB_DOTNET_TOOL[.]$MB_DOTNET_TOOL_VERSION[.]nupkg -> 200" \
    "mise-backends: the $MB_DOTNET_TOOL package did not come through $NUGET_REG"
  since="$(tail -n +"$((refused + 1))" "$CLOSED_PROXY_REFUSED")"
  if grep -q 'nuget[.]org' <<<"$since"; then
    heavy_fail "mise-backends: dotnet:$MB_DOTNET_TOOL reached for nuget.org past the settings"
  fi

  # Case 5, negative arm (T7): the version blocked, a cold install fails and
  # the package is not served.
  heavy_block "$NUGET_REG" "$MB_DOTNET_TOOL" "$MB_DOTNET_TOOL_VERSION"
  mb_env dotnet-blocked; heavy_mark mb-dotnet-blocked
  if cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${MB_ENV[@]}" "${mise[@]}" install "dotnet:$MB_DOTNET_TOOL@$MB_DOTNET_TOOL_VERSION"; then
    cat "$out" >&2
    heavy_fail "mise-backends: the blocked dotnet:$MB_DOTNET_TOOL@$MB_DOTNET_TOOL_VERSION installed"
  fi
  [[ "$(heavy_wire_count_after mb-dotnet-blocked "$MB_DOTNET_TOOL[.]$MB_DOTNET_TOOL_VERSION[.]nupkg -> 200")" == 0 ]] \
    || heavy_fail "mise-backends: the blocked package was served"

  # Case 8: the plan — asdf unsupported with the git reason, the embedded vfox
  # plugin planned with its archive URL rather than called unsupported.
  local lockdir="$base/lock"
  mkdir -p "$lockdir"
  printf '%s\n' '[[tools.postgres]]' 'version = "17.2"' 'backend = "asdf:mise-plugins/mise-postgres"' '' \
    '[[tools.ant]]' "version = \"$MH_ANT\"" 'backend = "vfox:jdx/vfox-ant"' \
    '[tools.ant."platforms.linux-x64"]' \
    "url = \"https://archive.apache.org/dist/ant/binaries/apache-ant-$MH_ANT-bin.tar.gz\"" \
    >"$lockdir/mise.lock"
  heavy_cli "$ADMIN_TOKEN" mise plan --lock "$lockdir/mise.lock" --platform linux-x64 -o "$base/plan.json"
  [[ "$HEAVY_CLI_CODE" == 0 ]] || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "mise-backends: mise plan exited $HEAVY_CLI_CODE"; }
  grep -q "unsupported: asdf:mise-plugins/mise-postgres: a git-fetched plugin backend" "$HEAVY_CLI_OUT" \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "mise-backends: mise plan did not name asdf unsupported"; }
  if grep -q "unsupported: vfox" "$HEAVY_CLI_OUT"; then
    cat "$HEAVY_CLI_OUT" >&2; heavy_fail "mise-backends: mise plan called the embedded vfox plugin unsupported"
  fi
  python3 -c 'import json, sys
p = json.load(open(sys.argv[1]))
ant = [e for e in p["entries"] if e["tool"] == "ant"]
assert ant and ant[0]["url"].startswith("https://archive.apache.org/dist/ant/"), ant
assert not [e for e in p["entries"] if e["tool"] == "postgres"]' "$base/plan.json" \
    || { cat "$base/plan.json" >&2; heavy_fail "mise-backends: the plan did not carry ant's archive URL"; }

  heavy_log "CLOSED-WORLD-MISE-BACKENDS-OK (conda-forge and bioconda each through their own registry; dotnet: listed and installed through nuget, refused once blocked; asdf unsupported, ant planned)"
}

# ── §10g. mise bootstrap rule and declared clients (RFC 0053 §6.P) ──────────
#
# A workspace platform's bootstrap rule lives in mise's *system* config, the
# lowest precedence: it is the only table before `setup apply`, and `setup`'s
# own file replaces it whole afterwards. The same variable set as
# MISE_URL_REPLACEMENTS shadows every rule `setup` writes, and `setup` says
# so. Then `setup apply` run before `mise install` configures npm because the
# project's mise.toml declares node, and only then.

phase_mise-bootstrap() {
  heavy_runner_for mise "$CW_MISE"
  local out base="$HEAVY_WORK/mise-bootstrap"
  out="$(cw_out mise-bootstrap)"
  local tools="$base/tools" sys="$base/etc-mise"
  mkdir -p "$tools" "$sys/conf.d"
  heavy_cli "$ADMIN_TOKEN" --version   # sets HEAVY_CLI, building it if needed
  local mise_bin
  mise_bin="$("${HEAVY_RUNNER[@]}" bash -c 'command -v mise')" || heavy_fail "mise-bootstrap: no mise binary"
  printf '#!/bin/sh\nexec %q "$@"\n' "$mise_bin" >"$tools/mise"
  chmod +x "$tools/mise"
  # A PATH with mise and the system tools only: whether npm is on it decides
  # what observation 4 can assert.
  local path="$tools:/usr/bin:/bin" npm_on_path=0
  PATH="$path" command -v npm >/dev/null 2>&1 && npm_on_path=1
  local rule="{\"https://mise-versions.jdx.dev/\": \"$HEAVY_TAP_BASE/proxy/$MV_REG/mise-versions/\"}"
  cat >"$sys/conf.d/00-bootstrap.toml" <<EOF
[settings.url_replacements]
"https://mise-versions.jdx.dev/" = "$HEAVY_TAP_BASE/proxy/$MV_REG/mise-versions/"
EOF
  local picks=(--pick "mise-versions=$MV_REG" --pick "nodedist=$NODEDIST_REG" --pick "npm=$NPM_REG"
    --pick "github=$GITHUB_REG")

  # mb_home <arm> — a fresh HOME and mise state per arm. Attestations are RFC
  # 0052's subject, off here so a fork without a token runs the phase too.
  mb_home() {
    local h="$base/$1/home"
    mkdir -p "$h"
    MB_ENV=(HOME="$h" XDG_CONFIG_HOME="$h/.config" PATH="$path"
            MISE_SYSTEM_CONFIG_DIR="$sys" MISE_DATA_DIR="$base/$1/data"
            MISE_CACHE_DIR="$base/$1/cache" MISE_STATE_DIR="$base/$1/state"
            MISE_YES=1 MISE_TRUSTED_CONFIG_PATHS="$base" MISE_GITHUB_ATTESTATIONS=false)
    MB_HOME="$h"
  }
  # setup_in <dir> <args…> — `setup apply` from <dir>, its exit in MB_CODE.
  setup_in() {
    local dir="$1"; shift
    MB_CODE=0
    (cd "$dir" && env "${MB_ENV[@]}" "$HEAVY_CLI" --server "$HEAVY_TAP_BASE" setup apply --yes "$@") \
      >"$base/setup.out" 2>&1 </dev/null || MB_CODE=$?
  }

  # 1. Before setup apply, the bootstrap rule alone lists node's versions.
  mb_home boot; heavy_mark mb-boot
  cw_step "$out" "$base" "${DENY[@]}" "${MB_ENV[@]}" "$tools/mise" ls-remote node \
    || { cat "$out" >&2; heavy_fail "mise-bootstrap: mise ls-remote node failed with the bootstrap rule alone"; }
  heavy_wire_re_after mb-boot "GET /proxy/$MV_REG/mise-versions/[^ ]* -> 200" \
    "mise-bootstrap: the version list did not come through $MV_REG via /etc/mise/conf.d"

  # 2. After setup apply, setup's table replaced the bootstrap one: a github
  # tool resolves through the github registry, which the bootstrap rule
  # does not cover.
  setup_in "$base" --only mise "${picks[@]}"
  [[ "$MB_CODE" == 0 || "$MB_CODE" == 6 ]] || { cat "$base/setup.out" >&2; heavy_fail "mise-bootstrap: setup apply exited $MB_CODE"; }
  [[ -f "$MB_HOME/.config/mise/conf.d/batlehub.toml" ]] \
    || { cat "$base/setup.out" >&2; heavy_fail "mise-bootstrap: setup wrote no mise file beside the system bootstrap"; }
  heavy_mark mb-after
  cw_step "$out" "$base" "${DENY[@]}" "${MB_ENV[@]}" "$tools/mise" exec "github:junegunn/fzf@$MB_FZF" -- fzf --version \
    || { cat "$out" >&2; heavy_fail "mise-bootstrap: fzf did not install with setup's table in place"; }
  # By its browser URL or, as the github backend fetches it, by asset id.
  heavy_wire_re_after mb-after "GET /proxy/$GITHUB_REG/junegunn/fzf/releases/(download|assets)/[^ ]* -> 200" \
    "mise-bootstrap: the fzf archive did not come through $GITHUB_REG"

  # 3. Refusal: the same rule as MISE_URL_REPLACEMENTS shadows setup's file.
  mb_home refuse
  MB_ENV+=(MISE_URL_REPLACEMENTS="$rule")
  setup_in "$base" --only mise "${picks[@]}"
  [[ "$MB_CODE" == 6 ]] || { cat "$base/setup.out" >&2; heavy_fail "mise-bootstrap: setup apply exited $MB_CODE under MISE_URL_REPLACEMENTS, not 6"; }
  grep -q 'MISE_URL_REPLACEMENTS points at this server but overrides .*move its rules to /etc/mise/conf.d/' "$base/setup.out" \
    || { cat "$base/setup.out" >&2; heavy_fail "mise-bootstrap: the conflict line does not name the fix"; }
  [[ ! -e "$MB_HOME/.config/mise/conf.d/batlehub.toml" ]] \
    || heavy_fail "mise-bootstrap: setup wrote a mise file the variable shadows"

  # 4. Declared before installed: node and npm:cowsay in the project's
  # mise.toml, npm configured by the same apply, then installed through it.
  local proj="$base/declared"
  mkdir -p "$proj"
  printf '[tools]\nnode = "%s"\n"npm:cowsay" = "%s"\n' "$MB_NODE" "$MB_COWSAY" >"$proj/mise.toml"
  mb_home declared
  setup_in "$proj" --only mise --only npm "${picks[@]}"
  [[ "$MB_CODE" == 0 || "$MB_CODE" == 6 ]] || { cat "$base/setup.out" >&2; heavy_fail "mise-bootstrap: setup apply exited $MB_CODE in the project"; }
  grep -q "$NPM_REG" "$MB_HOME/.npmrc" 2>/dev/null \
    || { cat "$base/setup.out" >&2; heavy_fail "mise-bootstrap: no ~/.npmrc for the npm the project's mise.toml declares"; }
  if [[ "$npm_on_path" == 0 ]]; then
    grep -q '(mise: node, npm:cowsay)' "$base/setup.out" \
      || { cat "$base/setup.out" >&2; heavy_fail "mise-bootstrap: the npm line does not say it came from mise config"; }
  fi
  heavy_mark mb-declared
  cw_step "$out" "$proj" "${DENY[@]}" "${MB_ENV[@]}" "$tools/mise" install \
    || { cat "$out" >&2; heavy_fail "mise-bootstrap: mise install failed in the project"; }
  heavy_wire_re_after mb-declared "GET /proxy/$NPM_REG/cowsay[^ ]* -> 200" \
    "mise-bootstrap: npm:cowsay did not resolve through $NPM_REG"

  # 5. Not declared, not written (only meaningful without npm on PATH).
  if [[ "$npm_on_path" == 0 ]]; then
    local bare="$base/bare"
    mkdir -p "$bare"
    printf '[tools]\n"github:junegunn/fzf" = "%s"\n' "$MB_FZF" >"$bare/mise.toml"
    mb_home bare
    setup_in "$bare" --only npm "${picks[@]}"
    [[ ! -e "$MB_HOME/.npmrc" ]] || { cat "$base/setup.out" >&2; heavy_fail "mise-bootstrap: ~/.npmrc written with no npm declared nor installed"; }
  fi

  heavy_log "CLOSED-WORLD-MISE-BOOTSTRAP-OK (bootstrap in /etc/mise, replaced by setup's table, the variable refused, npm configured from mise.toml)"
}

# ── §11. nvm ─────────────────────────────────────────────────────────────────
#
# `nodedist`, and the strongest shape the claim takes outside Rust: what comes
# through the proxy is the *runtime*, so the program below is executed by a
# Node this instance served rather than by the runner's. `tests/heavy/nvm.sh`
# owns the enforcement half (a blocked release is absent from `index.tab` and
# nvm stops on its own not-found); what is added here is that the install
# completes with nothing else reachable.
#
# nvm is a shell function, not a binary, so it is sourced into a fresh bash
# with `$NVM_DIR` inside the run — never the developer's own.

phase_nvm() {
  local out dir="$HEAVY_WORK/nvm" nvm_src nvm_sh mirror node_bin
  out="$(cw_out nvm)"
  mirror="$HEAVY_TAP_BASE/proxy/$NODEDIST_REG/nodedist"
  nvm_src="$(heavy_cached_dir "nvm-$NVM_VERSION" \
    "https://github.com/nvm-sh/nvm/archive/refs/tags/v$NVM_VERSION.tar.gz")"
  nvm_sh="$nvm_src/nvm-$NVM_VERSION/nvm.sh"
  [[ -f "$nvm_sh" ]] || heavy_fail "nvm: nvm.sh not found under $nvm_src"
  mkdir -p "$dir/home"
  cat >"$dir/app.js" <<'EOF'
// `process.version` rather than a computed value: the claim of this phase is
// *which* Node ran, and that is the one thing only the installed runtime knows.
console.log("CLOSED-WORLD-RAN", process.version);
EOF

  heavy_mark nvm
  heavy_log "nvm install $NODE_DIST_VERSION — the runtime itself through the proxy, with egress denied"
  "${DENY[@]}" NVM_DIR="$dir/home" NVM_NODEJS_ORG_MIRROR="$mirror" \
    bash -c '
      set -o pipefail
      export NVM_DIR NVM_NODEJS_ORG_MIRROR
      # shellcheck disable=SC1090
      source "$1"
      [[ "$(type -t nvm)" == "function" ]] || { echo "nvm.sh did not define nvm" >&2; exit 97; }
      nvm install "$2"
    ' _ "$nvm_sh" "$NODE_DIST_VERSION" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "nvm: the install failed inside the closed world"; }

  heavy_wire_after nvm "GET /proxy/$NODEDIST_REG/nodedist/index.tab -> 200" \
    "nvm did not read the release index through the proxy"
  # `.tar.xz` when the runner has xz on PATH (nvm_supports_xz), `.tar.gz`
  # otherwise — the same either-or `tests/heavy/nvm.sh` asserts, and the reason
  # this is a regex rather than two fixed strings.
  heavy_wire_re_after nvm \
    "GET /proxy/$NODEDIST_REG/nodedist/v$NODE_DIST_VERSION/node-v$NODE_DIST_VERSION-linux-x64[.]tar[.](xz|gz) -> 200" \
    "the Node tarball did not come through the proxy"
  heavy_wire_after nvm "GET /proxy/$NODEDIST_REG/nodedist/v$NODE_DIST_VERSION/SHASUMS256.txt -> 200" \
    "nvm did not read the checksum file through the proxy — the install was not verified"
  grep -qi "checksums matched" "$out" || {
    cat "$out" >&2
    heavy_fail "nvm: did not report a matching checksum — SHASUMS256.txt did not come through byte-exact (RFC 0010 §7)"
  }

  node_bin="$dir/home/versions/node/v$NODE_DIST_VERSION/bin/node"
  [[ -x "$node_bin" ]] || heavy_fail "nvm: no node at $node_bin after the install"
  cw_step "$out" "$dir" "${DENY[@]}" "$node_bin" app.js \
    || { cat "$out" >&2; heavy_fail "nvm: the installed runtime did not run"; }
  cw_ran nvm "$out" "v$NODE_DIST_VERSION"
  heavy_log "CLOSED-WORLD-NVM-OK (the runtime came from the instance: $(grep CLOSED-WORLD-RAN "$out" | head -1))"
}

# ── §12. SDKMAN ──────────────────────────────────────────────────────────────
#
# Same shape as nvm, one layer further: a JDK, fetched through the *broker*
# route, which is the part of this protocol where the server follows a 302 to
# whichever CDN the vendor named — so the client never learns the CDN's name
# and a closed world cannot stop it.
#
# The version installed is not pinned: it is read from the instance's own
# `candidates/default/java`, so this phase asks for whatever SDKMAN would have
# given a developer that day rather than a string that ages into a 404.
# `sdk` is a shell function; `$SDKMAN_DIR` is assembled by hand exactly as
# `tests/heavy/sdkman.sh` does, because the installer is a `curl | bash` this
# suite will not run.

phase_sdkman() {
  local out dir="$HEAVY_WORK/sdkman/home" api broker cli_root cli_src probe java_bin
  out="$(cw_out sdkman)"
  api="$HEAVY_TAP_BASE/proxy/$SDKMAN_REG/sdkman"
  broker="$api/broker"
  cli_src="$(heavy_cached_dir "sdkman-cli-$SDKMAN_CLI_VERSION" \
    "https://github.com/sdkman/sdkman-cli/releases/download/$SDKMAN_CLI_VERSION/sdkman-cli-$SDKMAN_CLI_VERSION.zip" zip)"
  cli_root="$cli_src/sdkman-$SDKMAN_CLI_VERSION"
  [[ -f "$cli_root/bin/sdkman-init.sh" ]] || heavy_fail "sdkman: no sdkman-init.sh under $cli_src"

  heavy_mark sdkman
  # Every curl below reaches 127.0.0.1, which `NO_PROXY` exempts — so the
  # bootstrap runs under the same denial as the install and there is no window
  # in this phase where the client could have reached anything else.
  mkdir -p "$dir"/{bin,src,contrib,var,tmp,etc,ext,candidates}
  cp -R "$cli_root/bin/." "$dir/bin/"
  cp -R "$cli_root/src/." "$dir/src/"
  cp -R "$cli_root/contrib/." "$dir/contrib/"
  echo "linuxx64" > "$dir/var/platform"
  touch "$dir/var/delay_upgrade"
  "${DENY[@]}" curl -fsS "$api/candidates/all" > "$dir/var/candidates" \
    || heavy_fail "sdkman: could not read candidates/all through the proxy"
  [[ -s "$dir/var/candidates" ]] || heavy_fail "sdkman: candidates/all answered an empty body"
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

  probe="${HEAVY_CW_SDKMAN_JAVA:-}"
  if [[ -z "$probe" ]]; then
    probe="$("${DENY[@]}" curl -fsS "$api/candidates/default/java" || true)"
  fi
  [[ -n "$probe" ]] || heavy_fail "sdkman: the instance named no default java version"
  heavy_log "sdk install java $probe (the JDK comes from the instance), with egress denied"

  "${DENY[@]}" SDKMAN_DIR="$dir" SDKMAN_CANDIDATES_API="$api" SDKMAN_BROKER_API="$broker" \
    bash -c '
      set -o pipefail
      export SDKMAN_DIR SDKMAN_CANDIDATES_API SDKMAN_BROKER_API
      # shellcheck disable=SC1090
      source "$SDKMAN_DIR/bin/sdkman-init.sh"
      [[ "$(type -t sdk)" == "function" ]] || { echo "sdkman-init.sh did not define sdk" >&2; exit 97; }
      sdk install java "$1"
    ' _ "$probe" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "sdkman: the install failed inside the closed world"; }

  heavy_wire_after sdkman "GET /proxy/$SDKMAN_REG/sdkman/candidates/all -> 200" \
    "the candidate list did not come through the proxy"
  heavy_wire_re_after sdkman \
    "GET /proxy/$SDKMAN_REG/sdkman/broker/download/java/[^ ]*/linuxx64 -> 200" \
    "the JDK did not come through the broker route — the server did not follow the vendor's 302, or the client went straight to the CDN"

  java_bin="$dir/candidates/java/$probe/bin/java"
  [[ -x "$java_bin" ]] || heavy_fail "sdkman: no java at $java_bin after the install"
  # Single-file source launch (Java 11+): the JDK this instance served both
  # compiles and runs the program, which is more than `java -version` proves.
  mkdir -p "$HEAVY_WORK/sdkman/src"
  cat >"$HEAVY_WORK/sdkman/src/Ran.java" <<'EOF'
public class Ran {
    public static void main(String[] args) {
        System.out.println("CLOSED-WORLD-RAN " + (6 * 7));
    }
}
EOF
  cw_step "$out" "$HEAVY_WORK/sdkman/src" "${DENY[@]}" "$java_bin" Ran.java \
    || { cat "$out" >&2; heavy_fail "sdkman: the installed JDK did not compile and run the program"; }
  cw_ran sdkman "$out" "42"
  heavy_log "CLOSED-WORLD-SDKMAN-OK (java $probe from the instance compiled and ran it)"
}

# ── §13. ovsx ────────────────────────────────────────────────────────────────
#
# Open VSX's own client, against the Open VSX REST API (`/api/{ns}/{ext}` and
# the `files.download` URL out of it) — not the VS Code gallery protocol, which
# §14 drives against the other extension kind. The two registry kinds share
# `require_vsx` and therefore share the gallery routes; what tells them apart
# is the upstream and the API shape a native client speaks, so each phase
# drives the client that is native to its kind.
#
# `ovsx` itself is installed *through this instance's npm registry*, which is
# not decoration: a closed world has no npmjs.org, so the only way the client
# exists at all is that the proxy served it. The one thing the extension is not
# is a program, so what is asserted at the end is that the package the instance
# served, opened, is the one that was asked for.

phase_ovsx() {
  heavy_need npm "$NODEJS"
  heavy_need node "$NODEJS"
  heavy_need unzip "unzip"
  local out dir="$HEAVY_WORK/ovsx" ns name
  out="$(cw_out ovsx)"
  ns="${OVSX_EXT%%.*}"
  name="${OVSX_EXT#*.}"
  mkdir -p "$dir"
  cat >"$dir/.npmrc" <<EOF
registry=$HEAVY_TAP_BASE/proxy/$NPM_REG/
audit=false
fund=false
update-notifier=false
EOF

  heavy_mark ovsx
  heavy_log "npm install ovsx@$OVSX_VERSION (the client comes from the instance too), with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" npm_config_cache="$HEAVY_WORK/ovsx-npm-cache" \
    npm install --no-audit --no-fund --no-save "ovsx@$OVSX_VERSION" \
    || { cat "$out" >&2; heavy_fail "ovsx: the client could not be installed from the proxied npm registry"; }
  heavy_wire_after ovsx "GET /proxy/$NPM_REG/ovsx -> 200" \
    "npm did not read ovsx's packument through the proxy"
  [[ -x "$dir/node_modules/.bin/ovsx" ]] || heavy_fail "ovsx: no ovsx binary after the install"

  heavy_log "ovsx get $OVSX_EXT through the proxy"
  # Retried, because the first hop out of this instance is open-vsx.org and it
  # is intermittently `503` — two of three consecutive requests on 2026-09-17,
  # the third a clean `200`. The instance relays that as a `502` carrying the
  # upstream's own error text, which is why the client's message names
  # `https://open-vsx.org/…` for a request it only ever made to the proxy.
  # `ovsx` 1.1.1 does not retry on its own the way `npm` does.
  heavy_retry 3 "the ovsx download" \
    cw_step "$out" "$dir" "${DENY[@]}" \
      "$dir/node_modules/.bin/ovsx" get "$OVSX_EXT" \
      --registryUrl "$HEAVY_TAP_BASE/proxy/$OVSX_REG" -o "$dir/ext.vsix" \
    || { cat "$out" >&2; heavy_fail "ovsx: the download failed inside the closed world"; }

  heavy_wire_re_after ovsx "GET /proxy/$OVSX_REG/api/${ns}/${name}[^ ]* -> 200" \
    "ovsx did not resolve the extension through this instance's Open VSX API"
  # Two requests, the second reached by following the `files.download` URL out
  # of the first: unrewritten, that URL sends the client to open-vsx.org for
  # the bytes, which in a closed world is a failure and in an open one is a
  # silent bypass of every rule on the way (RFC 0009 §12, the Terraform hole).
  heavy_wire_re_after ovsx "GET /proxy/$OVSX_REG/api/${ns}/${name}/[^ ]*/file/[^ ]* -> 200" \
    "the VSIX bytes did not come through the proxy — the files.download URL was not repointed at this instance"

  [[ -s "$dir/ext.vsix" ]] || heavy_fail "ovsx: the download wrote no file"
  head -c 2 "$dir/ext.vsix" | grep -q "PK" \
    || heavy_fail "ovsx: what came back is not a ZIP, so it is not a VSIX"
  # The identity is read out of the package the instance served, by node, so
  # the banner comes from the artifact rather than from this script. A file
  # rather than `node -e`: the quoting of a JS one-liner nested inside a
  # `bash -c` inside a heredoc is its own source of bugs.
  unzip -p "$dir/ext.vsix" extension/package.json >"$dir/package.json" 2>"$out" \
    || { cat "$out" >&2; heavy_fail "ovsx: the downloaded VSIX has no extension/package.json"; }
  cat >"$dir/identity.js" <<'JS'
const fs = require("fs");
const p = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
console.log("CLOSED-WORLD-RAN", p.publisher + "." + p.name);
JS
  cw_step "$out" "$dir" "${DENY[@]}" node identity.js package.json \
    || { cat "$out" >&2; heavy_fail "ovsx: the downloaded VSIX could not be opened"; }
  cw_ran ovsx "$out" "$OVSX_EXT"

  # Theia's client — and so Eclipse Che's — does not search and does not read
  # `api/{ns}/{ext}`: it resolves an extension through `api/v2/-/query`, paged
  # five at a time, and picks the newest version whose `engines.vscode` the
  # editor satisfies. `OVSXApiFilterImpl` is that exact code path, not a
  # re-implementation of it, so a field it reads and this server omits fails
  # here and not in a user's IDE. Its request service honours the proxy
  # variables, so `DENY` closes the world for it as it does for npm.
  #
  # Its own directory: installed beside `ovsx`, npm re-resolves ovsx's tree too
  # and reaches a Playwright postinstall that downloads Chrome. `--ignore-scripts`
  # because the client has none and a closed world should run nobody's.
  local tdir="$dir/theia"
  mkdir -p "$tdir"
  cp "$dir/.npmrc" "$tdir/.npmrc"
  heavy_log "@theia/ovsx-client@$THEIA_OVSX_VERSION resolves $OVSX_EXT through api/v2/-/query"
  cw_step "$out" "$tdir" "${DENY[@]}" npm_config_cache="$HEAVY_WORK/ovsx-npm-cache" \
    npm install --no-audit --no-fund --no-save --ignore-scripts "@theia/ovsx-client@$THEIA_OVSX_VERSION" \
    || { cat "$out" >&2; heavy_fail "ovsx: @theia/ovsx-client could not be installed from the proxied npm registry"; }
  cat >"$tdir/theia.js" <<'JS'
const { OVSXHttpClient, OVSXApiFilterImpl } = require("@theia/ovsx-client");
const { NodeRequestService } = require("@theia/request/lib/node-request-service");
const [base, extensionId] = process.argv.slice(2);
(async () => {
  const client = new OVSXHttpClient(base, new NodeRequestService());
  // The engine a current Theia advertises; an older match is still a pass,
  // and reaching it is what exercises the paging.
  const filter = new OVSXApiFilterImpl(client, "1.104.0");
  const ext = await filter.findLatestCompatibleExtension({
    extensionId, includeAllVersions: true, targetPlatform: "linux-x64",
  });
  if (!ext) throw new Error("no compatible version of " + extensionId);
  // Unrewritten, the IDE would fetch the VSIX from open-vsx.org.
  if (!ext.files.download.startsWith(base)) throw new Error("files.download leaves the proxy: " + ext.files.download);
  console.log("CLOSED-WORLD-RAN", ext.namespace + "." + ext.name + "@" + ext.version);
})().catch(e => { console.error(e); process.exit(1); });
JS
  heavy_retry 3 "the Theia query" \
    cw_step "$out" "$tdir" "${DENY[@]}" node theia.js "$HEAVY_TAP_BASE/proxy/$OVSX_REG/" "$OVSX_EXT" \
    || { cat "$out" >&2; heavy_fail "ovsx: Theia's client could not resolve the extension through api/v2/-/query"; }
  heavy_wire_re_after ovsx "GET /proxy/$OVSX_REG/api/v2/-/query[?][^ ]*extensionId=${OVSX_EXT}[^ ]* -> 200" \
    "Theia's client did not query this instance's api/v2/-/query"
  cw_ran ovsx "$out" "$OVSX_EXT@"

  # The fallback is the reason the query returns every version with its own
  # `engines`. Asked for an editor older than the newest version needs, the
  # client must page past it to an older one — without per-version engines it
  # takes the newest, and the IDE installs an extension it cannot activate.
  cat >"$tdir/fallback.js" <<'JS'
const semver = require("semver");
const { OVSXHttpClient, OVSXApiFilterImpl } = require("@theia/ovsx-client");
const { NodeRequestService } = require("@theia/request/lib/node-request-service");
const [base, extensionId, editor] = process.argv.slice(2);
(async () => {
  const client = new OVSXHttpClient(base, new NodeRequestService());
  const newest = (await client.query({ extensionId, size: 1 })).extensions[0];
  if (!newest) throw new Error("no " + extensionId);
  if (semver.satisfies(editor, newest.engines?.vscode ?? "*"))
    throw new Error(`the newest version (${newest.version}, ${newest.engines?.vscode}) already runs on ${editor}: nothing to fall back from`);
  const ext = await new OVSXApiFilterImpl(client, editor).findLatestCompatibleExtension({
    extensionId, includeAllVersions: true, targetPlatform: "linux-x64",
  });
  if (!ext) throw new Error("no version of " + extensionId + " runs on " + editor);
  if (ext.version === newest.version || !semver.satisfies(editor, ext.engines?.vscode ?? ""))
    throw new Error(`picked ${ext.version} (${ext.engines?.vscode}) for an editor at ${editor}`);
  console.log("CLOSED-WORLD-RAN fallback", ext.namespace + "." + ext.name, newest.version, "->", ext.version);
})().catch(e => { console.error(e); process.exit(1); });
JS
  heavy_log "the same client, as an editor at 1.80.0, falls back past $THEIA_FALLBACK_EXT's newest version"
  heavy_retry 3 "the Theia fallback" \
    cw_step "$out" "$tdir" "${DENY[@]}" node fallback.js "$HEAVY_TAP_BASE/proxy/$OVSX_REG/" "$THEIA_FALLBACK_EXT" 1.80.0 \
    || { cat "$out" >&2; heavy_fail "ovsx: Theia's client could not fall back to a version its editor can run — the query is not carrying per-version engines"; }
  cw_ran ovsx "$out" "fallback $THEIA_FALLBACK_EXT"
  heavy_log "CLOSED-WORLD-OVSX-OK ($OVSX_EXT fetched and opened, client and extension both from the instance)"
}
# ── §14. VS Code ─────────────────────────────────────────────────────────────
#
# The editor as the client, and the gallery protocol as the wire: with
# `product.json` pointed here, `--install-extension <id>` resolves the
# extension through `extensionsGallery.serviceUrl` — an `extensionquery` POST
# and then an asset fetch — which is what a developer configuring BatleHub as
# their marketplace actually does. `tests/heavy/marketplace.sh` proves that
# against a locally published extension; this proves it against the *upstream*
# marketplace, with the editor unable to reach it.
#
# The server build (`server-linux-x64-web`), not the desktop one: the same
# `ExtensionManagementCLI` under the node it bundles, with no Electron and so
# no xvfb on the runner. Since 1.136 the CLI verifies signatures on install and
# refuses anything the Microsoft marketplace did not sign, so
# `extensions.verifySignature` is turned off in the profile — RFC 0020 §4.5:
# the one lever a stock build has, and the one VSCodium and code-server ship
# off by default.

phase_vscode() {
  local out dir="$HEAVY_WORK/vscode" vscode_dir code_server product
  out="$(cw_out vscode)"
  vscode_dir="$(heavy_cached_dir "vscode-server-web-$VSCODE_VERSION" \
    "https://update.code.visualstudio.com/$VSCODE_VERSION/server-linux-x64-web/stable" tar.gz)"

  # The cached build is **copied** into the run before anything in it is
  # changed, rather than patched in place and restored afterwards.
  # `product.json` is the one file this phase has to rewrite, and that cache is
  # shared with `marketplace.sh`, `vsx_login.sh` and `vsx_view.sh`: a
  # restore-on-exit leaves the editor pointed at a dead port for every later
  # suite on that runner the moment this phase fails, because `heavy_fail`
  # exits rather than returning. A few hundred megabytes of `cp` buys the
  # guarantee that it cannot.
  mkdir -p "$dir/build"
  cp -a "$vscode_dir/." "$dir/build/" \
    || heavy_fail "vscode: could not copy the cached build into the run"
  # The tarball carries one top-level directory; `heavy_cached_dir` does not
  # strip it, so the build root is whatever single entry landed inside.
  code_server="$(find "$dir/build" -maxdepth 3 -type f -name code-server -perm -u+x | head -1)"
  [[ -n "$code_server" ]] || heavy_fail "vscode: no bin/code-server under $dir/build"
  product="$(dirname "$(dirname "$code_server")")/product.json"
  [[ -f "$product" ]] || heavy_fail "vscode: no product.json beside $code_server"

  mkdir -p "$dir/server/data/User" "$dir/user" "$dir/extensions"
  echo '{ "extensions.verifySignature": false }' >"$dir/server/data/User/settings.json"

  BASE="$HEAVY_TAP_BASE" REGISTRY="$VSCODE_REG" python3 tests/heavy/patch_product_json.py "$product" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "vscode: could not point product.json at this instance"; }

  heavy_mark vscode
  heavy_log "code-server --install-extension $VSCODE_EXT by id, through the gallery, with egress denied"
  # `env -u VSCODE_IPC_HOOK_CLI`: run from a terminal *inside* VS Code, the CLI
  # forwards every command to that editor over its IPC socket — the install
  # would land in the developer's own editor, against the developer's own
  # gallery, and pass while proving nothing about this instance.
  cw_step "$out" "$dir" "${DENY[@]}" env -u VSCODE_IPC_HOOK_CLI \
    "$code_server" --server-data-dir "$dir/server" --user-data-dir "$dir/user" \
    --extensions-dir "$dir/extensions" --install-extension "$VSCODE_EXT" --force \
    || { cat "$out" >&2; heavy_fail "vscode: the gallery install failed inside the closed world"; }

  heavy_wire_after vscode "POST /proxy/$VSCODE_REG/vscode/gallery/extensionquery -> 200" \
    "the editor did not resolve the extension through this instance's gallery"
  heavy_wire_re_after vscode "GET /proxy/$VSCODE_REG/vscode/(asset|unpkg)/[^ ]* -> 200" \
    "the VSIX bytes did not come through the proxy"

  cw_step "$out" "$dir" "${DENY[@]}" env -u VSCODE_IPC_HOOK_CLI \
    "$code_server" --server-data-dir "$dir/server" --user-data-dir "$dir/user" \
    --extensions-dir "$dir/extensions" --list-extensions \
    || { cat "$out" >&2; heavy_fail "vscode: the editor could not list its extensions"; }
  grep -qix "$VSCODE_EXT" "$out" || {
    cat "$out" >&2
    heavy_fail "vscode: $VSCODE_EXT is not listed after the install"
  }
  heavy_log "CLOSED-WORLD-VSCODE-OK ($VSCODE_EXT installed by id and listed back by the editor)"
}

# ── §15. JetBrains Marketplace ───────────────────────────────────────────────
#
# IntelliJ's headless `installPlugins`, with the marketplace host pointed here.
# `updatePlugins.xml` — the route `tests/heavy/marketplace.sh` uses — is a
# *local*-mode document and answers `404` on a proxy registry, so what this
# phase drives instead is the IDE-facing API the stock editor uses:
# `idea.plugins.host`, which is the one property that moves the whole flow
# (search, compatible-updates, download) onto another host.
#
# The IDE archive is ~1.5 GB and is cached across runs; the *plugin* is what
# crosses the proxy. `HEAVY_CW_SKIP_JB=1` leaves this row unmeasured on a
# runner that cannot spare the disk, and says so in the banner rather than
# passing quietly.

phase_jbplugin() {
  if [[ "${HEAVY_CW_SKIP_JB:-0}" == "1" ]]; then
    heavy_log "CLOSED-WORLD-JBPLUGIN-SKIPPED (HEAVY_CW_SKIP_JB=1 — the jetbrains-marketplace row is NOT measured)"
    return 0
  fi
  local out dir="$HEAVY_WORK/jbplugin" idea_dir downloads
  out="$(cw_out jbplugin)"
  # Unified installer naming since 2025.3; the Community tarball is the
  # fallback for an override pinning an older IDEA_VERSION.
  if ! idea_dir="$(heavy_cached_dir "idea-$IDEA_VERSION" \
      "https://download.jetbrains.com/idea/idea-$IDEA_VERSION.tar.gz" tar.gz 2>/dev/null)"; then
    idea_dir="$(heavy_cached_dir "ideaIC-$IDEA_VERSION" \
      "https://download.jetbrains.com/idea/ideaIC-$IDEA_VERSION.tar.gz" tar.gz)"
  fi
  local idea_sh
  idea_sh="$(find "$idea_dir" -maxdepth 3 -type f -name idea.sh | head -1)"
  [[ -n "$idea_sh" ]] || heavy_fail "jbplugin: no bin/idea.sh under $idea_dir"

  mkdir -p "$dir"/{config,system,plugins,log}
  # `idea.plugins.host` is the one property that moves the whole plugin flow —
  # search, compatible updates, download — onto another host, and
  # `idea.properties` is read into the system properties at startup, which is
  # why it can live beside the path redirections rather than in a vmoptions
  # file the launcher would also have to be told about.
  cat >"$dir/idea.properties" <<EOF
idea.config.path=$dir/config
idea.system.path=$dir/system
idea.plugins.path=$dir/plugins
idea.log.path=$dir/log
idea.plugins.host=$HEAVY_TAP_BASE/proxy/$JBM_REG
EOF

  heavy_mark jbplugin
  heavy_log "IntelliJ installPlugins $JB_PLUGIN (marketplace host = this instance), with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" \
    IDEA_PROPERTIES="$dir/idea.properties" \
    "$idea_sh" installPlugins "$JB_PLUGIN" \
    || { cat "$out" >&2; heavy_fail "jbplugin: installPlugins failed inside the closed world"; }

  # Either of the two canonical download URLs is the proof; which one the IDE
  # picks is a function of its build, not of this instance, so the assertion
  # covers both rather than pinning the one a single IDEA version happens to use.
  heavy_wire_re_after jbplugin \
    "GET /proxy/$JBM_REG/(pluginManager|plugin/download)[^ ]* -> 200" \
    "the plugin did not come through this instance — idea.plugins.host did not take"

  downloads="$(heavy_wire_count_after jbplugin "GET /proxy/$JBM_REG/[^ ]* -> 200")"
  [[ -n "$(ls -A "$dir/plugins" 2>/dev/null)" ]] \
    || { cat "$out" >&2; heavy_fail "jbplugin: no plugin was installed into $dir/plugins"; }
  find "$dir/plugins" -maxdepth 2 -iname "*${JB_PLUGIN_DIR_MATCH}*" | grep -q . \
    || { find "$dir/plugins" -maxdepth 2 >&2; heavy_fail "jbplugin: the installed plugins directory does not contain $JB_PLUGIN"; }
  heavy_log "CLOSED-WORLD-JBPLUGIN-OK ($JB_PLUGIN installed from this instance, $downloads requests through the proxy)"
}

# ── §16. JetBrains downloads ─────────────────────────────────────────────────
#
# `jetbrains`, the path-proxy kind: no metadata API at all, a plain file tree
# addressed by path. The file fetched is the JetBrains Runtime rather than an
# IDE archive — a JBR is ~100 MB against an IDE's ~1.5 GB, and it is a JDK, so
# the phase still ends in a program this instance served being executed. An IDE
# archive would also need `[limits].max_artifact_size_bytes` raised above its
# 500 MiB default, since `ProxyService::handle` buffers the whole artifact.
#
# `curl` is the client, and that is not a weakness of the phase but the shape
# of the kind: a path proxy has no protocol for a package manager to speak, so
# what has to be true is that the bytes arrive addressed by path and what they
# contain runs. The upstream answers a cross-host `302` to its CDN, which the
# server follows (SSRF-validated per hop) and the client never sees.

phase_jbr() {
  heavy_need curl "curl"
  local out dir="$HEAVY_WORK/jbr" java_bin
  out="$(cw_out jbr)"
  mkdir -p "$dir/unpacked" "$dir/src"

  heavy_mark jbr
  heavy_log "Fetching $JBR_PATH by path through the proxy, with egress denied"
  "${DENY[@]}" curl -fsS --max-time 900 \
    "$HEAVY_TAP_BASE/proxy/$JB_REG/jetbrains/$JBR_PATH" -o "$dir/jbr.tar.gz" \
    >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "jbr: the download failed inside the closed world"; }
  heavy_wire_after jbr "GET /proxy/$JB_REG/jetbrains/$JBR_PATH -> 200" \
    "the JBR did not come through the proxy"
  [[ -s "$dir/jbr.tar.gz" ]] || heavy_fail "jbr: the download wrote no file"

  tar -xzf "$dir/jbr.tar.gz" -C "$dir/unpacked" --strip-components=1 \
    || heavy_fail "jbr: what came back does not unpack as a gzip tarball"
  java_bin="$dir/unpacked/bin/java"
  [[ -x "$java_bin" ]] || heavy_fail "jbr: no bin/java in the unpacked runtime"

  cat >"$dir/src/Ran.java" <<'EOF'
public class Ran {
    public static void main(String[] args) {
        System.out.println("CLOSED-WORLD-RAN " + (6 * 7));
    }
}
EOF
  cw_step "$out" "$dir/src" "${DENY[@]}" "$java_bin" Ran.java \
    || { cat "$out" >&2; heavy_fail "jbr: the runtime this instance served did not run the program"; }
  cw_ran jbr "$out" "42"
  heavy_log "CLOSED-WORLD-JBR-OK ($JBR_PATH fetched by path and executed)"
}

# ── §17. Forgejo ─────────────────────────────────────────────────────────────
#
# mise's `forgejo:` backend against Codeberg. The release *routes* are shared
# with GitHub (`require_github` accepts both kinds), so what this phase adds
# over §10 is the upstream API shape: Forgejo answers
# `/api/v1/repos/{owner}/{repo}/releases`, which is not GitHub's, and the
# adapter is what makes one look like the other to a client.
#
# One rewrite rule is enough, and that is the load-bearing observation: the
# release document this instance serves has every `browser_download_url`
# repointed at the proxy (RFC 0019 §4.2), so a client that *follows* the
# document rather than building a path is carried through by the listing
# alone. Codeberg serves its attachments from `/attachments/{uuid}`, a host
# path this instance has no route for — so if the repointing ever stopped, the
# closed world would stop this phase rather than let it walk out.

phase_forgejo() {
  local out proxy="$HEAVY_TAP_BASE/proxy/$FORGEJO_REG"
  out="$(cw_out forgejo)"
  heavy_runner_for mise "$CW_MISE"
  local mise=("${HEAVY_RUNNER[@]}" mise)
  local root="$HEAVY_WORK/forgejo-mise"
  mkdir -p "$root"/{data,cache,config,state}
  cat >"$root/config/config.toml" <<EOF
[settings]
# The attestation check §10 records is a GitHub-only flow; off here for the
# same reason, so a refusal cannot be mistaken for one about this backend.
github_attestations = false

[settings.url_replacements]
"regex:^https://codeberg\\\\.org/api/v1/repos/(.+)" = "$proxy/\$1"
# The asset download is not the browser_download_url in the release document:
# mise's forgejo backend builds {forge}/attachments/{uuid} from its *own*
# configured api_url and downloads from that, so the rewritten document routes
# only the checksum sibling and the binary goes straight to codeberg - which,
# inside the closed world, is nowhere. The second rule is the asset itself.
# (No backticks: this heredoc is unquoted, so they would run as commands.)
"regex:^https://codeberg\\\\.org/attachments/(.+)" = "$proxy/attachments/\$1"
EOF
  local miseenv=(MISE_DATA_DIR="$root/data" MISE_CACHE_DIR="$root/cache"
                 MISE_CONFIG_DIR="$root/config" MISE_STATE_DIR="$root/state" MISE_YES=1)

  heavy_mark forgejo
  heavy_log "mise install forgejo:$FORGEJO_TOOL@$FORGEJO_TOOL_VERSION, with egress denied"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" \
    "${mise[@]}" install "forgejo:$FORGEJO_TOOL@$FORGEJO_TOOL_VERSION" \
    || { cat "$out" >&2; heavy_fail "forgejo: the install failed inside the closed world"; }

  heavy_wire_re_after forgejo "GET /proxy/$FORGEJO_REG/$FORGEJO_TOOL/releases[^ ]* -> 200" \
    "mise did not resolve the release listing through the proxy"
  # The checksum sibling, which mise does fetch by the document's own URL: what
  # this asserts is the rewrite.
  heavy_wire_re_after forgejo \
    "GET /proxy/$FORGEJO_REG/$FORGEJO_TOOL/releases/download/[^ ]*\\.sha256 -> 200" \
    "the release document's download URLs were not repointed at this instance"
  # The asset itself, by the uuid the document named it with (RFC 0019 §4.2).
  heavy_wire_re_after forgejo \
    "GET /proxy/$FORGEJO_REG/attachments/[^ ]* -> 200" \
    "the release asset did not come through the proxy — the attachment route did not serve it"

  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" \
    "${mise[@]}" exec "forgejo:$FORGEJO_TOOL@$FORGEJO_TOOL_VERSION" -- "$FORGEJO_TOOL_BIN" --version \
    || { cat "$out" >&2; heavy_fail "forgejo: the installed tool did not run"; }
  grep -q "$FORGEJO_TOOL_VERSION" "$out" || {
    cat "$out" >&2
    heavy_fail "forgejo: the tool that ran is not the version this instance served"
  }
  heavy_log "CLOSED-WORLD-FORGEJO-OK ($(grep -m1 -i version "$out"))"
}
# ── §18. GitLab ──────────────────────────────────────────────────────────────
#
# mise's `gitlab:` backend. The rewrite sends the backend's API call at the
# *typed* route (`{project}/-/releases`) rather than at the `api/v4`
# passthrough beside it, and the difference is the whole phase: the typed route
# renders the document through `proxy_document`, which repoints every asset URL
# at this instance, while the passthrough streams GitLab's own bytes with
# GitLab's own URLs inside — from which a client in a closed world goes
# nowhere. The project is percent-encoded by the backend (`group%2Fproject`)
# and decoded by actix into the `{project:.+}` parameter, so the encoded form
# is carried through the rewrite unchanged.

phase_gitlab() {
  local out proxy="$HEAVY_TAP_BASE/proxy/$GITLAB_REG"
  out="$(cw_out gitlab)"
  heavy_runner_for mise "$CW_MISE"
  local mise=("${HEAVY_RUNNER[@]}" mise)
  local root="$HEAVY_WORK/gitlab-mise"
  mkdir -p "$root"/{data,cache,config,state}
  cat >"$root/config/config.toml" <<EOF
[settings]
github_attestations = false

[settings.url_replacements]
"regex:^https://gitlab\\\\.com/api/v4/projects/([^/]+)/releases(.*)" = "$proxy/\$1/-/releases\$2"
EOF
  local miseenv=(MISE_DATA_DIR="$root/data" MISE_CACHE_DIR="$root/cache"
                 MISE_CONFIG_DIR="$root/config" MISE_STATE_DIR="$root/state" MISE_YES=1)

  heavy_mark gitlab
  heavy_log "mise install gitlab:$GITLAB_TOOL@$GITLAB_TOOL_VERSION, with egress denied"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" \
    "${mise[@]}" install "gitlab:$GITLAB_TOOL@$GITLAB_TOOL_VERSION" \
    || { cat "$out" >&2; heavy_fail "gitlab: the install failed inside the closed world"; }

  # The typed route, by name: if the rewrite ever lands on the `api/v4`
  # passthrough instead, this is the assertion that says so rather than a
  # confusing download failure three lines later.
  heavy_wire_re_after gitlab "GET /proxy/$GITLAB_REG/[^ ]*/-/releases[^ ]* -> 200" \
    "mise did not resolve the release listing through the typed GitLab route"
  heavy_wire_re_after gitlab "GET /proxy/$GITLAB_REG/[^ ]* -> 200" \
    "nothing at all came through the proxy"

  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" \
    "${mise[@]}" exec "gitlab:$GITLAB_TOOL@$GITLAB_TOOL_VERSION" -- "$GITLAB_TOOL_BIN" --version \
    || { cat "$out" >&2; heavy_fail "gitlab: the installed tool did not run"; }
  grep -q "$GITLAB_TOOL_VERSION" "$out" || {
    cat "$out" >&2
    heavy_fail "gitlab: the tool that ran is not the version this instance served"
  }
  heavy_log "CLOSED-WORLD-GITLAB-OK ($(grep -m1 -i version "$out"))"
}

# ── §19. helm ────────────────────────────────────────────────────────────────
#
# `generic`, the kind for an upstream with no package protocol at all: a plain
# file tree, addressed by path, with `path_allow` as the only thing standing
# between the registry and every other path on that host. The client is
# therefore whatever fetches by path — here `curl`, because that is what helm's
# own installer is — and the proof is on the far side of the download: the
# binary this instance served renders a chart.
#
# `helm template` rather than `helm version`: rendering is helm doing its job,
# and it needs no cluster, no network and no configuration to do it.

phase_helm() {
  heavy_need curl "curl"
  local out dir="$HEAVY_WORK/helm" tarball="helm-v$HELM_VERSION-linux-amd64.tar.gz" helm_bin
  out="$(cw_out helm)"
  mkdir -p "$dir/unpacked" "$dir/chart/templates"

  heavy_mark helm
  heavy_log "Fetching $tarball by path through the proxy, with egress denied"
  "${DENY[@]}" curl -fsS --max-time 300 \
    "$HEAVY_TAP_BASE/proxy/$HELM_REG/generic/$tarball" -o "$dir/helm.tar.gz" \
    >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "helm: the download failed inside the closed world"; }
  heavy_wire_after helm "GET /proxy/$HELM_REG/generic/$tarball -> 200" \
    "the helm archive did not come through the proxy"

  tar -xzf "$dir/helm.tar.gz" -C "$dir/unpacked" --strip-components=1 \
    || heavy_fail "helm: what came back does not unpack as a gzip tarball"
  helm_bin="$dir/unpacked/helm"
  [[ -x "$helm_bin" ]] || heavy_fail "helm: no helm binary in the unpacked archive"

  cat >"$dir/chart/Chart.yaml" <<'EOF'
apiVersion: v2
name: closedworld
version: 1.0.0
EOF
  cat >"$dir/chart/values.yaml" <<'EOF'
answer: 42
EOF
  cat >"$dir/chart/templates/ran.yaml" <<'EOF'
apiVersion: v1
kind: ConfigMap
metadata:
  name: closed-world
data:
  ran: "CLOSED-WORLD-RAN {{ .Values.answer }}"
EOF

  cw_step "$out" "$dir" "${DENY[@]}" "$helm_bin" template closedworld ./chart \
    || { cat "$out" >&2; heavy_fail "helm: the binary this instance served did not render the chart"; }
  cw_ran helm "$out" "42"

  # The `helm` kind (RFC 0029): the same binary adds a chart repository behind
  # this instance and installs-by-rendering a chart out of it, egress denied.
  # jetstack's URLs are relative, so a chart fetch that left the instance would
  # have to resolve against the tap and could not reach charts.jetstack.io.
  local home="$dir/home" charts="$HEAVY_TAP_BASE/proxy/$HELM_CHARTS_REG/helm"
  local -a helm_env=(HELM_CONFIG_HOME="$home/config" HELM_CACHE_HOME="$home/cache"
                     HELM_DATA_HOME="$home/data")
  # `helm pull -d` writes a temp file inside its destination and never creates it.
  mkdir -p "$dir/pulled"
  heavy_mark helm-charts
  cw_step "$out" "$dir" "${DENY[@]}" "${helm_env[@]}" "$helm_bin" repo add cw "$charts" \
    || { cat "$out" >&2; heavy_fail "helm: repo add of a helm registry failed inside the closed world"; }
  cw_step "$out" "$dir" "${DENY[@]}" "${helm_env[@]}" "$helm_bin" pull cw/cert-manager \
    --version "$HELM_CW_CHART" -d "$dir/pulled" \
    || { cat "$out" >&2; heavy_fail "helm: pulling a chart through the helm registry failed"; }
  heavy_wire_re_after helm-charts \
    "GET /proxy/$HELM_CHARTS_REG/helm/charts/cert-manager-${HELM_CW_CHART//./[.]}[.]tgz -> 200" \
    "helm: the chart archive did not come from this instance"
  cw_step "$out" "$dir" "${DENY[@]}" "${helm_env[@]}" "$helm_bin" template cm \
    "$dir/pulled/cert-manager-$HELM_CW_CHART.tgz" \
    || { cat "$out" >&2; heavy_fail "helm: the chart this instance served did not render"; }
  grep -q "name: cm-cert-manager" "$out" \
    || { tail -n 20 "$out" >&2; heavy_fail "helm: the rendered chart is not cert-manager's"; }
  heavy_log "CLOSED-WORLD-HELM-OK (helm v$HELM_VERSION fetched by path, rendered a chart, and \
pulled cert-manager $HELM_CW_CHART through a helm registry)"
}

# ── The three OS package managers ────────────────────────────────────────────
#
# `deb`, `rpm` and `pacman` are the family whose indexes are signed upstream and
# which BatleHub therefore cannot filter (RFC 0018 §4.4 — `tests/heavy/
# pathproxy.sh` measures the refusal half). What a closed world adds is the
# other half: the package still *arrives*, and what is in it runs, with the
# distribution's archive unreachable.
#
# **Two of the three run their client inside that distribution's own image, and
# the reason is not convenience.** A distribution package is dynamically linked
# against *its own* libraries: Arch's `jq` wants Arch's `libonig.so.5`, and an
# EPEL build wants EPEL's. Downloading such a package on Ubuntu and executing
# what is inside it cannot work, so a phase written that way could only ever
# pass on a host that already was that distribution — which for `pacman` means
# essentially no CI runner in existence. Running the client where the package
# was built is the only correct form of the claim, and it has a second payoff:
# the runner no longer has to be persuaded to host a foreign package manager,
# which is where the `rpm` row's fragility used to live.
#
# `deb` is the exception and stays on the host: the runner *is* Ubuntu, so its
# client is native and the package's binary runs. A container would add a
# dependency and prove nothing more.
#
# **The container is not the isolation.** With `--network host` — which is what
# keeps `127.0.0.1:<tap>` meaning the same thing inside as out — the container
# shares the host's network namespace, so egress is denied exactly as it is
# everywhere else in this file: by the six proxy variables, passed in with `-e`.
# Each containerised phase re-proves that denial from inside, against a real
# host, before it trusts anything else — §0 establishes it for a *host* process
# and cannot speak for a different process in a different filesystem.
#
# All three run with their state inside the run — on the host, redirected
# `Dir::` options and no root; in a container, a `--rm` that takes the state
# with it.

# ── §20. apt ─────────────────────────────────────────────────────────────────

phase_apt() {
  heavy_need apt-get "apt"
  heavy_need dpkg "dpkg"
  local out root="$HEAVY_WORK/apt" arch deb_url deb_path
  out="$(cw_out apt)"
  arch="$(dpkg --print-architecture)"
  [[ -r "$APT_KEYRING" ]] || heavy_fail "apt: no archive keyring at $APT_KEYRING — set HEAVY_CW_APT_KEYRING"
  mkdir -p "$root/state/lists/partial" "$root/cache/archives/partial" "$root/out" "$root/x"
  local apt_url="$HEAVY_TAP_BASE/proxy/$DEB_REG/deb"
  echo "deb [arch=$arch signed-by=$APT_KEYRING] $apt_url $APT_SUITE main" >"$root/sources.list"

  # apt, with every `Dir::` redirected into the run. `Debug::NoLocking` is what
  # lets it work without write access to /var/lib/dpkg.
  local apt=(apt-get -q
    -o "Dir::State=$root/state" -o "Dir::Cache=$root/cache"
    -o "Dir::Etc::SourceList=$root/sources.list" -o "Dir::Etc::SourceParts=/dev/null"
    -o "Dir::Etc::Preferences=/dev/null" -o "Dir::Etc::PreferencesParts=/dev/null"
    -o "Dir::Etc::Main=/dev/null" -o "Dir::Etc::Parts=/dev/null"
    -o "Acquire::Languages=none" -o "Debug::NoLocking=true")

  heavy_mark apt
  heavy_log "apt-get update + download $APT_PACKAGE, with egress denied"
  cw_step "$out" "$root/out" "${DENY[@]}" "${apt[@]}" update \
    || { cat "$out" >&2; heavy_fail "apt: update through the proxy failed inside the closed world"; }
  heavy_wire_after apt "GET /proxy/$DEB_REG/deb/dists/$APT_SUITE/InRelease -> 200" \
    "apt did not fetch the signed InRelease through the proxy"

  # The path apt will ask for, from apt itself rather than from a guess.
  cw_step "$out" "$root/out" "${DENY[@]}" "${apt[@]}" download --print-uris "$APT_PACKAGE" \
    || { cat "$out" >&2; heavy_fail "apt: --print-uris failed"; }
  deb_url="$(grep -o "'[^']*\.deb'" "$out" | head -1 | tr -d "'" || true)"
  [[ -n "$deb_url" ]] || { cat "$out" >&2; heavy_fail "apt: printed no .deb URI for $APT_PACKAGE"; }
  deb_path="${deb_url#"$apt_url"/}"

  cw_step "$out" "$root/out" "${DENY[@]}" "${apt[@]}" download "$APT_PACKAGE" \
    || { cat "$out" >&2; heavy_fail "apt: the download failed inside the closed world"; }
  heavy_wire_after apt "GET /proxy/$DEB_REG/deb/$deb_path -> 200" \
    "the .deb did not come through the proxy"

  local deb_file
  deb_file="$(ls "$root/out"/*.deb 2>/dev/null | head -1 || true)"
  [[ -n "$deb_file" ]] || heavy_fail "apt: reported success but wrote no .deb"
  dpkg -x "$deb_file" "$root/x" || heavy_fail "apt: the .deb could not be unpacked"
  [[ -x "$root/x/$APT_PACKAGE_BIN" ]] \
    || heavy_fail "apt: no $APT_PACKAGE_BIN in the unpacked package"

  "${DENY[@]}" "$root/x/$APT_PACKAGE_BIN" >"$root/ran.txt" 2>&1 \
    || { cat "$root/ran.txt" >&2; heavy_fail "apt: the packaged binary did not run"; }
  cw_ran_from apt "$out" "$APT_PACKAGE_RAN" "$root/ran.txt"
  heavy_log "CLOSED-WORLD-APT-OK ($deb_path fetched and executed)"
}

# ── §21. dnf ─────────────────────────────────────────────────────────────────
#
# AlmaLinux 9, because the registry's upstream is EPEL 9 and EPEL 9 targets the
# RHEL 9 line: a package built there installs and runs in that userland and in
# no other. The base repositories are *removed* rather than merely disabled, so
# `dnf` has this instance and nothing else to resolve from; the package's own
# dependencies come from what the image already has installed, which is why a
# dependency-light package is chosen and why `install_weak_deps` is off.
#
# `dnf install` rather than `dnf download` plus a hand-unpack: inside the
# container this phase is root, so the client can do the thing it exists to do,
# and what runs afterwards is an installed program rather than a file tree.

phase_dnf() {
  if [[ "${HEAVY_CW_SKIP_RPM:-0}" == "1" ]]; then
    heavy_log "CLOSED-WORLD-DNF-SKIPPED (HEAVY_CW_SKIP_RPM=1 — the rpm row is NOT measured)"
    return 0
  fi
  heavy_container_engine
  local out base denv script
  out="$(cw_out dnf)"
  base="$HEAVY_TAP_BASE/proxy/$RPM_REG/rpm"
  mapfile -t denv < <(cw_container_deny)

  heavy_mark dnf
  # The image is the *client*, and a client is obtained before the world closes
  # — exactly as nvm, sdkman and the editors are fetched outside the denial.
  heavy_log "Pulling $RPM_IMAGE (the client, before the world closes)"
  "${CW_ENGINE[@]}" pull "$RPM_IMAGE" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "dnf: could not pull $RPM_IMAGE"; }

  script="$(cat <<'SH'
set -eu
base="$1"; pkg="$2"; cmd="$3"; probe="$4"; code_fmt="$5"
command -v curl >/dev/null 2>&1 || { echo "no curl in the image: the egress control cannot be run" >&2; exit 96; }
# §0 proves the denial for a host process; this proves it for *this* process,
# in this image. Without it a container that ignored the variables would make
# every assertion below pass for the wrong reason.
# As §0 on the host: the denial answers `403 closed world: …`, which `curl`
# exits 0 on, so the body is what says whether this container is closed.
probe_status="$(curl -sS --max-time 20 -w "$code_fmt" -o /tmp/egress.body "$probe")" || probe_status=unreachable
case "$probe_status" in
  403) grep -q "closed world" /tmp/egress.body || { echo "the container got a 403 from something other than the closed-world proxy" >&2; exit 98; } ;;
  unreachable) ;;
  *) echo "the container reached $probe ($probe_status) — the world is not closed in here" >&2; exit 98 ;;
esac
rm -f /etc/yum.repos.d/*.repo
cat >/etc/yum.repos.d/closed-world.repo <<EOF
[closed-world]
name=closed-world
baseurl=$base
enabled=1
gpgcheck=0
EOF
dnf -y --disablerepo='*' --enablerepo=closed-world \
    --setopt=install_weak_deps=False install "$pkg"
echo "CLOSED-WORLD-RAN $("$cmd" --version 2>&1 | head -1)"
SH
)"

  heavy_log "dnf install $DNF_PACKAGE inside $RPM_IMAGE, with egress denied"
  "${CW_ENGINE[@]}" run --rm --network host "${denv[@]}" "$RPM_IMAGE" \
    bash -c "$script" _ "$base" "$DNF_PACKAGE" "$DNF_PACKAGE_CMD" \
    "https://dl.fedoraproject.org/pub/epel/9/Everything/x86_64/repodata/repomd.xml" \
    "$HTTP_CODE_FMT" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "dnf: the install failed inside the closed world"; }

  heavy_wire_re_after dnf "GET /proxy/$RPM_REG/rpm/[^ ]*repomd.xml -> 200" \
    "dnf did not read the repository metadata through the proxy"
  heavy_wire_re_after dnf "GET /proxy/$RPM_REG/rpm/[^ ]*[.]rpm -> 200" \
    "the .rpm did not come through the proxy"
  cw_ran dnf "$out" "$DNF_PACKAGE_RAN"
  heavy_log "CLOSED-WORLD-DNF-OK ($DNF_PACKAGE installed from this instance in $RPM_IMAGE and executed)"
}

# ── §22. pacman ──────────────────────────────────────────────────────────────
#
# Arch, in Arch's own image, for the reason above and one more: `pacman` cannot
# be apt-installed and no hosted runner ships it, so this kind's closed world
# was simply unmeasured before. `pacman.conf` is replaced rather than edited —
# the stock file carries an `Include` of the mirrorlist, and a registry that is
# merely *first* in a list still containing the internet is not a closed world.
#
# `SigLevel = Never`, deliberately. Arch's packages are signed and the image
# carries a keyring, so verification would normally pass and would be evidence
# the bytes arrived unaltered — but it would also make this phase fail whenever
# that keyring lagged a key rotation, which is a red that says nothing about
# BatleHub. What this family's rows measure is that the package arrives and
# runs; the signed index is the thing RFC 0018 §4.4 records BatleHub as unable
# to filter in the first place.

phase_pacman() {
  if [[ "${HEAVY_CW_SKIP_PACMAN:-0}" == "1" ]]; then
    heavy_log "CLOSED-WORLD-PACMAN-SKIPPED (HEAVY_CW_SKIP_PACMAN=1 — the pacman row is NOT measured)"
    return 0
  fi
  heavy_container_engine
  local out base arch denv script
  out="$(cw_out pacman)"
  base="$HEAVY_TAP_BASE/proxy/$PACMAN_REG/pacman"
  arch="$(uname -m)"
  mapfile -t denv < <(cw_container_deny)

  heavy_mark pacman
  heavy_log "Pulling $PACMAN_IMAGE (the client, before the world closes)"
  "${CW_ENGINE[@]}" pull "$PACMAN_IMAGE" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "pacman: could not pull $PACMAN_IMAGE"; }

  script="$(cat <<'SH'
set -eu
base="$1"; arch="$2"; pkg="$3"; cmd="$4"; probe="$5"; code_fmt="$6"
command -v curl >/dev/null 2>&1 || { echo "no curl in the image: the egress control cannot be run" >&2; exit 96; }
# As §0 on the host: the denial answers `403 closed world: …`, which `curl`
# exits 0 on, so the body is what says whether this container is closed.
probe_status="$(curl -sS --max-time 20 -w "$code_fmt" -o /tmp/egress.body "$probe")" || probe_status=unreachable
case "$probe_status" in
  403) grep -q "closed world" /tmp/egress.body || { echo "the container got a 403 from something other than the closed-world proxy" >&2; exit 98; } ;;
  unreachable) ;;
  *) echo "the container reached $probe ($probe_status) — the world is not closed in here" >&2; exit 98 ;;
esac
# The architecture is substituted here rather than left as pacman's own `$arch`
# so the file carries no variable at all: one less thing that can expand to
# something other than what this run measured.
cat >/etc/pacman.conf <<EOF
[options]
Architecture = $arch
SigLevel = Never

[core]
Server = $base/core/os/$arch

[extra]
Server = $base/extra/os/$arch
EOF
pacman -Sy --noconfirm "$pkg"
echo "CLOSED-WORLD-RAN $("$cmd" --version 2>&1 | head -1)"
SH
)"

  heavy_log "pacman -Sy $PACMAN_PACKAGE inside $PACMAN_IMAGE, with egress denied"
  "${CW_ENGINE[@]}" run --rm --network host "${denv[@]}" "$PACMAN_IMAGE" \
    bash -c "$script" _ "$base" "$arch" "$PACMAN_PACKAGE" "$PACMAN_PACKAGE_CMD" \
    "https://geo.mirror.pkgbuild.com/core/os/$arch/core.db" \
    "$HTTP_CODE_FMT" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "pacman: the install failed inside the closed world"; }

  heavy_wire_re_after pacman "GET /proxy/$PACMAN_REG/pacman/core/os/$arch/core.db -> 200" \
    "pacman did not read the core database through the proxy"
  heavy_wire_re_after pacman "GET /proxy/$PACMAN_REG/pacman/[^ ]*[.]pkg[.]tar[.](zst|xz) -> 200" \
    "the package did not come through the proxy"
  cw_ran pacman "$out" "$PACMAN_PACKAGE_RAN"
  heavy_log "CLOSED-WORLD-PACMAN-OK ($PACMAN_PACKAGE installed from this instance in $PACMAN_IMAGE and executed)"
}

# ── §23. ansible ─────────────────────────────────────────────────────────────
#
# `ansible-galaxy collection install` resolves every collection and every
# transitive dependency against the versions list, and then a **playbook runs a
# module out of what was installed** — the banner, as in every other phase.
# Reaching the collection is not the assertion; executing code that came out of
# it is (RFC 0031 §6.10).
#
# ansible-core is pinned into a run-local virtualenv with `uv`, and
# ANSIBLE_HOME/ANSIBLE_GALAXY_CACHE_DIR are redirected into the phase's own
# directory so nothing is shared with the developer's machine.

phase_ansible() {
  heavy_galaxy_down "closed world ansible" && return 0
  heavy_need uv "uv (https://docs.astral.sh/uv/)"
  local dir="$HEAVY_WORK/ansible" venv="$HEAVY_WORK/ansible-venv" out
  out="$(cw_out ansible)"
  mkdir -p "$dir"

  # Built *before* the world closes: the virtualenv's own wheels come from
  # PyPI, which is not what this phase proves.
  uv venv --quiet "$venv" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "ansible: creating the virtualenv failed"; }
  uv pip install --quiet --python "$venv/bin/python" \
    "ansible-core==$ANSIBLE_CORE_VERSION" >>"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "ansible: installing ansible-core==$ANSIBLE_CORE_VERSION failed"; }

  cat >"$dir/ansible.cfg" <<EOF
[galaxy]
server_list = batlehub

[galaxy_server.batlehub]
url = $HEAVY_TAP_BASE/proxy/$GALAXY_REG/galaxy/api/
EOF

  # `community.general` for the collection, and one of its own modules for the
  # banner: `community.general.dict` is pure Python with no external
  # dependency, so the play runs with egress denied.
  #
  # The filter takes a list **of pairs**, so the argument is `[['a', 1]]` and
  # not `['a', 1]` — the flat form raises "dictionary update sequence element
  # #0 has length 1; 2 is required" and fails the play. Verified against
  # ansible-core 2.19.3 with community.general installed, both forms side by
  # side; only the nested one yields the `{'a': 1}` that `cw_ran` asserts.
  cat >"$dir/play.yml" <<'EOF'
- name: closed world
  hosts: localhost
  gather_facts: false
  connection: local
  collections:
    - community.general
  tasks:
    - name: a filter plugin out of the installed collection
      ansible.builtin.debug:
        msg: "CLOSED-WORLD-RAN {{ [['a', 1]] | community.general.dict }}"
EOF

  heavy_mark ansible
  heavy_log "ansible-galaxy collection install, with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" \
    ANSIBLE_CONFIG="$dir/ansible.cfg" ANSIBLE_HOME="$dir/home" \
    ANSIBLE_GALAXY_CACHE_DIR="$dir/cache" ANSIBLE_LOCAL_TEMP="$dir/tmp" \
    "$venv/bin/ansible-galaxy" collection install community.general \
    || { cat "$out" >&2; heavy_fail "ansible: the collection install failed inside the closed world"; }

  # The four documents of one install, each through the proxy. The listing is
  # the one that matters: it is the chokepoint, and a phase that only asserted
  # the tarball would pass against a proxy that relayed the listing unfiltered.
  heavy_wire_re_after ansible "GET /proxy/$GALAXY_REG/galaxy/api/ -> 200" \
    "ansible: g_connect's discovery read did not come through the proxy"
  # `([?][^ ]*)?` because `ansible-galaxy` pages this endpoint: it asks for
  # `versions/?limit=100`, not the bare path `galaxy.sh`'s own curl uses. The
  # query string has to be *tolerated* and the path still *bounded* — a looser
  # `versions/[^ ]*` would be satisfied by `versions/13.4.0/`, which is the
  # per-version detail document and not the list this asserts.
  heavy_wire_re_after ansible \
    "GET /proxy/$GALAXY_REG/galaxy/api/v3/collections/community/general/versions/([?][^ ]*)? -> 200" \
    "ansible: the versions list — the enforcement chokepoint — did not come through the proxy"
  heavy_wire_re_after ansible \
    "GET /proxy/$GALAXY_REG/galaxy/api/v3/artifacts/collections/community-general-[^ ]*[.]tar[.]gz -> 200" \
    "ansible: the tarball did not come from this instance — download_url was not rewritten"

  heavy_log "ansible-playbook (a module out of the installed collection), with egress denied"
  cw_step "$out" "$dir" "${DENY[@]}" \
    ANSIBLE_CONFIG="$dir/ansible.cfg" ANSIBLE_HOME="$dir/home" \
    ANSIBLE_LOCAL_TEMP="$dir/tmp" \
    "$venv/bin/ansible-playbook" -i localhost, play.yml \
    || { cat "$out" >&2; heavy_fail "ansible: the playbook failed — the collection's code did not run"; }
  cw_ran ansible "$out" "{'a': 1}"
  heavy_log "CLOSED-WORLD-ANSIBLE-OK (community.general installed from this instance and its plugin executed)"
}

# ── Run the phases that were asked for ───────────────────────────────────────

RAN=()
# ── §24. devfile ─────────────────────────────────────────────────────────────
#
# `registry-library` — the library `odo` and the IDE plugins embed — pulling a
# stack through a `devfile` registry (RFC 0035). The client asks for the OCI
# manifest and layers at the **host root**, dropping any path prefix, so it is
# pointed at `devfile.localhost`, which the registry is bound to; the loopback
# exemption in `DENY` covers it, because Go's `NO_PROXY` matching treats the
# bare `localhost` entry as covering its subdomains.
#
# There is no "and it ran" step: a devfile is instructions a Che workspace
# executes, not code its client runs. What this phase proves instead is the
# thing the client itself fails to enforce — every file it wrote is the one the
# manifest names — because `registry-library` keeps a file that fails its own
# digest check and exits 0 (RFC 0035 §2.3). The wider cases (blocking, replay,
# the prefix trap, Che's reads) are `tests/heavy/devfile.sh`.
phase_devfile() {
  local out dir="$HEAVY_WORK/devfile" root want got
  heavy_devfile_client
  out="$(cw_out devfile)"
  root="http://devfile.localhost:$HEAVY_TAP_PORT/"
  mkdir -p "$dir/ctx" "$dir/home"

  heavy_mark devfile
  heavy_log "registry-library pull go:2.6.0 --all — a stack through the proxy, with egress denied"
  "${DENY[@]}" HOME="$dir/home" "$HEAVY_DEVFILE_CLIENT" pull "$root" go:2.6.0 \
    --all --new-index-schema --context "$dir/ctx" >"$out" 2>&1 || true
  grep -q "Failed" "$out" && { cat "$out" >&2; heavy_fail "devfile: the client reported a failure"; }
  heavy_wire_re_after devfile '^GET /v2index -> 200' \
    "devfile: the index was not read through the proxy"
  heavy_wire_re_after devfile '^HEAD /v2/devfile-catalog/go/manifests/2[.]6[.]0 -> 200' \
    "devfile: the manifest was not resolved through the proxy"
  [[ "$(heavy_wire_count_after devfile '^GET /v2/devfile-catalog/go/blobs/sha256:[0-9a-f]{64} -> 200')" -ge 2 ]] \
    || heavy_fail "devfile: the layers did not come through the proxy"
  [[ -s "$dir/ctx/devfile.yaml" && -d "$dir/ctx/docker" ]] \
    || { cat "$out" >&2; heavy_fail "devfile: the pull left no devfile and no unpacked archive"; }

  want="$(curl -fsS "$HEAVY_TAP_BASE/proxy/$DEVFILE_REG/v2/devfile-catalog/go/manifests/2.6.0" \
    | python3 -c 'import json,sys; m=json.load(sys.stdin); print([l["digest"] for l in m["layers"] if l.get("annotations",{}).get("org.opencontainers.image.title")=="devfile.yaml"][0])')"
  got="sha256:$(sha256sum "$dir/ctx/devfile.yaml" | cut -d' ' -f1)"
  [[ "$got" == "$want" ]] \
    || heavy_fail "devfile: the devfile on disk ($got) is not the layer the manifest names ($want)"
  heavy_log "CLOSED-WORLD-DEVFILE-OK (the stack came from the instance: $got)"

  # RFC 0039: a stack published to a `local` registry, then pulled with
  # egress denied. Published through the real CLI, so the bundle is the one
  # `batlehub publish` packs.
  local stack="$dir/acme-go" lroot="http://devfile-local.localhost:$HEAVY_TAP_PORT/" bh
  cargo build -p batlehub-cli >"$dir/cli-build.log" 2>&1 \
    || { cat "$dir/cli-build.log" >&2; heavy_fail "devfile: batlehub-cli did not build"; }
  bh="$HEAVY_ROOT/target/debug/batlehub-cli"
  mkdir -p "$stack/kubernetes" "$dir/lctx"
  printf 'schemaVersion: 2.2.0\nmetadata:\n  name: acme-go\n  version: 1.0.0\n' >"$stack/devfile.yaml"
  printf 'kind: Deployment\n' >"$stack/kubernetes/deploy.yaml"
  heavy_mark devfile-local
  HOME="$dir/home" BATLEHUB_SERVER="$HEAVY_TAP_BASE" BATLEHUB_TOKEN="$ADMIN_TOKEN" \
    "$bh" publish "$stack" --registry "devfile-local-$HEAVY_RUN" >"$out.publish" 2>&1 \
    || { cat "$out.publish" >&2; heavy_fail "devfile: the publish to the local registry failed"; }
  "${DENY[@]}" HOME="$dir/home" "$HEAVY_DEVFILE_CLIENT" pull "$lroot" acme-go:1.0.0 \
    --all --new-index-schema --context "$dir/lctx" >"$out" 2>&1 || true
  grep -q "Failed" "$out" && { cat "$out" >&2; heavy_fail "devfile: the local pull reported a failure"; }
  cmp -s "$dir/lctx/devfile.yaml" "$stack/devfile.yaml" \
    || { cat "$out" >&2; heavy_fail "devfile: the pulled devfile is not the published one"; }
  [[ -s "$dir/lctx/kubernetes/deploy.yaml" ]] \
    || heavy_fail "devfile: the published archive.tar was not unpacked"
  heavy_wire_re_after devfile-local '^HEAD /v2/devfile-catalog/acme-go/manifests/1[.]0[.]0 -> 200' \
    "devfile: the published manifest was not resolved through the instance"
  heavy_log "CLOSED-WORLD-DEVFILE-LOCAL-OK (a published stack pulled with egress denied)"
}

# ── §25. mise versions host ──────────────────────────────────────────────────
#
# RFC 0043 §6.8. `mise-versions`: the version list mise reads before any
# backend's own, for a tool whose backend is the registry default — `jq`
# (`aqua:jqlang/jq`), never a `github:` coordinate, which is why §10 never
# produced a single request to this host. Egress denied, so every listing the
# client sees came through this instance; the bytes come through the github
# registry's rules, placed *after* this kind's because mise applies the first
# matching rule only.
#
# The newest and the previous stable version are read from jq's own list at
# start-up (`MV_NEWEST`, `MV_PREV`, below the server config), so no case names
# a version that a future jq release turns into the wrong one.

phase_mise-versions() {
  heavy_runner_for mise "$CW_MISE"
  local mise=("${HEAVY_RUNNER[@]}" mise)
  local out base="$HEAVY_WORK/mise-versions"
  out="$(cw_out mise-versions)"
  local conf="$base/config"
  mkdir -p "$conf"
  local gh="$HEAVY_TAP_BASE/proxy/$GITHUB_REG"

  # mv_config <registry> [with-github] — this kind's rule first, then the
  # github rules unless told otherwise. Attestations and aqua's signature
  # checks are off: they reach Sigstore, which a closed world cannot.
  mv_config() {
    local mv="$HEAVY_TAP_BASE/proxy/$1/mise-versions"
    {
      printf '[settings]\ngithub_attestations = false\n'
      printf '[settings.aqua]\ncosign = false\nslsa = false\nminisign = false\ngithub_attestations = false\n'
      printf '[settings.url_replacements]\n'
      printf '"regex:^https://mise-versions\\\\.jdx\\\\.dev/(.+)" = "%s/$1"\n' "$mv"
      if [[ "${2:-with-github}" == with-github ]]; then
        printf '"regex:^https://api\\\\.github\\\\.com/repos/(.+)" = "%s/$1"\n' "$gh"
        printf '"regex:^https://github\\\\.com/([^/]+)/([^/]+)/releases/download/([^/]+)/(.+)" = "%s/$1/$2/releases/download/$3/$4"\n' "$gh"
      fi
    } >"$conf/config.toml"
  }
  # mv_fresh — a client with nothing cached: mise remembers remote versions.
  mv_fresh() {
    rm -rf "$base/data" "$base/cache" "$base/state"
    mkdir -p "$base/data" "$base/cache" "$base/state"
  }
  local miseenv=(MISE_DATA_DIR="$base/data" MISE_CACHE_DIR="$base/cache"
                 MISE_CONFIG_DIR="$conf" MISE_STATE_DIR="$base/state" MISE_YES=1)

  # 1. The list, through this instance.
  heavy_log "mise-versions §1: mise ls-remote jq, egress denied"
  mv_config "$MV_REG"; mv_fresh
  heavy_mark mv-list
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" ls-remote jq \
    || { cat "$out" >&2; heavy_fail "mise-versions: ls-remote failed inside the closed world"; }
  grep -qx "$MV_NEWEST" "$out" && grep -qx "$MV_PREV" "$out" \
    || { cat "$out" >&2; heavy_fail "mise-versions: ls-remote did not list $MV_PREV and $MV_NEWEST"; }
  heavy_wire_re_after mv-list "GET /proxy/$MV_REG/mise-versions/(data|tools)/jq[.]toml -> 200" \
    "mise-versions: the version list did not come through this instance"
  heavy_wire_seen_after mv-list "/proxy/$GITHUB_REG/jqlang/jq/releases?" \
    && heavy_fail "mise-versions: mise listed from the backend, so the versions host answer was not used"

  # 2. A block, seen by `latest`.
  heavy_log "mise-versions §2: $MV_NEWEST blocked, mise latest jq"
  heavy_block "$MV_REG" jq "$MV_NEWEST"
  mv_fresh
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" latest jq \
    || { cat "$out" >&2; heavy_fail "mise-versions: mise latest failed"; }
  [[ "$(tail -1 "$out" | tr -d '[:space:]')" == "$MV_PREV" ]] \
    || { cat "$out" >&2; heavy_fail "mise-versions: latest is not $MV_PREV with $MV_NEWEST blocked"; }
  mv_fresh
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" ls-remote jq || true
  grep -qx "$MV_NEWEST" "$out" \
    && { cat "$out" >&2; heavy_fail "mise-versions: ls-remote still lists the blocked $MV_NEWEST"; }

  # 3 and 4. The install picks the allowed version; the beacon stays here.
  heavy_log "mise-versions §3: mise install jq@latest"
  mv_fresh
  heavy_mark mv-install
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install jq@latest \
    || { cat "$out" >&2; heavy_fail "mise-versions: install jq@latest failed inside the closed world"; }
  cw_step "$out.run" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" exec jq@latest -- jq --version \
    || { cat "$out.run" >&2; heavy_fail "mise-versions: the installed jq did not run"; }
  grep -q "jq-$MV_PREV" "$out.run" \
    || { cat "$out.run" >&2; heavy_fail "mise-versions: the installed jq is not $MV_PREV"; }
  # aqua reads the release by tag, then fetches the asset through the API
  # (`releases/assets/{id}`), not through `releases/download/` — measured on
  # mise 2026.9.5.
  heavy_wire_re_after mv-install "GET /proxy/$GITHUB_REG/jqlang/jq/releases/tags/jq-$MV_PREV -> 200" \
    "mise-versions: the jq $MV_PREV release was not resolved through the github registry"
  heavy_wire_re_after mv-install "GET /proxy/$GITHUB_REG/jqlang/jq/releases/(assets/[0-9]+|download/jq-$MV_PREV/[^ ]*) -> 200" \
    "mise-versions: the jq asset did not come through the github registry"
  heavy_wire_seen_after mv-install "jq-$MV_NEWEST" \
    && heavy_fail "mise-versions: a request named the blocked jq-$MV_NEWEST"
  if heavy_wire_wait heavy_wire_re_seen_after mv-install "/proxy/$MV_REG/mise-versions/(t[?]|api/tools/|api/track)"; then
    heavy_wire_re_after mv-install "/proxy/$MV_REG/mise-versions/(t[?]|api/tools/|api/track)[^ ]* -> 204" \
      "mise-versions: the install beacon was not answered 204"
  else
    heavy_log "mise-versions: no beacon on the wire — mise exited before its fire-and-forget request"
  fi
  # The beacon is answered in its handler, which holds no upstream client, so
  # the 204 above is the whole proof on the wire; `mise_versions.rs` asserts
  # the mock upstream saw nothing. Case 5 of the RFC (a cache-hit counter) has
  # no counter to read: version documents are not metered (RFC 0043 §13).
  heavy_unblock "$MV_REG" jq "$MV_NEWEST"

  # 6. The GitHub mirror, refused with the status mise retries elsewhere.
  heavy_log "mise-versions §6: no github rules — the mirror is a 503 and mise asks api.github.com"
  mv_config "$MV_REG" without-github; mv_fresh
  heavy_mark mv-mirror
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" install "jq@$MV_PREV" || true
  heavy_wire_re_after mv-mirror "GET /proxy/$MV_REG/mise-versions/api/github/[^ ]* -> 503" \
    "mise-versions: mise did not ask the mirror, or the mirror did not answer 503"
  heavy_log "mise-versions: with the mirror refused, mise said:"
  heavy_client_said "$out" 'api.github.com|error' 3

  # 7. The age gate, on a registry whose gate sits one day past $MV_NEWEST.
  heavy_log "mise-versions §7: the age gate hides $MV_NEWEST"
  mv_config "$MV_GATED_REG"; mv_fresh
  heavy_mark mv-gate
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${mise[@]}" ls-remote jq \
    || { cat "$out" >&2; heavy_fail "mise-versions: ls-remote through the gated registry failed"; }
  grep -qx "$MV_PREV" "$out" && ! grep -qx "$MV_NEWEST" "$out" \
    || { cat "$out" >&2; heavy_fail "mise-versions: the gate did not hide $MV_NEWEST and keep $MV_PREV"; }
  heavy_wire_seen_after mv-gate "jq-$MV_NEWEST" \
    && heavy_fail "mise-versions: a request named jq-$MV_NEWEST through the gated registry"

  # 7b. The python-build-standalone index (RFC 0043 decision 3, phase 4).
  # With python.compile off, mise 2026.9.5 lists CPython from
  # `tools/python-precompiled-<arch>-<os>.gz` alone
  # (`_list_remote_versions` → `fetch_precompiled_remote_versions`); its pypy
  # index is outside the closed world and is only a warning.
  heavy_log "mise-versions §7b: mise ls-remote python reads the precompiled index"
  mv_config "$MV_REG"; mv_fresh
  local pyenv=(MISE_PYTHON_COMPILE=0)
  heavy_mark mv-py
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${pyenv[@]}" "${mise[@]}" ls-remote python \
    || { cat "$out" >&2; heavy_fail "mise-versions: ls-remote python failed inside the closed world"; }
  heavy_wire_re_after mv-py "GET /proxy/$MV_REG/mise-versions/(data|tools)/python-precompiled-[a-z0-9_-]+[.]gz -> 200" \
    "mise-versions: mise did not read the python index through this instance"
  local py_blocked
  py_blocked="$(grep -E '^[0-9]+[.][0-9]+[.][0-9]+$' "$out" | tail -1)"
  [[ -n "$py_blocked" ]] || { cat "$out" >&2; heavy_fail "mise-versions: ls-remote python listed no stable CPython"; }
  heavy_block "$MV_REG" python "$py_blocked"
  mv_fresh
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "${miseenv[@]}" "${pyenv[@]}" "${mise[@]}" ls-remote python \
    || { cat "$out" >&2; heavy_fail "mise-versions: ls-remote python failed with $py_blocked blocked"; }
  grep -qx "$py_blocked" "$out" \
    && { cat "$out" >&2; heavy_fail "mise-versions: ls-remote python still lists the blocked $py_blocked"; }
  heavy_unblock "$MV_REG" python "$py_blocked"

  heavy_log "CLOSED-WORLD-MISE-VERSIONS-OK (latest is $MV_PREV with $MV_NEWEST blocked or too young; python $py_blocked hidden from the precompiled index)"
  # 8. RFC 0045: the same tool through one auto-wire rule.
  mise_auto_wire_cases
}

# ── RFC 0051: the package allowlist against the real upstreams ───────────────
#
# §6.P observations 5-8: a listed package in and out of its range, a range that
# excludes `latest`, PyPI's spellings, and the bypass role. The refusals made
# before any dial are `authz.sh allowlist`, against an upstream that does not
# resolve; this half needs the real npmjs and pypi.org for its positive arms.
phase_allowlist() {
  heavy_need npm "$NODEJS"
  heavy_need python3 "python3 with venv"
  local reg="npm-allow-$HEAVY_RUN" lo="npm-allowlo-$HEAVY_RUN" py="pypi-allow-$HEAVY_RUN"
  local out rc before after
  out="$(cw_out allowlist)"
  said() {  # file, ere, explanation — fails, unlike heavy_client_said
    local file="$1" ere="$2" why="$3"
    grep -qiE -- "$ere" "$file" 2>/dev/null && return 0
    tail -n 40 "$file" >&2
    heavy_fail "allowlist: $why (nothing matching /$ere/)"
  }
  fetches() {  # registry -> artifact fetches the upstream histogram has seen
    local registry="$1"
    curl -fsS "$HEAVY_BASE/metrics" | awk -v r="registry=\"$registry\"" \
      '/^batlehub_upstream_request_duration_seconds_count/ && index($0, r) && index($0, "operation=\"fetch_artifact\"") { n += $NF } END { print n + 0 }'
  }
  npm_in() {  # registry, token-or-empty, spec, dir -> rc
    local r="$1" token="$2" spec="$3" dir="$HEAVY_WORK/allow-$4"
    mkdir -p "$dir"
    { echo "registry=$HEAVY_TAP_BASE/proxy/$r/"
      [[ -n "$token" ]] && echo "//127.0.0.1:$HEAVY_TAP_PORT/proxy/$r/:_authToken=$token"
      echo "audit=false"; echo "fund=false"; echo "update-notifier=false"; } >"$dir/.npmrc"
    cw_step "$out" "$dir" "${DENY[@]}" npm_config_cache="$dir/cache" \
      npm install --no-save --userconfig "$dir/.npmrc" "$spec"
  }
  heavy_log "npm $(npm --version), python $(python3 --version 2>&1)"

  # 5. A listed package, in and out of its range.
  heavy_mark allow-in
  npm_in "$reg" "" lodash@4.17.21 in \
    || { cat "$out" >&2; heavy_fail "allowlist: lodash@4.17.21 is in range and did not install"; }
  heavy_wire_after allow-in "GET /proxy/$reg/lodash/4.17.21/tarball -> 200" \
    "allowlist: the in-range tarball did not come through the proxy"
  heavy_mark allow-out
  before="$(fetches "$reg")"
  set +e; npm_in "$reg" "" lodash@4.17.20 out; rc=$?; set -e
  after="$(fetches "$reg")"
  [[ $rc -ne 0 ]] || heavy_fail "allowlist: lodash@4.17.20 is out of range and installed"
  heavy_wire_after allow-out "GET /proxy/$reg/lodash -> 200" \
    "allowlist: npm did not read the packument — the listing of a listed name is served whole"
  heavy_wire_after allow-out "GET /proxy/$reg/lodash/4.17.20/tarball -> 403" \
    "allowlist: the out-of-range tarball was not refused with a 403"
  heavy_log "npm's line, as captured: $(grep -m1 'npm error 403' "$out")"
  # npm prints `body.error`, which carries the refusal on a 403 (§15 decision 22).
  said "$out" "package allowlist: version '4.17.20' of 'lodash' is not allowed" \
    "npm did not print the version refusal"
  [[ "$before" == "$after" ]] || heavy_fail \
    "allowlist: the upstream was asked for an artifact ($before -> $after) the allowlist refused"

  # 6. A range that excludes `latest`: npm takes `latest` from the packument,
  #    which still lists it, and is refused (the listing non-goal, observed).
  heavy_mark allow-latest
  set +e; npm_in "$lo" "" lodash latest; rc=$?; set -e
  [[ $rc -ne 0 ]] || heavy_fail "allowlist: npm installed lodash's latest through a range that excludes it"
  heavy_wire_re_after allow-latest "GET /proxy/$lo/lodash/[0-9.]+/tarball -> 403" \
    "allowlist: npm's pick of latest was not refused at its tarball"

  # 7. PyPI: every spelling the server folds is the same package. Raw requests,
  #    because pip normalises before it asks.
  heavy_mark allow-pypi
  local a b
  a="$(curl -fsS "$HEAVY_TAP_BASE/proxy/$py/simple/Python.Dateutil/")" \
    || heavy_fail "allowlist: /simple/Python.Dateutil/ was not served"
  b="$(curl -fsS "$HEAVY_TAP_BASE/proxy/$py/simple/python_dateutil/")" \
    || heavy_fail "allowlist: /simple/python_dateutil/ was not served"
  [[ "$a" == "$b" ]] || heavy_fail "allowlist: two spellings of python-dateutil answered different pages"
  local venv="$HEAVY_WORK/allow-venv"
  python3 -m venv "$venv"
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "$venv/bin/pip" download --no-cache-dir -d "$HEAVY_WORK/allow-dl" \
    -i "$HEAVY_TAP_BASE/proxy/$py/simple/" python-dateutil \
    || { cat "$out" >&2; heavy_fail "allowlist: pip download python-dateutil failed"; }
  set +e
  cw_step "$out" "$HEAVY_WORK" "${DENY[@]}" "$venv/bin/pip" download --no-cache-dir -d "$HEAVY_WORK/allow-dl2" \
    -i "$HEAVY_TAP_BASE/proxy/$py/simple/" reqeusts
  rc=$?
  set -e
  [[ $rc -ne 0 ]] || heavy_fail "allowlist: pip downloaded a name the allowlist does not list"
  heavy_wire_after allow-pypi "GET /proxy/$py/simple/reqeusts/ -> 403" \
    "allowlist: pip's request for the unlisted name was not refused with a 403"
  heavy_log "pip's refusal, as captured: $(grep -m1 -iE '403|error' "$out")"

  # 8. The bypass role is served what nobody else is.
  heavy_mark allow-bypass
  npm_in "$reg" "heavy-admin-token" left-pad@1.3.0 bypass \
    || { cat "$out" >&2; heavy_fail "allowlist: the bypass role was refused an unlisted package"; }

  heavy_log "CLOSED-WORLD-ALLOWLIST-OK (in range served, out of range refused unfetched, latest refused at its tarball, spellings folded, bypass served)"
}

# ── §28. caffeine packs ─────────────────────────────────────────────────────
#
# RFC 0055 §6.P phase 1. The caffeine client does not exist yet (its phase 4
# replaces this with `tests/heavy/caffeine.sh`), so curl is the client, run
# inside the closed world like every other phase's. The kind is local only:
# there is no upstream, so no upstream wire to look at. What is asserted is
# each answer's status *and body*, and the tap's transcript line for every
# request, which proves it reached this instance. The end of the chain is the
# archive: downloaded with egress denied, its SHA-256 the published one and the
# one the metadata states, unpacked, its pack.yaml byte-equal to the published.

CAFFEINE_REG="caffeine-$HEAVY_RUN"

# cf_zst <tar> <out> — zstd with the binary when there is one, else Python ≥
# 3.14's own zstd (as `aw_pack`).
cf_zst() {
  if command -v zstd >/dev/null 2>&1; then
    zstd -q -f -o "$2" "$1"
    return $?
  fi
  python3 -c 'import sys, compression.zstd as z
open(sys.argv[2], "wb").write(z.compress(open(sys.argv[1], "rb").read()))' "$1" "$2"
  return $?
}

# cf_src <name> <version> [pack.yaml tail] — a valid pack's folder on stdout:
# pack.yaml, pipelines/main.yaml and a README, as Rust's `caffeine_pack`.
cf_src() {
  local src
  src="$(mktemp -d "$HEAVY_WORK/cf-src.XXXX")"
  mkdir -p "$src/pipelines"
  printf 'name: %s\nversion: %s\ndescription: the %s pack\n%s' "$1" "$2" "$1" "${3:-}" >"$src/pack.yaml"
  printf 'steps: []\n' >"$src/pipelines/main.yaml"
  printf '# %s\n' "$1" >"$src/README.md"
  echo "$src"
}

# cf_pack <out> <name> <version> [pack.yaml tail] — that folder as a .tar.zst.
cf_pack() {
  local out="$1" src
  src="$(cf_src "$2" "$3" "${4:-}")"
  tar -C "$src" -cf "$out.tar" pack.yaml pipelines README.md
  cf_zst "$out.tar" "$out"
}

# cf_req <body-out> <method> <token|-> <path> [curl args…] — the status on
# stdout, the body in <body-out>. With egress denied: curl is the client.
cf_req() {
  local out="$1" method="$2" token="$3" path="$4"
  shift 4
  local -a auth=()
  [[ "$token" == "-" ]] || auth=(-H "Authorization: Bearer $token")
  "${DENY[@]}" curl -sS -o "$out" -w "$HTTP_CODE_FMT" -X "$method" "${auth[@]}" "$@" \
    "$HEAVY_TAP_BASE/proxy/$CAFFEINE_REG/caffeine/$path"
}

# cf_put <out> <token> <name> <version> <archive> — publish; status on stdout.
cf_put() {
  cf_req "$1" PUT "$2" "$3/$4/$3-$4.tar.zst" \
    -H 'Content-Type: application/zstd' --data-binary "@$5"
}

# cf_json <file> <python expression over `d`> — one value out of a JSON body.
cf_json() {
  python3 -c 'import json, sys; d = json.load(open(sys.argv[1])); print(eval(sys.argv[2]))' "$1" "$2"
}

# cf_refused <label> <want-status> <body> <got-status> <fixed text> — a
# refusal is the status *and* the reason, because a 400 for the wrong reason
# (a mistyped coordinate) would pass on the status alone.
cf_refused() {
  local label="$1" want="$2" body="$3" got="$4" text="$5"
  [[ "$got" == "$want" ]] || { cat "$body" >&2; heavy_fail "caffeine: $label answered $got, expected $want"; }
  grep -qF -- "$text" "$body" \
    || { cat "$body" >&2; heavy_fail "caffeine: $label was refused, but not with '$text'"; }
}

phase_caffeine() {
  local dir="$HEAVY_WORK/caffeine" body code sha meta
  mkdir -p "$dir"
  body="$dir/body.json"

  # 1. Publish, then read the version back as a client would: the list, the
  #    metadata, then the archive.
  cf_pack "$dir/fmt-1.0.0.tar.zst" fmt 1.0.0 $'keywords: [format]\n'
  sha="$(sha256sum "$dir/fmt-1.0.0.tar.zst" | cut -d' ' -f1)"
  heavy_mark caffeine-publish
  code="$(cf_put "$body" "$ADMIN_TOKEN" fmt 1.0.0 "$dir/fmt-1.0.0.tar.zst")"
  [[ "$code" == 201 ]] || { cat "$body" >&2; heavy_fail "caffeine: the publish of fmt 1.0.0 answered $code"; }
  [[ "$(cf_json "$body" 'd["sha256"]')" == "$sha" ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: the publish answer does not state the archive's sha256 $sha"; }
  heavy_wire_re_after caffeine-publish "^PUT /proxy/$CAFFEINE_REG/caffeine/fmt/1[.]0[.]0/fmt-1[.]0[.]0[.]tar[.]zst -> 201" \
    "caffeine: the publish did not reach this instance"

  heavy_mark caffeine-read
  code="$(cf_req "$body" GET - '-/packs/fmt')"
  [[ "$code" == 200 && "$(cf_json "$body" 'd["latest"]')" == 1.0.0 ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: -/packs/fmt answered $code without latest = 1.0.0"; }
  meta="$dir/fmt-1.0.0.json"
  code="$(cf_req "$meta" GET - '-/packs/fmt/1.0.0')"
  [[ "$code" == 200 ]] || { cat "$meta" >&2; heavy_fail "caffeine: the metadata of fmt 1.0.0 answered $code"; }
  [[ "$(cf_json "$meta" '(d["name"], d["version"], d["sha256"], d["keywords"], d["yanked"], d["provenance"]["kind"])')" \
      == "('fmt', '1.0.0', '$sha', ['format'], False, 'publish')" ]] \
    || { cat "$meta" >&2; heavy_fail "caffeine: the metadata of fmt 1.0.0 is not the published pack's"; }
  code="$(cf_req "$dir/got.tar.zst" GET - 'fmt/1.0.0/fmt-1.0.0.tar.zst')"
  [[ "$code" == 200 ]] || heavy_fail "caffeine: the archive of fmt 1.0.0 answered $code"
  [[ "$(sha256sum "$dir/got.tar.zst" | cut -d' ' -f1)" == "$sha" ]] \
    || heavy_fail "caffeine: the archive served is not the one published"
  heavy_wire_re_after caffeine-read "^GET /proxy/$CAFFEINE_REG/caffeine/-/packs/fmt/1[.]0[.]0 -> 200" \
    "caffeine: the metadata read did not reach this instance"
  heavy_wire_re_after caffeine-read "^GET /proxy/$CAFFEINE_REG/caffeine/fmt/1[.]0[.]0/fmt-1[.]0[.]0[.]tar[.]zst -> 200" \
    "caffeine: the archive read did not reach this instance"
  mkdir -p "$dir/unpacked"
  if command -v zstd >/dev/null 2>&1; then
    zstd -q -d -c "$dir/got.tar.zst" | tar -C "$dir/unpacked" -xf -
  else
    python3 -c 'import sys, tarfile
tarfile.open(sys.argv[1], "r:zst").extractall(sys.argv[2], filter="data")' "$dir/got.tar.zst" "$dir/unpacked"
  fi
  grep -qx 'name: fmt' "$dir/unpacked/pack.yaml" && [[ -s "$dir/unpacked/pipelines/main.yaml" ]] \
    || heavy_fail "caffeine: the archive served does not unpack to the published pack"
  heavy_log "CLOSED-WORLD-CAFFEINE-READ-OK (published, listed, described and served back byte-exact: $sha)"

  # 2. Republish: the same bytes are 200 with the stored metadata, other bytes
  #    are 409 and leave the stored sha256 alone.
  heavy_mark caffeine-republish
  code="$(cf_put "$body" "$ADMIN_TOKEN" fmt 1.0.0 "$dir/fmt-1.0.0.tar.zst")"
  [[ "$code" == 200 && "$(cf_json "$body" 'd["sha256"]')" == "$sha" ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: the identical republish answered $code, expected 200 with the stored sha256"; }
  cf_pack "$dir/fmt-other.tar.zst" fmt 1.0.0 $'keywords: [other]\n'
  code="$(cf_put "$body" "$ADMIN_TOKEN" fmt 1.0.0 "$dir/fmt-other.tar.zst")"
  [[ "$code" == 409 ]] || { cat "$body" >&2; heavy_fail "caffeine: a republish with other bytes answered $code, expected 409"; }
  grep -q '"error"' "$body" || { cat "$body" >&2; heavy_fail "caffeine: the 409 carries no error message"; }
  cf_req "$meta" GET - '-/packs/fmt/1.0.0' >/dev/null
  [[ "$(cf_json "$meta" 'd["sha256"]')" == "$sha" ]] \
    || heavy_fail "caffeine: the refused republish changed the stored sha256"

  # 3. Refused archives (§4.4): each with its status and its reason.
  heavy_mark caffeine-refused
  local src
  src="$(cf_src bad 1.0.0)"
  ln -s /etc/passwd "$src/pipelines/link.yaml"
  tar -C "$src" -cf "$dir/link.tar" pack.yaml pipelines
  cf_zst "$dir/link.tar" "$dir/link.tar.zst"
  code="$(cf_put "$body" "$ADMIN_TOKEN" bad 1.0.0 "$dir/link.tar.zst")"
  cf_refused "a symlink entry" 400 "$body" "$code" "only regular files and directories are allowed"

  src="$(cf_src bad 1.0.0)"
  tar -C "$src" -cf "$dir/dup.tar" pack.yaml pipelines
  tar -C "$src" -rf "$dir/dup.tar" pack.yaml
  cf_zst "$dir/dup.tar" "$dir/dup.tar.zst"
  code="$(cf_put "$body" "$ADMIN_TOKEN" bad 1.0.0 "$dir/dup.tar.zst")"
  cf_refused "a duplicate path" 400 "$body" "$code" "pack.yaml: duplicate path"

  python3 -c 'import io, sys, tarfile
with tarfile.open(sys.argv[1], "w", format=tarfile.USTAR_FORMAT) as t:
    for name, data in (("pack.yaml", b"name: bad\nversion: 1.0.0\n"), ("pipelines/main.yaml", b"steps: []\n"), ("../x", b"x")):
        i = tarfile.TarInfo(name); i.size = len(data); t.addfile(i, io.BytesIO(data))' "$dir/dotdot.tar"
  cf_zst "$dir/dotdot.tar" "$dir/dotdot.tar.zst"
  code="$(cf_put "$body" "$ADMIN_TOKEN" bad 1.0.0 "$dir/dotdot.tar.zst")"
  cf_refused "a '..' entry" 400 "$body" "$code" "a '..' segment is not allowed"

  src="$(cf_src bad 1.0.0)"
  rm -r "$src/pipelines"
  tar -C "$src" -cf "$dir/nopipe.tar" pack.yaml README.md
  cf_zst "$dir/nopipe.tar" "$dir/nopipe.tar.zst"
  code="$(cf_put "$body" "$ADMIN_TOKEN" bad 1.0.0 "$dir/nopipe.tar.zst")"
  cf_refused "a pack with no pipelines/" 400 "$body" "$code" "no pipelines/ folder"

  cf_pack "$dir/mismatch.tar.zst" bad 1.0.1
  code="$(cf_put "$body" "$ADMIN_TOKEN" bad 1.0.0 "$dir/mismatch.tar.zst")"
  cf_refused "a coordinate mismatch" 400 "$body" "$code" "pack.yaml version 1.0.1 does not match the coordinate 1.0.0"

  # 65 MiB of zeros, a few KiB compressed: refused as too large unpacked.
  src="$(cf_src bad 1.0.0)"
  head -c $((65 * 1024 * 1024)) /dev/zero >"$src/pipelines/zero.yaml"
  tar -C "$src" -cf "$dir/bomb.tar" pack.yaml pipelines
  rm -r "$src"
  cf_zst "$dir/bomb.tar" "$dir/bomb.tar.zst"
  rm "$dir/bomb.tar"
  code="$(cf_put "$body" "$ADMIN_TOKEN" bad 1.0.0 "$dir/bomb.tar.zst")"
  [[ "$code" == 413 ]] || { cat "$body" >&2; heavy_fail "caffeine: a 65 MiB-unpacked archive answered $code, expected 413"; }

  # A user publishing a version of a pack another publisher owns. Not §6.P
  # obs. 5 (no `releases:publish`): §10 rule 5 gives every `role:user` that
  # verb on a local registry, so ownership is the boundary a user meets.
  cf_pack "$dir/fmt-2.tar.zst" fmt 2.0.0
  code="$(cf_put "$body" cw-aw-denied-token fmt 2.0.0 "$dir/fmt-2.tar.zst")"
  cf_refused "a user's publish of the admin's pack" 403 "$body" "$code" "you are not an owner of 'fmt'"
  code="$(cf_req "$body" GET - 'bad/1.0.0/bad-1.0.0.tar.zst')"
  [[ "$code" == 404 ]] || heavy_fail "caffeine: a refused pack left something behind ($code)"
  code="$(cf_req "$body" GET - 'fmt/2.0.0/fmt-2.0.0.tar.zst')"
  [[ "$code" == 404 ]] || heavy_fail "caffeine: the refused publish of fmt 2.0.0 left something behind ($code)"
  heavy_wire_re_after caffeine-refused "^PUT /proxy/$CAFFEINE_REG/caffeine/fmt/2[.]0[.]0/fmt-2[.]0[.]0[.]tar[.]zst -> 403" \
    "caffeine: the non-owner's publish was not refused by this instance"
  heavy_log "CLOSED-WORLD-CAFFEINE-REFUSED-OK (symlink, duplicate, '..', no pipelines, mismatch: 400; bomb: 413; not the owner: 403; nothing stored)"

  # 4. `requires` is checked at publish: held is accepted and recorded; not
  #    held, or a git source, is refused listing it.
  heavy_mark caffeine-requires
  cf_pack "$dir/site.tar.zst" site 1.0.0 $'requires:\n  fmt: { hub: fmt, version: 1.0.0 }\n'
  code="$(cf_put "$body" "$ADMIN_TOKEN" site 1.0.0 "$dir/site.tar.zst")"
  [[ "$code" == 201 ]] || { cat "$body" >&2; heavy_fail "caffeine: a pack requiring a held fmt 1.0.0 answered $code"; }
  [[ "$(cf_json "$body" 'd["requires"]')" == "{'fmt': {'hub': 'fmt', 'version': '1.0.0'}}" ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: the dependent pack's requires is not the one published"; }
  cf_pack "$dir/site-missing.tar.zst" site 1.1.0 $'requires:\n  fmt: { hub: fmt, version: 9.9.9 }\n'
  code="$(cf_put "$body" "$ADMIN_TOKEN" site 1.1.0 "$dir/site-missing.tar.zst")"
  cf_refused "a requires not held" 400 "$body" "$code" "fmt (hub: fmt @ 9.9.9)"
  cf_pack "$dir/site-git.tar.zst" site 1.1.0 $'requires:\n  tools: { git: https://github.com/acme/tools, ref: v0.3.0 }\n'
  code="$(cf_put "$body" "$ADMIN_TOKEN" site 1.1.0 "$dir/site-git.tar.zst")"
  cf_refused "a git requires" 400 "$body" "$code" "a hub version can only require hub packs"
  heavy_log "CLOSED-WORLD-CAFFEINE-REQUIRES-OK (a held dependency accepted; a missing one and a git one refused, listed)"

  # 5. Yank through the admin route: still described and served, never latest.
  cf_pack "$dir/fmt-1.1.0.tar.zst" fmt 1.1.0
  code="$(cf_put "$body" "$ADMIN_TOKEN" fmt 1.1.0 "$dir/fmt-1.1.0.tar.zst")"
  [[ "$code" == 201 ]] || { cat "$body" >&2; heavy_fail "caffeine: the publish of fmt 1.1.0 answered $code"; }
  cf_req "$body" GET - '-/packs/fmt' >/dev/null
  [[ "$(cf_json "$body" 'd["latest"]')" == 1.1.0 ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: fmt 1.1.0 is not latest once published"; }
  heavy_mark caffeine-yank
  code="$(curl -sS -o "$body" -w "$HTTP_CODE_FMT" -X POST -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H 'Content-Type: application/json' \
    --data '{"packages":[{"name":"fmt","version":"1.1.0"}]}' \
    "$HEAVY_TAP_BASE/api/v1/admin/registries/$CAFFEINE_REG/bulk-yank")"
  [[ "$code" == 200 && "$(cf_json "$body" 'd["succeeded"]')" == 1 ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: the yank of fmt 1.1.0 answered $code"; }
  code="$(cf_req "$body" GET - '-/packs/fmt')"
  [[ "$code" == 200 && "$(cf_json "$body" '(d["latest"], [(v["version"], v["yanked"]) for v in d["versions"]])')" \
      == "('1.0.0', [('1.1.0', True), ('1.0.0', False)])" ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: after the yank, -/packs/fmt does not list 1.1.0 yanked with latest 1.0.0"; }
  code="$(cf_req "$body" GET - '-/packs/fmt/1.1.0')"
  [[ "$code" == 200 && "$(cf_json "$body" 'd["yanked"]')" == True ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: the yanked version's metadata answered $code without yanked: true"; }
  code="$(cf_req "$dir/yanked.tar.zst" GET - 'fmt/1.1.0/fmt-1.1.0.tar.zst')"
  [[ "$code" == 200 ]] && cmp -s "$dir/yanked.tar.zst" "$dir/fmt-1.1.0.tar.zst" \
    || heavy_fail "caffeine: a yanked version's archive is no longer served ($code), so a lock pinning it breaks"
  heavy_wire_re_after caffeine-yank "^GET /proxy/$CAFFEINE_REG/caffeine/fmt/1[.]1[.]0/fmt-1[.]1[.]0[.]tar[.]zst -> 200" \
    "caffeine: the yanked archive read did not reach this instance"

  cf_import_phase "$dir"
  heavy_log "CLOSED-WORLD-CAFFEINE-OK (publish, read, republish, refusals, requires, yank and import, curl with egress denied)"
}

# cf_import <body-out> <token> <json body> — POST an import; status on stdout.
cf_import() {
  "${DENY[@]}" curl -sS -o "$1" -w "$HTTP_CODE_FMT" -X POST -H "Authorization: Bearer $2" \
    -H 'Content-Type: application/json' --data "$3" \
    "$HEAVY_TAP_BASE/api/v1/admin/registries/$CAFFEINE_REG/caffeine/import"
}

# cf_forge_quiet <label> <log-lines-before> <pattern> — the loopback forge
# received no request matching <pattern> since <log-lines-before>.
cf_forge_quiet() {
  tail -n +"$(($2 + 1))" "$AW_LOG" | grep -q -- "$3" \
    && { cat "$AW_LOG" >&2; heavy_fail "caffeine: $1 reached the forge ($3)"; }
  return 0
}

# RFC 0055 §6.P obs. 6–8: import from `aw-forge`, a Forgejo played by the
# loopback `aw_fixture.py`. The fixture serves files, so the repo is written
# here: a tag, a name that is both a tag and a branch, and the archive of the
# tag's commit with Forgejo's single top folder.
cf_import_phase() {
  local dir="$1" body="$1/import.json" code sha before src
  local commit="0055005500550055005500550055005500550055"
  local api="$AW_ROOT/api/v1/repos/acme/notify"
  mkdir -p "$api/tags" "$api/branches" "$AW_ROOT/acme/notify/archive" "$dir/forge/notify"
  printf '{"name":"v2.1.0","commit":{"sha":"%s","created":"2026-12-01T00:00:00Z"}}' "$commit" >"$api/tags/v2.1.0"
  printf '{"name":"both","commit":{"sha":"%s","created":"2026-12-01T00:00:00Z"}}' "$commit" >"$api/tags/both"
  printf '{"name":"both","commit":{"id":"%s","timestamp":"2026-12-01T00:00:00Z"}}' "$commit" >"$api/branches/both"
  src="$(cf_src notify 2.1.0)"
  cp -r "$src/." "$dir/forge/notify/"
  tar -C "$dir/forge" -czf "$AW_ROOT/acme/notify/archive/$commit.tar.gz" notify

  # 6. Import at a tag: provenance names the tag's commit; again, the same sha256.
  heavy_mark caffeine-import
  code="$(cf_import "$body" "$ADMIN_TOKEN" "{\"from\":\"$AW_FORGE_REG\",\"repo\":\"acme/notify\",\"ref\":\"v2.1.0\",\"name\":\"notify\"}")"
  [[ "$code" == 201 ]] || { cat "$body" >&2; heavy_fail "caffeine: the import of acme/notify@v2.1.0 answered $code"; }
  [[ "$(cf_json "$body" '(d["created"], d["pack"]["version"], d["pack"]["provenance"]["kind"], d["pack"]["provenance"]["commit"], d["pack"]["provenance"]["ref"])')" \
      == "(True, '2.1.0', 'import', '$commit', 'v2.1.0')" ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: the imported version does not record the tag's commit"; }
  sha="$(cf_json "$body" 'd["pack"]["sha256"]')"
  grep -q "^GET /acme/notify/archive/$commit[.]tar[.]gz" "$AW_LOG" \
    || { cat "$AW_LOG" >&2; heavy_fail "caffeine: the import never fetched the commit's archive from the forge"; }
  code="$(cf_import "$body" "$ADMIN_TOKEN" "{\"from\":\"$AW_FORGE_REG\",\"repo\":\"acme/notify\",\"ref\":\"v2.1.0\",\"name\":\"notify\"}")"
  [[ "$code" == 200 && "$(cf_json "$body" '(d["created"], d["pack"]["sha256"])')" == "(False, '$sha')" ]] \
    || { cat "$body" >&2; heavy_fail "caffeine: a second import of the same commit answered $code, not 200 with sha256 $sha"; }
  code="$(cf_req "$dir/imported.tar.zst" GET - 'notify/2.1.0/notify-2.1.0.tar.zst')"
  [[ "$code" == 200 && "$(sha256sum "$dir/imported.tar.zst" | cut -d' ' -f1)" == "$sha" ]] \
    || heavy_fail "caffeine: the imported archive is not served byte-exact ($code)"
  heavy_wire_re_after caffeine-import "^POST /api/v1/admin/registries/$CAFFEINE_REG/caffeine/import -> 201" \
    "caffeine: the import did not reach this instance"
  heavy_log "CLOSED-WORLD-CAFFEINE-IMPORT-OK (acme/notify@v2.1.0 → commit $commit, sha256 $sha, twice)"

  # 7. Rights and allowlist first: no request reaches the forge for any of them.
  before="$(wc -l <"$AW_LOG")"
  code="$(cf_import "$body" cw-aw-denied-token "{\"from\":\"$AW_FORGE_REG\",\"repo\":\"acme/notify\",\"ref\":\"v2.1.0\",\"name\":\"notify\"}")"
  cf_refused "an import of another owner's pack" 403 "$body" "$code" "you are not an owner of 'notify'"
  code="$(cf_import "$body" cw-aw-denied-token "{\"from\":\"$AW_FORGE_REG\",\"repo\":\"acme/notify\",\"ref\":\"v2.1.0\",\"name\":\"notify-fork\"}")"
  cf_refused "an import without source:read in the forge registry" 403 "$body" "$code" "source:read on acme/notify in $AW_FORGE_REG is required"
  code="$(cf_import "$body" "$ADMIN_TOKEN" "{\"from\":\"$AW_FORGE_REG\",\"repo\":\"acme/other\",\"ref\":\"v2.1.0\",\"name\":\"other\"}")"
  cf_refused "an import outside import_repos" 404 "$body" "$code" "does not import from $AW_FORGE_REG:acme/other"
  cf_forge_quiet "a refused import" "$before" "acme/"

  # 8. A bare SHA never reaches the forge; a name both tag and branch is
  #    looked up, refused, and its archive never fetched.
  code="$(cf_import "$body" "$ADMIN_TOKEN" "{\"from\":\"$AW_FORGE_REG\",\"repo\":\"acme/notify\",\"ref\":\"$commit\",\"name\":\"notify\"}")"
  [[ "$code" == 400 ]] || { cat "$body" >&2; heavy_fail "caffeine: an import at a bare SHA answered $code, expected 400"; }
  cf_forge_quiet "an import at a bare SHA" "$before" "acme/"
  code="$(cf_import "$body" "$ADMIN_TOKEN" "{\"from\":\"$AW_FORGE_REG\",\"repo\":\"acme/notify\",\"ref\":\"both\",\"name\":\"notify\"}")"
  cf_refused "an import at a name both tag and branch" 400 "$body" "$code" "is both a tag and a branch"
  cf_forge_quiet "an ambiguous import" "$before" "/archive/"
  heavy_log "CLOSED-WORLD-CAFFEINE-IMPORT-REFUSED-OK (not the owner, no source:read: 403; outside import_repos: 404; bare SHA, tag and branch: 400; no archive fetched)"
}

# ── git: a forge's [git] facet (RFC 0056 §6.9) ──────────────────────────────
#
# Not a kind — the github kind's git facet — so the phase is claimed by hand in
# `registry_kind_coverage.rs`. Two clients through one `insteadOf` rule: git
# (protocol v2) clones the repository, then cargo (libgit2, protocol v0)
# resolves a `git =` dependency on it, builds, and runs a program whose only
# code path is the dependency's macro expansion. Both read the rule from the
# run's own config — libgit2 only from `$HOME/.gitconfig` — with no askpass, no
# prompt and none of the user's git configuration (signing, helpers).

phase_git() {
  heavy_need git "git"
  heavy_need cargo "cargo (libgit2, protocol v0)"
  local proxy="$HEAVY_TAP_BASE/proxy/$GIT_REG" root="$HEAVY_WORK/git-cw" out head
  out="$(cw_out git)"
  rm -rf "$root"
  mkdir -p "$root/home" "$root/app/src"
  printf '[url "%s/%s"]\n\tinsteadOf = https://github.com/%s\n' "$proxy" "$GIT_REPO" "$GIT_REPO" \
    > "$root/gitconfig"
  cp "$root/gitconfig" "$root/home/.gitconfig"
  local gitenv=(env -u GIT_ASKPASS -u SSH_ASKPASS -u VSCODE_GIT_ASKPASS_MAIN -u VSCODE_GIT_ASKPASS_NODE
                HOME="$root/home" GIT_CONFIG_GLOBAL="$root/gitconfig" GIT_CONFIG_NOSYSTEM=1
                GIT_TERMINAL_PROMPT=0)

  heavy_mark git
  heavy_log "git clone https://github.com/$GIT_REPO, with egress denied"
  cw_step "$out" "$root" "${DENY[@]}" "${gitenv[@]}" git clone -q "https://github.com/$GIT_REPO" clone \
    || { cat "$out" >&2; heavy_fail "git: the clone failed inside the closed world"; }
  heavy_wire_re_after git "GET /proxy/$GIT_REG/$GIT_REPO/info/refs[?]service=git-upload-pack -> 200" \
    "git: the clone's advertisement did not come from this instance"
  heavy_wire_re_after git "POST /proxy/$GIT_REG/$GIT_REPO/git-upload-pack -> 200" \
    "git: the clone's pack did not come from this instance"
  git -C "$root/clone" fsck --strict >"$out" 2>&1 || { cat "$out" >&2; heavy_fail "git: git fsck failed on the clone"; }
  head="$(git -C "$root/clone" rev-parse HEAD)"

  cat >"$root/app/Cargo.toml" <<TOML
[package]
name = "closed-world-git"
version = "0.1.0"
edition = "2021"

[dependencies]
cfg-if = { git = "https://github.com/$GIT_REPO" }
TOML
  cat >"$root/app/src/main.rs" <<'RUST'
cfg_if::cfg_if! {
    if #[cfg(any(unix, windows))] {
        fn which() -> &'static str { "cfg-if" }
    } else {
        fn which() -> &'static str { "no-branch" }
    }
}

fn main() {
    println!("CLOSED-WORLD-RAN {}", which());
}
RUST
  heavy_mark git-cargo
  heavy_log "cargo run with a git = dependency (libgit2), with egress denied"
  cw_step "$out" "$root/app" "${DENY[@]}" "${gitenv[@]}" CARGO_HOME="$root/cargo" \
    RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_NET_GIT_FETCH_WITH_CLI=false CARGO_TARGET_DIR="$root/target" cargo run -q \
    || { cat "$out" >&2; heavy_fail "git: cargo could not build against the git dependency inside the closed world"; }
  heavy_wire_re_after git-cargo "POST /proxy/$GIT_REG/$GIT_REPO([.]git)?/git-upload-pack -> 200" \
    "git: cargo's libgit2 fetch did not come through this instance"
  cw_ran git "$out" "cfg-if"
  grep -qF "git+https://github.com/$GIT_REPO#$head" "$root/app/Cargo.lock" \
    || { cat "$root/app/Cargo.lock" >&2; heavy_fail "git: Cargo.lock does not pin the commit the instance advertised ($head)"; }
  heavy_log "CLOSED-WORLD-GIT-OK ($GIT_REPO at $head, cloned by git and built by cargo)"
}

# ── §27. Hugging Face Hub (RFC 0058 phases 1–7) ────────────────────────────────
#
# `hf` and `huggingface_hub` with `hf_xet` installed, pointed at the instance
# through `HF_ENDPOINT`, against the real huggingface.co: the cases of
# RFC 0058 §6.8 (1–10, 30, 31), plus 20 and 22 on the Xet read side (a
# registry whose `xet_above_bytes` is under a small Xet-backed file) and 18 on
# a hybrid registry with no upstream token. The client never reaches the Hub, its CDN or
# the Xet CAS — the closed world sees to that — so a download that succeeds is
# one the instance answered whole, with every `xetHash` stripped (no
# `xet-read-token` request ever reaches it). What happens between the instance
# and the Hub is not on this tap; where a case says "no upstream request", the
# instance's own upstream histogram is what is compared.
#
# No "and it ran" banner: a model is weights, not a program. What is asserted
# instead is what a pull owes — every LFS blob in the client's cache hashes to
# the name the tree gave it, and the snapshot is pinned to the commit the
# instance resolved.

# hf_upstream_calls <registry> — every upstream call the instance has timed
# for <registry> (documents and files), from its own histogram.
hf_upstream_calls() {
  local reg="$1"
  curl -fsS "$HEAVY_BASE/metrics" | awk -v r="registry=\"$reg\"" \
    '/^batlehub_upstream_request_duration_seconds_count/ && index($0, r) { n += $NF } END { print n + 0 }'
}

# hf_cache_hits <registry> — `batlehub_artifact_cache_hits_total` for it.
hf_cache_hits() {
  local reg="$1"
  curl -fsS "$HEAVY_BASE/metrics" | awk -v r="registry=\"$reg\"" \
    '/^batlehub_artifact_cache_hits_total/ && index($0, r) { n += $NF } END { print n + 0 }'
}

phase_huggingface() {
  heavy_need uv "uv (https://docs.astral.sh/uv/)"
  local dir="$HEAVY_WORK/hf" venv="$HEAVY_WORK/hf-venv" out
  local repo="hf-internal-testing/tiny-random-bert"
  out="$(cw_out huggingface)"
  mkdir -p "$dir"

  # Built *before* the world closes, as `ansible`'s is: the client's own wheels
  # come from PyPI, which is not what this phase proves.
  uv venv --quiet "$venv" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "huggingface: creating the virtualenv failed"; }
  uv pip install --quiet --python "$venv/bin/python" \
    "huggingface_hub==$HF_HUB_VERSION" "hf_xet==$HF_XET_VERSION" \
    "transformers==$HF_TRANSFORMERS_VERSION" >>"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "huggingface: installing huggingface_hub==$HF_HUB_VERSION, hf_xet==$HF_XET_VERSION and transformers==$HF_TRANSFORMERS_VERSION failed"; }
  "$venv/bin/python" -c 'import hf_xet' >>"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "huggingface: hf_xet is not importable — case 1 would not prove the Xet hints are stripped"; }

  # hf_env <registry> <home> — the client's environment: the instance as
  # HF_ENDPOINT, a cache of its own, no token unless the step adds one, and
  # the 60 s read timeout the Setup Guide recommends (§14 q58).
  hf_env() {
    printf '%s\n' "HF_ENDPOINT=$HEAVY_TAP_BASE/proxy/$1" "HF_HOME=$dir/$2" \
      "HF_HUB_CACHE=$dir/$2/hub" "XDG_CACHE_HOME=$dir/$2/xdg" \
      "HF_HUB_DISABLE_IMPLICIT_TOKEN=1" "HF_HUB_DISABLE_TELEMETRY=1" \
      "HF_HUB_DOWNLOAD_TIMEOUT=60" "HF_HUB_ETAG_TIMEOUT=60"
  }
  hf_run() {  # <registry> <home> <argv…> → the client's exit code; output to $out
    local reg="$1" home="$2"
    shift 2
    local envs
    mapfile -t envs < <(hf_env "$reg" "$home")
    cw_step "$out" "$dir" env -u HF_TOKEN "${DENY[@]}" "${envs[@]}" "$@"
  }
  hf_refused() {  # <why> <fixed text> — the client's output names the refusal
    local why="$1" text="$2"
    grep -qF -- "$text" "$out" || { tail -n 40 "$out" >&2; heavy_fail "huggingface: $why (no \"$text\" in the client's output)"; }
  }

  # Case 1: a whole repository with hf_xet installed, from the instance only.
  heavy_mark huggingface
  heavy_log "case 1: hf download $repo, hf_xet installed, egress denied"
  hf_run "$HF_REG" c1 "$venv/bin/hf" download "$repo" \
    || { cat "$out" >&2; heavy_fail "huggingface: hf download failed inside the closed world"; }
  heavy_wire_re_after huggingface "GET /proxy/$HF_REG/api/models/$repo/revision/main -> 200" \
    "huggingface: the repository's revision document did not come from this instance"
  heavy_wire_re_after huggingface "GET /proxy/$HF_REG/$repo/resolve/[0-9a-f]{40}/config[.]json -> 200" \
    "huggingface: config.json was not served by this instance at a commit"
  [[ "$(heavy_wire_count_after huggingface "xet-read-token")" == 0 ]] \
    || heavy_fail "huggingface: the client asked for a Xet read token — an xetHash reached it"
  local blob bad=0 blobs=0
  for blob in "$dir"/c1/hub/models--hf-internal-testing--tiny-random-bert/blobs/*; do
    [[ "$(basename "$blob")" =~ ^[0-9a-f]{64}$ ]] || continue
    blobs=$((blobs + 1))
    [[ "$(sha256sum "$blob" | cut -d' ' -f1)" == "$(basename "$blob")" ]] || { echo "bad: $blob" >&2; bad=1; }
  done
  [[ "$blobs" -gt 0 && "$bad" == 0 ]] \
    || heavy_fail "huggingface: $blobs LFS blob(s) in the client's cache, and not every one hashes to its lfs.oid"

  # Case 2: a branch, pinned to the commit the instance resolved.
  heavy_mark huggingface-ref
  heavy_log "case 2 and 31: --revision main resolves to a commit, MUTABLE_REF warned"
  hf_run "$HF_REG" c2 "$venv/bin/hf" download "$repo" config.json --revision main \
    || { cat "$out" >&2; heavy_fail "huggingface: hf download --revision main failed"; }
  local sha pinned headers
  sha="$(curl -fsS "$HEAVY_BASE/proxy/$HF_REG/api/models/$repo/revision/main" \
    | "$venv/bin/python" -c 'import json,sys; print(json.load(sys.stdin)["sha"])')"
  pinned="$(cat "$dir/c2/hub/models--hf-internal-testing--tiny-random-bert/refs/main")"
  [[ "$pinned" == "$sha" ]] \
    || heavy_fail "huggingface: the client's refs/main is '$pinned', the instance's revision/main is '$sha'"
  headers="$(curl -fsS -o /dev/null -D - "$HEAVY_BASE/proxy/$HF_REG/$repo/resolve/main/config.json")"
  grep -qi "^x-repo-commit: $sha" <<<"$headers" \
    || { echo "$headers" >&2; heavy_fail "huggingface: X-Repo-Commit is not the resolved commit"; }
  grep -qi '^x-batlehub-ref-kind: branch' <<<"$headers" \
    || { echo "$headers" >&2; heavy_fail "huggingface: X-BatleHub-Ref-Kind does not say branch"; }
  # Case 31: `huggingface_hub` logs `X-HF-Warning` once per topic.
  hf_refused "the MUTABLE_REF warning did not reach the client from X-HF-Warning" "MUTABLE_REF"

  # Case 3: a second client, empty cache, served from storage.
  local calls hits files
  calls="$(hf_upstream_calls "$HF_REG")" hits="$(hf_cache_hits "$HF_REG")"
  files="$(find "$dir/c1/hub/models--hf-internal-testing--tiny-random-bert/snapshots" -type f -o -type l | wc -l)"
  heavy_log "case 3: the same download from an empty cache, $files file(s) from storage"
  hf_run "$HF_REG" c3 "$venv/bin/hf" download "$repo" \
    || { cat "$out" >&2; heavy_fail "huggingface: the second hf download failed"; }
  [[ "$(( $(hf_cache_hits "$HF_REG") - hits ))" -ge "$files" ]] \
    || heavy_fail "huggingface: the second download did not hit the cache once per file ($files)"
  local fetched
  fetched="$(curl -fsS "$HEAVY_BASE/metrics" | awk -v r="registry=\"$HF_REG\"" \
    '/^batlehub_upstream_request_duration_seconds_count/ && index($0, r) && index($0, "operation=\"fetch_artifact\"") { n += $NF } END { print n + 0 }')"
  heavy_log "upstream calls before/after case 3: $calls / $(hf_upstream_calls "$HF_REG") (fetch_artifact total $fetched)"

  # Case 4: a name outside the allowlist, refused before any upstream call.
  heavy_log "case 4: openai-community/gpt2 outside package_allowlist"
  calls="$(hf_upstream_calls "$HF_ALLOW_REG")"
  hf_run "$HF_ALLOW_REG" c4 "$venv/bin/python" -c \
    'from huggingface_hub import hf_hub_download; hf_hub_download("openai-community/gpt2", "config.json")' \
    && heavy_fail "huggingface: a repository outside the allowlist was downloaded"
  hf_refused "the allowlist refusal was not the client's error" "403 Forbidden"
  hf_refused "the allowlist refusal did not name the allowlist" "allowlist"
  [[ "$(hf_upstream_calls "$HF_ALLOW_REG")" == "$calls" ]] \
    || heavy_fail "huggingface: a refused name still cost an upstream request"

  # Case 9: the legacy name is canonicalised before the allowlist reads it.
  heavy_log "case 9: gpt2 admitted by an allowlist naming only openai-community/*"
  hf_run "$HF_OC_REG" c9 "$venv/bin/python" -c \
    'from huggingface_hub import hf_hub_download; print(hf_hub_download("gpt2", "config.json"))' \
    || { cat "$out" >&2; heavy_fail "huggingface: gpt2 was refused by an allowlist naming openai-community/*"; }

  # Case 5: pickle = "deny" — the pickle file is not listed and not served.
  # `allow_patterns` keeps the pull to the files the case is about: gpt2's
  # repository also holds TF, Flax, Rust and ONNX weights the case is not.
  heavy_log "case 5: pickle = \"deny\", snapshot_download(openai-community/gpt2)"
  hf_run "$HF_REG" c5 "$venv/bin/python" -c '
from huggingface_hub import snapshot_download
import os, sys
path = snapshot_download("openai-community/gpt2", allow_patterns=["*.json", "*.bin", "*.safetensors"])
names = set(os.listdir(path))
print("snapshot:", sorted(names))
sys.exit(0 if "model.safetensors" in names and "pytorch_model.bin" not in names else 3)
' || { cat "$out" >&2; heavy_fail "huggingface: the snapshot lacks model.safetensors or holds pytorch_model.bin"; }
  # The snapshot above fetched what it was allowed to; the two refusals
  # below must not fetch anything more.
  fetched="$(curl -fsS "$HEAVY_BASE/metrics" | awk -v r="registry=\"$HF_REG\"" \
    '/^batlehub_upstream_request_duration_seconds_count/ && index($0, r) && index($0, "operation=\"fetch_artifact\"") { n += $NF } END { print n + 0 }')"
  hf_run "$HF_REG" c5 "$venv/bin/python" -c \
    'from huggingface_hub import hf_hub_download; hf_hub_download("openai-community/gpt2", "pytorch_model.bin")' \
    && heavy_fail "huggingface: pytorch_model.bin was served under pickle = \"deny\""
  hf_refused "the pickle refusal did not say why" "PICKLE_WEIGHTS"

  # Case 6: a gated repository, refused by this instance before any resolve.
  heavy_log "case 6: gated = \"deny\", a gated repository's config.json"
  hf_run "$HF_REG" c6 "$venv/bin/python" -c \
    'from huggingface_hub import hf_hub_download; hf_hub_download("meta-llama/Llama-3.2-1B", "config.json")' \
    && heavy_fail "huggingface: a gated repository was served under gated = \"deny\""
  hf_refused "the gated refusal was not this instance's" "gated"
  [[ "$(curl -fsS "$HEAVY_BASE/metrics" | awk -v r="registry=\"$HF_REG\"" \
      '/^batlehub_upstream_request_duration_seconds_count/ && index($0, r) && index($0, "operation=\"fetch_artifact\"") { n += $NF } END { print n + 0 }')" \
      == "$fetched" ]] \
    || heavy_fail "huggingface: a refused pickle or gated file still cost an upstream file fetch"

  # Case 7: a tag blocked by its name leaves `refs` and is refused on resolve.
  # bloom-560m is the smallest public repository found carrying a tag.
  local tagged="bigscience/bloom-560m" tag="gs555750"
  heavy_log "case 7: tag $tag of $tagged in the block list"
  local list_tags="from huggingface_hub import HfApi; print(' '.join(t.name for t in HfApi().list_repo_refs('$tagged').tags))"
  hf_run "$HF_REG" c7 "$venv/bin/python" -c "$list_tags" \
    || { cat "$out" >&2; heavy_fail "huggingface: list_repo_refs($tagged) failed"; }
  grep -qw -- "$tag" "$out" \
    || { tail -n 20 "$out" >&2; heavy_fail "huggingface: $tagged no longer carries $tag upstream — pick another tagged repository"; }
  heavy_block "$HF_REG" "$tagged" "$tag"
  hf_run "$HF_REG" c7 "$venv/bin/python" -c "$list_tags" \
    || { cat "$out" >&2; heavy_fail "huggingface: list_repo_refs($tagged) failed after the block"; }
  grep -qw -- "$tag" "$out" \
    && { tail -n 20 "$out" >&2; heavy_fail "huggingface: list_repo_refs still names the blocked tag $tag"; }
  hf_run "$HF_REG" c7 "$venv/bin/hf" download "$tagged" config.json --revision "$tag" \
    && heavy_fail "huggingface: a blocked tag was downloaded"
  hf_refused "the tag refusal was not the client's error" "403 Forbidden"
  hf_refused "the tag refusal did not name the tag" "blocked: ref '$tag'"
  heavy_unblock "$HF_REG" "$tagged" "$tag"

  # Case 30: a Hugging Face token is told it is the wrong token, outside the
  # IP ban — the next anonymous read from this address still answers.
  heavy_log "case 30: HF_TOKEN=hf_… refused with the instruction"
  hf_run "$HF_REG" c30 env HF_HUB_DISABLE_IMPLICIT_TOKEN=0 HF_TOKEN="hf_$(printf 'a%.0s' $(seq 1 34))" "$venv/bin/hf" download "$repo" config.json \
    && heavy_fail "huggingface: a Hugging Face token was accepted"
  hf_refused "the hf_ token refusal did not carry the instruction" "batlehub-cli auth token"
  for _ in 1 2 3 4 5 6; do
    hf_run "$HF_REG" c30 env HF_HUB_DISABLE_IMPLICIT_TOKEN=0 HF_TOKEN="hf_$(printf 'b%.0s' $(seq 1 34))" "$venv/bin/hf" download "$repo" config.json || true
  done
  [[ "$(curl -s -o /dev/null -w "$HTTP_CODE_FMT" "$HEAVY_BASE/proxy/$HF_REG/api/models/$repo/revision/main")" == 200 ]] \
    || heavy_fail "huggingface: repeated hf_ tokens got this address banned"

  # Case 10: a dataset, served where `repo_types` names it and refused where
  # it does not — refused by this instance, not by an allowlist.
  local dataset="hf-internal-testing/fixtures_image_utils"
  heavy_mark huggingface-dataset
  heavy_log "case 10: hf download --repo-type dataset $dataset README.md"
  hf_run "$HF_REG" c10 "$venv/bin/hf" download --repo-type dataset "$dataset" README.md \
    || { cat "$out" >&2; heavy_fail "huggingface: a dataset was refused by repo_types = [\"model\", \"dataset\"]"; }
  heavy_wire_re_after huggingface-dataset "/proxy/$HF_REG/datasets/$dataset/resolve/[^ ]*README[.]md -> 200" \
    "huggingface: the dataset's README.md was not served by this instance"
  hf_run "$HF_STALE_REG" c10b "$venv/bin/hf" download --repo-type dataset "$dataset" README.md \
    && heavy_fail "huggingface: a dataset was served by repo_types = [\"model\"]"
  heavy_wire_re_after huggingface-dataset "/proxy/$HF_STALE_REG/(api/)?datasets/$dataset/[^ ]* -> 404" \
    "huggingface: the dataset was not refused with a 404 by repo_types = [\"model\"]"
  refusal="$(curl -sS "$HEAVY_BASE/proxy/$HF_STALE_REG/api/datasets/$dataset/revision/main")"
  grep -qF "(repo_types)" <<<"$refusal" \
    || heavy_fail "huggingface: the refusal on $HF_STALE_REG does not name repo_types"

  # Cases 20 and 22 against the real Hub (RFC 0058 §6.8, §16.7): a Xet-backed
  # file above `hf-xet`'s lowered `xet_above_bytes`, reconstructed by a real
  # `hf_xet` from this instance only — the CAS token, the reconstruction and
  # every xorb range — while this instance read them from the Hub's CAS. The
  # closed world is the proof the client went nowhere else: a request to
  # cas-server.xethub.hf.co or a CDN would be refused, and logged.
  local xrepo="hf-internal-testing/tiny-random-gpt2" xoid xpath refused0 verified0 got
  heavy_mark huggingface-xet
  heavy_log "case 20: hf_hub_download($xrepo, model.safetensors) through hf_xet, xet_above_bytes = 100000"
  xoid="$(curl -fsS "$HEAVY_BASE/proxy/$HF_XET_REG/api/models/$xrepo/tree/main" \
    | "$venv/bin/python" -c 'import json, sys; print(next(e["lfs"]["oid"] for e in json.load(sys.stdin) if e["path"] == "model.safetensors"))')" \
    || heavy_fail "huggingface: the tree of $xrepo did not name model.safetensors's lfs.oid"
  refused0="$(wc -l <"$CLOSED_PROXY_REFUSED")"
  verified0="$(curl -fsS "$HEAVY_BASE/metrics" | awk -v r="registry=\"$HF_XET_REG\"" \
    '/^batlehub_xet_file_pass_total/ && index($0, r) && index($0, "outcome=\"verified\"") { n += $NF } END { print n + 0 }')"
  hf_run "$HF_XET_REG" c20 env -u HF_HUB_DISABLE_TELEMETRY HF_XET_CACHE="$dir/c20/xet" "$venv/bin/python" -c "
import os
from huggingface_hub import hf_hub_download
print('HF-PATH', os.path.realpath(hf_hub_download('$xrepo', 'model.safetensors')))" \
    || { cat "$out" >&2; heavy_fail "huggingface: hf_xet could not reconstruct $xrepo's model.safetensors through the instance"; }
  xpath="$(awk '/^HF-PATH /{print $2}' "$out")"
  got="$(sha256sum "$xpath" | cut -d' ' -f1)"
  [[ "$got" == "$xoid" ]] || heavy_fail "huggingface: the Xet file hashes to $got, its lfs.oid is $xoid"
  heavy_wire_re_after huggingface-xet "GET /proxy/$HF_XET_REG/api/models/$xrepo/xet-read-token/[0-9a-f]{40} -> 200" \
    "huggingface: hf_xet did not ask this instance for a CAS token"
  heavy_wire_re_after huggingface-xet "GET /proxy/$HF_XET_REG/_xet/v2/reconstructions/[0-9a-f]{64} -> 200" \
    "huggingface: no reconstruction answered by this instance"
  heavy_wire_re_after huggingface-xet "GET /proxy/$HF_XET_REG/_xet/xorbs/[0-9a-f]{64}/[0-9]+-[0-9]+[?]token=[^ ]+ -> 206" \
    "huggingface: no xorb range served by this instance"
  heavy_wire_re_after huggingface-xet "POST /(proxy/$HF_XET_REG/(_xet/)?)?v1/telemetry -> 204" \
    "huggingface: hf_xet's telemetry was not answered 204 by this instance"
  [[ "$(heavy_wire_count_after huggingface-xet "/resolve/main/model[.]safetensors -> 200 [(][1-9]")" == 0 ]] \
    || heavy_fail "huggingface: the Xet file's bytes came over HTTP resolve, not Xet"
  # Whatever the client asked of anything but this instance, the closed
  # proxy refused and wrote down.
  if [[ "$(wc -l <"$CLOSED_PROXY_REFUSED")" != "$refused0" ]]; then
    tail -n +"$((refused0 + 1))" "$CLOSED_PROXY_REFUSED" >&2
    heavy_fail "huggingface: hf_xet tried hosts other than this instance (above)"
  fi
  local verified=""
  for _ in $(seq 1 20); do
    verified="$(curl -fsS "$HEAVY_BASE/metrics" | awk -v r="registry=\"$HF_XET_REG\"" \
      '/^batlehub_xet_file_pass_total/ && index($0, r) && index($0, "outcome=\"verified\"") { n += $NF } END { print n + 0 }')"
    [[ "$verified" -gt "$verified0" ]] && break
    sleep 0.5
  done
  [[ "$verified" == $((verified0 + 1)) ]] \
    || heavy_fail "huggingface: batlehub_xet_file_pass_total{outcome=\"verified\"} moved from $verified0 to $verified, not by 1"
  heavy_log "case 20: $(heavy_wire_count_after huggingface-xet '/_xet/xorbs/.* -> 206') xorb range(s), $(heavy_wire_count_after huggingface-xet '/_xet/v2/reconstructions/.* -> 200') reconstruction(s), sha256 = lfs.oid $xoid, pass verified, nothing refused by the closed world"

  # Case 18 against the real Hub (§16.6): `hf upload` into a name the Hub has,
  # without the claim. `create_repo(exist_ok=True)` reads its 403 as "may
  # exist", asks `repo_info` — which the Hub answers here, through the
  # proxied side — and goes on; `preupload` then refuses with the claim.
  local hyb_dir="$dir/hyb-model" fresh="cw-heavy-$HEAVY_RUN/fresh-model"
  mkdir -p "$hyb_dir"
  echo '{"model_type": "gpt2"}' >"$hyb_dir/config.json"
  heavy_mark huggingface-hybrid
  heavy_log "case 18: hf upload openai-community/gpt2 on a hybrid registry, no claim"
  hf_run "$HF_HYB_REG" c18 env HF_HUB_DISABLE_IMPLICIT_TOKEN=0 HF_TOKEN=cw-hf-publisher-token HF_HUB_DISABLE_XET=1 \
    "$venv/bin/hf" upload openai-community/gpt2 "$hyb_dir" \
    && heavy_fail "huggingface: hf upload into the Hub's openai-community/gpt2 succeeded without the claim"
  hf_refused "hf upload's error does not name the claim" "huggingface:repo:claim"
  heavy_wire_re_after huggingface-hybrid "POST /proxy/$HF_HYB_REG/api/repos/create -> 403" \
    "huggingface: create of a Hub-owned name was not refused 403"
  heavy_wire_re_after huggingface-hybrid "GET /proxy/$HF_HYB_REG/api/models/openai-community/gpt2([/?][^ ]*)? -> 200" \
    "huggingface: the client's repo_info of the Hub's repository was not answered 200"
  heavy_wire_re_after huggingface-hybrid "POST /proxy/$HF_HYB_REG/api/models/openai-community/gpt2/preupload/main -> 403" \
    "huggingface: preupload into the Hub's repository was not refused 403"
  [[ "$(heavy_wire_count_after huggingface-hybrid "^(PUT /proxy/$HF_HYB_REG/_upload|POST /proxy/$HF_HYB_REG/(api/models/openai-community/gpt2/commit/|openai-community/gpt2[.]git/))")" == 0 ]] \
    || heavy_fail "huggingface: hf upload went past preupload into the Hub's repository"

  # A name the Hub does not have, still without the claim: with no upstream
  # token the Hub answers 401 and `whoami-v2` cannot vouch, so the creation
  # fails closed (503), never a creation (§14 q30).
  heavy_mark huggingface-hybrid-fresh
  heavy_log "case 18: hf upload $fresh, a name the Hub does not have, no token, no claim"
  hf_run "$HF_HYB_REG" c18b env HF_HUB_DISABLE_IMPLICIT_TOKEN=0 HF_TOKEN=cw-hf-publisher-token HF_HUB_DISABLE_XET=1 \
    "$venv/bin/hf" upload "$fresh" "$hyb_dir" \
    && heavy_fail "huggingface: $fresh was created with no upstream token to vouch for the Hub's 401"
  heavy_wire_re_after huggingface-hybrid-fresh "POST /proxy/$HF_HYB_REG/api/repos/create -> 503" \
    "huggingface: create of a name the Hub answers 401 for was not 503"
  hf_refused "the 503 did not say whoami-v2 could not vouch" "whoami-v2"
  [[ "$(heavy_wire_count_after huggingface-hybrid-fresh "^POST /proxy/$HF_HYB_REG/api/models/")" == 0 ]] \
    || heavy_fail "huggingface: hf upload went past a failed create"

  # The claim holder is not checked against the Hub: created, committed, and
  # read back from this instance.
  heavy_mark huggingface-hybrid-claim
  heavy_log "case 18: hf upload $fresh by the claim holder, then hf download"
  hf_run "$HF_HYB_REG" c18c env HF_HUB_DISABLE_IMPLICIT_TOKEN=0 HF_TOKEN=cw-hf-claimer-token HF_HUB_DISABLE_XET=1 \
    "$venv/bin/hf" upload "$fresh" "$hyb_dir" \
    || { cat "$out" >&2; heavy_fail "huggingface: the claim holder could not create $fresh"; }
  heavy_wire_re_after huggingface-hybrid-claim "POST /proxy/$HF_HYB_REG/api/models/$fresh/commit/main -> 200" \
    "huggingface: the claim holder's commit was not 200"
  hf_run "$HF_HYB_REG" c18d env HF_HUB_DISABLE_IMPLICIT_TOKEN=0 HF_TOKEN=cw-hf-publisher-token \
    "$venv/bin/hf" download "$fresh" config.json \
    || { cat "$out" >&2; heavy_fail "huggingface: hf download of the hosted $fresh failed"; }
  heavy_wire_re_after huggingface-hybrid-claim "/proxy/$HF_HYB_REG/$fresh/resolve/[^ ]+/config[.]json -> 200 .*X-BatleHub-Origin: local" \
    "huggingface: the hosted repository's file was not answered X-BatleHub-Origin: local"
  heavy_log "case 18: the Hub's name refused at preupload, a fresh name 503 without the claim, created with it"

  # Case 8: a model loaded, then the instance's egress to the Hub cut, then
  # loaded again by a client with an empty cache — from the branch's last
  # commit and the files the instance holds.
  local load="from transformers import AutoConfig, AutoTokenizer
c = AutoConfig.from_pretrained('$repo'); t = AutoTokenizer.from_pretrained('$repo')
print('CLOSED-WORLD-RAN', c.model_type, len(t('hello world')['input_ids']))"
  heavy_mark huggingface-load
  heavy_log "case 8: AutoConfig + AutoTokenizer.from_pretrained($repo), Hub reachable"
  hf_run "$HF_STALE_REG" c8 "$venv/bin/python" -c "$load" \
    || { cat "$out" >&2; heavy_fail "huggingface: from_pretrained failed with the Hub reachable"; }
  grep -q "CLOSED-WORLD-RAN bert" "$out" || { tail -n 20 "$out" >&2; heavy_fail "huggingface: from_pretrained did not load a bert"; }
  heavy_log "case 8: cutting $HF_STALE_REG's egress (upstreams -> a closed port, by reload)"
  aw_reload "/^name = \"$HF_STALE_REG\"\$/,/^upstreams/ s|^upstreams = .*|upstreams = [\"http://127.0.0.1:9\"]|"
  # The probe is a branch never resolved: the documents read above are now
  # answered from the cache, so only what was never asked shows the cut.
  local code=""
  for _ in $(seq 1 20); do
    code="$(curl -s -o /dev/null -w "$HTTP_CODE_FMT" "$HEAVY_BASE/proxy/$HF_STALE_REG/api/models/$repo/revision/cut-probe-$HEAVY_RUN")"
    [[ "$code" == 502 ]] && break
    sleep 1
  done
  [[ "$code" == 502 ]] || heavy_fail "huggingface: $HF_STALE_REG still asks the Hub for a branch ($code) — the cut did not cut"
  sleep 11 # past branch_ttl_secs = 10: the ref has to be asked for again
  heavy_mark huggingface-stale
  heavy_log "case 8: the same load, empty client cache, Hub unreachable from the instance"
  hf_run "$HF_STALE_REG" c8b "$venv/bin/python" -c "$load" \
    || { cat "$out" >&2; grep -E " -> [45][0-9][0-9]" <(sed -n '/^### huggingface-stale/,$p' "$HEAVY_LOG") >&2 || true
         heavy_fail "huggingface: from_pretrained failed with the Hub cut (the failing requests above)"; }
  grep -q "CLOSED-WORLD-RAN bert" "$out" || { tail -n 20 "$out" >&2; heavy_fail "huggingface: from_pretrained did not load a bert from the instance alone"; }
  # The API documents the load reads, as last cached (RFC 0058 §4.2): the
  # info and the recursive tree flagged stale, and the chat-template
  # directory the commit lacks the Hub's own 404 — none of them a 502. The
  # info names main's last commit, so every file is then asked at it.
  heavy_wire_re_after huggingface-stale "/proxy/$HF_STALE_REG/api/models/$repo -> 200 .*X-BatleHub-Ref-Stale: true" \
    "huggingface: the model info was not served from the cache, flagged stale"
  heavy_wire_re_after huggingface-stale "/proxy/$HF_STALE_REG/$repo/resolve/[0-9a-f]{40}/config[.]json -> 200" \
    "huggingface: config.json at main's last commit was not served"
  heavy_wire_re_after huggingface-stale "/proxy/$HF_STALE_REG/api/models/$repo/tree/main[?][^ ]*recursive=[Tt]rue[^ ]* -> 200 .*X-BatleHub-Ref-Stale: true" \
    "huggingface: the recursive tree of main was not served from the cache, flagged stale"
  heavy_wire_re_after huggingface-stale "/proxy/$HF_STALE_REG/api/models/$repo/tree/main/additional_chat_templates[^ ]* -> 404" \
    "huggingface: the chat-template listing did not answer the Hub's 404 from the cache"
  [[ "$(heavy_wire_count_after huggingface-stale "/proxy/$HF_STALE_REG/api/models/$repo(/tree/[^ ]*)? -> 502")" == 0 ]] \
    || heavy_fail "huggingface: an API document the first load read still answered 502 with the Hub cut"

  # A client that lists the commit: snapshot_download, from an empty cache,
  # of the files the first load fetched (the weights were never asked).
  heavy_log "case 8: snapshot_download($repo), empty client cache, Hub unreachable from the instance"
  hf_run "$HF_STALE_REG" c8c "$venv/bin/python" -c "
import os
from huggingface_hub import snapshot_download
p = snapshot_download('$repo', allow_patterns=['*.json', '*.txt'])
print('CLOSED-WORLD-RAN', sorted(os.listdir(p)))" \
    || { cat "$out" >&2; heavy_fail "huggingface: snapshot_download failed with the Hub cut"; }
  grep -q "CLOSED-WORLD-RAN .*'config.json'.*'vocab.txt'" "$out" \
    || { tail -n 20 "$out" >&2; heavy_fail "huggingface: the snapshot lacks config.json or vocab.txt"; }

  heavy_log "CLOSED-WORLD-HUGGINGFACE-OK ($repo at $sha, through this instance only)"
}

# RFC 0054 §6.P: a `local` rpm registry, two packages published through the
# CLI whose files were one before the epoch had its own path segment —
# `ds-base` at epoch 389 and `389-ds-base` at epoch 0 — then both installed by
# dnf 4 with egress denied. The fixtures are built with `rpmbuild` in the same
# image *before* the world closes, the way the client image itself is pulled.
#
# Observations 5 and 6 are `phase_dnf_upgrade`'s; 7 and 8 run in
# `tests/interop/verify.sh`.
# cw_rpm_fixtures <dir> <out> — build the RFC 0054 fixtures in $RPM_IMAGE:
# `ds-base` at epoch 389, `389-ds-base` at epoch 0, and `slash.rpm`, whose
# name is `qq/zz`.
cw_rpm_fixtures() {
  local dir="$1" out="$2" build
  mkdir -p "$dir/specs"
  # `qqxzz` becomes `qq/zz` in the built header below (same length, so the
  # header's bookkeeping holds): rpmbuild refuses a `/` in a name, a
  # hand-edited upload does not.
  local name epoch
  for name in ds-base:389 389-ds-base:0 qqxzz:0; do
    epoch="${name#*:}"; name="${name%%:*}"
    {
      printf 'Name: %s\nVersion: 1.0\nRelease: 1\n' "$name"
      [[ "$epoch" == 0 ]] || printf 'Epoch: %s\n' "$epoch"
      printf 'Summary: RFC 0054 fixture\nLicense: MIT\nBuildArch: noarch\n'
      printf '%%description\nRFC 0054 fixture %s\n' "$name"
      printf '%%install\nmkdir -p %%{buildroot}/usr/share/%s\n' "$name"
      printf 'echo %s >%%{buildroot}/usr/share/%s/marker\n' "$name" "$name"
      printf '%%files\n/usr/share/%s/marker\n' "$name"
    } >"$dir/specs/$name.spec"
  done
  build='set -eu
dnf -y -q install rpm-build >/dev/null
for spec in /work/specs/*.spec; do
  rpmbuild -bb --define "_topdir /work/rpmbuild" "$spec" >/dev/null
done
ls /work/rpmbuild/RPMS/noarch'
  heavy_log "Building the RFC 0054 fixtures with rpmbuild (before the world closes)"
  "${CW_ENGINE[@]}" run --rm --network host -v "$dir:/work:Z" "$RPM_IMAGE" \
    bash -c "$build" >"$out.build" 2>&1 \
    || { cat "$out.build" >&2; heavy_fail "rpm fixtures: rpmbuild failed"; }
  local rpms="$dir/rpmbuild/RPMS/noarch"
  python3 - "$rpms/qqxzz-1.0-1.noarch.rpm" "$dir/slash.rpm" <<'PY'
import sys
data = open(sys.argv[1], "rb").read()
assert b"qqxzz" in data
open(sys.argv[2], "wb").write(data.replace(b"qqxzz", b"qq/zz"))
PY

}

phase_dnf_local() {
  if [[ "${HEAVY_CW_SKIP_RPM:-0}" == "1" ]]; then
    heavy_log "CLOSED-WORLD-DNF-LOCAL-SKIPPED (HEAVY_CW_SKIP_RPM=1 — the rpm row is NOT measured)"
    return 0
  fi
  heavy_container_engine
  local out dir base denv script rpms
  out="$(cw_out dnf_local)"
  dir="$HEAVY_WORK/dnf_local"
  base="$HEAVY_TAP_BASE/proxy/$RPM_LOCAL_REG/rpm"
  mapfile -t denv < <(cw_container_deny)

  heavy_log "Pulling $RPM_IMAGE (the client, before the world closes)"
  "${CW_ENGINE[@]}" pull "$RPM_IMAGE" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "dnf_local: could not pull $RPM_IMAGE"; }

  cw_rpm_fixtures "$dir" "$out"
  rpms="$dir/rpmbuild/RPMS/noarch"

  # Observation 1: both publish; before RFC 0054 the second answered 409.
  local f
  for f in ds-base-1.0-1.noarch.rpm 389-ds-base-1.0-1.noarch.rpm; do
    heavy_cli "$ADMIN_TOKEN" publish "$rpms/$f" --registry "$RPM_LOCAL_REG"
    [[ "$HEAVY_CLI_CODE" == 0 ]] \
      || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "dnf_local: publishing $f failed"; }
  done
  # Observation 4: a `/` in a name is refused, and nothing lands in the
  # segment the epoch uses.
  heavy_mark rpm_slash_refusal
  heavy_cli "$ADMIN_TOKEN" publish "$dir/slash.rpm" --registry "$RPM_LOCAL_REG"
  [[ "$HEAVY_CLI_CODE" != 0 ]] \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "dnf_local: a name with '/' was published"; }
  heavy_wire_re_after rpm_slash_refusal "PUT /proxy/$RPM_LOCAL_REG/rpm/upload -> 400" \
    "dnf_local: a name with '/' was not refused 400"
  heavy_client_must_say "$HEAVY_CLI_OUT" "must not contain '/'" \
    "dnf_local: the 400 for a name with '/' does not say why"
  local status
  status="$(curl -sS -o /dev/null -w "$HTTP_CODE_FMT" "$base/packages/qq/zz-1.0-1.noarch.rpm")"
  [[ "$status" == 404 ]] \
    || heavy_fail "dnf_local: packages/qq/zz-… answered $status, not 404"

  # `--disablerepo='*'` keeps the image's own repositories out of the resolve.
  script="$(cat <<'SH'
set -eu
base="$1"; probe="$2"; code_fmt="$3"
command -v curl >/dev/null 2>&1 || { echo "no curl in the image: the egress control cannot be run" >&2; exit 96; }
probe_status="$(curl -sS --max-time 20 -w "$code_fmt" -o /tmp/egress.body "$probe")" || probe_status=unreachable
case "$probe_status" in
  403) grep -q "closed world" /tmp/egress.body || { echo "the container got a 403 from something other than the closed-world proxy" >&2; exit 98; } ;;
  unreachable) ;;
  *) echo "the container reached $probe ($probe_status) — the world is not closed in here" >&2; exit 98 ;;
esac
cat >/etc/yum.repos.d/closed-world-local.repo <<EOF
[closed-world-local]
name=closed-world-local
baseurl=$base
enabled=1
gpgcheck=0
EOF
dnf -y --disablerepo='*' --enablerepo=closed-world-local \
    --setopt=install_weak_deps=False install ds-base 389-ds-base
echo "CLOSED-WORLD-RAN $(rpm -q --qf '%{EPOCH}:%{NAME} ' ds-base 389-ds-base)"
SH
)"

  # Observations 2 and 3: dnf installs both, each from its own file.
  heavy_mark dnf_local
  heavy_log "dnf install ds-base 389-ds-base inside $RPM_IMAGE, with egress denied"
  "${CW_ENGINE[@]}" run --rm --network host "${denv[@]}" "$RPM_IMAGE" \
    bash -c "$script" _ "$base" \
    "https://dl.fedoraproject.org/pub/epel/9/Everything/x86_64/repodata/repomd.xml" \
    "$HTTP_CODE_FMT" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "dnf_local: the install failed inside the closed world"; }

  heavy_wire_re_after dnf_local "GET /proxy/$RPM_LOCAL_REG/rpm/packages/389/ds-base-1[.]0-1[.]noarch[.]rpm -> 200" \
    "ds-base was not fetched from its epoch segment"
  heavy_wire_re_after dnf_local "GET /proxy/$RPM_LOCAL_REG/rpm/packages/389-ds-base-1[.]0-1[.]noarch[.]rpm -> 200" \
    "389-ds-base was not fetched from its own file"
  cw_ran dnf_local "$out" "389:ds-base (none):389-ds-base"
  heavy_log "CLOSED-WORLD-DNF-LOCAL-OK (both NEVRAs that shared a file installed from this instance)"
}

# ── dnf_upgrade: RFC 0054 §6.P observations 5 and 6 ──────────────────────────
#
# The legacy objects are written the way production has them, by the previous
# release: the v1.11.0 image publishes `(389, ds-base)` at
# `packages/389-ds-base-….rpm`, then the build under test starts on the same
# storage and database. Its own config, its own port and a fresh database:
# v1.11.0 cannot parse the full closed-world config (kinds added since), and
# the main server's database is already past it.
#
# The first pass runs as the server starts, so the window "before the pass"
# of observation 6 is made by holding the migration's advisory lock from a
# psql session: `lead_once` is a try-lock and skips the pass. Observation 5's
# stale client keeps its metadata with `metadata_expire=-1` rather than
# `--cacheonly`, which would also refuse to download the package and fail on
# that instead of the checksum.
phase_dnf_upgrade() {
  if [[ "${HEAVY_CW_SKIP_RPM:-0}" == "1" ]]; then
    heavy_log "CLOSED-WORLD-DNF-UPGRADE-SKIPPED (HEAVY_CW_SKIP_RPM=1 — the rpm row is NOT measured)"
    return 0
  fi
  heavy_container_engine
  local out dir port base reg storage cache db url query rpms status body cfg denv
  local old_image="${HEAVY_CW_OLD_IMAGE:-ghcr.io/batlehub/batlehub:1.11.0}"
  local pg_image="${HEAVY_CW_PG_IMAGE:-docker.io/library/postgres:17-alpine}"
  local lock_key=364687130624 # RPM_EPOCH_MIGRATION_LEADER_KEY, 0x0054_e90c_0000
  # Fixed names: a failed run's leftovers are removed by the next one.
  local old="bh-cw-v1110" lock="bh-cw-rpm-lock"
  out="$(cw_out dnf_upgrade)"
  dir="$HEAVY_WORK/dnf_upgrade"
  port="${HEAVY_CW_UPGRADE_PORT:-8159}"
  reg="rpm-upgrade-$HEAVY_RUN"
  base="http://127.0.0.1:$port/proxy/$reg/rpm"
  storage="$dir/storage"
  cache="$dir/dnfcache"
  cfg="$dir/config.toml"
  mkdir -p "$storage" "$cache"
  mapfile -t denv < <(cw_container_deny)

  local image
  for image in "$RPM_IMAGE" "$old_image" "$pg_image"; do
    heavy_log "Pulling $image (before the world closes)"
    "${CW_ENGINE[@]}" pull "$image" >"$out" 2>&1 \
      || { cat "$out" >&2; heavy_fail "dnf_upgrade: could not pull $image"; }
  done
  cw_rpm_fixtures "$dir" "$out"
  rpms="$dir/rpmbuild/RPMS/noarch"

  psql_in() { "${CW_ENGINE[@]}" run --rm --network host "$pg_image" psql "$@"; }
  query=""
  url="$DATABASE_URL"
  [[ "$url" == *\?* ]] && { query="?${url#*\?}"; url="${url%%\?*}"; }
  db="rpm_upgrade_${HEAVY_RUN//[^a-zA-Z0-9]/_}"
  psql_in "$DATABASE_URL" -v ON_ERROR_STOP=1 -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" \
    -c "CREATE DATABASE $db" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "dnf_upgrade: could not create database $db"; }
  url="${url%/*}/$db$query"

  # Keys v1.11.0 knows: no `source:read`, which came with RFC 0056.
  cat >"$cfg" <<EOF
[server]
host = "127.0.0.1"
port = $port
roles = ["proxy"]

[database]
type = "postgresql"
url = "\${DATABASE_URL}"
# The pass holds one connection under its lock and the storage router takes
# more for the copy, while the start-up rollups take theirs: 5 starved it.
max_connections = 10

[[auth]]
type = "token"

[[auth.tokens]]
value = "$ADMIN_TOKEN"
role = "admin"
user_id = "ci-admin"

[storage]
type = "filesystem"
path = "/data"

[[registries]]
type = "rpm"
name = "$reg"
mode = "local"

[registries.rbac]
anonymous = ["releases:read", "releases:list"]
user = ["releases:read", "releases:list"]
admin = ["*"]
EOF

  upload() {
    status="$(curl -sS -o "$out.body" -w "$HTTP_CODE_FMT" -X PUT \
      -H "Authorization: Bearer $ADMIN_TOKEN" --data-binary "@$rpms/$1" \
      "http://127.0.0.1:$port/proxy/$reg/rpm/upload")"
    body="$(cat "$out.body")"
  }
  wait_healthy() {
    local i
    for i in $(seq 1 60); do
      curl -sf "http://127.0.0.1:$port/healthz" >/dev/null 2>&1 && return 0
      sleep 2
    done
    return 1
  }
  # $1: the steps, run in $RPM_IMAGE against a dnf cache that outlives it.
  stale_client() {
    "${CW_ENGINE[@]}" run --rm --network host "${denv[@]}" -v "$cache:/var/cache/dnf:Z" \
      "$RPM_IMAGE" bash -c "cat >/etc/yum.repos.d/up.repo <<REPO
[up]
name=up
baseurl=$base
enabled=1
gpgcheck=0
metadata_expire=-1
REPO
$1"
  }
  local log2="$HEAVY_WORK/server2.log"

  # v1.11.0 writes the legacy object.
  "${CW_ENGINE[@]}" rm -f "$old" "$lock" >/dev/null 2>&1 || true
  heavy_log "Starting v1.11.0 ($old_image) on $port"
  "${CW_ENGINE[@]}" run -d --name "$old" --network host --user 0:0 \
    -e "DATABASE_URL=$url" -v "$storage:/data:Z" -v "$cfg:/etc/batlehub/config.toml:ro,Z" \
    "$old_image" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "dnf_upgrade: v1.11.0 did not start"; }
  wait_healthy || { "${CW_ENGINE[@]}" logs "$old" >&2; heavy_fail "dnf_upgrade: v1.11.0 never answered /healthz"; }
  upload ds-base-1.0-1.noarch.rpm
  [[ "$status" == 201 ]] || heavy_fail "dnf_upgrade: v1.11.0 answered $status to ds-base: $body"
  status="$(curl -sS -o /dev/null -w "$HTTP_CODE_FMT" "$base/packages/389-ds-base-1.0-1.noarch.rpm")"
  [[ "$status" == 200 ]] || heavy_fail "dnf_upgrade: v1.11.0 did not store ds-base at its legacy path ($status)"

  # Observation 5, first half: a client caches v1.11.0's metadata.
  stale_client "dnf -y --disablerepo='*' --enablerepo=up makecache" >"$out.makecache" 2>&1 \
    || { cat "$out.makecache" >&2; heavy_fail "dnf_upgrade: makecache against v1.11.0 failed"; }
  "${CW_ENGINE[@]}" rm -f "$old" >/dev/null 2>&1 || true

  # Observation 6, before the pass: the lock held, the build under test starts.
  "${CW_ENGINE[@]}" run -d --name "$lock" --network host -e PGAPPNAME="$lock" "$pg_image" \
    psql "$url" -c "SELECT pg_advisory_lock($lock_key)" -c "SELECT pg_sleep(3600)" >/dev/null
  local i held=""
  for i in $(seq 1 30); do
    [[ "$(psql_in "$url" -tAc "SELECT pg_try_advisory_lock($lock_key)" 2>/dev/null)" == f ]] && { held=1; break; }
    sleep 1
  done
  [[ -n "$held" ]] || heavy_fail "dnf_upgrade: the psql session never took the migration lock"
  DATABASE_URL="$url" heavy_start_second_server "$cfg" "$port" "$storage"
  upload 389-ds-base-1.0-1.noarch.rpm
  [[ "$status" == 409 && "$body" == *"it moves within 15 minutes of the upgrade, retry then"* ]] \
    || heavy_fail "dnf_upgrade: before the pass, 389-ds-base answered $status, not the §4.5 409: $body"
  ! grep -q "rpm epoch migration: $reg: done" "$log2" \
    || heavy_fail "dnf_upgrade: the pass ran while its lock was held"
  heavy_stop_second_server
  # `docker rm -f` kills psql without closing its session, which keeps the lock.
  "${CW_ENGINE[@]}" rm -f "$lock" >/dev/null 2>&1 || true
  psql_in "$url" -tAc "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = '$lock'" \
    >/dev/null 2>&1 || true

  # Observation 6, the pass: it runs at start, moves the object and says so.
  DATABASE_URL="$url" heavy_start_second_server "$cfg" "$port" "$storage"
  for i in $(seq 1 60); do
    grep -q "rpm epoch migration: $reg: done, moved 1" "$log2" && break
    sleep 1
    [[ "$i" == 60 ]] && { tail -40 "$log2" >&2; heavy_fail "dnf_upgrade: no 'done, moved 1' line within 60 s"; }
  done
  curl -sS "$base/repodata/primary.xml.gz" | gzip -dc >"$out.primary" \
    || heavy_fail "dnf_upgrade: could not read primary.xml"
  [[ "$(grep -c '<location href="packages/389/ds-base-1.0-1.noarch.rpm"/>' "$out.primary")" == 1 \
     && "$(grep -c '<name>ds-base</name>' "$out.primary")" == 1 ]] \
    || { cat "$out.primary" >&2; heavy_fail "dnf_upgrade: primary.xml does not list ds-base once at packages/389/"; }
  upload 389-ds-base-1.0-1.noarch.rpm
  [[ "$status" == 201 ]] || heavy_fail "dnf_upgrade: after the pass, 389-ds-base answered $status: $body"

  # Observation 5, second half: the stale metadata sends ds-base's request to
  # the file 389-ds-base now owns; dnf refuses it, then a refresh installs.
  stale_client "dnf -y --disablerepo='*' --enablerepo=up install ds-base; echo \"STALE-EXIT \$?\"" \
    >"$out.stale" 2>&1 || true
  grep -q '^STALE-EXIT 0$' "$out.stale" \
    && { cat "$out.stale" >&2; heavy_fail "dnf_upgrade: dnf installed ds-base from stale metadata"; }
  grep -q '^STALE-EXIT ' "$out.stale" \
    || { cat "$out.stale" >&2; heavy_fail "dnf_upgrade: the stale client did not run"; }
  heavy_client_must_say "$out.stale" "checksum doesn't match|incorrect checksum" \
    "dnf_upgrade: the stale client failed, but not on the checksum"
  heavy_log "dnf on stale metadata (RFC 0054 §6.P obs. 5):"
  grep -iE 'checksum' "$out.stale" | sed 's/^/  /'
  stale_client "set -e
dnf clean metadata
dnf -y --disablerepo='*' --enablerepo=up makecache
dnf -y --disablerepo='*' --enablerepo=up install ds-base
echo \"CLOSED-WORLD-RAN \$(rpm -q --qf '%{EPOCH}:%{NAME}' ds-base)\"" >"$out" 2>&1 \
    || { cat "$out" >&2; heavy_fail "dnf_upgrade: after a metadata refresh, ds-base did not install"; }
  cw_ran dnf_upgrade "$out" "389:ds-base"
  heavy_stop_second_server

  # Observation 6, the next pass: nothing left, nothing logged.
  DATABASE_URL="$url" heavy_start_second_server "$cfg" "$port" "$storage"
  sleep 10
  ! grep -q "rpm epoch migration: $reg:" "$log2" \
    || { grep "rpm epoch migration" "$log2" >&2; heavy_fail "dnf_upgrade: the next pass logged something"; }
  heavy_stop_second_server
  psql_in "$DATABASE_URL" -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" >/dev/null 2>&1 || true
  heavy_log "CLOSED-WORLD-DNF-UPGRADE-OK (v1.11.0's legacy object moved; a stale client refused, a refreshed one installed)"
}

for phase in "${WANTED[@]}"; do
  heavy_log "── phase: $phase ──"
  "phase_$phase"
  RAN+=("$phase")
done

heavy_done "CLOSED-WORLD-HEAVY-OK: ${RAN[*]}"
