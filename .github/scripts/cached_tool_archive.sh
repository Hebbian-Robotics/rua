#!/usr/bin/env bash
set -euo pipefail

# Namespace persists target across checks. Always verify archives before extraction.
checksum=${1:?Expected a SHA-256 checksum}
url=${2:?Expected a release archive URL}
cache_directory=target/ci-tool-archives
archive="$cache_directory/$checksum.tar.gz"

verify_archive() {
  printf '%s  %s\n' "$checksum" "$1" | shasum -a 256 -c - >/dev/null
}

if [[ ! -f "$archive" ]] || ! verify_archive "$archive"; then
  mkdir -p "$cache_directory"
  download=$(mktemp "$cache_directory/download.XXXXXX")
  trap 'rm -f "$download"' EXIT
  curl --fail --silent --show-error --location --connect-timeout 10 --max-time 30 --retry 2 \
    --output "$download" "$url"
  verify_archive "$download"
  mv "$download" "$archive"
fi
printf '%s\n' "$archive"
