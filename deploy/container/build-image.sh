#!/usr/bin/env bash
set -euo pipefail

image=${1:?Provide the image tag}
image_context=${2:+$(realpath "$2")}
container_directory=$(realpath "$(dirname "${BASH_SOURCE[0]}")")
cd "$container_directory/../.."

case "$(uname -s)/$(uname -m)" in
    Linux/x86_64) platform=linux/amd64 ;;
    Linux/aarch64) platform=linux/arm64 ;;
    *)
        echo 'Build this image on Linux x86-64 or ARM64.' >&2
        exit 1
        ;;
esac

source_revision=$(git rev-parse HEAD)
if [[ -z "$image_context" ]]; then
    target_directory=$(realpath -m "${CARGO_TARGET_DIR:-target}")
    build_directory=$(mktemp -d)
    trap 'rm -rf "$build_directory"' EXIT
    image_context="$build_directory/image"
    build_messages="$build_directory/cargo-messages.jsonl"
    mkdir "$image_context"

    uv sync --locked --no-install-package hebbian-rua
    uv run --no-sync rua-dev setup
    time CC="${CC:-clang-21}" CXX="${CXX:-clang++-21}" cargo build --locked --release \
        --target-dir "$target_directory" -p hebbian-rua-server -p livekit-cameras \
        --message-format=json-render-diagnostics >"$build_messages"

    uv run --no-sync python - "$image_context" "$build_messages" <<'PYTHON'
import sys
from pathlib import Path

from rua_dev.packaging import stage_container_notices, stage_robot_assets

image_context = Path(sys.argv[1])
stage_container_notices(Path.cwd(), image_context, Path(sys.argv[2]))
stage_robot_assets(Path.cwd(), image_context)
PYTHON

    install -s "$target_directory"/release/hebbian-rua-{server,media} "$image_context/"
fi

base_options=()
if [[ -n ${RUA_RUNTIME_BASE_CACHE:-} ]]; then
    # Only the Dockerfile and target platform determine the base. Never cache release files.
    base_digest=$(sha256sum "$container_directory/Dockerfile" | cut -d' ' -f1)
    base_tag="localhost/rua-runtime-base:${platform#linux/}-$base_digest"
    base_archive="$RUA_RUNTIME_BASE_CACHE/${platform#linux/}-$base_digest.tar"
    if [[ ! -f "$base_archive" ]] || ! docker load --input "$base_archive"; then
        mkdir -p "$RUA_RUNTIME_BASE_CACHE"
        docker build --platform "$platform" --target runtime-base --build-arg SOURCE_DATE_EPOCH=0 \
            --file "$container_directory/Dockerfile" --tag "$base_tag" "$image_context"
        docker save --output "$base_archive" "$base_tag"
    fi
    base_options=(--build-context "runtime-base=docker-image://$base_tag")
fi

# A fixed epoch prevents regenerated file and directory timestamps from changing layer digests.
time docker build "${base_options[@]}" --platform "$platform" --label "org.opencontainers.image.revision=$source_revision" \
    --build-arg SOURCE_DATE_EPOCH=0 \
    --output type=image,oci-mediatypes=true,compression=zstd,compression-level=19,force-compression=true,rewrite-timestamp=true \
    --build-arg "RUA_DEPLOYMENT_REVISION=$source_revision" \
    --file "$container_directory/Dockerfile" --tag "$image" "$image_context"
