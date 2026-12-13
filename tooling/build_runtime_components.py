import argparse
import hashlib
import os
import platform
import shutil
import subprocess
import tarfile
import tempfile
from pathlib import Path

from rua_dev.licenses.rust import collect_rust_licenses
from rua_dev.licenses.webrtc import collect_webrtc_license
from rua_dev.packaging import host_target, stage_robot_assets

COMPONENT_PACKAGES = {"server": "hebbian-rua-server", "media": "livekit-cameras"}

BINARIES = {"server": "hebbian-rua-server", "media": "hebbian-rua-media"}
PLATFORMS = {
    ("Linux", "x86_64"): "linux-amd64",
    ("Linux", "aarch64"): "linux-arm64",
    ("Darwin", "arm64"): "macos-arm64",
}


def build_components(components: list[str], messages: Path, *, timings: bool) -> None:
    # WHY: --bin alone drops the other package from feature resolution, rebuilding
    # shared crates. Select both libraries but link only the missing binaries.
    command = [
        "cargo",
        "build",
        "--locked",
        "--release",
        "--lib",
        "--message-format=json-render-diagnostics",
    ]
    if timings:
        command.append("--timings")
    for package in COMPONENT_PACKAGES.values():
        command.extend(["--package", package])
    for component in components:
        command.extend(["--bin", BINARIES[component]])
    with messages.open("wb") as output:
        subprocess.run(command, stdout=output, check=True)


def package_component(component: str, bundle: Path, messages: Path) -> None:
    repository = Path.cwd()
    binary = BINARIES[component]
    executable = bundle / binary
    target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    shutil.copy2(target / "release" / binary, executable)
    if platform.system() == "Linux":
        libraries = subprocess.check_output(["ldd", executable], text=True)
        if "not found" in libraries:
            raise RuntimeError(libraries)

    for filename in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
        shutil.copy2(repository / filename, bundle)
    (bundle / "REVISION").write_bytes(
        subprocess.check_output(["git", "rev-parse", "HEAD"])
    )
    licenses = bundle / "licenses"
    collect_rust_licenses(
        repository, COMPONENT_PACKAGES[component], licenses / "rust", host_target()
    )
    if component == "server":
        stage_robot_assets(repository, bundle)
    else:
        shutil.copy2("licenses/media-notices.md", licenses)
        shutil.copytree("licenses/recording-schema", licenses / "recording-schema")
        collect_webrtc_license(messages, licenses / "webrtc")


def build_runtime(
    components: list[str], output: Path, target_platform: str, *, timings: bool
) -> None:
    if PLATFORMS.get((platform.system(), platform.machine())) != target_platform:
        raise ValueError("The runtime platform must match the build host")
    with tempfile.TemporaryDirectory() as temporary:
        staging = Path(temporary)
        messages = staging / "cargo.jsonl"
        build_components(components, messages, timings=timings)
        for component in components:
            bundle = staging / component
            bundle.mkdir()
            package_component(component, bundle, messages)
            destination = output / component
            destination.mkdir(parents=True, exist_ok=True)
            archive = destination / f"rua-{component}-{target_platform}.tar.gz"
            with tarfile.open(archive, "w:gz", compresslevel=1) as compressed:
                compressed.add(bundle, arcname=".")
            with archive.open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
            archive.with_name(f"{archive.name}.sha256").write_text(
                f"{digest}  {archive.name}\n"
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("platform", choices=PLATFORMS.values())
    parser.add_argument("output", type=Path)
    parser.add_argument("components", nargs="+", choices=COMPONENT_PACKAGES)
    parser.add_argument("--timings", action="store_true")
    arguments = parser.parse_args()
    build_runtime(
        arguments.components,
        arguments.output,
        arguments.platform,
        timings=arguments.timings,
    )
