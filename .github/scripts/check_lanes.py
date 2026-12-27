import json
import os
import subprocess
import sys
from pathlib import Path, PurePosixPath

ALL_LANES = {
    "documentation",
    "comments",
    "release_workflow",
    "python",
    "typescript",
    "rust",
    "rust_sdk",
    "windows_client",
    "server",
    "viewer",
    "contracts",
    "wheel",
}
TYPESCRIPT_CONFIG = {
    ".nvmrc",
    "biome.json",
    "components.json",
    "knip.json",
    "package.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "tsconfig.json",
}
RUST_CONFIG = {
    "Cargo.lock",
    "Cargo.toml",
    "clippy.toml",
    "rust-toolchain.toml",
}
WINDOWS_CLIENT_LANE = {"windows_client"}
RUST_CONFIGURATION_LANES = {
    "comments",
    "rust",
    "python",
    "server",
    "contracts",
    "wheel",
}
WIRE_CONTRACT_LANES = RUST_CONFIGURATION_LANES | {"typescript"}
SDK_LANES = {"comments", "rust_sdk", "python", "server", "wheel"}
SDK_TEST_LANES = {"comments", "rust_sdk"}
SERVER_LANES = {"comments", "rust", "server", "wheel"}
RUST_TEST_LANES = {"comments", "rust"}
TYPESCRIPT_LANES = {"comments", "typescript"}
TYPESCRIPT_SDK_LANES = TYPESCRIPT_LANES | {"server"}
VIEWER_LANES = TYPESCRIPT_LANES | {"viewer"}
PYTHON_LANES = {"comments", "python"}
ROBOT_EXAMPLE_LANES = RUST_TEST_LANES | {"python", "server"}

FILE_LANES = {
    "source-doc-lint.toml": {"comments"},
    "tooling/source-doc-lint/install-ci.sh": {"comments"},
    "tooling/source-doc-lint/SHA256SUMS": {"comments"},
    ".github/actionlint.yaml": {"release_workflow"},
    ".github/workflows/build-artifacts.yml": {"release_workflow"},
    ".github/workflows/publish.yml": {"release_workflow", "wheel"},
    "tooling/build-native-executable.sh": {"release_workflow"},
    "deploy/container/build-image.sh": {"release_workflow"},
    "deploy/container/Dockerfile": {"release_workflow"},
    "THIRD_PARTY_NOTICES.md": {"documentation", "wheel"},
    "licenses/media-notices.md": {"documentation", "wheel"},
    "server/Cargo.toml": SERVER_LANES | {"contracts"},
    "server/tests/sdk.rs": SDK_TEST_LANES,
    # WHY: Wheel assembly checks the firmware's SO-101 revision against the asset pin.
    "firmware/esp32/Cargo.toml": RUST_TEST_LANES | {"wheel"},
    "examples/external_observation/pyproject.toml": PYTHON_LANES,
    "examples/external_observation/uv.lock": PYTHON_LANES,
    "examples/mujoco_sim/pyproject.toml": PYTHON_LANES,
    "examples/mujoco_sim/uv.lock": PYTHON_LANES,
    "tooling/rua_dev/validation.py": PYTHON_LANES | {"rust", "server"},
    "tooling/rua_dev/versions.py": PYTHON_LANES | {"wheel"},
    "tooling/rua_dev/native_build.py": PYTHON_LANES | {"rust", "server"},
    "tooling/rua_dev/robot_assets.py": SERVER_LANES | {"python"},
    "tooling/rua_dev/contracts.py": PYTHON_LANES | {"contracts"},
    "tooling/rua_dev/generated.py": PYTHON_LANES | {"contracts"},
    "examples/typescript/viewer/shared/media-status-schema.ts": VIEWER_LANES
    | {"contracts"},
    "examples/typescript/viewer/shared/recording-status-schema.ts": VIEWER_LANES
    | {"contracts"},
    "scripts/build-standalone-cli.sh": {"release_workflow"},
    "scripts/find-release-cli-artifacts.sh": {"release_workflow"},
    "scripts/build-client.ts": TYPESCRIPT_SDK_LANES,
    "scripts/check-client-package.ts": TYPESCRIPT_SDK_LANES,
    "scripts/lint-json-examples.ts": TYPESCRIPT_LANES | {"documentation"},
    "scripts/lint-json-examples.test.ts": TYPESCRIPT_LANES | {"documentation"},
    "schemas/robot-tools.json": WIRE_CONTRACT_LANES | {"documentation"},
    "kubb.config.ts": TYPESCRIPT_LANES | {"contracts"},
    "vite.config.ts": TYPESCRIPT_LANES,
    "hebbian_rua/adapters/contract.py": WIRE_CONTRACT_LANES,
    "hebbian_rua/simulator/contract.py": WIRE_CONTRACT_LANES,
}

