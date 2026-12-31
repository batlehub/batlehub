#!/usr/bin/env bash
# Heavy Nexus URL test (RFC 0059 phase 1): npm, mvn, twine/pip and dotnet,
# each configured with the URLs it would carry for a Nexus Repository and
# nothing else, publish and install against BatleHub.
#
# What this proves, on the wire and not on exit codes:
#
#   1. Each client's publish reaches the registry through `/repository/<name>/`
#      in the path layout Nexus uses for its format.
#   2. Each install reads documents BatleHub generated, and follows the URLs
#      in them back under `/repository/<name>/`: no request of the whole run
#      goes to `/proxy/`. npm and NuGet scope the credential by URL prefix, so
#      one advertised `/proxy/` URL would be a request sent without it.
#
# Run via `task test:nexus-compat-heavy` or directly. Needs network for Maven
# Central (the group's plugins).
#
# Environment knobs: DATABASE_URL (required), HEAVY_PORT (8242),
# HEAVY_TAP_PORT (8243), COVERAGE, DOTNET_VERSION (10).

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

heavy_init nexus-compat 8242 8243
heavy_need npm "nodejs"
heavy_need python3 "python3 with venv"
heavy_runner_for mvn maven@3.9.16 java@temurin-21.0.11+10.0.LTS
MVN=("${HEAVY_RUNNER[@]}" mvn)
DOTNET_VERSION="${DOTNET_VERSION:-10}"
heavy_runner_for dotnet "dotnet@$DOTNET_VERSION"
DOTNET=("${HEAVY_RUNNER[@]}" dotnet)

heavy_start_server tests/heavy/config.nexus-compat.toml
heavy_start_tap

NEXUS="$HEAVY_TAP_BASE/repository"
TAP_KEY="//127.0.0.1:$HEAVY_TAP_PORT/repository"

# ── npm ──────────────────────────────────────────────────────────────────────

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

# ── Maven ────────────────────────────────────────────────────────────────────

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

# ── twine and pip ────────────────────────────────────────────────────────────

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

# ── dotnet ───────────────────────────────────────────────────────────────────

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

# ── The whole run ────────────────────────────────────────────────────────────

heavy_wire_not "/proxy/" \
  "a client sent a request to /proxy/: a generated document advertised the native URL"

heavy_done NEXUS-COMPAT-HEAVY-OK
