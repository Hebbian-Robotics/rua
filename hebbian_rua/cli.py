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


def run_so101(arguments: list[str], *, allow_standalone: bool) -> None:
    executable = Path(sysconfig.get_path("data")) / "share/hebbian-rua-so101/so101"
    if executable.is_file():
        if arguments[:1] == ["update"]:
            raise SystemExit(
                "This SO-101 CLI is bundled with RUA. Upgrade hebbian-rua to update it. "
                "For a uv tool install, run rua update."
            )
    elif allow_standalone:
        installed_launcher = (Path(sysconfig.get_path("scripts")) / "so101").resolve()
        for directory in os.get_exec_path():
            standalone = shutil.which("so101", path=directory or os.curdir)
            if standalone and Path(standalone).resolve() != installed_launcher:
                executable = Path(standalone)
                break
    if not executable.is_file():
        raise SystemExit(
            "SO101 CLI is missing. Install a RUA release wheel that includes it."
        )
    os.execv(executable, ["so101", *arguments])


def so101_main() -> None:
    run_so101(sys.argv[1:], allow_standalone=False)


def main() -> None:
    if len(sys.argv) > 1 and sys.argv[1] == "history":
        from hebbian_rua.history_archive import history_command

        history_command(sys.argv[2:], sys.stdout)
        return

    if len(sys.argv) > 1 and sys.argv[1] == "update":
        update_tool(sys.argv[2:])
        return

    if len(sys.argv) > 1 and sys.argv[1] == "so101":
        run_so101(sys.argv[2:], allow_standalone=True)
        return

    executable_name = "hebbian-rua-server"
    installed_executable = Path(sysconfig.get_path("scripts")) / executable_name
    override = os.environ.get("HEBBIAN_RUA_SERVER")
    if override:
        candidates = [Path(override)]
    else:
        checkout = Path(__file__).resolve().parent.parent
        on_path = shutil.which(executable_name)
        candidates = [
            installed_executable,
            checkout / "target/debug" / executable_name,
            *([Path(on_path)] if on_path else []),
            checkout / "target/release" / executable_name,
        ]
    executable = next(
        (candidate for candidate in candidates if candidate.is_file()), None
    )
    if executable is None:
        raise SystemExit(
            "RUA server binary is missing. Install a hebbian-rua wheel for your platform, or build the server from source."
        )
    environment = os.environ.copy()
    if not override and executable == installed_executable:
        # WHY: A symlink install can resolve the executable into a package cache.
        environment["HEBBIAN_RUA_INSTALL_DATA"] = sysconfig.get_path("data")
    os.execve(str(executable), ["rua", *sys.argv[1:]], environment)
