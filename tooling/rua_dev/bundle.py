import subprocess
import tempfile
import tomllib
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from zipfile import ZipFile, ZipInfo

from packaging.utils import parse_wheel_filename
from wheel.wheelfile import WheelFile


@dataclass(frozen=True)
class NativeComponentWheels:
    server: Path
    media: Path
    cli: Path

    def by_distribution(self) -> tuple[tuple[Path, str], ...]:
        return (
            (self.server, "hebbian-rua-server"),
            (self.media, "hebbian-rua-media"),
            (self.cli, "hebbian-rua-cli"),
        )


def bundle_platforms(
    sdk_wheel: Path, native_wheels: NativeComponentWheels, version: str
) -> set[str]:
    native_platforms: set[str] | None = None
    for artifact, expected_name in (
        (sdk_wheel, "hebbian-rua"),
        *native_wheels.by_distribution(),
    ):
        artifact_name, artifact_version, _, tags = parse_wheel_filename(artifact.name)
        if artifact_name != expected_name:
            raise ValueError(f"Expected {expected_name} wheel: {artifact}")
        if str(artifact_version) != version:
            raise ValueError(f"Wheel version does not match {version}: {artifact}")
        platforms = {tag.platform for tag in tags if tag.platform != "any"}
        native_platforms = (
            platforms if native_platforms is None else native_platforms & platforms
        )
    if not native_platforms:
        raise ValueError("Native component wheels need matching platform tags")
    return native_platforms


def assemble_bundle(
    repository: Path,
    sdk_wheel: Path,
    native_wheels: NativeComponentWheels,
    output: Path,
) -> Path:
    source_manifest = tomllib.loads((repository / "pyproject.toml").read_text())
    project = source_manifest["project"].copy()
    if project["name"] != "hebbian-rua":
        raise ValueError("The root package must be hebbian-rua")
    version = project["version"]
    native_platforms = bundle_platforms(sdk_wheel, native_wheels, version)
    platform_tag = ".".join(sorted(native_platforms))
    robot_directory = repository / "robots"
    robot_assets = {
        path.relative_to(repository).as_posix()
        for pattern in (
            "README.md",
            "*/README.md",
            "*/profiles/*.toml",
            "*/assets.toml",
            "*/cli.toml",
            "*/assets/**/*",
        )
        for path in robot_directory.glob(pattern)
        if path.is_file()
    }
    for manifest in robot_directory.glob("*/assets.toml"):
        asset_pin = tomllib.loads(manifest.read_text())
        model = manifest.parent.relative_to(repository)
        robot_assets.update(
            (model / "model" / filename).as_posix() for filename in asset_pin["files"]
        )
    output.mkdir(parents=True, exist_ok=True)
    # WHY: Keep staging on the output filesystem so publication is one atomic rename.
    with tempfile.TemporaryDirectory(prefix=".rua-bundle-", dir=output) as temporary:
        staging = Path(temporary)
        _, _, _, sdk_tags = parse_wheel_filename(sdk_wheel.name)
        if {(tag.interpreter, tag.abi) for tag in sdk_tags} != {("cp312", "abi3")}:
            raise ValueError(f"Expected a CPython 3.12 stable ABI wheel: {sdk_wheel}")
        destination = output / f"hebbian_rua-{version}-cp312-abi3-{platform_tag}.whl"
        distribution = f"hebbian_rua-{version}"
        included: set[str] = set()
        staged_wheel = staging / destination.name
        with WheelFile(staged_wheel, "w") as bundle:
            native_artifacts = [path for path, _ in native_wheels.by_distribution()]
            for artifact in (sdk_wheel, *native_artifacts):
                with ZipFile(artifact) as source:
                    for entry in source.infolist():
                        if entry.is_dir() or entry.filename.endswith("/RECORD"):
                            continue
                        parts = PurePosixPath(entry.filename).parts
                        if artifact != sdk_wheel and parts[0].endswith(".dist-info"):
                            continue
                        target = entry.filename
                        if parts[0].endswith(".data"):
                            target = f"{distribution}.data/" + "/".join(parts[1:])
                            asset = target.split("/data/share/hebbian-rua/", 1)
                            if len(asset) == 2 and not include_bundle_asset(
                                asset[1], robot_assets
                            ):
                                continue
                        if target in included:
                            raise ValueError(
                                f"Conflicting bundled wheel file: {target}"
                            )
                        included.add(target)
                        content = source.read(entry)
                        if target.endswith(".dist-info/WHEEL"):
                            metadata = [
                                line
                                for line in content.decode().splitlines()
                                if not line.startswith("Tag:")
                            ]
                            metadata.extend(
                                f"Tag: cp312-abi3-{platform}"
                                for platform in sorted(native_platforms)
                            )
                            content = ("\n".join(metadata) + "\n").encode()
                        if target.endswith(
                            "/data/share/hebbian-rua/THIRD_PARTY_NOTICES.md"
                        ):
                            content = (
                                repository / "THIRD_PARTY_NOTICES.md"
                            ).read_bytes()
                        copied_entry = ZipInfo(target, entry.date_time)
                        copied_entry.external_attr = entry.external_attr
                        copied_entry.compress_type = entry.compress_type
                        bundle.writestr(copied_entry, content)
            bundle.write(
                str(repository / "schemas/sim-plant.schema.json"),
                "hebbian_rua/sim-plant.schema.json",
            )
        staged_wheel.replace(destination)
    return destination


def include_bundle_asset(relative_path: str, robot_assets: set[str]) -> bool:
    if relative_path.startswith("dist/"):
        return False
    if relative_path.startswith("robots/"):
        return relative_path in robot_assets
    return True


def build_rua_bundle(repository: Path, *, source_directory: Path | None = None) -> Path:
    from rua_dev.packaging import (
        build_component_wheels,
        built_wheel,
        maturin_build_command,
    )

    with tempfile.TemporaryDirectory(prefix="rua-native-wheels-") as temporary:
        directory = Path(temporary)
        build_component_wheels(repository, directory)
        version = tomllib.loads((repository / "pyproject.toml").read_text())["project"][
            "version"
        ]
        subprocess.run(
            [
                *maturin_build_command("maturin>=1.12,<2"),
                "--locked",
                "--profile",
                "python-extension",
                "--compatibility",
                "off",
                "--out",
                str(directory),
            ],
            cwd=repository,
            check=True,
        )
        return assemble_bundle(
            source_directory or repository,
            built_wheel(directory, "hebbian_rua", version),
            NativeComponentWheels(
                server=built_wheel(directory, "hebbian_rua_server", version),
                media=built_wheel(directory, "hebbian_rua_media", version),
                cli=built_wheel(directory, "hebbian_rua_cli", version),
            ),
            repository / "dist",
        )
