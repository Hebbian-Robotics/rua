#!/usr/bin/env bash
set -euo pipefail

destination=${1:?standalone output directory}

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

uv run --no-sync python - "$scratch" <<'PYTHON'
import sys
from pathlib import Path

from rua_dev.models import WheelComponent
from rua_dev.packaging import build_component_wheel

build_component_wheel(Path.cwd(), WheelComponent.CLI, Path(sys.argv[1]))
PYTHON
wheel=$(printf '%s\n' "$scratch"/hebbian_rua_cli-*.whl)
case "$PLATFORM" in
    linux-*)
        uvx --with patchelf auditwheel repair --plat "manylinux_2_39_$(uname -m)" \
            --wheel-dir "$scratch/repaired" "$wheel"
        ;;
    macos-arm64)
        uvx --from delocate delocate-wheel --require-archs arm64 \
            --wheel-dir "$scratch/repaired" "$wheel"
        ;;
    *)
        echo "Unsupported staging CLI platform: $PLATFORM" >&2
        exit 1
        ;;
esac
archive=$(python3 scripts/package-standalone.py "$scratch"/repaired/*.whl "$PLATFORM" "$destination")
mkdir "$scratch/unpacked"
tar -xzf "$archive" -C "$scratch/unpacked"
"$scratch/unpacked/bin/rua" version --json | jq -e --arg commit "$RUA_BUILD_COMMIT" '.commit == $commit'
