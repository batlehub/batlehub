#!/usr/bin/env bash
# Heavy Nexus URL test (RFC 0059 phases 1 and 2): each format's real client,
# configured with the URLs it would carry for a Nexus Repository and nothing
# else, publishes or installs against BatleHub.
#
# What this proves, on the wire and not on exit codes:
#
#   1. Each client's requests reach the registry through `/repository/<name>/`
#      in the path layout Nexus uses for its format.
#   2. Each install reads documents BatleHub generated, and follows the URLs
#      in them back under `/repository/<name>/`: no request of the whole run
#      goes to `/proxy/`. npm and NuGet scope the credential by URL prefix, so
#      one advertised `/proxy/` URL would be a request sent without it.
#
# The `rest` phase needs podman or docker for the reference Nexus.
#
# Run via `task test:nexus-compat-heavy`, or `bash tests/heavy/nexus_compat.sh
# <phase>...` for some phases. Needs network: the proxy registries' upstreams
# are the public ones.
#
# Environment knobs: DATABASE_URL (required), HEAVY_PORT (8242),
# HEAVY_TAP_PORT (8243), COVERAGE, DOTNET_VERSION (10), RUBY_VERSION (3.3.12),
# MICROMAMBA_VERSION
# (2.9.0), COMPOSER_VERSION (2.10.2), STATIC_PHP_VERSION (8.3.28).

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

PHASES=(npm maven pypi nuget ruby go apt dnf conda cargo composer raw rest)
WANTED=("$@")
[[ "${#WANTED[@]}" == 0 || "${WANTED[0]}" == "all" ]] && WANTED=("${PHASES[@]}")
for want in "${WANTED[@]}"; do
  printf '%s\n' "${PHASES[@]}" | grep -qx "$want" \
    || { echo "unknown phase '$want' (one of: ${PHASES[*]})" >&2; exit 2; }
done

heavy_init nexus-compat 8242 8243
heavy_need python3 "python3 with venv"
heavy_need curl "curl"

heavy_start_server tests/heavy/config.nexus-compat.toml
heavy_start_tap

NEXUS="$HEAVY_TAP_BASE/repository"
TAP_KEY="//127.0.0.1:$HEAVY_TAP_PORT/repository"

# ── npm ──────────────────────────────────────────────────────────────────────

phase_npm() {
heavy_need npm "nodejs"
NPM_PKG="nexus-probe-$HEAVY_RUN"
cat > "$HEAVY_WORK/npmrc" <<EOF
registry=$NEXUS/npm-group/
$TAP_KEY/npm-group/:_authToken=$ADMIN_TOKEN
$TAP_KEY/npm-hosted/:_authToken=$ADMIN_TOKEN
EOF
export NPM_CONFIG_USERCONFIG="$HEAVY_WORK/npmrc"
export NPM_CONFIG_FUND=false NPM_CONFIG_AUDIT=false NPM_CONFIG_UPDATE_NOTIFIER=false

mkdir -p "$HEAVY_WORK/npm-pkg"
cat > "$HEAVY_WORK/npm-pkg/package.json" <<EOF
{ "name": "$NPM_PKG", "version": "1.0.0", "license": "MIT", "main": "index.js" }
EOF
echo "module.exports = '$NPM_PKG';" > "$HEAVY_WORK/npm-pkg/index.js"

heavy_mark "npm-publish"
heavy_log "npm publish $NPM_PKG -> npm-hosted"
(cd "$HEAVY_WORK/npm-pkg" && NPM_CONFIG_CACHE="$HEAVY_WORK/npm-cache-publish" \
  npm publish --registry "$NEXUS/npm-hosted/") \
  || heavy_fail "npm publish to the Nexus hosted URL failed"
heavy_wire_after "npm-publish" "PUT /repository/npm-hosted/$NPM_PKG -> 200" \
  "npm publish did not reach the registry through /repository/npm-hosted/"

heavy_mark "npm-install"
mkdir -p "$HEAVY_WORK/npm-consumer"
echo '{ "name": "consumer", "version": "0.0.0", "private": true }' > "$HEAVY_WORK/npm-consumer/package.json"
(cd "$HEAVY_WORK/npm-consumer" && NPM_CONFIG_CACHE="$HEAVY_WORK/npm-cache-install" \
  npm install "$NPM_PKG@1.0.0") \
  || heavy_fail "npm install from the Nexus group URL failed"
[[ -f "$HEAVY_WORK/npm-consumer/node_modules/$NPM_PKG/index.js" ]] \
  || heavy_fail "npm install did not unpack $NPM_PKG"
heavy_wire_after "npm-install" "GET /repository/npm-group/$NPM_PKG -> 200" \
  "npm did not read the packument through /repository/npm-group/"
heavy_wire_re_after "npm-install" "GET /repository/npm-group/$NPM_PKG/.* -> 200" \
  "the tarball was not fetched under /repository/npm-group/ — the packument advertised another URL"
heavy_log "NEXUS-NPM-OK"
}

# ── Maven ────────────────────────────────────────────────────────────────────

