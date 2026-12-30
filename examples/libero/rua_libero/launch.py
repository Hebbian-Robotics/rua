import os
import re
import shutil
import signal
import subprocess
import sys
import time
import tomllib
from collections.abc import Generator
from contextlib import contextmanager
from pathlib import Path

from hebbian_rua.client.contract.server_api import ControllerProvisioningRevision

from .protocol import Mode

EXAMPLE = Path(__file__).resolve().parents[1]


@contextmanager
def launch(
    run: Path, name: str, command: list[str], settings: dict[str, str]
) -> Generator[subprocess.Popen[bytes]]:
    environment = {
        "PATH": os.defpath,
        "HOME": str(run),
        "TMPDIR": str(run),
        "LANG": "C.UTF-8",
        **settings,
    }
    with (run / f"{name}.log").open("wb") as log:
        child = subprocess.Popen(
            command,
            cwd=run,
            env=environment,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        try:
            yield child
        finally:
            if child.poll() is None:
                child.send_signal(signal.SIGINT)
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGTERM)
                    child.wait(timeout=5)


def checked_assignment(model: Path, mode: Mode) -> Path:
    # ROBOT-SAFETY: Only the observer uses a registered backend. No physical
    # actuator may be opened by either mode, even after editing the example.
    assignment = model / mode
    (record_file,) = (assignment / "controllers").glob("*.json")
    record = ControllerProvisioningRevision.model_validate_json(
        record_file.read_bytes()
    )
    deployment = record.provisioning.deployment.mode
    ((name, group),) = record.provisioning.control_groups.items()
    if (
        name != "panda"
        or group.source != "profile"
        or group.profile != f"{mode}.toml"
        or group.profile_control_group != "panda"
    ):
        raise ValueError("Expected the example's single Panda profile")
    profile = tomllib.loads((model / group.profile).read_text())
    match mode:
        case Mode.JOINTS:
            if deployment != "simulator" or profile["driver"] != "simulator":
                raise ValueError("The joints example requires a simulator deployment")
        case Mode.OBSERVE:
            if (
                deployment != "hardware"
                or profile["driver"] != "backend"
                or profile["backends"]["panda"]["name"] != "external_observation"
            ):
                raise ValueError("The observe example requires a read-only observer")
    return assignment


@contextmanager
def private_server(run: Path, mode: Mode, executable: Path) -> Generator[str]:
    model = shutil.copytree(EXAMPLE / "model", run / "model")
    assignment = checked_assignment(model, mode)
    keys = ["LIBERO_PYTHON", "LIBERO_ROOT", "LIBERO_CONFIG_PATH"]
    if mode == Mode.OBSERVE:
        keys.append("LIBERO_INITIAL_STATE")
    settings = {key: os.environ[key] for key in keys if key in os.environ}
    settings["PYTHONPATH"] = str(EXAMPLE)
    adapter = [sys.executable, "-Bu", "-m", "rua_libero.adapter", mode, str(run)]
    endpoint = run / "panda.sock"
    with launch(run, "adapter", adapter, settings) as driver:
        deadline = time.monotonic() + 120
        ready = endpoint if mode == Mode.OBSERVE else run / "initial.json"
        while not ready.exists():
            if driver.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError(
                    f"Simulator failed to start. Check {run / 'adapter.log'}"
                )
            time.sleep(0.1)
        # WHY: A missing media companion keeps camera discovery out of this headless example.
        command = [
            str(executable),
            "serve",
            f"--profile-directory={model}",
            f"--config={model}/server.json",
            f"--configuration-directory={assignment}",
            "--http-address=127.0.0.1:0",
            "--media-address=127.0.0.1:0",
            "--local-only-no-remote-cameras",
            f"--media-executable={run}/media-unused",
            f"--work-directory={run}/work",
            f"--trace-directory={run}/traces",
            f"--recordings-directory={run}/recordings",
        ]
        server_settings = {"RUA_WORKSPACE_DATABASE": str(run / "workspaces.sqlite3")}
        if mode == Mode.OBSERVE:
            server_settings["RUA_OBSERVATION_SOCKET_PANDA"] = str(endpoint)
        with launch(run, "server", command, server_settings) as server:
            deadline = time.monotonic() + 40
            connection = run / "work/controllers/main/controller.connection"
            while not connection.exists():
                if server.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError(f"Check server.log under {run}")
                time.sleep(0.1)
            controller_command = [
                str(executable),
                "controller",
                "--connection-file",
                str(connection),
            ]
            with launch(
                run, "controller", controller_command, server_settings
            ) as controller:
                while True:
                    if (
                        server.poll() is not None
                        or controller.poll() is not None
                        or driver.poll() is not None
                        or time.monotonic() > deadline
                    ):
                        raise RuntimeError(
                            f"Check server.log, controller.log and adapter.log under {run}"
                        )
                    address = re.search(
                        r"HTTP on (http://127\.0\.0\.1:\d+)",
                        (run / "server.log").read_text(),
                    )
                    if address and (run / "physics.jsonl").stat().st_size:
                        yield address.group(1)
                        return
                    time.sleep(0.1)
