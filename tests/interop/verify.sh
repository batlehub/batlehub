#!/usr/bin/env bash
# apt/dnf interop verification for BatleHub's Deb/RPM repository hosting.
#
# Generates signed APT + RPM repositories using the PRODUCTION signing and
# index-generation code (the `repo_interop` generator in batlehub-adapters), then
# points **real** `apt` and `dnf` (in throwaway containers) at them over `file://`
# to confirm they accept BatleHub's hand-rolled Ed25519 OpenPGP signatures and
# generated metadata — end to end, including a full package install.
#
# Run via `task test:repo-interop` or directly. Requires podman or docker.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ENGINE="${CONTAINER_ENGINE:-}"
if [[ -z "$ENGINE" ]]; then
  if command -v podman >/dev/null 2>&1; then ENGINE=podman
  elif command -v docker >/dev/null 2>&1; then ENGINE=docker
  else echo "ERROR: need podman or docker" >&2; exit 1; fi
fi

DEBIAN_IMAGE="${DEBIAN_IMAGE:-docker.io/library/debian:stable-slim}"
FEDORA_IMAGE="${FEDORA_IMAGE:-docker.io/library/fedora:41}"
ALMA_IMAGE="${ALMA_IMAGE:-quay.io/almalinuxorg/almalinux:9}"
ARCH_IMAGE="${ARCH_IMAGE:-docker.io/library/archlinux:latest}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
OUT="$WORK/repos"
mkdir -p "$OUT"

echo "==> Generating signed repos with the production signing/index code"
REPO_INTEROP_OUT="$OUT" cargo test -p batlehub-adapters --test it -- \
  --ignored --exact repo_interop::generate_signed_repos --nocapture

# Mount flag: add SELinux relabel (:Z) when the engine is podman on an SELinux host.
MNT_SUFFIX="ro"
if [[ "$ENGINE" == "podman" ]]; then MNT_SUFFIX="ro,Z"; fi

echo "==> Verifying APT accepts the signed repo (update + install)"
"$ENGINE" run --rm --user 0 -v "$OUT/apt:/srv/apt:$MNT_SUFFIX" "$DEBIAN_IMAGE" bash -c '
  set -e
  mkdir -p /tmp/lists/partial /tmp/cache/archives/partial /tmp/aptetc
  echo "deb [signed-by=/srv/apt/key.asc] file:/srv/apt stable main" > /tmp/b.list
  APTOPT="-o Dir::Etc::SourceList=/tmp/b.list -o Dir::Etc::SourceParts=/tmp/aptetc \
          -o Dir::State::Lists=/tmp/lists -o Dir::Cache=/tmp/cache"
  apt-get $APTOPT update
  apt-get $APTOPT install -y --no-install-recommends hello-batlehub
  test -f /usr/share/doc/hello-batlehub/README
  echo "APT-INTEROP-OK"
'

echo "==> Verifying DNF accepts the signed repodata (makecache + install)"
"$ENGINE" run --rm --user 0 -e HOME=/tmp -v "$OUT/yum:/srv/yum:$MNT_SUFFIX" "$FEDORA_IMAGE" bash -c '
  set -e
  mkdir -p /tmp/repos /tmp/dnfcache
  printf "[batlehub]\nname=batlehub\nbaseurl=file:///srv/yum\nenabled=1\nrepo_gpgcheck=1\ngpgcheck=0\ngpgkey=file:///srv/yum/repodata/repomd.xml.key\n" \
    > /tmp/repos/batlehub.repo
  DNFOPT="--setopt=reposdir=/tmp/repos --setopt=cachedir=/tmp/dnfcache --disablerepo=* --enablerepo=batlehub"
  dnf -y $DNFOPT makecache
  dnf -y $DNFOPT install hello-batlehub
  test -f /usr/share/hello-batlehub/data.txt
  echo "DNF-INTEROP-OK"
'

