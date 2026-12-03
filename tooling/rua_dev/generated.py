import contextlib
import os
import shutil
import subprocess
import tempfile
from collections.abc import Callable, Sequence
from pathlib import Path

SHARED_CACHES = frozenset({"target", "node_modules"})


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
    # WHY: Regeneration writes files, so running it in the checkout could overwrite
    # unstaged, staged or untracked generated edits, and a killed run could leave
    # partial output behind. Run it in a scratch copy of the tree instead: the checkout,
    # its working tree and its index are never written to.
    checkout = Path.cwd()
    with tempfile.TemporaryDirectory() as scratch_parent:
        scratch = Path(scratch_parent) / "tree"
        _copy_tree(checkout, scratch)
        with contextlib.chdir(scratch):
            regenerate()
            generated = {
                path: (scratch / path).read_bytes()
                if (scratch / path).is_file()
                else None
                for path in paths
            }
    drifted = [
        str(path) for path in paths if generated[path] != _committed_content(path)
    ]
    if drifted:
        raise RuntimeError(
            "Generated files differ from the committed output:\n" + "\n".join(drifted)
        )


def _copy_tree(source: Path, destination: Path) -> None:
    shutil.copytree(
        source,
        destination,
        symlinks=True,
        ignore=shutil.ignore_patterns(".git", *SHARED_CACHES),
    )
    # WHY: Build and package caches are large and only read by the generators, so the
    # scratch tree links to them rather than copying them.
    for directory, subdirectories, _ in os.walk(source):
        for name in list(subdirectories):
            if name == ".git" or name in SHARED_CACHES:
                subdirectories.remove(name)
            if name in SHARED_CACHES:
                relative = Path(directory).relative_to(source)
                (destination / relative / name).symlink_to(Path(directory) / name)


def _committed_content(path: Path) -> bytes | None:
    result = subprocess.run(
        ["git", "show", f"HEAD:{path.as_posix()}"], capture_output=True
    )
    return result.stdout if result.returncode == 0 else None
