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


def index_state(root: Path) -> tuple[str, str]:
    return (
        subprocess.run(
            ["git", "-C", str(root), "status", "--porcelain", "--untracked-files=all"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout,
        subprocess.run(
            ["git", "-C", str(root), "diff", "--cached"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout,
    )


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


def test_matching_regeneration_passes_and_leaves_checkout_unchanged(
    checkout: Path,
) -> None:
    before = index_state(checkout)

    check_generated_files_preserving_checkout([GENERATED], regenerate_to("committed\n"))

    assert GENERATED.read_text() == "committed\n"
    assert index_state(checkout) == before


def test_generation_never_writes_into_checkout(checkout: Path) -> None:
    def regenerate_and_inspect_checkout() -> None:
        GENERATED.write_text("drifted\n")
        assert index_state(checkout)[0] == ""

    with pytest.raises(RuntimeError, match="differ"):
        check_generated_files_preserving_checkout(
            [GENERATED], regenerate_and_inspect_checkout
        )


def test_drift_fails_and_leaves_checkout_unchanged(checkout: Path) -> None:
    before = index_state(checkout)

    with pytest.raises(RuntimeError, match="differ"):
        check_generated_files_preserving_checkout(
            [GENERATED], regenerate_to("drifted\n")
        )

    assert GENERATED.read_text() == "committed\n"
    assert index_state(checkout) == before


def test_generator_failure_leaves_checkout_unchanged(checkout: Path) -> None:
    stray = Path("schemas/partial.json")
    before = index_state(checkout)

    def failing_generator() -> None:
        GENERATED.write_text("half written\n")
        stray.write_text("partial\n")
        raise RuntimeError("generator failed")

    with pytest.raises(RuntimeError, match="generator failed"):
        check_generated_files_preserving_checkout([GENERATED, stray], failing_generator)

    assert GENERATED.read_text() == "committed\n"
    assert not stray.exists()
    assert index_state(checkout) == before


@pytest.mark.usefixtures("checkout")
def test_ignored_runtime_data_is_not_copied_into_scratch() -> None:
    Path(".gitignore").write_text("recordings/\n")
    Path("recordings").mkdir()
    Path("recordings/session.bin").write_text("large\n")

    def regenerate_and_inspect_scratch() -> None:
        assert not Path("recordings").exists()
        GENERATED.write_text("committed\n")

    check_generated_files_preserving_checkout(
        [GENERATED], regenerate_and_inspect_scratch
    )


def test_local_staged_and_unstaged_edits_are_preserved(checkout: Path) -> None:
    GENERATED.write_text("staged edit\n")
    git("add", str(GENERATED))
    GENERATED.write_text("unstaged edit\n")
    before = index_state(checkout)

    check_generated_files_preserving_checkout([GENERATED], regenerate_to("committed\n"))

    assert GENERATED.read_text() == "unstaged edit\n"
    assert index_state(checkout) == before
