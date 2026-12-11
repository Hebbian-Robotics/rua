import os
import shutil
import subprocess
import sys
import sysconfig
from argparse import ArgumentParser
from pathlib import Path


def update_tool(arguments: list[str]) -> None:
    parser = ArgumentParser(
        prog="rua update",
        description="Upgrade RUA when installed with uv tool install.",
    )
    parser.parse_args(arguments)
    install_directory = Path(sys.prefix).resolve()
    if not (install_directory / "uv-receipt.toml").is_file():
        raise SystemExit(
            "This RUA installation is not managed by uv tool install. "
            "Upgrade hebbian-rua using the installer or project that provided it."
        )
    uv = shutil.which("uv")
    if uv is None:
        raise SystemExit(
            "uv is missing from PATH. Run uv tool upgrade hebbian-rua once it is available."
        )
    tool_directory = subprocess.run(
        [uv, "tool", "dir"], check=False, capture_output=True, text=True
    )
    configured_directory = tool_directory.stdout.strip()
    if (
        tool_directory.returncode != 0
        or not configured_directory
        or (Path(configured_directory) / "hebbian-rua").resolve() != install_directory
    ):
        raise SystemExit(
            "uv does not recognize this RUA installation in its configured tool directory. "
            "Use the same uv tool directory settings used to install it."
        )
    os.execv(uv, [uv, "tool", "upgrade", "hebbian-rua"])


def main() -> None:
    if sys.argv[1:3] == ["debug", "history"]:
        from hebbian_rua.history_archive import history_command

        history_command(sys.argv[3:], sys.stdout)
        return

    if len(sys.argv) > 1 and sys.argv[1] == "update":
        update_tool(sys.argv[2:])
        return

    executable = Path(sysconfig.get_path("scripts")) / "hebbian-rua"
    if not executable.is_file():
        raise SystemExit(
            "Install the release wheel to use this launcher. From a checkout, run cargo run --locked -p hebbian-rua --bin rua -- COMMAND."
        )
    os.execv(executable, ["rua", *sys.argv[1:]])
