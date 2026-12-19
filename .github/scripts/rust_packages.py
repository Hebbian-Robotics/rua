import json
import os
import subprocess
import sys
from pathlib import Path


def affected_packages(changes: list[str]) -> list[str]:
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
        )
    )
    workspace = Path(metadata["workspace_root"])
    packages = metadata["packages"]
    sources = {
        Path(package["manifest_path"]).parent.relative_to(workspace) / "src": package[
            "name"
        ]
        for package in packages
    }
    affected: set[str] = set()
    for filename in changes:
        path = Path(filename)
        owners = [
            name for source, name in sources.items() if path.is_relative_to(source)
        ]
        if (
            path.suffix != ".rs"
            or len(owners) != 1
            or owners[0] == "hebbian-rua-contracts"
        ):
            return []
        affected.update(owners)

    # WHY: The default feature graph misses optional, platform and test consumers.
    pending = affected.copy()
    while pending:
        dependency = pending.pop()
        for package in packages:
            name = package["name"]
            if name not in affected and any(
                edge.get("path") and edge["name"] == dependency
                for edge in package["dependencies"]
            ):
                affected.add(name)
                pending.add(name)

    # WHY: Server integration tests execute the CLI built by the SDK package.
    if "hebbian-rua-server" in affected:
        affected.add("hebbian-rua")
    return sorted(affected)


def pull_request_packages() -> list[str]:
    try:
        parents = subprocess.check_output(
            ["git", "rev-list", "--parents", "-n", "1", "HEAD"], text=True
        ).split()
        if len(parents) != 3:
            return []
        changes = subprocess.check_output(
            [
                "git",
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                parents[1],
                "HEAD",
                "--",
            ]
        )
        return affected_packages(os.fsdecode(changes.removesuffix(b"\0")).split("\0"))
    except (
        KeyError,
        OSError,
        subprocess.CalledProcessError,
        TypeError,
        ValueError,
    ) as error:
        print(f"Using full workspace after selection error: {error}", file=sys.stderr)
        return []


if __name__ == "__main__":
    selected = (
        pull_request_packages()
        if os.environ["GITHUB_EVENT_NAME"] == "pull_request"
        else []
    )
    names = " ".join(selected)
    print(f"Selected Rust packages: {names or 'entire workspace'}")
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        print(f"names={names}", file=output)
