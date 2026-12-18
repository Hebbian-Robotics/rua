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

prepare_runtime_base() (
    set -euo pipefail
    cache_directory=$RUA_RUNTIME_BASE_CACHE
    digest_directory=$RUA_RUNTIME_BASE_DIGEST_DIR
    mkdir -p -- "$cache_directory"
    umask 077
    mkdir -p -- "$digest_directory"
    if [[ "$cache_directory" -ef "$digest_directory" || -L "$digest_directory" || ! -O "$digest_directory" ]] ||
        ((8#$(stat -c %a "$digest_directory") & 0022)); then
        echo "Use a separate, owner-controlled runtime digest directory." >&2
        exit 1
    fi
    base_archive="$cache_directory/$base_key.tar"
    digest_file="$digest_directory/$base_key.sha256"
    staging_directory=$(mktemp -d)
    trap 'rm -rf "$staging_directory"' EXIT
    staged_archive="$staging_directory/base.tar"

    # Verify a private copy so replacing the shared file cannot change what Docker loads.
    if [[ -f "$digest_file" && ! -L "$digest_file" && -f "$base_archive" && ! -L "$base_archive" ]] &&
        cp -P -- "$base_archive" "$staged_archive" && [[ -f "$staged_archive" && ! -L "$staged_archive" ]] &&
        [[ $(<"$digest_file") =~ ^[a-f0-9]{64}$ ]] &&
        [[ $(sha256sum "$staged_archive" | cut -d' ' -f1) == "$(<"$digest_file")" ]] &&
        docker load --input "$staged_archive"; then
        return
    fi

    docker build --platform "$platform" --target runtime-base --build-arg SOURCE_DATE_EPOCH=0 \
        --file "$container_directory/Dockerfile" --tag "$base_tag" "$image_context"
    docker save "$base_tag" >"$staging_directory/created.tar"
    sha256sum "$staging_directory/created.tar" | cut -d' ' -f1 >"$staging_directory/digest"
    mv -fT -- "$staging_directory/created.tar" "$base_archive"
    mv -fT -- "$staging_directory/digest" "$digest_file"
)

base_options=()
if [[ -n ${RUA_RUNTIME_BASE_CACHE:-} && -n ${RUA_RUNTIME_BASE_DIGEST_DIR:-} ]]; then
    base_key="${platform#linux/}-$(sha256sum "$container_directory/Dockerfile" | cut -d' ' -f1)"
    base_tag="localhost/rua-runtime-base:$base_key"
    prepare_runtime_base
    base_options=(--build-context "runtime-base=docker-image://$base_tag")
fi

# A fixed epoch prevents regenerated file and directory timestamps from changing layer digests.
time docker build "${base_options[@]}" --platform "$platform" --label "org.opencontainers.image.revision=$source_revision" \
    --build-arg SOURCE_DATE_EPOCH=0 \
    --output type=image,oci-mediatypes=true,compression=zstd,compression-level=19,force-compression=true,rewrite-timestamp=true \
    --build-arg "RUA_DEPLOYMENT_REVISION=$source_revision" \
    --file "$container_directory/Dockerfile" --tag "$image" "$image_context"