phase_maven() {
heavy_runner_for mvn maven@3.9.16 java@temurin-21.0.11+10.0.LTS
MVN=("${HEAVY_RUNNER[@]}" mvn)
MVN_ARTIFACT="lib$HEAVY_RUN"
cat > "$HEAVY_WORK/settings.xml" <<EOF
<settings>
  <mirrors>
    <mirror>
      <id>nexus</id>
      <mirrorOf>*</mirrorOf>
      <url>$NEXUS/maven-public/</url>
    </mirror>
  </mirrors>
  <servers>
    <server>
      <id>nexus</id>
      <username>ci-admin</username>
      <password>$ADMIN_TOKEN</password>
    </server>
  </servers>
</settings>
EOF
echo "nexus probe $HEAVY_RUN" > "$HEAVY_WORK/lib.txt"
(cd "$HEAVY_WORK" && python3 -c "import zipfile; zipfile.ZipFile('lib.jar', 'w').write('lib.txt')") \
  || heavy_fail "could not build the probe jar"

run_mvn() {  # <local repo> <args...>
  local repo="$1"
  shift
  (cd "$HEAVY_WORK" && "${MVN[@]}" -B -s "$HEAVY_WORK/settings.xml" -Dmaven.repo.local="$repo" "$@") \
    >"$HEAVY_WORK/mvn.log" 2>&1
}

heavy_mark "mvn-deploy"
heavy_log "mvn deploy:deploy-file com.heavy:$MVN_ARTIFACT:1.0.0 -> maven-releases"
run_mvn "$HEAVY_WORK/m2-deploy" deploy:deploy-file -DrepositoryId=nexus \
  -Durl="$NEXUS/maven-releases/" -Dfile="$HEAVY_WORK/lib.jar" -DgroupId=com.heavy \
  -DartifactId="$MVN_ARTIFACT" -Dversion=1.0.0 -Dpackaging=jar -DgeneratePom=true \
  || { tail -40 "$HEAVY_WORK/mvn.log" >&2; heavy_fail "mvn deploy to the Nexus releases URL failed"; }
heavy_wire_after "mvn-deploy" \
  "PUT /repository/maven-releases/com/heavy/$MVN_ARTIFACT/1.0.0/$MVN_ARTIFACT-1.0.0.jar -> 201" \
  "mvn did not deploy through /repository/maven-releases/"

heavy_mark "mvn-get"
run_mvn "$HEAVY_WORK/m2-get" dependency:get -Dartifact="com.heavy:$MVN_ARTIFACT:1.0.0" \
  || { tail -40 "$HEAVY_WORK/mvn.log" >&2; heavy_fail "mvn could not resolve the deployed artifact through the Nexus group URL"; }
cmp -s "$HEAVY_WORK/lib.jar" \
  "$HEAVY_WORK/m2-get/com/heavy/$MVN_ARTIFACT/1.0.0/$MVN_ARTIFACT-1.0.0.jar" \
  || heavy_fail "the jar mvn resolved is not the one it deployed"
heavy_wire_after "mvn-get" \
  "GET /repository/maven-public/com/heavy/$MVN_ARTIFACT/1.0.0/$MVN_ARTIFACT-1.0.0.jar -> 200" \
  "mvn did not resolve the jar through /repository/maven-public/"
heavy_log "NEXUS-MAVEN-OK"
}

# ── twine and pip ────────────────────────────────────────────────────────────

