import json
import os
import platform
import shutil
import subprocess
import tempfile
import tomllib
from collections.abc import Generator, Iterable, Iterator
from contextlib import contextmanager
from enum import StrEnum
from pathlib import Path

from rua_dev.licenses.rust import collect_rust_licenses
from rua_dev.licenses.webrtc import collect_webrtc_license
from rua_dev.models import WheelComponent
from rua_dev.robot_assets import asset_path, prepare_robot_bundle
from rua_dev.so101_cli import stage_so101_cli
from rua_dev.versions import check_release_versions


def maturin_build_command(repository: Path) -> list[str]:
    if executable := os.environ.get("RUA_MATURIN"):
        return [executable, "build"]
    with (repository / "pyproject.toml").open("rb") as manifest:
        (requirement,) = tomllib.load(manifest)["build-system"]["requires"]
    return ["uvx", "--from", requirement, "maturin", "build"]


def tracked_robot_assets(repository: Path) -> list[Path]:
    result = subprocess.run(
        ["git", "ls-files", "-z", "--", "robots", ":(exclude,glob)robots/*/local/**"],
        cwd=repository,
        capture_output=True,
        check=True,
    )
    assets = (
        Path(os.fsdecode(filename))
        for filename in result.stdout.split(b"\0")
        if filename
    )
    return [
        asset
        for asset in assets
        if asset.suffix.lower() not in {".onnx", ".pt", ".pth", ".safetensors"}
    ]


def robot_asset_manifests(assets: Iterable[Path]) -> Iterator[Path]:
    return (asset for asset in assets if asset.match("robots/*/assets.toml"))


def host_target() -> str:
    result = subprocess.run(
        ["rustc", "-vV"], capture_output=True, text=True, check=True
    )
    return next(
        line.removeprefix("host: ")
        for line in result.stdout.splitlines()
        if line.startswith("host: ")
    )


def stage_server_assets(
    repository_directory: Path, staging_directory: Path, target: str
) -> None:
    asset_directory = staging_directory / "data/share/hebbian-rua"
    stage_robot_assets(repository_directory, asset_directory)
    for filename in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
        shutil.copy2(repository_directory / filename, asset_directory / filename)
    collect_rust_licenses(
        repository_directory,
        "hebbian-rua-python",
        asset_directory / "licenses/python-sdk",
        target,
    )
    collect_rust_licenses(
        repository_directory,
        "hebbian-rua-server",
        asset_directory / "licenses/rust",
        target,
    )


def stage_robot_assets(repository_directory: Path, asset_directory: Path) -> None:
    tracked_assets = tracked_robot_assets(repository_directory)
    tracked_sources = [
        (asset, asset_path(repository_directory, asset.as_posix()))
        for asset in tracked_assets
    ]
    robot_assets = tuple(
        source
        for manifest in robot_asset_manifests(tracked_assets)
        for source in prepare_robot_bundle(
            repository_directory / manifest,
            repository_directory / ".cache" / manifest.parent.name,
        )
    )
    (asset_directory / "robots").mkdir(parents=True, exist_ok=True)
    for asset, source in tracked_sources:
        destination = asset_directory / asset
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, destination)
    for source in robot_assets:
        destination = asset_directory / source.relative_to(repository_directory)
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, destination)


class ContainerNotice(StrEnum):
    LICENSE = "notices/LICENSE"
    THIRD_PARTY = "notices/THIRD_PARTY_NOTICES.md"
    MEDIA = "notices/licenses/media-notices.md"
    RECORDING_SCHEMA = "notices/licenses/recording-schema"
    SERVER_DEPENDENCIES = "notices/licenses/server"
    MEDIA_DEPENDENCIES = "notices/licenses/media"
    WEBRTC = "notices/licenses/webrtc"


def stage_container_notices(
    repository: Path, image_context: Path, build_messages: Path
) -> None:
    (image_context / ContainerNotice.MEDIA).parent.mkdir(parents=True)
    shutil.copy2(repository / "LICENSE", image_context / ContainerNotice.LICENSE)
    shutil.copy2(
        repository / "THIRD_PARTY_NOTICES.md",
        image_context / ContainerNotice.THIRD_PARTY,
    )
    shutil.copy2(
        repository / "licenses/media-notices.md", image_context / ContainerNotice.MEDIA
    )
    shutil.copytree(
        repository / "licenses/recording-schema",
        image_context / ContainerNotice.RECORDING_SCHEMA,
    )
    target = host_target()
    collect_rust_licenses(
        repository,
        "hebbian-rua-server",
        image_context / ContainerNotice.SERVER_DEPENDENCIES,
        target,
    )
    collect_rust_licenses(
        repository,
        "rua-media",
        image_context / ContainerNotice.MEDIA_DEPENDENCIES,
        target,
    )
    collect_webrtc_license(build_messages, image_context / ContainerNotice.WEBRTC)


