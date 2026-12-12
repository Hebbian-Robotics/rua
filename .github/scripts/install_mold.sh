#!/usr/bin/env bash
set -euo pipefail

# WHY: Linker-only jobs can use Ubuntu Noble's package without refreshing
# every apt index. Keep the verified archive on the job's Cargo cache volume.
architecture="$(dpkg --print-architecture)"
case "$architecture" in
  amd64)
    mirror=https://archive.ubuntu.com/ubuntu
    checksum=6427745eaedb5349a276a9d127cb697edf8c82140a93bd0f338e94dab27947e1
    ;;
  arm64)
    mirror=https://ports.ubuntu.com/ubuntu-ports
    checksum=59a7a7d60c82ca75a083584f639190ac3796cdbf037a9fb8c6473c0e28427aaf
    ;;
  *)
    echo "Unsupported linker architecture: $architecture" >&2
    exit 1
    ;;
esac

package="mold_2.30.0+dfsg-1build1_${architecture}.deb"
archive="target/ci-tools/$package"
mkdir -p target/ci-tools
if ! echo "$checksum  $archive" | sha256sum --check --status 2>/dev/null; then
  if ! curl --fail --silent --show-error --location --connect-timeout 5 --max-time 15 --retry 1 \
    --output "$archive" "$mirror/pool/universe/m/mold/$package"; then
    sudo apt-get update
    sudo apt-get install -y --no-install-recommends mold
    exit 0
  fi
  echo "$checksum  $archive" | sha256sum --check
fi
directory="$(mktemp -d "$RUNNER_TEMP/mold.XXXXXX")"
dpkg-deb --extract "$archive" "$directory"
echo "$directory/usr/bin" >>"$GITHUB_PATH"