phase_pypi() {
PY_DIST="nexus-probe-$HEAVY_RUN"
PY_MODULE="nexus_probe_$HEAVY_RUN"
python3 -m venv "$HEAVY_WORK/venv" || heavy_fail "python3 -m venv failed"
VPY="$HEAVY_WORK/venv/bin/python"
"$VPY" -m pip install --quiet --upgrade pip setuptools wheel build twine \
  || heavy_fail "could not install the build toolchain"
mkdir -p "$HEAVY_WORK/py/$PY_MODULE"
cat > "$HEAVY_WORK/py/pyproject.toml" <<EOF
[build-system]
requires = ["setuptools>=68"]
build-backend = "setuptools.build_meta"

[project]
name = "$PY_DIST"
version = "1.0.0"
requires-python = ">=3.8"

[tool.setuptools]
packages = ["$PY_MODULE"]
EOF
echo "VALUE = '$PY_DIST'" > "$HEAVY_WORK/py/$PY_MODULE/__init__.py"
(cd "$HEAVY_WORK/py" && "$VPY" -m build --wheel --no-isolation) >"$HEAVY_WORK/build.log" 2>&1 \
  || { tail -30 "$HEAVY_WORK/build.log" >&2; heavy_fail "python -m build failed"; }

heavy_mark "twine-upload"
TWINE_USERNAME="__token__" TWINE_PASSWORD="$ADMIN_TOKEN" \
  "$HEAVY_WORK/venv/bin/twine" upload --repository-url "$NEXUS/pypi-hosted/" \
  --disable-progress-bar "$HEAVY_WORK"/py/dist/*.whl \
  || heavy_fail "twine upload to the Nexus hosted URL failed"
heavy_wire_after "twine-upload" "POST /repository/pypi-hosted/ -> 20" \
  "twine did not upload through /repository/pypi-hosted/"

heavy_mark "pip-install"
python3 -m venv "$HEAVY_WORK/consumer" || heavy_fail "consumer venv failed"
"$HEAVY_WORK/consumer/bin/python" -m pip install --quiet --no-cache-dir \
  --index-url "$NEXUS/pypi-hosted/simple" "$PY_DIST==1.0.0" \
  || heavy_fail "pip install from the Nexus simple URL failed"
"$HEAVY_WORK/consumer/bin/python" -c "import $PY_MODULE; assert ${PY_MODULE}.VALUE == '$PY_DIST'" \
  || heavy_fail "the installed distribution is not the one twine uploaded"
heavy_wire_after "pip-install" "GET /repository/pypi-hosted/simple/$PY_DIST/ -> 200" \
  "pip did not read the simple page under /repository/pypi-hosted/"
heavy_wire_re_after "pip-install" "GET /repository/pypi-hosted/packages/.*\\.whl -> 200" \
  "pip did not download the wheel under /repository/pypi-hosted/"
heavy_log "NEXUS-PYPI-OK"
}

# ── dotnet ───────────────────────────────────────────────────────────────────

phase_nuget() {
heavy_runner_for dotnet "dotnet@${DOTNET_VERSION:-10}"
DOTNET=("${HEAVY_RUNNER[@]}" dotnet)
export DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 DOTNET_SKIP_FIRST_TIME_EXPERIENCE=1
export NUGET_PACKAGES="$HEAVY_WORK/nuget-packages"
export NUGET_HTTP_CACHE_PATH="$HEAVY_WORK/nuget-http-cache"
NUGET_PKG="NexusProbe.A$HEAVY_RUN"
NUGET_DIR="$HEAVY_WORK/dotnet"
mkdir -p "$NUGET_DIR/src"
cat > "$NUGET_DIR/nuget.config" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <add key="nexus" value="$NEXUS/nuget-hosted/index.json" allowInsecureConnections="true" />
  </packageSources>
</configuration>
EOF
TFM="net$("${DOTNET[@]}" --version | cut -d. -f1).0"
cat > "$NUGET_DIR/src/$NUGET_PKG.csproj" <<EOF
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>$TFM</TargetFramework>
    <PackageId>$NUGET_PKG</PackageId>
    <Version>1.0.0</Version>
    <Authors>batlehub heavy tests</Authors>
    <Description>RFC 0059 heavy probe</Description>
  </PropertyGroup>
</Project>
EOF
echo "namespace Probe { public static class Marker { } }" > "$NUGET_DIR/src/Marker.cs"
(cd "$NUGET_DIR/src" && "${DOTNET[@]}" pack -c Release -o "$NUGET_DIR/out") >"$HEAVY_WORK/pack.log" 2>&1 \
  || { tail -30 "$HEAVY_WORK/pack.log" >&2; heavy_fail "dotnet pack failed"; }

# Nexus documents the push source as the repository root, not index.json:
# NuGet then PUTs to that root. NuGet refuses a plain-HTTP source it was not
# told is allowed, so the root is a source of its own, in a directory the
# restore below never reads.
heavy_mark "nuget-push"
PUSH_DIR="$HEAVY_WORK/nuget-push"
mkdir -p "$PUSH_DIR"
cat > "$PUSH_DIR/nuget.config" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <add key="nexus-hosted" value="$NEXUS/nuget-hosted/" allowInsecureConnections="true" />
  </packageSources>
</configuration>
EOF
(cd "$PUSH_DIR" && "${DOTNET[@]}" nuget push "$NUGET_DIR/out/$NUGET_PKG.1.0.0.nupkg" \
  --source nexus-hosted --api-key "$ADMIN_TOKEN") >"$HEAVY_WORK/push.log" 2>&1 \
  || { tail -30 "$HEAVY_WORK/push.log" >&2; heavy_fail "dotnet nuget push to the Nexus root failed"; }
heavy_wire_after "nuget-push" "PUT /repository/nuget-hosted/ -> 201" \
  "dotnet nuget push did not reach the registry through the Nexus root"

# pack already read the service index: an empty HTTP cache makes restore read it again.
rm -rf "$NUGET_HTTP_CACHE_PATH"
heavy_mark "nuget-restore"
mkdir -p "$NUGET_DIR/consumer"
cat > "$NUGET_DIR/consumer/consumer.csproj" <<EOF
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>$TFM</TargetFramework>
  </PropertyGroup>
</Project>
EOF
(cd "$NUGET_DIR/consumer" && "${DOTNET[@]}" add package "$NUGET_PKG" --version 1.0.0) \
  >"$HEAVY_WORK/add.log" 2>&1 \
  || { tail -30 "$HEAVY_WORK/add.log" >&2; heavy_fail "dotnet add package from the Nexus source failed"; }
find "$NUGET_PACKAGES" -maxdepth 1 -iname "$NUGET_PKG*" | grep -q . \
  || heavy_fail "$NUGET_PKG is not in the run's package cache"
heavy_wire_after "nuget-restore" "GET /repository/nuget-hosted/index.json -> 200" \
  "restore did not read the service index under /repository/nuget-hosted/"
heavy_wire_after "nuget-restore" "GET /repository/nuget-hosted/nuget/v3/flat/" \
  "restore did not follow the advertised flat container under /repository/nuget-hosted/"
heavy_log "NEXUS-NUGET-OK"
}

# ── gem ──────────────────────────────────────────────────────────────────────

phase_ruby() {
heavy_runner_for gem "ruby@${RUBY_VERSION:-3.3.12}"
mkdir -p "$HEAVY_WORK/gem"
heavy_mark "gem-fetch"
(cd "$HEAVY_WORK/gem" && GEM_HOME="$HEAVY_WORK/gem-home" \
  "${HEAVY_RUNNER[@]}" gem fetch tzinfo -v 2.0.6 --clear-sources --source "$NEXUS/rubygems-proxy/") \
  >"$HEAVY_WORK/gem.log" 2>&1 \
  || { cat "$HEAVY_WORK/gem.log" >&2; heavy_fail "gem fetch from the Nexus proxy URL failed"; }
[[ -f "$HEAVY_WORK/gem/tzinfo-2.0.6.gem" ]] || heavy_fail "gem fetch wrote no tzinfo-2.0.6.gem"
heavy_wire_after "gem-fetch" "GET /repository/rubygems-proxy/gems/tzinfo-2.0.6.gem -> 200" \
  "gem did not download the gem under /repository/rubygems-proxy/"
heavy_log "NEXUS-RUBYGEMS-OK"
}

# ── go ───────────────────────────────────────────────────────────────────────

phase_go() {
heavy_need go "the Go toolchain"
local dir="$HEAVY_WORK/go" cache="$HEAVY_WORK/go-cache"
mkdir -p "$dir" "$cache/mod" "$cache/build"
printf 'module example.com/nexus\n\ngo 1.22\n' >"$dir/go.mod"
heavy_mark "go-download"
(cd "$dir" && GOMODCACHE="$cache/mod" GOCACHE="$cache/build" GOPATH="$cache/gopath" \
  GOPROXY="$NEXUS/go-proxy/" GOFLAGS="-modcacherw" GOTOOLCHAIN=local \
  go mod download github.com/google/uuid@v1.6.0) >"$HEAVY_WORK/go.log" 2>&1 \
  || { cat "$HEAVY_WORK/go.log" >&2; heavy_fail "go mod download through the Nexus proxy URL failed"; }
heavy_wire_after "go-download" "GET /repository/go-proxy/github.com/google/uuid/@v/v1.6.0.zip -> 200" \
  "go did not download the module zip under /repository/go-proxy/"
heavy_wire_after "go-download" "GET /repository/go-proxy/sumdb/sum.golang.org/supported -> 200" \
  "go did not find the checksum database under /repository/go-proxy/"
heavy_log "NEXUS-GO-OK"
}

# ── apt ──────────────────────────────────────────────────────────────────────

phase_apt() {
heavy_need apt-get "apt"
local keyring="${HEAVY_APT_KEYRING:-/usr/share/keyrings/ubuntu-archive-keyring.gpg}"
[[ -r "$keyring" ]] || heavy_fail "no archive keyring at $keyring — set HEAVY_APT_KEYRING"
local root="$HEAVY_WORK/apt" arch
arch="$(dpkg --print-architecture)"
mkdir -p "$root/state/lists/partial" "$root/cache/archives/partial" "$root/out"
echo "deb [arch=$arch signed-by=$keyring] $NEXUS/apt-proxy noble main" >"$root/sources.list"
run_apt() {
  (cd "$root/out" && apt-get -q \
    -o "Dir::State=$root/state" -o "Dir::Cache=$root/cache" \
    -o "Dir::Etc::SourceList=$root/sources.list" -o "Dir::Etc::SourceParts=/dev/null" \
    -o "Dir::Etc::Preferences=/dev/null" -o "Dir::Etc::PreferencesParts=/dev/null" \
    -o "Dir::Etc::Main=/dev/null" -o "Dir::Etc::Parts=/dev/null" \
    -o "Acquire::Languages=none" -o "Debug::NoLocking=true" "$@") >"$HEAVY_WORK/apt.log" 2>&1
}
heavy_mark "apt"
run_apt update || { cat "$HEAVY_WORK/apt.log" >&2; heavy_fail "apt-get update through the Nexus proxy URL failed"; }
run_apt download hello || { cat "$HEAVY_WORK/apt.log" >&2; heavy_fail "apt-get download through the Nexus proxy URL failed"; }
ls "$root/out"/*.deb >/dev/null 2>&1 || heavy_fail "apt reported success but wrote no .deb"
heavy_wire_after "apt" "GET /repository/apt-proxy/dists/noble/InRelease -> 200" \
  "apt did not read InRelease under /repository/apt-proxy/"
heavy_wire_re_after "apt" "GET /repository/apt-proxy/pool/.*\\.deb -> 200" \
  "apt did not download the .deb under /repository/apt-proxy/"
heavy_log "NEXUS-APT-OK"
}

# ── dnf ──────────────────────────────────────────────────────────────────────

phase_dnf() {
if ! dnf download --help >/dev/null 2>&1; then
  [[ "${HEAVY_NEXUS_SKIP_DNF:-0}" == "1" ]] \
    || heavy_fail "dnf with its download plugin is needed (apt-get install dnf dnf-plugins-core), or set HEAVY_NEXUS_SKIP_DNF=1"
  echo "::warning::nexus_compat: dnf is not installed, the yum layout is unmeasured"
  return 0
fi
local root="$HEAVY_WORK/dnf"
mkdir -p "$root/repos" "$root/cache" "$root/log" "$root/persist" "$root/out"
cat >"$root/repos/nexus.repo" <<EOF
[nexus]
name=nexus
baseurl=$NEXUS/yum-proxy/
enabled=1
gpgcheck=0
EOF
run_dnf() {
  dnf -q -y --releasever=9 \
    --setopt="reposdir=$root/repos" --setopt="cachedir=$root/cache" \
    --setopt="logdir=$root/log" --setopt="persistdir=$root/persist" \
    --disablerepo='*' --enablerepo=nexus "$@" >"$HEAVY_WORK/dnf.log" 2>&1
}
heavy_mark "dnf"
run_dnf makecache || { cat "$HEAVY_WORK/dnf.log" >&2; heavy_fail "dnf makecache through the Nexus proxy URL failed"; }
run_dnf download --destdir="$root/out" htop \
  || { cat "$HEAVY_WORK/dnf.log" >&2; heavy_fail "dnf download through the Nexus proxy URL failed"; }
heavy_wire_after "dnf" "GET /repository/yum-proxy/repodata/repomd.xml -> 200" \
  "dnf did not read repomd.xml under /repository/yum-proxy/"
heavy_wire_re_after "dnf" "GET /repository/yum-proxy/.*\\.rpm -> 200" \
  "dnf did not download the .rpm under /repository/yum-proxy/"
heavy_log "NEXUS-YUM-OK"
}

# ── conda ────────────────────────────────────────────────────────────────────

phase_conda() {
local mm_dir mm pkg="nexus-probe-$HEAVY_RUN" file
mm_dir="$(heavy_cached_dir "micromamba-${MICROMAMBA_VERSION:-2.9.0}" \
  "https://micro.mamba.pm/api/micromamba/linux-64/${MICROMAMBA_VERSION:-2.9.0}" tar.bz2)"
mm="$mm_dir/bin/micromamba"
[[ -x "$mm" ]] || heavy_fail "micromamba was not at $mm"
file="$HEAVY_WORK/$pkg-1.0.0-0.tar.bz2"
python3 tests/heavy/make_conda_package.py "$file" "$pkg" 1.0.0 0 linux-64 >&2 \
  || heavy_fail "building the conda package failed"
# A Nexus conda URL names the channel (`main`); this registry is one channel.
heavy_mark "conda-publish"
curl -fsS -o /dev/null -X POST -H "Authorization: Bearer $ADMIN_TOKEN" \
  --data-binary @"$file" "$NEXUS/conda-hosted/main/linux-64/" \
  || heavy_fail "publishing to the Nexus conda URL failed"
heavy_wire_after "conda-publish" "POST /repository/conda-hosted/main/linux-64/ -> 20"
heavy_mark "conda-install"
MAMBA_ROOT_PREFIX="$HEAVY_WORK/mamba-root" "$mm" create -y -q -p "$HEAVY_WORK/conda-env" \
  --override-channels -c "$NEXUS/conda-hosted/main" "$pkg" >"$HEAVY_WORK/conda.log" 2>&1 \
  || { cat "$HEAVY_WORK/conda.log" >&2; heavy_fail "micromamba create from the Nexus channel URL failed"; }
heavy_wire_re_after "conda-install" "GET /repository/conda-hosted/main/linux-64/repodata\\.json(\\.zst)? -> 200" \
  "micromamba did not read repodata under /repository/conda-hosted/main/"
heavy_wire_re_after "conda-install" "GET /repository/conda-hosted/main/linux-64/$pkg-1.0.0-0\\.tar\\.bz2 -> 200" \
  "micromamba did not download the package under /repository/conda-hosted/main/"
heavy_log "NEXUS-CONDA-OK"
}

# ── cargo ────────────────────────────────────────────────────────────────────

phase_cargo() {
heavy_need cargo "the Rust toolchain"
local dir="$HEAVY_WORK/cargo"
mkdir -p "$dir/src" "$dir/.cargo"
cat >"$dir/Cargo.toml" <<EOF
[package]
name = "nexus-consumer"
version = "0.0.0"
edition = "2021"

[dependencies]
itoa = "=1.0.11"
EOF
echo 'fn main() {}' >"$dir/src/main.rs"
cat >"$dir/.cargo/config.toml" <<EOF
[source.crates-io]
replace-with = "nexus"

[source.nexus]
registry = "sparse+$NEXUS/cargo-proxy/"
EOF
heavy_mark "cargo"
(cd "$dir" && CARGO_HOME="$HEAVY_WORK/cargo-home" CARGO_TERM_COLOR=never cargo fetch) \
  >"$HEAVY_WORK/cargo.log" 2>&1 \
  || { cat "$HEAVY_WORK/cargo.log" >&2; heavy_fail "cargo fetch through the Nexus sparse URL failed"; }
heavy_wire_after "cargo" "GET /repository/cargo-proxy/config.json -> 200" \
  "cargo did not read config.json under /repository/cargo-proxy/"
heavy_wire_after "cargo" "GET /repository/cargo-proxy/it/oa/itoa -> 200" \
  "cargo did not read the index file under /repository/cargo-proxy/"
heavy_wire_after "cargo" "GET /repository/cargo-proxy/itoa/1.0.11/download -> 200" \
  "cargo did not follow config.json's dl template under /repository/cargo-proxy/"
heavy_log "NEXUS-CARGO-OK"
}

# ── composer ─────────────────────────────────────────────────────────────────

phase_composer() {
local php composer=() pkg="nexusprobe/p$HEAVY_RUN" dir="$HEAVY_WORK/composer"
if php --version >/dev/null 2>&1; then
  php="$(command -v php)"
else
  local php_dir
  php_dir="$(heavy_cached_dir "static-php-${STATIC_PHP_VERSION:-8.3.28}" \
    "https://dl.static-php.dev/static-php-cli/common/php-${STATIC_PHP_VERSION:-8.3.28}-cli-linux-x86_64.tar.gz" tar.gz)"
  php="$php_dir/php"
  [[ -x "$php" ]] || heavy_fail "the static PHP archive did not contain php at $php"
fi
if command -v composer >/dev/null 2>&1 && composer --version >/dev/null 2>&1; then
  composer=(composer)
else
  local phar="$HEAVY_CACHE/composer-${COMPOSER_VERSION:-2.10.2}.phar"
  if [[ ! -f "$phar" ]]; then
    mkdir -p "$HEAVY_CACHE"
    curl -fsSL --proto '=https' --proto-redir '=https' -o "$phar" \
      "https://getcomposer.org/download/${COMPOSER_VERSION:-2.10.2}/composer.phar" \
      || heavy_fail "could not download composer.phar"
  fi
  composer=("$php" "$phar")
fi
python3 tests/heavy/make_composer_zip.py "$HEAVY_WORK/probe.zip" "$pkg" 1.0.0 \
  || heavy_fail "building the composer zip failed"
heavy_mark "composer-publish"
curl -fsS -o /dev/null -X POST -H "Authorization: Bearer $ADMIN_TOKEN" \
  --data-binary @"$HEAVY_WORK/probe.zip" "$NEXUS/composer-hosted/api/upload" \
  || heavy_fail "publishing through the Nexus composer URL failed"
mkdir -p "$dir"
cat >"$dir/composer.json" <<EOF
{
  "name": "nexus/consumer",
  "repositories": [
    { "type": "composer", "url": "$NEXUS/composer-hosted" },
    { "packagist.org": false }
  ],
  "config": { "secure-http": false }
}
EOF
heavy_mark "composer-require"
(cd "$dir" && COMPOSER_HOME="$HEAVY_WORK/composer-home" COMPOSER_CACHE_DIR="$HEAVY_WORK/composer-cache" \
  COMPOSER_NO_INTERACTION=1 "${composer[@]}" require --no-progress "$pkg:1.0.0") \
  >"$HEAVY_WORK/composer.log" 2>&1 \
  || { cat "$HEAVY_WORK/composer.log" >&2; heavy_fail "composer require from the Nexus URL failed"; }
heavy_wire_after "composer-require" "GET /repository/composer-hosted/packages.json -> 200" \
  "composer did not read packages.json under /repository/composer-hosted/"
heavy_wire_re_after "composer-require" "GET /repository/composer-hosted/dist/$pkg/[^ ]* -> 200" \
  "composer did not download the dist under /repository/composer-hosted/"
heavy_log "NEXUS-COMPOSER-OK"
}

# ── raw ──────────────────────────────────────────────────────────────────────

phase_raw() {
heavy_mark "raw"
curl -fsS -o "$HEAVY_WORK/SHASUMS256.txt" "$NEXUS/raw-proxy/v22.12.0/SHASUMS256.txt" \
  || heavy_fail "curl through the Nexus raw proxy URL failed"
grep -q 'node-v22.12.0' "$HEAVY_WORK/SHASUMS256.txt" \
  || heavy_fail "the raw proxy answered something that is not node's SHASUMS256.txt"
heavy_wire_after "raw" "GET /repository/raw-proxy/v22.12.0/SHASUMS256.txt -> 200"
heavy_log "NEXUS-RAW-OK"
}

# ── REST, against a real Nexus ───────────────────────────────────────────────
#
# The same artifacts go to a pinned Nexus Repository Community Edition and to
# BatleHub, under the same repository names, and the same REST calls are made
# to both. nexus_rest_diff.py compares the answers field by field; a
# difference not named in nexus_rest_known.txt fails the phase.

NEXUS_IMAGE="${NEXUS_IMAGE:-docker.io/sonatype/nexus3:3.99.3@sha256:1871e2473d5aca137eb094c2507c159f40730d44f0fcf8f6948f34c3235785b7}"

phase_rest() {
heavy_container_engine
local engine=("${CW_ENGINE[@]}") name="nexus-ref-$HEAVY_RUN" ref="http://127.0.0.1:8244"
local work="$HEAVY_WORK/rest" pw
mkdir -p "$work"
# Expanded now: the trap runs at exit, where this function's locals are gone
# and `set -u` would end it before the container is removed.
trap "$(printf '%q ' "${engine[@]}") rm -f $(printf '%q' "$name") >/dev/null 2>&1 || true; heavy_cleanup" EXIT
heavy_log "Starting $NEXUS_IMAGE"
"${engine[@]}" run -d --name "$name" -p 127.0.0.1:8244:8081 \
  -e INSTALL4J_ADD_VM_PARAMS="-Xms1g -Xmx1g -XX:MaxDirectMemorySize=1g" \
  "$NEXUS_IMAGE" >/dev/null || heavy_fail "the Nexus container did not start"
for _ in $(seq 1 120); do
  curl -fsS -o /dev/null "$ref/service/rest/v1/status/writable" 2>/dev/null && break
  sleep 3
done
curl -fsS -o /dev/null "$ref/service/rest/v1/status/writable" \
  || { "${engine[@]}" logs --tail 50 "$name" >&2; heavy_fail "Nexus was not writable after six minutes"; }
pw="$("${engine[@]}" exec "$name" cat /nexus-data/admin.password)" \
  || heavy_fail "no initial admin password in the Nexus container"
local auth=(-u "admin:$pw")
# Community Edition asks for its EULA once; an instance that has it already
# answers the GET with accepted=true and the POST changes nothing.
curl -fsS "${auth[@]}" "$ref/service/rest/v1/system/eula" \
  | python3 -I -c 'import json,sys; d=json.load(sys.stdin); d["accepted"]=True; print(json.dumps(d))' \
  >"$work/eula.json" \
  && curl -fsS -o /dev/null "${auth[@]}" -H 'Content-Type: application/json' \
    --data @"$work/eula.json" "$ref/service/rest/v1/system/eula" \
  || heavy_log "no EULA endpoint on this Nexus; carrying on"

local storage='"online":true,"storage":{"blobStoreName":"default","strictContentTypeValidation":true,"writePolicy":"allow"}'
curl -fsS -o /dev/null "${auth[@]}" -H 'Content-Type: application/json' \
  --data "{\"name\":\"maven-hosted\",$storage,\"maven\":{\"versionPolicy\":\"RELEASE\",\"layoutPolicy\":\"STRICT\",\"contentDisposition\":\"INLINE\"}}" \
  "$ref/service/rest/v1/repositories/maven/hosted" || heavy_fail "creating maven-hosted on Nexus failed"
curl -fsS -o /dev/null "${auth[@]}" -H 'Content-Type: application/json' \
  --data "{\"name\":\"npm-rest\",$storage}" \
  "$ref/service/rest/v1/repositories/npm/hosted" || heavy_fail "creating npm-rest on Nexus failed"

# The same bytes for both servers. A jar is a real zip: the repository
# validates content types, and a text file named .jar is a 400 there.
nexus_jar() {
  python3 -I -c 'import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as z:
    z.writestr(zipfile.ZipInfo("META-INF/MANIFEST.MF", (1980, 1, 1, 0, 0, 0)), "Manifest-Version: 1.0\nCreated-By: " + sys.argv[2] + "\n")' "$1" "$2"
}
local g="org/nexusprobe" a="probe-$HEAVY_RUN" v
for v in 1.9.0 1.10.0; do
  printf '<?xml version="1.0" encoding="UTF-8"?>\n<project><modelVersion>4.0.0</modelVersion><groupId>org.nexusprobe</groupId><artifactId>%s</artifactId><version>%s</version><packaging>jar</packaging></project>\n' \
    "$a" "$v" >"$work/$a-$v.pom"
  nexus_jar "$work/$a-$v.jar" "$a $v"
  for ext in pom jar; do
    curl -sS --fail-with-body -o "$work/put.out" "${auth[@]}" --upload-file "$work/$a-$v.$ext" \
      "$ref/repository/maven-hosted/$g/$a/$v/$a-$v.$ext" \
      || { cat "$work/put.out" >&2; heavy_fail "deploying $a-$v.$ext to Nexus failed"; }
    curl -fsS -o /dev/null -H "Authorization: Bearer $ADMIN_TOKEN" --upload-file "$work/$a-$v.$ext" \
      "$NEXUS/maven-hosted/$g/$a/$v/$a-$v.$ext" || heavy_fail "deploying $a-$v.$ext to BatleHub failed"
  done
done
local npm_pkg="nexus-rest-$HEAVY_RUN"
python3 -I - "$work/packument.json" "$npm_pkg" <<'PYEOF'
import base64, hashlib, io, json, sys, tarfile
out, name = sys.argv[1], sys.argv[2]
def tarball(version):
    manifest = json.dumps({"name": name, "version": version}).encode()
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        info = tarfile.TarInfo("package/package.json")
        info.size, info.mtime = len(manifest), 0
        tar.addfile(info, io.BytesIO(manifest))
    return buf.getvalue()
tgz = tarball("1.0.0")
dist = {"shasum": hashlib.sha1(tgz).hexdigest(),
        "tarball": f"http://x/{name}/-/{name}-1.0.0.tgz"}
doc = {"_id": name, "name": name, "dist-tags": {"latest": "1.0.0"},
       "versions": {"1.0.0": {"name": name, "version": "1.0.0", "dist": dist}},
       "_attachments": {f"{name}-1.0.0.tgz": {"content_type": "application/octet-stream",
                        "data": base64.b64encode(tgz).decode(), "length": len(tgz)}}}
json.dump(doc, open(out, "w"))
open(out.replace("packument.json", "upload.tgz"), "wb").write(tarball("1.1.0"))
PYEOF
curl -fsS -o /dev/null "${auth[@]}" -X PUT -H 'Content-Type: application/json' \
  --data @"$work/packument.json" "$ref/repository/npm-rest/$npm_pkg" || heavy_fail "npm publish to Nexus failed"
curl -fsS -o /dev/null -H "Authorization: Bearer $ADMIN_TOKEN" -X PUT -H 'Content-Type: application/json' \
  --data @"$work/packument.json" "$NEXUS/npm-rest/$npm_pkg" || heavy_fail "npm publish to BatleHub failed"

# Nexus indexes search a moment after a write.
nexus_search_settles() {
  local want=$1 _
  for _ in $(seq 1 60); do
    [[ "$(curl -fsS "${auth[@]}" "$ref/service/rest/v1/search?repository=maven-hosted&group=org.nexusprobe" \
      | python3 -I -c 'import json,sys; print(len(json.load(sys.stdin)["items"]))')" == "$want" ]] && return
    sleep 2
  done
  heavy_fail "Nexus search never showed $want org.nexusprobe components"
}

# The REST writes (phase 4), the same form to both servers: Nexus answers 204.
rest_upload_both() {
  local repo=$1 st_ref st_ours; shift
  st_ref=$(curl -sS -o "$work/up-ref.out" -w '%{http_code}' "${auth[@]}" "$@" \
    "$ref/service/rest/v1/components?repository=$repo")
  st_ours=$(curl -sS -o "$work/up-ours.out" -w '%{http_code}' -H "Authorization: Bearer $ADMIN_TOKEN" "$@" \
    "$HEAVY_TAP_BASE/service/rest/v1/components?repository=$repo")
  [[ $st_ref == 204 && $st_ours == 204 ]] \
    || { cat "$work/up-ref.out" "$work/up-ours.out" >&2; heavy_fail "upload to $repo: Nexus $st_ref, BatleHub $st_ours"; }
}
local up="upload-$HEAVY_RUN" drop="drop-$HEAVY_RUN"
printf '<?xml version="1.0" encoding="UTF-8"?>\n<project><modelVersion>4.0.0</modelVersion><groupId>org.nexusprobe</groupId><artifactId>%s</artifactId><version>2.0.0</version><packaging>jar</packaging></project>\n' "$up" >"$work/$up.pom"
nexus_jar "$work/$up.jar" "$up"
printf '<?xml version="1.0" encoding="UTF-8"?>\n<project><modelVersion>4.0.0</modelVersion><groupId>org.nexusprobe</groupId><artifactId>%s</artifactId><version>1.0.0</version><packaging>pom</packaging></project>\n' "$drop" >"$work/$drop.pom"
heavy_mark "rest-upload"
rest_upload_both maven-hosted -F "maven2.asset1=@$work/$up.pom" -F maven2.asset1.extension=pom \
  -F "maven2.asset2=@$work/$up.jar" -F maven2.asset2.extension=jar
rest_upload_both maven-hosted -F "maven2.asset1=@$work/$drop.pom" -F maven2.asset1.extension=pom
rest_upload_both npm-rest -F "npm.asset=@$work/upload.tgz"
nexus_search_settles 4
heavy_mark "rest-delete"
local base hdr id st
for base in "$ref" "$HEAVY_TAP_BASE"; do
  if [[ $base == "$ref" ]]; then hdr=("${auth[@]}"); else hdr=(-H "Authorization: Bearer $ADMIN_TOKEN"); fi
  id=$(curl -fsS "${hdr[@]}" "$base/service/rest/v1/search?repository=maven-hosted&name=$drop" \
    | python3 -I -c 'import json,sys; i=json.load(sys.stdin)["items"]; print(i[0]["id"] if len(i)==1 else "")')
  [[ -n $id ]] || heavy_fail "$drop is not the one search hit on $base"
  st=$(curl -sS -o /dev/null -w '%{http_code}' "${hdr[@]}" -X DELETE "$base/service/rest/v1/components/$id")
  [[ $st == 204 ]] || heavy_fail "DELETE $drop on $base answered $st"
done
nexus_search_settles 3

local q="repository=maven-hosted&maven.groupId=org.nexusprobe&maven.artifactId=$a"
local calls=(
  "repositories/maven-hosted"
  "repositories/nope"
  "components?repository=maven-hosted"
  "components?repository=npm-rest"
  "components?repository=nope"
  "assets?repository=maven-hosted"
  "search?repository=maven-hosted&group=org.nexusprobe&sort=version"
  "search?repository=maven-hosted&name=$a&version=1.9.0"
  "search/assets?$q&maven.extension=jar"
  "search/assets/download?$q&maven.extension=jar&sort=version"
  "search/assets/download?$q&maven.extension=jar"
  "search/assets/download?$q&version=9.9.9"
)
heavy_mark "rest"
python3 -I - "$work/calls.json" "$ref" "$HEAVY_TAP_BASE" "$pw" "$ADMIN_TOKEN" "${calls[@]}" <<'PYEOF'
import base64, json, sys, urllib.error, urllib.request
out, ref, ours, pw, token, *calls = sys.argv[1:]
class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None
opener = urllib.request.build_opener(NoRedirect)
def get(base, call, header):
    req = urllib.request.Request(f"{base}/service/rest/v1/{call}", headers={"Authorization": header})
    try:
        resp = opener.open(req, timeout=60)
    except urllib.error.HTTPError as e:
        resp = e
    raw = resp.read()
    try:
        body = json.loads(raw) if raw else None
    except ValueError:
        body = raw.decode(errors="replace")[:200]
    return {"status": resp.status if hasattr(resp, "status") else resp.code,
            "location": resp.headers.get("Location"), "body": body}
basic = "Basic " + base64.b64encode(f"admin:{pw}".encode()).decode()
def key(call):
    path, _, query = call.partition("?")
    names = sorted(p.split("=")[0] for p in query.split("&") if p)
    return path + ("?" + "&".join(names) if names else "")
json.dump([{"call": key(c), "nexus": get(ref, c, basic), "batlehub": get(ours, c, f"Bearer {token}")}
           for c in calls], open(out, "w"), indent=1)
PYEOF
python3 -I tests/heavy/nexus_rest_diff.py "$work/calls.json" tests/heavy/nexus_rest_known.txt \
  || { cat "$work/calls.json" >&2
    heavy_fail "BatleHub's Nexus REST answers differ from the real Nexus's (above)"; }
heavy_log "NEXUS-REST-OK"

# Phase 5: the same Nexus, copied in by `batlehub-cli import nexus` as the
# operator would, then read back through BatleHub byte for byte.
heavy_mark "import"
nexus_import() {
  NEXUS_PASSWORD="$pw" heavy_cli "$ADMIN_TOKEN" import nexus --from "$ref" \
    --repository "$1" --nexus-user admin --registry "$2"
  [[ $HEAVY_CLI_CODE == 0 ]] && grep -q "$3" "$HEAVY_CLI_OUT" \
    || { cat "$HEAVY_CLI_OUT" >&2; heavy_fail "import nexus $1 -> $2 did not report '$3'"; }
}
nexus_import maven-hosted "mvn-import-$HEAVY_RUN" "imported 3, skipped 0, errors 0"
nexus_import npm-rest "npm-import-$HEAVY_RUN" "imported 2, skipped 0, errors 0"
nexus_import maven-hosted "mvn-import-$HEAVY_RUN" "imported 0, skipped 3, errors 0"
curl -fsS -o "$work/imported.jar" \
  "$HEAVY_TAP_BASE/proxy/mvn-import-$HEAVY_RUN/maven2/$g/$a/1.10.0/$a-1.10.0.jar" \
  && cmp -s "$work/imported.jar" "$work/$a-1.10.0.jar" \
  || heavy_fail "the imported $a-1.10.0.jar is not the bytes deployed to Nexus"
curl -fsS -o "$work/imported.tgz" \
  "$HEAVY_TAP_BASE/proxy/npm-import-$HEAVY_RUN/$npm_pkg/-/$npm_pkg-1.1.0.tgz" \
  && cmp -s "$work/imported.tgz" "$work/upload.tgz" \
  || heavy_fail "the imported $npm_pkg-1.1.0.tgz is not the bytes uploaded to Nexus"
heavy_wire_after "import" "PUT /proxy/mvn-import-$HEAVY_RUN/maven2/$g/$a/1.9.0/$a-1.9.0.pom -> 201" \
  "the import did not publish the Maven history through the native route"
heavy_wire_after "import" "PUT /proxy/npm-import-$HEAVY_RUN/$npm_pkg -> 200" \
  "the import did not publish the npm history through the native route"
heavy_log "NEXUS-IMPORT-OK"
}

# ── The whole run ────────────────────────────────────────────────────────────

for phase in "${WANTED[@]}"; do
  "phase_$phase"
done

# Up to the import, which publishes through /proxy/ on purpose.
awk 'index($0, "### import") == 1 { exit } index($0, "/proxy/") { found = 1 } END { exit !found }' \
  "$HEAVY_LOG" \
  && heavy_fail "a client sent a request to /proxy/: a generated document advertised the native URL"

heavy_done NEXUS-COMPAT-HEAVY-OK
