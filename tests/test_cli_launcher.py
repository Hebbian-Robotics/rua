import os
import shutil
import subprocess
import sys
from pathlib import Path
from zipfile import ZipFile

import pytest


@pytest.mark.parametrize("custom_setup_directory", [False, True])
def test_so101_launcher_preserves_setup_directory_environment(
    tmp_path: Path, custom_setup_directory: bool
) -> None:
    executable = tmp_path / "so101"
    executable.write_text(
        '#!/bin/sh\nprintf "%s\\n" "${SO101_SETUP_DIRECTORY-unset}" "$@"\n'
    )
    executable.chmod(0o755)
    environment = os.environ | {
        "PATH": f"{tmp_path}:/usr/bin:/bin",
        "HEBBIAN_SO101_CONFIG_DIRECTORY": str(tmp_path / "old-arm-configs"),
        "XDG_CONFIG_HOME": str(tmp_path / "config"),
    }
    environment.pop("SO101_SETUP_DIRECTORY", None)
    if custom_setup_directory:
        environment["SO101_SETUP_DIRECTORY"] = str(tmp_path / "arm-configs")
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sysconfig; sysconfig.get_path = lambda name: '/nonexistent'; "
            "from hebbian_rua.cli import main; main()",
            "so101",
            "setup",
            "--help",
        ],
        env=environment,
        check=True,
        capture_output=True,
        text=True,
    )
    assert result.stdout.splitlines() == [
        str(tmp_path / "arm-configs") if custom_setup_directory else "unset",
        "setup",
        "--help",
    ]


def write_updater_test_wheel(wheel_directory: Path, version: str) -> None:
    name = f"hebbian_rua-{version}"
    metadata = f"{name}.dist-info"
    launcher = (
        Path(__file__).resolve().parents[1] / "hebbian_rua" / "cli.py"
    ).read_text()
    files = {
        "hebbian_rua/cli.py": launcher,
        f"{metadata}/METADATA": (
            f"Metadata-Version: 2.1\nName: hebbian-rua\nVersion: {version}\n"
        ),
        f"{metadata}/WHEEL": "Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
        f"{metadata}/entry_points.txt": "[console_scripts]\nrua = hebbian_rua.cli:main\n",
    }
    record = f"{metadata}/RECORD"
    with ZipFile(wheel_directory / f"{name}-py3-none-any.whl", "w") as wheel:
        for path, contents in files.items():
            wheel.writestr(path, contents)
        wheel.writestr(record, "".join(f"{path},,\n" for path in [*files, record]))


@pytest.mark.parametrize(
    ("installation", "expected_error"),
    [
        ("matching", None),
        ("different-tool-directory", "uv does not recognize this RUA installation"),
        ("missing-receipt", "This RUA installation is not managed by uv tool install"),
        ("missing-uv", "uv is missing from PATH"),
    ],
)
def test_rua_update_only_upgrades_the_configured_tool(
    tmp_path: Path, installation: str, expected_error: str | None
) -> None:
    uv = shutil.which("uv")
    if uv is None:
        pytest.skip("uv is required to exercise the installed updater")
    wheel_directory = tmp_path / "wheels"
    wheel_directory.mkdir()
    write_updater_test_wheel(wheel_directory, "1.0")
    tool_directory = tmp_path / "tools"
    bin_directory = tmp_path / "bin"
    bin_directory.mkdir()
    (bin_directory / "uv").symlink_to(Path(uv).resolve())
    environment = {
        "PATH": str(bin_directory),
        "UV_TOOL_DIR": str(tool_directory),
        "UV_TOOL_BIN_DIR": str(bin_directory),
        "UV_CACHE_DIR": str(tmp_path / "cache"),
        "UV_FIND_LINKS": str(wheel_directory),
        "UV_NO_INDEX": "1",
        "UV_OFFLINE": "1",
        "UV_NO_CONFIG": "1",
    }
    subprocess.run(
        [uv, "tool", "install", "--python", sys.executable, "hebbian-rua"],
        env=environment,
        cwd=tmp_path,
        check=True,
        timeout=30,
    )
    write_updater_test_wheel(wheel_directory, "2.0")
    install_directory = tool_directory / "hebbian-rua"
    if installation == "different-tool-directory":
        environment["UV_TOOL_DIR"] = str(tmp_path / "other-tools")
    elif installation == "missing-receipt":
        (install_directory / "uv-receipt.toml").unlink()
    elif installation == "missing-uv":
        (bin_directory / "uv").unlink()

    result = subprocess.run(
        [str(bin_directory / "rua"), "update"],
        env=environment,
        cwd=tmp_path,
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if expected_error is None:
        assert result.returncode == 0, result.stderr
        expected_version = "2.0"
    else:
        assert result.returncode == 1, result.stderr
        assert expected_error in result.stderr
        expected_version = "1.0"
    installed_version = subprocess.check_output(
        [
            str(install_directory / "bin" / "python"),
            "-I",
            "-c",
            "from importlib.metadata import version; print(version('hebbian-rua'))",
        ],
        cwd=tmp_path,
        text=True,
        timeout=30,
    )
    assert installed_version.strip() == expected_version