@contextmanager
def fresh_staging_directory(directory: Path) -> Generator[Path]:
    # INVARIANT: Never delete staging owned by an earlier or concurrent build.
    directory.mkdir()
    try:
        yield directory
    finally:
        shutil.rmtree(directory)


def media_build_environment() -> dict[str, str]:
    return os.environ | {
        "CXX": os.environ.get(
            "CXX", "clang++" if platform.system() == "Darwin" else "clang++-21"
        )
    }


def build_with_media(
    repository: Path,
    media_assets: Path,
    target: str,
    environment: dict[str, str],
    binaries: dict[str, str],
) -> dict[str, Path]:
    media_assets.mkdir(parents=True)
    shutil.copy2(repository / "LICENSE", media_assets / "LICENSE")
    shutil.copy2(
        repository / "licenses/media-notices.md",
        media_assets / "THIRD_PARTY_NOTICES.md",
    )
    shutil.copytree(
        repository / "licenses/recording-schema",
        media_assets / "licenses/recording-schema",
    )
    collect_rust_licenses(
        repository, "rua-media", media_assets / "licenses/rust", target
    )
    targets = []
    for binary, package in binaries.items():
        targets.extend(["-p", package, "--bin", binary])
    with tempfile.TemporaryDirectory(prefix="rua-media-build-") as temporary:
        build_messages = Path(temporary) / "messages.jsonl"
        with build_messages.open("w") as output:
            subprocess.run(
                [
                    "cargo",
                    "build",
                    "--locked",
                    "--release",
                    "--message-format=json-render-diagnostics",
                    *targets,
                ],
                cwd=repository,
                stdout=output,
                env=environment,
                check=True,
            )
        collect_webrtc_license(build_messages, media_assets / "licenses/webrtc")
        executables = {}
        for line in build_messages.read_text().splitlines():
            message = json.loads(line)
            if message.get("executable") and message["target"]["name"] in binaries:
                executables[message["target"]["name"]] = Path(message["executable"])
        if executables.keys() != binaries.keys():
            raise RuntimeError(
                f"Missing executables: {binaries.keys() - executables.keys()}"
            )
        return executables


def stage_cli_assets(repository: Path, staging: Path, target: str) -> None:
    cli_assets = staging / "data/share/hebbian-rua-cli"
    client_bin = cli_assets / "bin"
    client_bin.mkdir(parents=True)
    shutil.copy2(repository / "LICENSE", cli_assets / "LICENSE")
    collect_rust_licenses(
        repository, "hebbian-rua", cli_assets / "licenses/rust", target
    )
    collect_rust_licenses(
        repository, "hebbian-rua-server", cli_assets / "licenses/controller", target
    )
    executables = build_with_media(
        repository,
        cli_assets / "camera",
        target,
        media_build_environment(),
        {
            "hebbian-rua-controller": "hebbian-rua-server",
            "hebbian-rua-camera": "rua-media",
        },
    )
    for name, executable in executables.items():
        shutil.copy2(executable, client_bin / name)


def build_component_wheel(
    repository: Path, component: WheelComponent, output_directory: Path
) -> None:
    check_release_versions(repository)
    output_directory = output_directory.resolve()
    common_arguments = [
        *maturin_build_command(repository),
        "--locked",
        "--compatibility",
        "off",
        "--out",
        str(output_directory),
    ]
    if component is WheelComponent.SDK:
        subprocess.run(
            [
                *common_arguments,
                "--profile",
                "python-extension",
            ],
            cwd=repository,
            check=True,
        )
        return

    build_arguments = [
        *common_arguments,
        "--release",
    ]
    target = host_target()
    match component:
        case WheelComponent.SERVER:
            with fresh_staging_directory(repository / "server/wheel-data") as staging:
                stage_server_assets(repository, staging, target)
                stage_so101_cli(repository, staging)
                subprocess.run(
                    [*build_arguments, "--manifest-path", "server/Cargo.toml"],
                    cwd=repository,
                    check=True,
                )
        case WheelComponent.CLI:
            with fresh_staging_directory(repository / "cli/wheel-data") as staging:
                stage_cli_assets(repository, staging, target)
                subprocess.run(build_arguments, cwd=repository / "cli", check=True)
        case WheelComponent.MEDIA:
            media_environment = media_build_environment()
            with fresh_staging_directory(
                repository / "rua-media/wheel-data"
            ) as staging:
                build_with_media(
                    repository,
                    staging / "data/share/hebbian-rua-media",
                    target,
                    media_environment,
                    {"hebbian-rua-media": "rua-media"},
                )
                subprocess.run(
                    [*build_arguments, "--manifest-path", "rua-media/Cargo.toml"],
                    cwd=repository,
                    env=media_environment,
                    check=True,
                )


def built_wheel(directory: Path, distribution: str, version: str) -> Path:
    candidates = sorted(directory.glob(f"{distribution}-{version}-*.whl"))
    if len(candidates) != 1:
        raise ValueError(
            f"Expected one {distribution} {version} wheel in {directory}; found {len(candidates)}"
        )
    return candidates[0]
