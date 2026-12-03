import subprocess
from collections.abc import Callable, Iterator
from pathlib import Path

import pytest
from rua_dev.generated import check_generated_files_preserving_checkout

GENERATED = Path("schemas/generated.json")


def git(*arguments: str) -> str:
    return subprocess.run(
        ["git", *arguments], check=True, capture_output=True, text=True
    ).stdout


@pytest.fixture
def checkout(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[Path]:
    monkeypatch.chdir(tmp_path)
    git("init", "-q")
    git("config", "user.email", "test@example.invalid")
    git("config", "user.name", "test")
    (tmp_path / "schemas").mkdir()
    GENERATED.write_text("committed\n")
    git("add", "schemas")
    git("commit", "-q", "-m", "generated output")
    yield tmp_path


def regenerate_to(content: str) -> Callable[[], None]:
    def regenerate() -> None:
        GENERATED.write_text(content)

    return regenerate


def test_matching_regeneration_passes_and_leaves_checkout_clean(checkout: Path) -> None:
    check_generated_files_preserving_checkout([GENERATED], regenerate_to("committed\n"))

    assert GENERATED.read_text() == "committed\n"
    assert git("status", "--porcelain") == ""


def test_unstaged_local_edit_is_refused_and_preserved(checkout: Path) -> None:
    GENERATED.write_text("local edit\n")
    called = []

    with pytest.raises(RuntimeError, match="local changes"):
        check_generated_files_preserving_checkout(
            [GENERATED], lambda: called.append(True)
        )

    assert called == []
    assert GENERATED.read_text() == "local edit\n"


def test_untracked_generated_output_is_refused_and_preserved(checkout: Path) -> None:
    stray = Path("schemas/stray.json")
    stray.write_text("not committed\n")

    with pytest.raises(RuntimeError, match="local changes"):
        check_generated_files_preserving_checkout([GENERATED, stray], lambda: None)

    assert stray.read_text() == "not committed\n"


def test_drift_fails_and_restores_committed_content(checkout: Path) -> None:
    with pytest.raises(subprocess.CalledProcessError):
        check_generated_files_preserving_checkout(
            [GENERATED], regenerate_to("drifted\n")
        )

    assert GENERATED.read_text() == "committed\n"
    assert git("status", "--porcelain") == ""


def test_generator_failure_restores_checkout_and_removes_partial_output(
    checkout: Path,
) -> None:
    stray = Path("schemas/partial.json")

    def failing_generator() -> None:
        GENERATED.write_text("half written\n")
        stray.write_text("partial\n")
        raise RuntimeError("generator failed")

    with pytest.raises(RuntimeError, match="generator failed"):
        check_generated_files_preserving_checkout([GENERATED, stray], failing_generator)

    assert GENERATED.read_text() == "committed\n"
    assert not stray.exists()
    assert git("status", "--porcelain") == ""
