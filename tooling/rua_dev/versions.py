import json
import tomllib
from pathlib import Path

from packaging.requirements import Requirement
from packaging.utils import canonicalize_name
from packaging.version import Version

from rua_dev.robot_assets import RobotAssetSource


def check_example_pins(repository: Path) -> None:
    versions: dict[str, Version] = {}
    for example in ("python", "mujoco_sim", "external_observation"):
        manifest = repository / "examples" / example / "pyproject.toml"
        if not manifest.is_file():
            continue
        dependencies = tomllib.loads(manifest.read_text())["project"]["dependencies"]
        rua_dependencies = [
            requirement
            for requirement in map(Requirement, dependencies)
            if canonicalize_name(requirement.name) == "hebbian-rua"
        ]
        if len(rua_dependencies) != 1:
            raise ValueError(f"{manifest}: expected one hebbian-rua requirement")
        requirement = rua_dependencies[0]
        specifiers = list(requirement.specifier)
        if (
            requirement.marker is not None
            or len(specifiers) != 1
            or specifiers[0].operator != "=="
            or specifiers[0].version.endswith(".*")
        ):
            raise ValueError(f"{manifest}: pin hebbian-rua to one exact release")
        versions[example] = Version(specifiers[0].version)
    distinct_versions = set(versions.values())
    if len(distinct_versions) > 1:
        details = ", ".join(
            f"{example}={version}" for example, version in versions.items()
        )
        raise ValueError(
            f"Python examples must pin the same hebbian-rua release ({details})"
        )
    if distinct_versions:
        print(f"Python examples pin hebbian-rua {next(iter(distinct_versions))}")


def check_release_versions(repository: Path, *, tag: str | None = None) -> None:
    manifests = {
        "rua": ("pyproject.toml", "project"),
        "server": ("server/Cargo.toml", "package"),
        "compiler": ("compiler/Cargo.toml", "package"),
        "controller": ("controller/Cargo.toml", "package"),
        "observation-adapter": ("adapters/observation/Cargo.toml", "package"),
        "simulator-adapter": ("adapters/simulator/Cargo.toml", "package"),
        "server-core": ("server-core/Cargo.toml", "package"),
        "media": ("rua-media/Cargo.toml", "package"),
        "python-bindings": ("python-bindings/Cargo.toml", "package"),
        "rust-sdk": ("sdk/Cargo.toml", "package"),
        "rust-contracts": ("contracts/Cargo.toml", "package"),
    }
    sections = {}
    for name, (filename, section) in manifests.items():
        with (repository / filename).open("rb") as source:
            sections[name] = (tomllib.load(source), section)
    versions = {
        name: manifest[section]["version"]
        for name, (manifest, section) in sections.items()
    }
    typescript_manifest = repository / "typescript-client/package.json"
    if typescript_manifest.is_file():
        versions["typescript-sdk"] = json.loads(typescript_manifest.read_text())[
            "version"
        ]
    if len(set(versions.values())) != 1:
        raise SystemExit(f"Release package versions do not match: {versions}")
    rust_sdk, _ = sections["rust-sdk"]
    contracts_version = rust_sdk["dependencies"]["hebbian-contracts"]["version"]
    if contracts_version != versions["rust-contracts"]:
        raise SystemExit(
            "The Rust SDK dependency must match the contracts crate version"
        )
    assets = RobotAssetSource.load(repository / "robots/so101/assets.toml")
    for filename, package in (
        ("server/Cargo.toml", "hebbian-rua-so101"),
        ("firmware/esp32/Cargo.toml", "hebbian-rua-so101"),
        ("controller/Cargo.toml", "hebbian-so101-policy"),
    ):
        dependencies = tomllib.loads((repository / filename).read_text())[
            "dependencies"
        ]
        dependency = dependencies[package]
        if (
            dependency.get("git") != f"https://github.com/{assets.repository}"
            or dependency.get("rev") != assets.revision
        ):
            raise SystemExit(f"{filename}: pin {package} to the robot asset revision")
    expected_tag = f"v{versions['rua']}"
    if tag is not None and tag != expected_tag:
        raise SystemExit(f"Release tag {tag} must equal {expected_tag}")
    print(f"RUA release packages agree on version {versions['rua']}")
