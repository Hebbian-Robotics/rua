import subprocess
from pathlib import Path

import pytest
from rua_dev.generated import check_generated_files_preserving_checkout

GENERATED = Path("generated.json")
COMMITTED_CONTENT = '{"version": 1}\n'
DRIFTED_CONTENT = '{"version": 2}\n'


def git(*arguments: str) -> str:
    return subprocess.run(
        ["git", *arguments], check=True, capture_output=True, text=True
    ).stdout


def checkout_state() -> tuple[str, str, str]:
    return (
        GENERATED.read_text(),
        git("status", "--porcelain", "--untracked-files=all"),
        git("diff", "--cached"),
    )


def regenerate_committed_output() -> None:
    GENERATED.write_text(COMMITTED_CONTENT)


@pytest.fixture
def checkout(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    monkeypatch.chdir(tmp_path)
    git("init", "-q")
    GENERATED.write_text(COMMITTED_CONTENT)
    git("add", str(GENERATED))
    git(
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "user.name=Test",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "Commit generated output",
    )
    return tmp_path


def test_matching_regeneration_preserves_checkout(checkout: Path) -> None:
    original_state = checkout_state()

    check_generated_files_preserving_checkout([GENERATED], regenerate_committed_output)

    assert checkout_state() == original_state


def test_drift_is_reported_without_overwriting_checkout(checkout: Path) -> None:
    original_state = checkout_state()

    def regenerate_drifted_output() -> None:
        GENERATED.write_text(DRIFTED_CONTENT)
        assert (checkout / GENERATED).read_text() == COMMITTED_CONTENT

    with pytest.raises(RuntimeError, match=r"committed output:\ngenerated\.json"):
        check_generated_files_preserving_checkout(
            [GENERATED], regenerate_drifted_output
        )

    assert checkout_state() == original_state


def test_generator_failure_preserves_checkout(checkout: Path) -> None:
    original_state = checkout_state()

    def fail_after_writing_partial_output() -> None:
        GENERATED.write_text("partial output\n")
        raise RuntimeError("generator failed after writing")

    with pytest.raises(RuntimeError, match="generator failed after writing"):
        check_generated_files_preserving_checkout(
            [GENERATED], fail_after_writing_partial_output
        )

    assert checkout_state() == original_state


def test_ignored_runtime_data_is_not_visible_to_generators(checkout: Path) -> None:
    Path(".gitignore").write_text("recordings/\n")
    recording = Path("recordings/session.bin")
    recording.parent.mkdir()
    recording.write_bytes(b"runtime data")

    def regenerate_without_runtime_data() -> None:
        assert not recording.exists()
        regenerate_committed_output()

    check_generated_files_preserving_checkout(
        [GENERATED], regenerate_without_runtime_data
    )


@pytest.mark.parametrize("with_staged_edit", [False, True])
def test_regeneration_compares_with_head_and_preserves_local_edits(
    checkout: Path, with_staged_edit: bool
) -> None:
    if with_staged_edit:
        GENERATED.write_text("staged edit\n")
        git("add", str(GENERATED))
    GENERATED.write_text("unstaged edit\n")
    original_state = checkout_state()

    check_generated_files_preserving_checkout([GENERATED], regenerate_committed_output)

    assert checkout_state() == original_state