# RFC 0054 §6.P observations 7 and 8, in dnf5 (Fedora) and dnf 4 (AlmaLinux).
# 7 is asserted: a file whose bytes are not the checksum primary.xml names is
# refused. 8 is recorded only: one NEVRA listed at two locations, as an older
# replica writes it during the migration; the RFC reads the result.
rpm_epoch_obs() {
  local label="$1" image="$2" out
  out="$("$ENGINE" run --rm --user 0 -e HOME=/tmp \
    -v "$OUT/yum-badsum:/srv/badsum:$MNT_SUFFIX" -v "$OUT/yum-dup:/srv/dup:$MNT_SUFFIX" \
    "$image" bash -c '
  mkdir -p /tmp/repos /tmp/dnfcache
  for r in badsum dup; do
    printf "[%s]\nname=%s\nbaseurl=file:///srv/%s\nenabled=1\nrepo_gpgcheck=1\ngpgcheck=0\ngpgkey=file:///srv/%s/repodata/repomd.xml.key\n" \
      "$r" "$r" "$r" "$r" > "/tmp/repos/$r.repo"
  done
  DNFOPT="--setopt=reposdir=/tmp/repos --setopt=cachedir=/tmp/dnfcache --disablerepo=*"
  dnf -y $DNFOPT --enablerepo=badsum install hello-badsum > /tmp/badsum.out 2>&1
  echo "OBS7 exit=$?"
  grep -iE "checksum|digest|mismatch|does not match|damaged" /tmp/badsum.out | sed "s/^/OBS7 text: /"
  test -e /usr/share/hello-badsum/data.txt && echo "OBS7 INSTALLED"
  dnf -y $DNFOPT --enablerepo=dup install hello-dup > /tmp/dup.out 2>&1
  echo "OBS8 exit=$?"
  tail -n 8 /tmp/dup.out | sed "s/^/OBS8 dnf: /"
  test -e /usr/share/hello-dup/data.txt && echo "OBS8 INSTALLED"
  ' 2>&1)" || true
  printf '%s\n' "$out" | sed "s/^/[$label] /"
  grep -q '^OBS7 exit=0$' <<<"$out" && { echo "ERROR: $label installed a package whose checksum does not match" >&2; return 1; }
  grep -q '^OBS7 exit=' <<<"$out" || { echo "ERROR: $label did not run observation 7" >&2; return 1; }
  grep -q '^OBS7 INSTALLED' <<<"$out" && { echo "ERROR: $label left the mismatched package installed" >&2; return 1; }
  grep -qi '^OBS7 text: .*checksum' <<<"$out" || { echo "ERROR: $label refused, but not on the checksum" >&2; return 1; }
  return 0
}

echo "==> RFC 0054 observations 7 and 8 (dnf5, dnf 4)"
rpm_epoch_obs dnf5 "$FEDORA_IMAGE"
rpm_epoch_obs dnf4 "$ALMA_IMAGE"

echo "==> Verifying pacman accepts the signed repo (sync + install)"
"$ENGINE" run --rm --user 0 -v "$OUT/pacman:/srv/pacman:$MNT_SUFFIX" "$ARCH_IMAGE" bash -c '
  set -e
  # Fresh keyring, then import and locally trust the BatleHub Ed25519 repo key.
  pacman-key --init
  pacman-key --add /srv/pacman/key.gpg
  FPR=$(gpg --homedir /etc/pacman.d/gnupg --list-keys --with-colons interop@batlehub.test \
        | awk -F: "/^fpr:/{print \$10; exit}")
  pacman-key --lsign-key "$FPR"

  # Replace pacman.conf with just our repo so the offline sync never reaches the
  # default Arch mirrors. SigLevel=Required verifies both the DB and the package
  # signature; $arch / $repo are expanded by pacman, so keep them literal here.
  cat > /etc/pacman.conf <<"PACMANCONF"
[options]
Architecture = x86_64
SigLevel = Required

[batlehub]
Server = file:///srv/pacman/$arch
PACMANCONF

  pacman -Sy
  pacman -S --noconfirm hello-batlehub
  test -f /usr/share/hello-batlehub/data.txt
  echo "PACMAN-INTEROP-OK"
'

echo "==> apt + dnf + pacman interop PASSED"
