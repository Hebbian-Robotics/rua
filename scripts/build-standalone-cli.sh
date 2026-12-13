#!/usr/bin/env bash
set -euo pipefail

destination=${1:?standalone output directory}

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

uv run --no-sync rua-dev package component cli "$scratch"
bash scripts/repair-cli-wheel.sh "$scratch"/hebbian_rua_cli-*.whl "$scratch/repaired"
archive=$(python3 scripts/package-standalone.py "$scratch"/repaired/*.whl "$PLATFORM" "$destination")
mkdir "$scratch/unpacked"
tar -xzf "$archive" -C "$scratch/unpacked"
"$scratch/unpacked/bin/rua" version --json | jq -e --arg commit "$RUA_BUILD_COMMIT" '.commit == $commit'
