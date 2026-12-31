import asyncio
import collections
import json
import os
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
from collections.abc import Generator
from contextlib import closing, contextmanager, suppress
from dataclasses import dataclass
from pathlib import Path
from typing import Literal

import httpx2
import psutil

from examples.mujoco_sim.control_group_config import ControlGroupConfig
from hebbian_rua.client.contract.server_api import (
    RobotState,
)
from hebbian_rua.client.rua_client import RuaClient
from hebbian_rua.history_archive import DATABASE_NAME, robot_recordings
from tests.fixture_wait import wait_until

REPOSITORY_ROOT = Path(__file__).resolve().parents[1]
CONTROL_GROUP = "arm"
MUJOCO_PROFILE = REPOSITORY_ROOT / "examples/mujoco_sim/profiles/single.toml"
HTTP_ANNOUNCEMENT = "HTTP on "
STOP_SECONDS = 10.0
type ServerCommand = Path | tuple[Path, *tuple[Path | str, ...]]


def seed_controller(database_path: Path, provisioning: dict[str, object]) -> None:
    record = {"controller": "main", "revision": 1, "provisioning": provisioning}
    schema = REPOSITORY_ROOT / "server/src/database/configuration.sql"
    with closing(sqlite3.connect(database_path)) as database, database:
        database.executescript(schema.read_text())
        # WHY: Restart tests must keep the original controller revision.
        database.execute(
            "INSERT INTO rua_controllers (controller_id, record) VALUES ('main', ?) "
            "ON CONFLICT (controller_id) DO NOTHING",
            (json.dumps(record),),
        )


def write_server_config(
    path: Path,
    database_path: Path,
    profile: Path,
    mode: str,
    control_groups: tuple[str, ...] = (CONTROL_GROUP,),
) -> None:
    path.write_text(json.dumps({"files_directory": str(profile.resolve().parent)}))
    seed_controller(
        database_path,
        {
            "deployment": {"mode": mode},
            "control_groups": {
                control_group: {
                    "source": "profile",
                    "profile": profile.name,
                    "profile_control_group": control_group,
                }
                for control_group in control_groups
            },
        },
    )


def resolve_simulator_control_group(
    executable: Path,
    profile: Path = MUJOCO_PROFILE,
    *,
    control_group: str = CONTROL_GROUP,
) -> ControlGroupConfig:
    config = subprocess.run(
        [
            str(executable),
            "config",
            "--profile",
            str(profile),
            "--control-group",
            control_group,
            "--urdf-limits",
        ],
        check=True,
        capture_output=True,
    )
    return ControlGroupConfig.model_validate_json(config.stdout)


