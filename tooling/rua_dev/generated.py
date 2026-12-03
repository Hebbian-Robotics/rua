import subprocess
from collections.abc import Callable, Sequence
from pathlib import Path


def check_generated_files(paths: Sequence[Path]) -> None:
    path_arguments = [str(path) for path in paths]
    subprocess.run(
        ["git", "diff", "--exit-code", "HEAD", "--", *path_arguments], check=True
    )
    # WHY: Regeneration can restore HEAD in the worktree while leaving a different
    # generated version staged for the next commit.
    subprocess.run(
        ["git", "diff", "--exit-code", "--cached", "HEAD", "--", *path_arguments],
        check=True,
    )
    untracked = subprocess.run(
        ["git", "ls-files", "--others", "--exclude-standard", "--", *path_arguments],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    if untracked:
        raise RuntimeError(f"Generated files are not committed:\n{untracked.rstrip()}")


def check_generated_files_preserving_checkout(
    paths: Sequence[Path], regenerate: Callable[[], None]
) -> None:
    # WHY: Regeneration writes into the checkout, so a check would silently overwrite
    # unstaged, staged or untracked generated edits. Refuse to start on such a state,
    # and restore HEAD for the paths afterwards on success, drift and generator failure.
    path_arguments = [str(path) for path in paths]
    dirty = subprocess.run(
        [
            "git",
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--",
            *path_arguments,
        ],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    if dirty:
        raise RuntimeError(
            "Generated files have local changes; the check will not overwrite them:\n"
            + dirty.rstrip()
        )
    try:
        regenerate()
        check_generated_files(paths)
    finally:
        subprocess.run(["git", "clean", "-f", "--", *path_arguments], check=True)
        tracked = subprocess.run(
            ["git", "ls-files", "--", *path_arguments],
            capture_output=True,
            text=True,
            check=True,
        ).stdout.splitlines()
        if tracked:
            subprocess.run(
                [
                    "git",
                    "restore",
                    "--source=HEAD",
                    "--staged",
                    "--worktree",
                    "--",
                    *tracked,
                ],
                check=True,
            )
