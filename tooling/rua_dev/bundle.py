import tempfile
import tomllib
from pathlib import Path, PurePosixPath
from zipfile import ZipFile, ZipInfo

from packaging.utils import parse_wheel_filename
from wheel.wheelfile import WheelFile

from rua_dev.models import WheelComponent


def bundle_platforms(sdk_wheel: Path, cli_wheel: Path, version: str) -> set[str]:
    native_platforms: set[str] | None = None
    for artifact, expected_name in (
        (sdk_wheel, "hebbian-rua"),
        (cli_wheel, "hebbian-rua-cli"),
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
    cli_wheel: Path,
    output: Path,
) -> Path:
    source_manifest = tomllib.loads((repository / "pyproject.toml").read_text())
    project = source_manifest["project"].copy()
    if project["name"] != "hebbian-rua":
        raise ValueError("The root package must be hebbian-rua")
    version = project["version"]
    native_platforms = bundle_platforms(sdk_wheel, cli_wheel, version)
    platform_tag = ".".join(sorted(native_platforms))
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
            for artifact in (sdk_wheel, cli_wheel):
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
                        if artifact == cli_wheel and parts[1:] == ("scripts", "rua"):
                            # WHY: The Python rua entry point also supports local history and uv updates.
                            target = f"{distribution}.data/scripts/hebbian-rua"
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
                        copied_entry = ZipInfo(target, entry.date_time)
                        copied_entry.external_attr = entry.external_attr
                        copied_entry.compress_type = entry.compress_type
                        bundle.writestr(copied_entry, content)
            for schema in ("sim-plant.schema.json", "observation.schema.json"):
                bundle.write(
                    str(repository / "schemas" / schema), f"hebbian_rua/{schema}"
                )
        staged_wheel.replace(destination)
    return destination


def assemble_component_wheels(repository: Path, directory: Path, output: Path) -> Path:
    from rua_dev.packaging import built_wheel

    version = tomllib.loads((repository / "pyproject.toml").read_text())["project"][
        "version"
    ]
    return assemble_bundle(
        repository,
        built_wheel(directory, "hebbian_rua", version),
        built_wheel(directory, "hebbian_rua_cli", version),
        output,
    )


def build_rua_bundle(repository: Path) -> Path:
    from rua_dev.packaging import build_component_wheel

    with tempfile.TemporaryDirectory(prefix="rua-native-wheels-") as temporary:
        directory = Path(temporary)
        for component in (WheelComponent.SDK, WheelComponent.CLI):
            build_component_wheel(repository, component, directory)
        return assemble_component_wheels(repository, directory, repository / "dist")