class ServerProcess:
    def __init__(
        self, arguments: list[str], executable: ServerCommand, database_path: Path
    ) -> None:
        # WHY: Never run a test server against the developer's own fleet.
        command = [executable] if isinstance(executable, Path) else executable
        self.command = command
        self.controller: subprocess.Popen[bytes] | None = None
        self.process = subprocess.Popen(
            [*command, "serve", *arguments],
            env=os.environ
            | {"RUA_DATABASE_URL": f"sqlite://{database_path.resolve()}"},
            start_new_session=os.name == "posix",
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.recent_errors: collections.deque[str] = collections.deque(maxlen=50)
        threading.Thread(target=self.relay_errors, daemon=True).start()

    def start_controller(self, work: Path, name: str = "main") -> None:
        connection = work / "controllers" / name / "controller.connection"
        wait_until(
            lambda: connection.exists() or self.process.poll() is not None,
            timeout=20,
            message=f"Missing {connection}",
        )
        assert self.process.poll() is None, "\n".join(self.recent_errors)
        self.controller = subprocess.Popen(
            [*self.command, "controller", "--connection-file", connection]
        )

    def controller_pid(self) -> int | None:
        if self.controller is not None and self.controller.poll() is None:
            with suppress(psutil.NoSuchProcess):
                for child in psutil.Process(self.controller.pid).children():
                    if "--managed-child" in child.cmdline():
                        return child.pid
        return None

    def relay_errors(self) -> None:
        assert self.process.stderr is not None
        for line in self.process.stderr:
            self.recent_errors.append(line.rstrip())
            sys.stderr.write(line)

    def http_server(self) -> str:
        announced: list[str] = []

        def announcement_seen() -> bool:
            announced[:] = [
                line.removeprefix(HTTP_ANNOUNCEMENT)
                for line in list(self.recent_errors)
                if line.startswith(HTTP_ANNOUNCEMENT)
            ]
            assert self.process.poll() is None, "\n".join(self.recent_errors)
            return bool(announced)

        wait_until(
            announcement_seen,
            timeout=30,
            interval=0.02,
            message="the server never announced its HTTP address",
        )
        return announced[0]

    def crash(self) -> None:
        if os.name == "posix":
            os.killpg(self.process.pid, signal.SIGKILL)
        else:
            self.process.kill()
        self.process.wait(timeout=STOP_SECONDS)

    def stop(self) -> None:
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(STOP_SECONDS)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        if self.controller is not None and self.controller.poll() is None:
            self.controller.terminate()
            self.controller.wait(timeout=STOP_SECONDS)


@dataclass(frozen=True)
class RunningServer:
    server: str
    robot: str

    def get(self, path: str) -> httpx2.Response:
        response = httpx2.get(f"{self.robot}{path}", timeout=10)
        response.raise_for_status()
        return response


def robot_url(server: str, *, headers: dict[str, str] | None = None) -> str:
    response = httpx2.get(f"{server}/v1/robots", headers=headers, timeout=10)
    response.raise_for_status()
    [robot] = response.json()
    return f"{server}/v1/robots/{robot['id']}"


def robot_history_database(recordings: Path) -> Path:
    return robot_recordings(recordings) / DATABASE_NAME


def wait_until_server_live(
    server: str, seconds: float = 30.0, *, headers: dict[str, str] | None = None
) -> None:
    robot = robot_url(server, headers=headers)

    def every_control_group_reported() -> bool:
        response = httpx2.get(f"{robot}/state", headers=headers, timeout=10)
        if response.status_code != 200:
            return False
        control_groups = RobotState.model_validate_json(response.content).control_groups
        return bool(control_groups) and all(
            control_group.sampled_unix_nano is not None
            for control_group in control_groups
        )

    wait_until(
        every_control_group_reported,
        timeout=seconds,
        interval=0.05,
        message="the server never reported the control group's joints",
    )


@contextmanager
def server_process(
    executable: ServerCommand,
    *extra_arguments: str,
    profile: Path | None = MUJOCO_PROFILE,
    mode: Literal["stand_in", "simulator", "hardware"] = "stand_in",
    control_groups: tuple[str, ...] = (CONTROL_GROUP,),
    http_address: str = "127.0.0.1:0",
    work_directory: Path | None = None,
    recordings_directory: Path | None = None,
    local_cameras_only: bool = True,
    database_path: Path | None = None,
) -> Generator[ServerProcess]:
    with tempfile.TemporaryDirectory(prefix="hebbian-test-") as scratch:
        work = work_directory if work_directory is not None else Path(scratch) / "work"
        database_path = database_path or Path(scratch) / "rua.sqlite3"
        configuration = []
        if profile is not None:
            path = Path(scratch) / "server.json"
            write_server_config(path, database_path, profile, mode, control_groups)
            configuration = ["--config", str(path)]
        server = ServerProcess(
            [
                *configuration,
                *(("--local-only-no-remote-cameras",) if local_cameras_only else ()),
                "--http-address",
                http_address,
                *(
                    ("--media-address", "127.0.0.1:0")
                    if "--media-address" not in extra_arguments
                    else ()
                ),
                "--work-directory",
                str(work),
                "--recordings-directory",
                str(
                    recordings_directory
                    if recordings_directory is not None
                    else Path(scratch) / "recordings"
                ),
                *extra_arguments,
            ],
            executable,
            database_path,
        )
        try:
            server.http_server()
            server.start_controller(work)
            yield server
        finally:
            server.stop()


@contextmanager
def running_server(
    executable: Path, *, enabled: bool = True, media_address: str | None = None
) -> Generator[RunningServer]:
    arguments = ("--media-address", media_address) if media_address is not None else ()
    with server_process(executable, *arguments) as server:
        server = server.http_server()
        wait_until_server_live(server)
        if enabled:

            async def enable() -> None:
                async with RuaClient(server) as client, client.session(record=False):
                    enabled_result = await client.control_group(CONTROL_GROUP).enable()
                    assert enabled_result.completed, enabled_result

            asyncio.run(enable())
        yield RunningServer(server, robot_url(server))
