# CONSTRAINT: This release smoke check verifies transport and packaging, not
# physical robot behavior or simulator physics.
import asyncio
import hashlib
import importlib.metadata
import importlib.util
import json
import os
import shutil
import signal
import socket
import subprocess
import sysconfig
import tempfile
import threading
import time
import tomllib
from pathlib import Path

from hebbian_rua import RuaClient
from hebbian_rua.client.contract.server_api import (
    CompiledJob,
    Job,
    JobCompiled,
    JobJointsGoal,
    JobMove,
    JobRunStopped,
    JobStep,
    PreparationFailure,
    RejectionReason,
)


def available_port() -> int:
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return int(listener.getsockname()[1])


def simulator_peer(socket_path: Path, stopped: threading.Event) -> None:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(1)
        connection.connect(str(socket_path))
        state = {
            "positions": [0.0, -1.0, 1.0, 0.5, 0.0],
            "velocities": [0.0] * 5,
            "efforts": [0.0] * 5,
            "gripper_angle": 0.0,
        }
        hello = {
            "protocol_version": 1,
            "joint_names": [
                "shoulder_pan",
                "shoulder_lift",
                "elbow_flex",
                "wrist_flex",
                "wrist_roll",
                "gripper",
            ],
            "state": state,
        }
        connection.sendall(json.dumps(hello).encode() + b"\n")
        with connection.makefile("rb") as reader:
            while not stopped.is_set():
                try:
                    step = reader.readline()
                    if not step:
                        return
                    connection.sendall(json.dumps(state).encode() + b"\n")
                except (OSError, TimeoutError):
                    return


async def check_compiler(server: RuaClient, joints: list[float]) -> None:
    source = Job(
        steps=[JobStep(arms={"arm": JobMove(goal=JobJointsGoal(joints=joints))})],
    )
    outcome = await server.compile_job(source)
    if not isinstance(outcome, JobCompiled):
        raise RuntimeError(f"Installed compiler rejected valid source: {outcome}")
    exported = CompiledJob.model_validate_json(outcome.artifact.model_dump_json())
    imported = await server.import_compiled_job(exported)
    if not isinstance(imported, JobCompiled):
        raise RuntimeError(f"Installed compiler rejected its export: {imported}")
    if imported.artifact.compilation_id == exported.compilation_id:
        raise RuntimeError("Imported source reused a foreign compilation identity")
    handle = await server.start_compiled_job_execution(
        imported.artifact.compilation_id, purpose="Verify job execution"
    )
    execution = await handle.wait()
    if not (
        isinstance(execution.phase, JobRunStopped)
        and isinstance(execution.phase.failure, PreparationFailure)
        and execution.phase.failure.reason == RejectionReason.not_enabled
    ):
        raise RuntimeError("Compiled execution bypassed disabled-arm preparation")
    print(
        "Installed SDK and native compiler agree on import, identity and live preparation"
    )


async def check_client(address: str) -> None:
    deadline = time.monotonic() + 20
    last_connection_error: ConnectionError | None = None
    while time.monotonic() < deadline:
        async with RuaClient(address) as server:
            try:
                state = await server.arm("arm").state()
            except ConnectionError as error:
                # WHY: The HTTP socket can answer before the simulator finishes its handshake.
                last_connection_error = error
            else:
                if state.measured_joints:
                    print(
                        "Installed SDK received arm feedback from a user-owned socket connection"
                    )
                    await check_compiler(server, list(state.measured_joints))
                    return
        await asyncio.sleep(0.05)
    raise RuntimeError(
        "No simulator feedback reached the Python client"
    ) from last_connection_error


def check_server_cli(server_cli: str, address: str) -> None:
    result = subprocess.run(
        [server_cli, "--server", address, "state"],
        capture_output=True,
        text=True,
        check=True,
    )
    arm_names = [arm["arm"] for arm in json.loads(result.stdout)["arms"]]
    if arm_names != ["arm"]:
        raise RuntimeError(f"Installed CLI did not report the arm: {result.stdout}")
    print("Installed CLI read server state")


def check_so101_setup(command: str, shared_data: Path) -> None:
    subprocess.run([command, "so101", "--version"], check=True)
    subprocess.run(
        [command, "so101", "setup", "--help"], check=True, stdout=subprocess.DEVNULL
    )
    subprocess.run(["so101", "--version"], check=True)
    for invocation in ([command, "so101"], ["so101"]):
        update = subprocess.run(
            [*invocation, "update"], capture_output=True, text=True, check=False
        )
        if update.returncode != 1 or "Upgrade hebbian-rua" not in update.stderr:
            raise RuntimeError(
                f"Bundled SO-101 update did not redirect: {update.stderr}"
            )
    for filename in ("LICENSE", "NOTICE", "THIRD_PARTY_NOTICES.txt"):
        notice = shared_data / "hebbian-rua-so101" / filename
        if not notice.read_text().strip():
            raise RuntimeError(f"The installed SO-101 notice is empty: {filename}")


