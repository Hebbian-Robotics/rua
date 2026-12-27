import subprocess
from pathlib import Path

from pydantic import BaseModel


class CargoBuildDirectories(BaseModel):
    target_directory: Path


def build_native_binary(
    package: str,
    binary: str,
    *,
    working_directory: Path | None = None,
    example: bool = False,
) -> Path:
    subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "--quiet",
            "--package",
            package,
            "--example" if example else "--bin",
            binary,
        ],
        cwd=working_directory,
        check=True,
    )
    output = f"examples/{binary}" if example else binary
    return debug_binary_path(output, working_directory=working_directory)


def debug_binary_path(binary: str, *, working_directory: Path | None = None) -> Path:
    metadata = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=working_directory,
        capture_output=True,
        text=True,
        check=True,
    )
    target_directory = CargoBuildDirectories.model_validate_json(
        metadata.stdout
    ).target_directory
    return target_directory / "debug" / binary


def build_server() -> Path:
    return build_native_binary("hebbian-rua-server", "hebbian-rua-server")
