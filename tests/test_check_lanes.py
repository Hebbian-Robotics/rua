import json
import os
import runpy
import subprocess
import sys
from pathlib import Path

import pytest

CLASSIFIER = Path(__file__).resolve().parents[1] / ".github/scripts/check_lanes.py"


def git(repository: Path, *arguments: str) -> str:
    return subprocess.check_output(
        [
            "git",
            "-c",
            "user.name=CI test",
            "-c",
            "user.email=ci@example.invalid",
            *arguments,
        ],
        cwd=repository,
        text=True,
    ).strip()


def commit_file(repository: Path, filename: str) -> str:
    file = repository / filename
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text("fixture\n")
    git(repository, "add", filename)
    git(repository, "commit", "--quiet", "--message", filename)
    return git(repository, "rev-parse", "HEAD")


def classify_push(repository: Path, base: str, head: str) -> dict[str, str]:
    event_path = repository / "push.json"
    event_path.write_text(json.dumps({"before": base, "after": head}))
    output_path = repository / "check-outputs"
    subprocess.run(
        [sys.executable, str(CLASSIFIER)],
        cwd=repository,
        env=os.environ
        | {
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_EVENT_PATH": str(event_path),
            "GITHUB_OUTPUT": str(output_path),
        },
        check=True,
    )
    return dict(line.split("=", 1) for line in output_path.read_text().splitlines())


@pytest.fixture
def checkout(tmp_path: Path) -> Path:
    git(tmp_path, "init", "--quiet")
    return tmp_path


def test_push_selects_the_live_viewer_across_the_whole_commit_range(
    checkout: Path,
) -> None:
    before = commit_file(checkout, "README.md")
    commit_file(checkout, "examples/typescript/viewer/server/src/main.ts")
    after = commit_file(checkout, "docs/viewer.md")

    checks = classify_push(checkout, before, after)

    assert checks["viewer"] == checks["typescript"] == checks["documentation"] == "true"
    assert checks["server"] == checks["wheel"] == checks["contracts"] == "false"


def test_unavailable_push_base_preserves_all_validation(checkout: Path) -> None:
    after = commit_file(checkout, "README.md")

    checks = classify_push(checkout, "0" * 40, after)

    assert checks == dict.fromkeys(
        (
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
        ),
        "true",
    )


def test_sdk_source_changes_use_the_narrow_rust_check(checkout: Path) -> None:
    before = commit_file(checkout, "README.md")
    after = commit_file(checkout, "sdk/src/http.rs")

    checks = classify_push(checkout, before, after)

    assert checks["rust_sdk"] == checks["server"] == checks["wheel"] == "true"
    assert checks["rust"] == checks["contracts"] == "false"
    assert checks["windows_client"] == "true"


@pytest.mark.parametrize(
    ("filename", "expected"),
    [
        ("examples/external_observation/pyproject.toml", {"python"}),
        ("examples/external_observation/uv.lock", {"python"}),
        ("examples/mujoco_sim/pyproject.toml", {"python"}),
        ("examples/mujoco_sim/uv.lock", {"python"}),
        ("examples/rotary_joint/driver.toml", {"rust", "server", "python"}),
        (
            "examples/external_observation/src/rua_head_example/files/head.toml",
            {"rust", "server", "python"},
        ),
        ("examples/libero/rua_libero/client.py", {"python", "server"}),
        ("robots/so101/assets.toml", {"rust", "python", "server", "wheel"}),
        ("firmware/esp32/Cargo.toml", {"rust", "wheel"}),
        ("tooling/rua_dev/validation.py", {"rust", "python", "server"}),
        ("tooling/rua_dev/generators/routes.py", {"python", "contracts"}),
    ],
)
def test_changes_cover_consumers_without_unrelated_builds(
    filename: str, expected: set[str]
) -> None:
    file_lanes = runpy.run_path(str(CLASSIFIER))["file_lanes"]
    assert file_lanes(filename) == expected | {"comments"}


def test_release_workflow_changes_keep_wheel_checks_without_unrelated_suites(
    checkout: Path,
) -> None:
    before = commit_file(checkout, "README.md")
    after = commit_file(checkout, ".github/workflows/publish.yml")

    checks = classify_push(checkout, before, after)

    assert checks["release_workflow"] == checks["wheel"] == "true"
    assert checks["rust"] == checks["server"] == checks["typescript"] == "false"


@pytest.mark.parametrize(
    ("filename", "expected"),
    [
        ("server/src/web.rs", "false"),
        ("compiler/src/lib.rs", "false"),
        ("controller/src/lib.rs", "false"),
        ("adapters/observation/src/lib.rs", "false"),
        ("adapters/simulator/src/lib.rs", "false"),
        ("server-core/src/lib.rs", "false"),
        ("rua-media/src/main.rs", "false"),
        ("recordings/src/archive.rs", "false"),
        ("contracts/src/execution/job.rs", "true"),
        ("sdk/tests/config.rs", "true"),
        ("Cargo.toml", "true"),
        ("Cargo.lock", "true"),
        ("clippy.toml", "true"),
        ("rust-toolchain.toml", "true"),
        (".cargo/config.toml", "true"),
        ("tests/fixtures/response.json", "true"),
    ],
)
def test_windows_client_tracks_rust_sdk_inputs(
    checkout: Path, filename: str, expected: str
) -> None:
    before = commit_file(checkout, "README.md")
    after = commit_file(checkout, filename)

    assert classify_push(checkout, before, after)["windows_client"] == expected


@pytest.mark.parametrize(
    "filename",
    [
        "source-doc-lint.toml",
        "tooling/source-doc-lint/install-ci.sh",
        "tooling/source-doc-lint/SHA256SUMS",
    ],
)
def test_linter_changes_only_select_comment_checks(filename: str) -> None:
    file_lanes = runpy.run_path(str(CLASSIFIER))["file_lanes"]
    assert file_lanes(filename) == {"comments"}


def test_compiler_changes_cover_runtime_and_server_cli() -> None:
    select_packages = runpy.run_path(str(CLASSIFIER.with_name("rust_packages.py")))[
        "affected_packages"
    ]
    selected = select_packages(["compiler/src/lib.rs"])
    assert {
        "hebbian-rua-compiler",
        "hebbian-rua-core",
        "hebbian-rua-server",
        "hebbian-rua",
    } <= set(selected)
    assert "hebbian-rua-python" not in selected


@pytest.mark.parametrize(
    "shared_input",
    ["contracts/src/lib.rs", "Cargo.lock", "compiler/Cargo.toml", "unknown/src/lib.rs"],
)
def test_shared_or_unknown_changes_keep_workspace_coverage(shared_input: str) -> None:
    select_packages = runpy.run_path(str(CLASSIFIER.with_name("rust_packages.py")))[
        "affected_packages"
    ]
    assert select_packages(["compiler/src/lib.rs", shared_input]) == []