def main() -> None:
    own_distributions = sorted(
        distribution.metadata["Name"]
        for distribution in importlib.metadata.distributions()
        if distribution.metadata["Name"].startswith("hebbian-")
    )
    if own_distributions != ["hebbian-rua"]:
        raise RuntimeError(f"Expected one public distribution: {own_distributions}")
    for unwanted in ("hebbian_robot_use_client", "mujoco", "so101_setup", "rustypot"):
        if importlib.util.find_spec(unwanted) is not None:
            raise RuntimeError(f"Unexpected runtime dependency: {unwanted}")
    command = shutil.which("rua")
    media = shutil.which("hebbian-rua-media")
    server_cli = shutil.which("hebbian-rua")
    if command is None or media is None or server_cli is None:
        raise RuntimeError("The installed wheel is missing its commands")
    for executable in (command, media, server_cli):
        subprocess.run([executable, "--help"], check=True, stdout=subprocess.DEVNULL)
    if sysconfig.get_platform().startswith("linux-"):
        capture_helper = Path(media).with_name("livekit-camera-capture")
        subprocess.run([capture_helper, "--help"], check=True, stdout=subprocess.DEVNULL)
    subprocess.run([command, "--version"], check=True)
    shared_data = Path(sysconfig.get_path("data")) / "share"
    check_so101_setup(command, shared_data)
    subprocess.run(
        [command, "camera", "livekit", "--help"], check=True, stdout=subprocess.DEVNULL
    )
    shared_assets = shared_data / "hebbian-rua"
    asset_pin = tomllib.loads((shared_assets / "robots/so101/assets.toml").read_text())
    model_directory = shared_assets / "robots/so101/model"
    installed_files = {
        path.relative_to(model_directory).as_posix()
        for path in model_directory.rglob("*")
        if path.is_file()
    }
    if installed_files != asset_pin["files"].keys():
        raise RuntimeError("Installed robot assets differ from the wheel allowlist")
    for filename, digest in asset_pin["files"].items():
        asset = model_directory / filename
        if hashlib.sha256(asset.read_bytes()).hexdigest() != digest:
            raise RuntimeError(
                f"Installed robot asset does not match its pin: {filename}"
            )
    print("Installed models, license and attribution match the pinned SO-101 release")
    port = available_port()
    stopped = threading.Event()
    with tempfile.TemporaryDirectory(
        prefix="rua-installed-check-", dir="/tmp"
    ) as temporary:
        directory = Path(temporary)
        environment = {
            name: value
            for name, value in os.environ.items()
            if not name.startswith(("HEBBIAN_", "LIVEKIT_"))
        }
        config = directory / "server.json"
        config.write_text(
            json.dumps(
                {
                    "arms": {
                        "arm": {
                            "profile": "so101-sim-only-no-real-arm",
                            "profile_arm": "arm",
                        }
                    },
                    "controllers": {
                        "main": {"arms": ["arm"], "deployment": {"mode": "simulator"}}
                    },
                }
            )
        )
        with (directory / "server.log").open("w+") as log:
            process = subprocess.Popen(
                [
                    command,
                    "serve",
                    "--local-only-no-remote-cameras",
                    "--config",
                    str(config),
                    "--work-directory",
                    temporary,
                    "--http-address",
                    f"127.0.0.1:{port}",
                    "--media-address",
                    "127.0.0.1:0",
                ],
                cwd=directory,
                env=environment,
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
            peer: threading.Thread | None = None
            try:
                socket_path = directory / "arm.plant.sock"
                deadline = time.monotonic() + 20
                while not socket_path.exists():
                    if process.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError(
                            "Installed server did not open the simulator socket"
                        )
                    time.sleep(0.05)
                peer = threading.Thread(
                    target=simulator_peer, args=(socket_path, stopped), daemon=True
                )
                peer.start()
                asyncio.run(check_client(f"http://127.0.0.1:{port}"))
                check_server_cli(server_cli, f"http://127.0.0.1:{port}")
            except Exception:
                log.flush()
                log.seek(0)
                print(log.read())
                raise
            finally:
                stopped.set()
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGTERM)
                    try:
                        process.wait(timeout=15)
                    except subprocess.TimeoutExpired:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait()
                if peer is not None:
                    peer.join(timeout=2)
    print(
        "Single-wheel install, SDK, CLI, server, media and external simulator connection passed"
    )


if __name__ == "__main__":
    main()
