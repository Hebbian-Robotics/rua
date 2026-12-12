#!/usr/bin/env bash
set -euo pipefail

component=${1:?Provide server, client, or media}
platform=${2:?Provide the artifact platform}
output_directory=${3:?Provide an output directory}
case "$component" in
    server) package=hebbian-rua-server; binary=hebbian-rua-server; executable=hebbian-rua-server ;;
    client) package=hebbian-rua; binary=rua; executable=rua ;;
    media) package=livekit-cameras; binary=hebbian-rua-media; executable=hebbian-rua-media ;;
    *) echo 'Expected server, client, or media.' >&2; exit 1 ;;
esac
case "$platform:$(uname -s):$(uname -m)" in
    linux-arm64:Linux:aarch64|linux-amd64:Linux:x86_64|macos-arm64:Darwin:arm64) ;;
    *) echo 'The artifact platform must match the build host.' >&2; exit 1 ;;
esac

cd "$(dirname "${BASH_SOURCE[0]}")/.."
mkdir -p "$output_directory"
output_directory="$(cd "$output_directory" && pwd)"
build_directory=$(mktemp -d)
trap 'rm -r "$build_directory"' EXIT
bundle="$build_directory/bundle"
mkdir "$bundle"
target_directory=${CARGO_TARGET_DIR:-target}
build_messages="$build_directory/cargo.jsonl"
source_revision=$(git rev-parse HEAD)

RUA_BUILD_COMMIT="$source_revision" cargo build --locked --release --package "$package" --bin "$binary" \
    --message-format=json-render-diagnostics > "$build_messages"
install -m 0755 "$target_directory/release/$binary" "$bundle/$executable"
case "$component" in
    server) "$bundle/$executable" controller --help ;;
    client|media) "$bundle/$executable" --help ;;
esac
if [[ "$platform" == linux-* ]]; then
    shared_libraries=$(ldd "$bundle/$executable")
    printf '%s\n' "$shared_libraries"
    [[ "$shared_libraries" != *'not found'* ]]
fi

install -m 0644 LICENSE THIRD_PARTY_NOTICES.md "$bundle/"
printf '%s\n' "$source_revision" > "$bundle/REVISION"
uv sync --locked --package rua-dev --no-dev --no-install-package hebbian-rua
uv run --no-sync python - \
    "$package" "$bundle" "$build_messages" <<'PYTHON'
import shutil
import sys
from pathlib import Path

from rua_dev.licenses.rust import collect_rust_licenses
from rua_dev.licenses.webrtc import collect_webrtc_license
from rua_dev.packaging import host_target, stage_robot_assets

package, bundle_path, messages = sys.argv[1:]
bundle = Path(bundle_path)
collect_rust_licenses(Path.cwd(), package, bundle / "licenses" / "rust", host_target())
if package == "hebbian-rua-server":
    stage_robot_assets(Path.cwd(), bundle)
if package == "livekit-cameras":
    shutil.copy2("licenses/media-notices.md", bundle / "licenses")
    shutil.copytree("licenses/recording-schema", bundle / "licenses" / "recording-schema")
    collect_webrtc_license(Path(messages), bundle / "licenses" / "webrtc")
PYTHON

archive="rua-$component-$platform.tar.gz"
tar -C "$bundle" -cf - . | gzip -1 > "$output_directory/$archive"
(
    cd "$output_directory"
    shasum -a 256 "$archive" > "$archive.sha256"
)
