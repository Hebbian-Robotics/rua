#!/usr/bin/env bash
set -euo pipefail

wheel=${1:?input wheel}
wheel_directory=${2:?repaired wheel directory}
script_directory=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

uv venv --python 3.14 "$scratch/venv"
uv pip sync --python "$scratch/venv/bin/python" --only-binary :all: --require-hashes "$script_directory/wheel-repair-requirements.txt"
# auditwheel resolves patchelf from PATH.
export PATH="$scratch/venv/bin:$PATH"

case "$(uname -s)" in
    Linux)
        auditwheel repair --plat "manylinux_2_39_$(uname -m)" --wheel-dir "$wheel_directory" "$wheel"
        ;;
    Darwin)
        delocate-wheel --require-archs "$(uname -m)" --wheel-dir "$wheel_directory" "$wheel"
        ;;
    *)
        echo "Unsupported CLI wheel repair host: $(uname -s)" >&2
        exit 1
        ;;
esac
