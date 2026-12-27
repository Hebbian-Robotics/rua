import hashlib
import json
import os
import subprocess
import tomllib
from collections import defaultdict
from pathlib import Path

SNAPSHOT = Path("target/ci-cargo-inputs.json")


def tracked_files(*paths: str) -> list[Path]:
    filenames = subprocess.check_output(["git", "ls-files", "-z", "--", *paths])
    return [Path(os.fsdecode(name)) for name in filenames.split(b"\0") if name]


def fingerprint(files: list[Path]) -> str:
    digest = hashlib.sha256()
    for path in files:
        digest.update(os.fsencode(path) + b"\0")
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def previous_timestamps() -> dict[str, list[int]]:
    # WHY: Scheduled and manual checks also exercise a fresh checkout.
    if os.environ["GITHUB_EVENT_NAME"] not in {"pull_request", "push"}:
        return {}
    try:
        snapshot = json.loads(SNAPSHOT.read_bytes())
    except (FileNotFoundError, ValueError):
        return {}
    return snapshot if isinstance(snapshot, dict) else {}


def main() -> None:
    members = tomllib.loads(Path("Cargo.toml").read_text())["workspace"]["members"]
    configuration = fingerprint(
        tracked_files(
            "Cargo.lock", "Cargo.toml", ".cargo", "rust-toolchain.toml", "*clippy.toml"
        )
    )
    # WHY: A clean checkout makes Cargo rebuild every workspace crate on a warm
    # volume. Match paths and bytes so adding or removing a module also invalidates
    # its whole crate. Cargo still tracks dependencies and embedded files.
    groups: dict[str, list[Path]] = defaultdict(list)
    for path in tracked_files(*members, "schemas", "tests/fixtures"):
        groups[path.parts[0]].append(path)

    previous = previous_timestamps()
    restored_groups = 0
    current: dict[str, list[int]] = {}
    for group, files in groups.items():
        if any(path.is_symlink() for path in files):
            continue
        key = configuration + fingerprint(files)
        # WHY: Cargo can fingerprint a build script by its newest input's path
        # and time. Giving every file the same time changes which path wins.
        timestamps = [path.stat().st_mtime_ns for path in files]
        earliest = min(timestamps)
        cached = previous.get(key)
        if (
            isinstance(cached, list)
            and len(cached) == len(files)
            and all(isinstance(value, int) and 0 < value < earliest for value in cached)
        ):
            for path, timestamp in zip(files, cached, strict=True):
                os.utime(path, ns=(path.stat().st_atime_ns, timestamp))
            print(f"Restored Cargo input timestamps for {group}")
            restored_groups += 1
            timestamps = cached
        current[key] = timestamps

    # CONSTRAINT: Keep only the last checkout alongside its artifacts. Reverting
    # a change must never recover an older timestamp against a newer build.
    SNAPSHOT.parent.mkdir(exist_ok=True)
    temporary = SNAPSHOT.with_suffix(".tmp")
    temporary.write_text(json.dumps(current))
    temporary.replace(SNAPSHOT)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with Path(summary).open("a") as output:
            print(
                f"Cargo inputs reused for {restored_groups}/{len(groups)} groups "
                f"({len(previous)} groups in the previous snapshot).",
                file=output,
            )


if __name__ == "__main__":
    main()
