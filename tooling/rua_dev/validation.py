import os
import subprocess
import sys
import sysconfig
import tomllib
from pathlib import Path

from rua_dev.models import ValidationLane
from rua_dev.native_build import build_server, debug_binary_path
from rua_dev.robot_assets import prepare_robot_assets
from rua_dev.versions import check_example_pins


def check_python_static() -> None:
    for arguments in (
        ["ruff", "check"],
        ["ruff", "format", "--check"],
        ["ty", "check"],
    ):
        subprocess.run(arguments, check=True)
    project = tomllib.loads(Path("pyproject.toml").read_text())
    if "importlinter" in project.get("tool", {}):
        subprocess.run(["lint-imports"], check=True)


def prepare_server() -> None:
    os.environ["HEBBIAN_RUA_SERVER"] = str(build_server())


def check_minimal_dependencies(package: str, forbidden: set[str]) -> None:
    # WHY: A workspace build unifies host and HTTP features across consumers.
    # Resolve the production dependencies of each minimal build separately.
    dependencies = subprocess.check_output(
        [
            "cargo",
            "tree",
            "--locked",
            "--package",
            package,
            "--no-default-features",
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ],
        text=True,
    )
    unexpected = forbidden.intersection(
        line.split(maxsplit=1)[0] for line in dependencies.splitlines()
    )
    if unexpected:
        raise SystemExit(
            f"{package} without default features depends on "
            + ", ".join(sorted(unexpected))
        )


def check_rust_architecture() -> None:
    hardware = {"hebbian-rua-so101", "hebbian-so101", "rustypot", "serialport"}
    host = {"ort", "tokio", "serialport"}
    check_minimal_dependencies(
        "hebbian-rua-core",
        hardware
        | {"hebbian-rua-simulator", "hebbian-rua-observation", "axum", "recordings"},
    )
    check_minimal_dependencies("hebbian-rua-controller", host | hardware)
    check_minimal_dependencies("hebbian-rua-observation", host | hardware)
    check_minimal_dependencies("hebbian-rua-simulator", host | hardware)
    check_minimal_dependencies("hebbian-rua-so101", host)
    subprocess.run(
        [
            "cargo",
            "clippy",
            "--locked",
            "--lib",
            "--all-features",
            "-p",
            "hebbian-rua-compiler",
            "-p",
            "hebbian-rua-core",
            "-p",
            "hebbian-rua-server",
            "--",
            "-A",
            "clippy::disallowed_methods",
        ],
        env={
            **os.environ,
            "CLIPPY_CONF_DIR": str(Path("tooling/architecture/decisions").resolve()),
        },
        check=True,
    )
    manifests = [
        ("compiler/Cargo.toml", "compiler"),
        ("controller/Cargo.toml", "controller"),
        ("controller-cloud/Cargo.toml", "controller"),
        ("adapters/so101/Cargo.toml", "adapter"),
        ("adapters/observation/Cargo.toml", "adapter"),
        ("adapters/simulator/Cargo.toml", "adapter"),
        ("server-core/Cargo.toml", "server"),
        ("server/Cargo.toml", "server"),
        *(
            (manifest, "client")
            for manifest in ("sdk/Cargo.toml",)
            if Path(manifest).is_file()
        ),
    ]
    for manifest, policy in manifests:
        subprocess.run(
            [
                "cargo",
                "deny",
                "--manifest-path",
                manifest,
                "--config",
                f"tooling/architecture/{policy}.toml",
                "--all-features",
                "--exclude-dev",
                "--locked",
                "check",
                "bans",
            ],
            check=True,
        )


def check_rust() -> None:
    check_rust_architecture()
    for arguments in (
        ["cargo", "fmt", "--check"],
        ["cargo", "machete", "--with-metadata", "--skip-target-dir"],
        [
            "cargo",
            "clippy",
            "--locked",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--",
            "-D",
            "warnings",
        ],
    ):
        subprocess.run(arguments, check=True)
    run_workspace_tests()


def run_workspace_tests(packages: tuple[str, ...] = ()) -> None:
    # WHY: Focused server tests use the SDK binary even when invoked outside CI.
    if "hebbian-rua-server" in packages and "hebbian-rua" not in packages:
        packages = (*packages, "hebbian-rua")
    selection = [f"--package={package}" for package in packages] or ["--workspace"]
    workspace = ["--locked", *selection, "--all-features"]
    environment = os.environ.copy()
    # WHY: PyO3 links against uv's Python outside the system library search path.
    if library_directory := sysconfig.get_config_var("LIBDIR"):
        search_path = (
            "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
        )
        directories = [str(library_directory)]
        if existing := environment.get(search_path):
            directories.append(existing)
        environment[search_path] = os.pathsep.join(directories)
    # WHY: Each nextest process would otherwise build the CLI independently.
    environment["HEBBIAN_RUA_TEST_CLI"] = str(debug_binary_path("rua"))
    subprocess.run(["cargo", "nextest", "run", *workspace], env=environment, check=True)
    subprocess.run(["cargo", "test", *workspace, "--doc"], env=environment, check=True)


def check_python_tests(lane: ValidationLane, *, server: bool) -> None:
    project = tomllib.loads(Path("pyproject.toml").read_text())
    configuration = project.get("tool", {}).get("pytest", {}).get("ini_options", {})
    markers = {
        marker.split(":", 1)[0].strip() for marker in configuration.get("markers", [])
    }
    if server and "server" not in markers:
        return
    selection = []
    if "server" in markers:
        selection.append("server" if server else "not server")
    if lane != ValidationLane.FULL and "typescript" in markers:
        selection.append("not typescript")
    report_directory = Path(".cache/validation")
    report_directory.mkdir(parents=True, exist_ok=True)
    test_lane = "server" if server else "fast"
    subprocess.run(
        [
            "pytest",
            *(["-m", " and ".join(selection)] if selection else []),
            *(["-n", "4"] if server else []),
            "--durations=25",
            "--durations-min=0.1",
            f"--junitxml={report_directory}/python-{lane}-{test_lane}.xml",
        ],
        check=True,
    )


def validate(lane: ValidationLane) -> None:
    subprocess.run(
        ["source-doc-lint", "--config", "source-doc-lint.toml"],
        check=True,
    )
    if lane is not ValidationLane.CONTRACTS:
        prepare_robot_assets(Path.cwd())
    if lane in {ValidationLane.PYTHON, ValidationLane.FAST, ValidationLane.FULL}:
        check_python_static()
        check_example_pins(Path.cwd())
    if lane in {ValidationLane.VIEWER, ValidationLane.FAST, ValidationLane.FULL}:
        subprocess.run(["pnpm", "check"], check=True)
        subprocess.run(["pnpm", "test:viewer"], check=True)
    if lane in {ValidationLane.SERVER, ValidationLane.FULL}:
        prepare_server()
    if lane in {ValidationLane.SERVER, ValidationLane.FULL}:
        check_rust()
    if lane in {ValidationLane.CONTRACTS, ValidationLane.FULL}:
        from rua_dev.contracts import available_sdk_targets, generate_contracts

        generate_contracts(available_sdk_targets(), check=True)
    if lane in {ValidationLane.PYTHON, ValidationLane.FAST, ValidationLane.FULL}:
        check_python_tests(lane, server=False)
    if lane in {ValidationLane.SERVER, ValidationLane.FULL}:
        check_python_tests(lane, server=True)
