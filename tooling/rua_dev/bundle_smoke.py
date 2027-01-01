# CONSTRAINT: This release smoke check verifies transport and packaging, not
# physical robot behavior or simulator physics.
import asyncio
import json
import os
import re
import secrets
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time
from pathlib import Path

from hebbian_rua import RuaClient
from hebbian_rua.adapters import JointAdapter
from hebbian_rua.client.contract.server_api import (
    CompiledJob,
    ControlGroupState,
    Job,
    JobCompiled,
    JobJointsGoal,
    JobMove,
    JobRunStopped,
    JobStep,
    PreparationFailure,
    RejectionReason,
)


def server_address(process: subprocess.Popen[bytes], log: Path, deadline: float) -> str:
    while process.poll() is None and time.monotonic() < deadline:
        if match := re.search(
            r"^HTTP on (http://127\.0\.0\.1:\d+)$", log.read_text(), re.M
        ):
            return match.group(1)
        time.sleep(0.05)
    raise RuntimeError("Server did not announce its address")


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


async def check_compiler(server: RuaClient, sample: ControlGroupState) -> None:
    source = Job(
        steps=[
            JobStep(
                control_groups={
                    sample.control_group: JobMove(
                        goal=JobJointsGoal(joints=sample.measured_joints)
                    )
                }
            )
        ],
    )
    outcome = await server.compile_job(source)
    if not isinstance(outcome, JobCompiled):
        raise RuntimeError(f"Installed compiler rejected valid source: {outcome}")
    exported_payload = outcome.artifact.model_dump(mode="json")
    exported_payload["compilation_id"] = "0" * 64
    exported = CompiledJob.model_validate(exported_payload)
    imported = await server.import_compiled_job(exported)
    if not isinstance(imported, JobCompiled):
        raise RuntimeError(f"Installed compiler rejected its export: {imported}")
    if imported.artifact.compilation_id != outcome.artifact.compilation_id:
        raise RuntimeError(
            "Imported source did not reproduce its content-addressed identity"
        )
    async with server.session(record=False):
        handle = await server.start_compiled_job_execution(
            imported.artifact.compilation_id, purpose="Verify job execution"
        )
        execution = await handle.wait()
    if not (
        isinstance(execution.phase, JobRunStopped)
        and isinstance(execution.phase.failure, PreparationFailure)
        and execution.phase.failure.reason == RejectionReason.not_enabled
    ):
        raise RuntimeError(
            "Compiled execution bypassed preparation for a disabled control group"
        )
    print(
        "Installed SDK and native compiler agree on import, identity and live preparation"
    )


async def check_client(address: str) -> None:
    deadline = time.monotonic() + 20
    last_connection_error: ConnectionError | None = None
    while time.monotonic() < deadline:
        async with RuaClient(address) as server:
            try:
                if not await server.list_robots():
                    await asyncio.sleep(0.05)
                    continue
                state = await server.control_group("arm").state()
            except ConnectionError as error:
                # WHY: The HTTP socket can answer before the simulator finishes its handshake.
                last_connection_error = error
            else:
                if state.measured_joints:
                    print(
                        "Installed SDK received control group feedback from a user-owned socket connection"
                    )
                    await check_compiler(server, state)
                    return
        await asyncio.sleep(0.05)
    raise RuntimeError(
        "No simulator feedback reached the Python client"
    ) from last_connection_error


def check_server_cli(server_cli: str, address: str) -> None:
    result = subprocess.run(
        [server_cli, "state", "--api-url", address],
        capture_output=True,
        text=True,
        check=True,
    )
    control_group_names = [
        sample["control_group"]
        for sample in json.loads(result.stdout)["control_groups"]
    ]
    if control_group_names != ["arm"]:
        raise RuntimeError(
            f"Installed CLI did not report the control group: {result.stdout}"
        )
    print("Installed CLI read server state")


def check_live_installation(server_binary: str) -> None:
    stopped = threading.Event()
    with tempfile.TemporaryDirectory(
        prefix="rua-installed-check-", dir="/tmp"
    ) as temporary:
        directory = Path(temporary)
        environment = {
            name: value
            for name, value in os.environ.items()
            if not name.startswith(("HEBBIAN_", "LIVEKIT_", "RUA_"))
        }
        operator = environment | {"RUA_MANAGEMENT_TOKEN": secrets.token_hex(32)}
        provisioning = {
            "deployment": {"mode": "simulator"},
            "control_groups": {
                "arm": {
                    "source": "profile",
                    "profile": "so101-sim-only-no-real-arm",
                    "profile_control_group": "arm",
                }
            },
        }
        log_path = directory / "server.log"
        with log_path.open("w+") as log:
            process = subprocess.Popen(
                [
                    "rua",
                    "server",
                    "start",
                    "--local-only-no-remote-cameras",
                    "--work-directory",
                    temporary,
                    "--http-address",
                    "127.0.0.1:0",
                    "--media-address",
                    "127.0.0.1:0",
                ],
                cwd=directory,
                env=operator
                | {
                    "HEBBIAN_RUA_SERVER": server_binary,
                    "RUA_DATABASE_URL": f"sqlite://{directory}/rua.sqlite3",
                },
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
            controller: subprocess.Popen[bytes] | None = None
            peer: threading.Thread | None = None
            try:
                socket_path = directory / "arm.plant.sock"
                deadline = time.monotonic() + 20
                address = server_address(process, log_path, deadline)
                subprocess.run(
                    [
                        "rua",
                        "operator",
                        "controllers",
                        "apply",
                        "main",
                        "-",
                        "--api-url",
                        address,
                    ],
                    input=json.dumps(provisioning).encode(),
                    env=operator,
                    check=True,
                    timeout=10,
                )
                connection = directory / "controllers/main/controller.connection"
                while not connection.exists():
                    if process.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError(
                            "Server did not publish a controller connection"
                        )
                    time.sleep(0.05)
                controller = subprocess.Popen(
                    ["rua", "controller", "start", "--connection-file", connection],
                    cwd=directory,
                    env=environment,
                    stdout=log,
                    stderr=subprocess.STDOUT,
                )
                while not socket_path.exists():
                    if (
                        controller.poll() is not None
                        or process.poll() is not None
                        or time.monotonic() > deadline
                    ):
                        raise RuntimeError(
                            "Installed controller did not open the simulator socket"
                        )
                    time.sleep(0.05)
                peer = threading.Thread(
                    target=simulator_peer, args=(socket_path, stopped), daemon=True
                )
                peer.start()
                asyncio.run(check_client(address))
                check_server_cli("rua", address)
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
                if controller is not None and controller.poll() is None:
                    controller.terminate()
                    controller.wait(timeout=15)
                if peer is not None:
                    peer.join(timeout=2)


def main() -> None:
    assert callable(RuaClient)
    assert callable(JointAdapter)
    for command in (
        ["state", "--help"],
        ["debug", "traces", "--help"],
        ["auth", "--help"],
        ["controller", "start", "--help"],
        ["camera", "devices", "--help"],
        ["camera", "publish", "--help"],
        ["camera", "livekit", "--help"],
    ):
        subprocess.run(["rua", *command], check=True)
    for executable in ("hebbian-rua-server", "hebbian-rua-media", "so101"):
        if shutil.which(executable):
            raise RuntimeError(f"Unexpected executable in installation: {executable}")

    if server := os.environ.get("RUA_WHEEL_TEST_SERVER"):
        check_live_installation(server)


if __name__ == "__main__":
    main()