# CONSTRAINT: Configure specialized subtrees before their enclosing directories.
DIRECTORY_LANES = (
    (".cargo", RUST_CONFIGURATION_LANES | WINDOWS_CLIENT_LANE),
    ("contracts", WIRE_CONTRACT_LANES | WINDOWS_CLIENT_LANE),
    ("schemas", WIRE_CONTRACT_LANES),
    ("server-schema", {"comments", "rust", "contracts", "wheel"}),
    ("sdk/src/generated", SDK_LANES | WINDOWS_CLIENT_LANE | {"contracts"}),
    ("sdk/tests", SDK_TEST_LANES | WINDOWS_CLIENT_LANE),
    ("sdk", SDK_LANES | WINDOWS_CLIENT_LANE),
    ("python-bindings", SDK_LANES),
    ("rua-media/tests", RUST_TEST_LANES),
    ("rua-media", {"comments", "rust", "wheel"}),
    ("cli", {"comments", "rust", "wheel"}),
    ("server/tests/sdk", SDK_TEST_LANES),
    ("server/tests", RUST_TEST_LANES),
    ("server", SERVER_LANES),
    ("adapters", SERVER_LANES),
    ("controller/tests", RUST_TEST_LANES),
    ("controller", SERVER_LANES),
    ("server-core/tests", RUST_TEST_LANES),
    ("server-core", SERVER_LANES),
    ("compiler", SERVER_LANES),
    ("controller-cloud", SERVER_LANES),
    ("server-access", SERVER_LANES),
    ("robot-geometry", SERVER_LANES),
    ("recordings", SERVER_LANES),
    ("firmware/esp32", RUST_TEST_LANES),
    ("robots", SERVER_LANES | {"python"}),
    ("tooling/architecture", RUST_TEST_LANES),
    ("tooling/rua_dev/generators", PYTHON_LANES | {"contracts"}),
    ("tooling/rua_dev/licenses", PYTHON_LANES | {"wheel"}),
    ("examples/typescript/viewer", VIEWER_LANES),
    ("examples/typescript/agent", VIEWER_LANES),
    ("examples/typescript", TYPESCRIPT_LANES),
    ("typescript-client/src/generated", TYPESCRIPT_SDK_LANES | {"contracts"}),
    ("typescript-client", TYPESCRIPT_SDK_LANES),
    ("hebbian_rua/client/contract", WIRE_CONTRACT_LANES),
    ("hebbian_rua", PYTHON_LANES | {"server", "wheel"}),
    ("tests/fixtures", ALL_LANES),
    ("tests", PYTHON_LANES | {"server"}),
    ("typings", PYTHON_LANES | {"server"}),
    # WHY: Rust server tests load these profiles directly from the checkout.
    ("examples/external_observation/src/rua_head_example/files", ROBOT_EXAMPLE_LANES),
    ("examples/external_observation", PYTHON_LANES | {"server"}),
    ("examples/mobile_manipulator", ROBOT_EXAMPLE_LANES),
    ("examples/rotary_joint", ROBOT_EXAMPLE_LANES),
    ("examples/libero", PYTHON_LANES | {"server"}),
    ("examples/mujoco_sim", PYTHON_LANES | {"server"}),
    ("examples/python", PYTHON_LANES),
    ("examples/applications", PYTHON_LANES),
)


def file_lanes(filename: str) -> set[str]:
    path = PurePosixPath(filename)
    if filename in FILE_LANES:
        return FILE_LANES[filename]
    if path.suffix == ".md" or filename == ".markdownlint-cli2.jsonc":
        return {"documentation"}
    if filename in TYPESCRIPT_CONFIG:
        return TYPESCRIPT_SDK_LANES | {"documentation", "contracts"}
    if filename in RUST_CONFIG:
        return RUST_CONFIGURATION_LANES | WINDOWS_CLIENT_LANE
    for directory, lanes in DIRECTORY_LANES:
        if path.is_relative_to(directory):
            return lanes
    if path.suffix == ".py" and path.is_relative_to("scripts"):
        return PYTHON_LANES
    return ALL_LANES


def changed_lanes(event_name: str) -> set[str]:
    try:
        if event_name == "pull_request":
            parents = subprocess.check_output(
                ["git", "rev-list", "--parents", "-n", "1", "HEAD"], text=True
            ).split()
            if len(parents) != 3:
                return ALL_LANES
            # CONSTRAINT: The PR checkout is a merge commit with the exact base as first parent.
            base, head = parents[1], parents[0]
        elif event_name == "push":
            event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
            base, head = event["before"], event["after"]
            if not all(
                isinstance(revision, str)
                and len(revision) == 40
                and all(character in "0123456789abcdef" for character in revision)
                for revision in (base, head)
            ):
                return ALL_LANES
        else:
            return ALL_LANES
        changes = subprocess.check_output(
            ["git", "diff", "--name-status", "--no-renames", "-z", base, head, "--"]
        )
        if not changes:
            return ALL_LANES
        fields = os.fsdecode(changes.removesuffix(b"\0")).split("\0")
        lanes: set[str] = set()
        for status, filename in zip(fields[::2], fields[1::2], strict=True):
            lanes.update(file_lanes(filename))
            if status != "M":
                lanes.add("documentation")
        return lanes
    except (
        KeyError,
        OSError,
        subprocess.CalledProcessError,
        TypeError,
        ValueError,
    ) as error:
        print(f"Could not classify {event_name} changes: {error}", file=sys.stderr)
        return ALL_LANES


def main() -> None:
    lanes = changed_lanes(os.environ["GITHUB_EVENT_NAME"])
    print(f"Selected checks: {', '.join(sorted(lanes))}")
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        for lane in sorted(ALL_LANES):
            print(f"{lane}={str(lane in lanes).lower()}", file=output)


if __name__ == "__main__":
    main()
