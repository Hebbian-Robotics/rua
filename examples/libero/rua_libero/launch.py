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


@contextmanager
def private_server(run: Path, mode: Mode, executable: Path) -> Generator[str]:
    model = shutil.copytree(EXAMPLE / "model", run / "model")
    assignment = model / mode
    if mode == Mode.JOINTS:
        # ROBOT-SAFETY: The command demo only starts a simulator and never targets an existing server.
        record = ControllerProvisioningRevision.model_validate_json(
            (assignment / "controllers/main.json").read_bytes()
        )
        profile = tomllib.loads((model / "joints.toml").read_text())
        if (
            record.provisioning.deployment.mode != "simulator"
            or profile["driver"] != "simulator"
        ):
            raise ValueError("The joints example requires a simulator deployment")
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
            while True:
                if (
                    server.poll() is not None
                    or driver.poll() is not None
                    or time.monotonic() > deadline
                ):
                    raise RuntimeError(f"Check server.log and adapter.log under {run}")
                address = re.search(
                    r"HTTP on (http://127\.0\.0\.1:\d+)",
                    (run / "server.log").read_text(),
                )
                if address and (run / "physics.jsonl").stat().st_size:
                    yield address.group(1)
                    return
                time.sleep(0.1)
