import hashlib
import os
import platform
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
from pathlib import Path

from rua_dev.robot_assets import download_archive


def stage_so101_cli(repository: Path, destination: Path) -> None:
    manifest = tomllib.loads((repository / "robots/so101/cli.toml").read_text())
    platform_names = {
        ("Linux", "x86_64"): "so101-linux-x64.tar.gz",
        ("Darwin", "arm64"): "so101-macos-arm64.tar.gz",
    }
    platform_key = (platform.system(), platform.machine())
    if platform_key == ("Linux", "aarch64"):
        stage_so101_from_source(
            repository, destination, manifest["source_revision"], manifest["version"]
        )
        return
    if platform_key not in platform_names:
        raise ValueError(f"No SO101 release for {platform_key}")
    archive_name = platform_names[platform_key]
    expected_digest = manifest["archives"][archive_name]
    url = f"https://github.com/Hebbian-Robotics/so101/releases/download/v{manifest['version']}/{archive_name}"
    with tempfile.TemporaryDirectory(prefix="rua-so101-") as temporary:
        archive_path = Path(temporary) / archive_name
        download_archive(url, archive_path)
        if hashlib.sha256(archive_path.read_bytes()).hexdigest() != expected_digest:
            raise ValueError(f"SO101 archive checksum mismatch: {archive_name}")
        with tarfile.open(archive_path, "r:gz") as archive:
            for filename in ("so101", "LICENSE", "NOTICE", "THIRD_PARTY_NOTICES.txt"):
                member = archive.getmember(f"./{filename}")
                if not member.isfile() or member.size > 64 * 1024 * 1024:
                    raise ValueError(f"Invalid SO101 archive member: {filename}")
                source = archive.extractfile(member)
                if source is None:
                    raise ValueError(f"Missing SO101 archive member: {filename}")
                output = destination / "data/share/hebbian-rua-so101" / filename
                output.parent.mkdir(parents=True, exist_ok=True)
                output.write_bytes(source.read())
                if filename == "so101":
                    output.chmod(0o755)


def stage_so101_from_source(
    repository: Path, destination: Path, revision: str, version: str
) -> None:
    # CONSTRAINT: The pinned SO-101 release has no Linux ARM64 binary.
    # WHY: Keep Cargo fingerprints and dependency artifacts on the runner's cache volume.
    cargo_target_directory = repository / os.environ.get("CARGO_TARGET_DIR", "target")
    target = cargo_target_directory / "so101-controller" / revision
    with tempfile.TemporaryDirectory(prefix="rua-so101-source-") as temporary:
        source = Path(temporary)
        subprocess.run(["git", "init", "--quiet"], cwd=source, check=True)
        subprocess.run(
            [
                "git",
                "fetch",
                "--depth=1",
                "https://github.com/Hebbian-Robotics/so101.git",
                revision,
            ],
            cwd=source,
            check=True,
        )
        subprocess.run(
            ["git", "checkout", "--quiet", "--detach", revision], cwd=source, check=True
        )
        subprocess.run(["pnpm", "install", "--frozen-lockfile"], cwd=source, check=True)
        subprocess.run(["pnpm", "build"], cwd=source, check=True)
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "--release",
                "--manifest-path",
                str(source / "setup/native/Cargo.toml"),
                "--target-dir",
                str(target),
            ],
            cwd=repository,
            check=True,
        )
        binary = target / "release/so101"
        actual_version = subprocess.check_output(
            [binary, "--version"], text=True
        ).strip()
        if actual_version != f"so101 {version}":
            raise ValueError(f"Expected SO-101 version {version}, got {actual_version}")
        payload_directory = destination / "data/share/hebbian-rua-so101"
        payload_directory.mkdir(parents=True, exist_ok=True)
        shutil.copy2(binary, payload_directory / "so101")
        for notice in (
            source / "LICENSE",
            source / "NOTICE",
            source / "setup/src/so101_setup/assets/web/THIRD_PARTY_NOTICES.txt",
        ):
            shutil.copy2(notice, payload_directory / notice.name)
