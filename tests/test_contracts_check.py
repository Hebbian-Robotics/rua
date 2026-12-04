import json
import subprocess
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest
from rua_dev import contracts
from rua_dev.generators import catalog, commands, routes
from rua_dev.models import SdkTarget

TARGETS = frozenset({SdkTarget.PYTHON})
GENERATED = Path("schemas/openapi.json")
REAL_RUN: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run
GENERATOR: dict[str, Any] = {
    "suffix": "",
    "fail_on_call": None,
    "calls": 0,
    "seen": [],
}


def git(*arguments: str) -> str:
    return subprocess.run(
        ["git", *arguments], check=True, capture_output=True, text=True
    ).stdout


def index_state(root: Path) -> tuple[str, str]:
    return (
        git("-C", str(root), "status", "--porcelain", "--untracked-files=all"),
        git("-C", str(root), "diff", "--cached"),
    )


def fake_run(
    arguments: list[str], *args: object, **kwargs: object
) -> subprocess.CompletedProcess[str]:
    if arguments[0] != "cargo":
        return REAL_RUN(arguments, *args, **kwargs)
    GENERATOR["calls"] = int(GENERATOR["calls"]) + 1
    # what the generator sees: its directory and the checkout's generated file at that moment
    checkout_file = GENERATOR["checkout"] / GENERATED
    GENERATOR["seen"].append(
        (Path.cwd(), checkout_file.read_text() if checkout_file.exists() else None)
    )
    if GENERATOR["fail_on_call"] == GENERATOR["calls"]:
        raise subprocess.CalledProcessError(1, arguments)
    output = {"call": arguments[-1], "suffix": GENERATOR["suffix"]}
    return subprocess.CompletedProcess(
        arguments, 0, stdout=json.dumps(output) + "\n", stderr=""
    )


@pytest.fixture
def checkout(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[Path]:
    monkeypatch.chdir(tmp_path)
    GENERATOR["checkout"] = tmp_path
    monkeypatch.setattr(subprocess, "run", fake_run)
    monkeypatch.setattr(contracts, "generate_python_models", lambda: None)
    monkeypatch.setattr(catalog, "generate", lambda *arguments: None)
    monkeypatch.setattr(commands, "generate", lambda *arguments: None)
    monkeypatch.setattr(routes, "generate", lambda *arguments: None)
    git("init", "-q")
    git("config", "user.email", "test@example.invalid")
    git("config", "user.name", "test")
    Path("station").mkdir()
    Path("station/Cargo.toml").write_text('[package]\nversion = "0.1.0"\n')
    Path("hebbian_rua/client").mkdir(parents=True)
    Path("schemas").mkdir()
    contracts.generate_contracts(TARGETS)
    git("add", "-A")
    git("commit", "-q", "-m", "generated output")
    GENERATOR.update(calls=0, seen=[])
    yield tmp_path


@pytest.fixture(autouse=True)
def reset_generator() -> Iterator[None]:
    GENERATOR.update(suffix="", fail_on_call=None, calls=0)
    yield


def test_matching_regeneration_passes_and_leaves_checkout_unchanged(
    checkout: Path,
) -> None:
    before = index_state(checkout)

    contracts.generate_contracts(TARGETS, check=True)

    assert index_state(checkout) == before


def test_generation_never_writes_into_checkout(checkout: Path) -> None:
    GENERATOR["suffix"] = "drifted"
    before = GENERATED.read_text()

    with pytest.raises(RuntimeError, match="differ"):
        contracts.generate_contracts(TARGETS, check=True)

    assert GENERATED.read_text() == before
    # while the generator ran, it was outside the checkout and the checkout was untouched
    assert GENERATOR["seen"]
    for generator_directory, content in GENERATOR["seen"]:
        assert generator_directory != checkout.resolve()
        assert content == before


def test_drift_fails_and_leaves_checkout_unchanged(checkout: Path) -> None:
    GENERATOR["suffix"] = "drifted"
    before = index_state(checkout)

    with pytest.raises(RuntimeError, match="differ"):
        contracts.generate_contracts(TARGETS, check=True)

    assert index_state(checkout) == before


def test_generator_failure_leaves_checkout_unchanged(checkout: Path) -> None:
    GENERATOR["suffix"] = "partial"
    GENERATOR["fail_on_call"] = 3
    before = index_state(checkout)

    with pytest.raises(subprocess.CalledProcessError):
        contracts.generate_contracts(TARGETS, check=True)

    assert index_state(checkout) == before


def test_ignored_runtime_data_is_not_visible_to_generators(
    checkout: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    Path(".gitignore").write_text("recordings/\n")
    Path("recordings").mkdir()
    Path("recordings/session.bin").write_text("large\n")

    def run_and_check_no_recordings(
        arguments: list[str], *args: object, **kwargs: object
    ) -> subprocess.CompletedProcess[str]:
        if arguments[0] == "cargo":
            assert not Path("recordings").exists()
        return fake_run(arguments, *args, **kwargs)

    monkeypatch.setattr(subprocess, "run", run_and_check_no_recordings)

    contracts.generate_contracts(TARGETS, check=True)


def test_local_unstaged_edit_is_preserved(checkout: Path) -> None:
    GENERATED.write_text("unstaged edit\n")
    before = index_state(checkout)

    contracts.generate_contracts(TARGETS, check=True)

    assert GENERATED.read_text() == "unstaged edit\n"
    assert index_state(checkout) == before


def test_local_staged_edit_is_preserved(checkout: Path) -> None:
    GENERATED.write_text("staged edit\n")
    git("add", str(GENERATED))
    GENERATED.write_text("unstaged edit\n")
    before = index_state(checkout)

    contracts.generate_contracts(TARGETS, check=True)

    assert GENERATED.read_text() == "unstaged edit\n"
    assert index_state(checkout) == before
