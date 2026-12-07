#!/usr/bin/env bash
set -euo pipefail

image=${1:?Provide the image tag}
container_directory=$(realpath "$(dirname "${BASH_SOURCE[0]}")")
cd "$container_directory/../.."

case "$(uname -s)/$(uname -m)" in
    Linux/x86_64) platform=linux/amd64 ;;
    Linux/aarch64) platform=linux/arm64 ;;
    *) echo 'Build this image on Linux x86-64 or ARM64.' >&2; exit 1 ;;
esac

source_revision=$(git rev-parse HEAD)
target_directory=$(realpath -m "${CARGO_TARGET_DIR:-target}")
image_context=$(mktemp -d)
trap 'rm -rf "$image_context"' EXIT

uv sync --locked --no-install-package hebbian-rua
uv run --no-sync rua-dev setup
time CC="${CC:-clang-21}" CXX="${CXX:-clang++-21}" cargo build --locked --release \
    --target-dir "$target_directory" -p hebbian-rua-server -p livekit-cameras

install -s "$target_directory"/release/hebbian-rua-{server,media} "$image_context/"
cp -a profiles "$image_context/"
mkdir "$image_context/robots"
cp -LR robots/so101 "$image_context/robots/"

time docker build --platform "$platform" --label "org.opencontainers.image.revision=$source_revision" \
    --file "$container_directory/Dockerfile" --tag "$image" "$image_context"
