import asyncio
import contextlib
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from uuid import uuid4

import httpx2
import psutil
import pytest

from hebbian_rua.client.contract.server_api import (
    ControlGroupMode,
    Job,
    JobJointsGoal,
    JobMove,
    JobStep,
)
from hebbian_rua.client.rua_client import RuaClient
from hebbian_rua.simulator import PlantConnection, PlantDisconnected, SimState
from tests.fixture_server import (
    CONTROL_GROUP,
    MUJOCO_PROFILE,
    REPOSITORY_ROOT,
    controller_pid,
    robot_url,
    server_process,
    wait_until_server_live,
    write_server_config,
)
from tests.fixture_wait import wait_for_value, wait_until, wait_until_async


async def enable_control_group(server: str, control_group: str) -> None:
    async with RuaClient(server) as client, client.session(record=False):
        assert (await client.control_group(control_group).enable()).completed


@pytest.mark.server
def test_server_termination_waits_for_clean_controller_exit(
    server_binary: Path,
) -> None:
    with server_process(server_binary) as running_server:
        server = running_server.http_server()
        wait_until_server_live(server)
        asyncio.run(enable_control_group(server, CONTROL_GROUP))
        running_server.process.terminate()
        assert running_server.process.wait(timeout=25) == 0
        wait_until(
            lambda: any(
                "Controller shut down cleanly" in line
                for line in list(running_server.recent_errors)
            ),
            timeout=2,
            message="server did not report a clean controller exit",
        )


@pytest.mark.server
def test_simulated_controller_exits_and_stops_tracing_when_server_is_killed(
    server_binary: Path, tmp_path: Path
) -> None:
    traces = tmp_path / "traces"

    def trace_sizes() -> dict[Path, int]:
        return {path: path.stat().st_size for path in traces.rglob("*trace.jsonl*")}

    def simulate_turntable(plant: PlantConnection) -> None:
        state = SimState(positions=[0.0], velocities=[0.0], efforts=[0.0])
        plant.send_hello(["rotation"], state)
        with contextlib.suppress(
            PlantDisconnected, BrokenPipeError, ConnectionResetError
        ):
            while True:
                plant.read_step()
                plant.send_state(state)

    with (
        tempfile.TemporaryDirectory(prefix="rua-sim-", dir="/tmp") as directory,
        server_process(
            server_binary,
            "--trace-directory",
            str(traces),
            "--simulator-reply-seconds",
            "30",
            profile=REPOSITORY_ROOT / "examples/rotary_joint/turntable.toml",
            control_groups=("turntable",),
            mode="simulator",
            work_directory=Path(directory),
        ) as running_server,
        PlantConnection.connect(Path(directory), "turntable") as plant,
        ThreadPoolExecutor(max_workers=1) as simulator,
    ):
        server = running_server.process
        controller = psutil.Process(wait_for_value(lambda: controller_pid(server.pid)))

        def controller_exited() -> bool:
            # WHY: An orphan may remain a zombie until the container reaps it.
            try:
                return controller.status() == psutil.STATUS_ZOMBIE
            except psutil.NoSuchProcess:
                return True

        simulation = simulator.submit(simulate_turntable, plant)
        try:
            address = running_server.http_server()
            wait_until_server_live(address)
            asyncio.run(enable_control_group(address, "turntable"))
            initial_bytes = wait_for_value(
                lambda: sum(trace_sizes().values()) or None, message="no trace records"
            )
            wait_until(
                lambda: sum(trace_sizes().values()) > initial_bytes,
                message="controller trace did not grow",
            )
            assert not simulation.done()
            # WHY: ServerProcess.crash() kills the entire process group.
            server.kill()
            wait_until(
                controller_exited, timeout=5, message="controller survived server loss"
            )
            assert server.wait(timeout=5) == -signal.SIGKILL
            simulation.result(timeout=1)
            final_sizes = trace_sizes()
            assert sum(final_sizes.values()) > initial_bytes
            # WHY: A running 50 Hz turntable flushes its trace every 25 cycles.
            time.sleep(1)
            assert trace_sizes() == final_sizes
        finally:
            if not controller_exited():
                with contextlib.suppress(psutil.NoSuchProcess):
                    controller.kill()


@pytest.mark.server
def test_draining_server_rejects_new_work_and_keeps_program_outcomes(
    server_binary: Path,
) -> None:
    with server_process(server_binary) as running_server:
        server = running_server.http_server()
        wait_until_server_live(server)
        child = wait_for_value(lambda: controller_pid(running_server.process.pid))
        with httpx2.Client(base_url=robot_url(server), timeout=3) as client:
            request = {
                "request_id": str(uuid4()),
                "server_instance_id": client.get("/instance").json()["id"],
                "program": {"kind": "compiled", "compilation_id": str(uuid4())},
                "purpose": "Check shutdown admission",
            }
            connected = client.post(
                "/session/connect", json={"client": "Shutdown check", "record": False}
            )
            assert connected.status_code == 200, connected.text
            client.headers["x-rua-connection"] = connected.json()["connection_id"]
            original = client.post("/job-runs", json=request)
            assert original.status_code == 404, original.text

            def server_is_draining() -> bool:
                response = client.post("/jobs/compile", json={})
                if response.status_code != 503:
                    return False
                assert response.headers.get("connection") == "close"
                return True

            os.kill(child, signal.SIGSTOP)
            try:
                running_server.process.terminate()
                wait_until(
                    server_is_draining,
                    timeout=3,
                    message="server kept accepting compilation requests during shutdown",
                )
                new_request = {**request, "request_id": str(uuid4())}
                new_submission = client.post("/job-runs", json=new_request)
                assert new_submission.status_code == 503, new_submission.text
                replayed = client.post("/job-runs", json=request)
                assert (replayed.status_code, replayed.text) == (404, original.text)
                assert httpx2.get(f"{server}/health", timeout=3).status_code == 200
            finally:
                os.kill(child, signal.SIGCONT)
        assert running_server.process.wait(timeout=10) == 0


@pytest.mark.server
def test_second_server_cannot_overwrite_an_active_work_directory(
    tmp_path: Path,
    server_binary: Path,
) -> None:
    # WHY: Unix socket paths have a short length limit.
    with tempfile.TemporaryDirectory(prefix="rua-work-", dir="/tmp") as directory:
        work_directory = Path(directory)
        with server_process(
            server_binary, work_directory=work_directory
        ) as first_server:
            server = first_server.http_server()
            wait_until_server_live(server)
            config_path = (
                work_directory / "controllers" / "main" / f"{CONTROL_GROUP}.json"
            )
            original_config = config_path.read_bytes()
            second = subprocess.run(
                [
                    str(server_binary),
                    "serve",
                    "--local-only-no-remote-cameras",
                    "--config",
                    str(tmp_path / "server.json"),
                    "--configuration-directory",
                    str(
                        write_server_config(
                            tmp_path / "server.json", MUJOCO_PROFILE, "stand_in"
                        )
                    ),
                    "--http-address",
                    server.removeprefix("http://"),
                    "--media-address",
                    "127.0.0.1:0",
                    "--work-directory",
                    str(work_directory),
                    "--trace-directory",
                    str(tmp_path / "second-traces"),
                ],
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            assert config_path.read_bytes() == original_config
            assert second.returncode != 0
            assert "Cannot lock work directory" in second.stderr

        with server_process(server_binary, work_directory=work_directory) as restarted:
            wait_until_server_live(restarted.http_server())


@pytest.mark.server
@pytest.mark.skipif(sys.platform != "linux", reason="requires /proc/self/exe")
def test_server_reconnects_disabled_using_its_running_binary(
    tmp_path: Path, server_binary: Path
) -> None:
    installed_binary = tmp_path / "server-before-upgrade"
    shutil.copy2(server_binary, installed_binary)
    with server_process(installed_binary) as running_server:
        server = running_server.http_server()
        wait_until_server_live(server)
        installed_binary.unlink()
        process_id = wait_for_value(lambda: controller_pid(running_server.process.pid))
        command_line = psutil.Process(process_id).cmdline()
        control_group_argument = next(
            argument for argument in command_line if argument.startswith("arm=")
        )
        configuration_path = Path(control_group_argument.split("=", 1)[1])
        configuration = configuration_path.read_bytes()
        robot = robot_url(server)

        async def exercise() -> None:
            async with RuaClient(server) as client, client.session(record=False):
                assert (await client.control_group(CONTROL_GROUP).enable()).completed
                target = list(
                    (await client.control_group(CONTROL_GROUP).state()).measured_joints
                )
                target[0] += 0.3
                execution = await client.start_job_execution(
                    Job(
                        steps=[
                            JobStep(
                                control_groups={
                                    CONTROL_GROUP: JobMove(
                                        goal=JobJointsGoal(joints=target),
                                        max_joint_speed=0.05,
                                    )
                                }
                            )
                        ]
                    ),
                    purpose="Verify that controller interruption stops an active job",
                )
                await client.wait_for_state(
                    lambda state: (
                        state.control_groups[0].mode is ControlGroupMode.moving
                    )
                )
                os.kill(process_id, signal.SIGKILL)
                assert running_server.process.poll() is None
                assert httpx2.get(f"{server}/health").status_code == 200
                run = await asyncio.wait_for(execution.wait(), timeout=10)
                assert run.phase.state == "stopped", run

                async def unavailable() -> bool:
                    return (
                        httpx2.get(f"{robot}/controller").json()["phase"]
                        == "unavailable"
                    )

                await wait_until_async(unavailable, timeout=10)
                assert (
                    httpx2.post(
                        f"{robot}/controller/reconnect",
                        json={"supported": False},
                    ).status_code
                    == 400
                )
                configuration_path.unlink()
                try:
                    assert (
                        httpx2.post(
                            f"{robot}/controller/reconnect",
                            json={"supported": True},
                        ).status_code
                        == 200
                    )

                    async def startup_failed() -> bool:
                        status = httpx2.get(f"{robot}/controller").json()
                        return (
                            status["phase"] == "unavailable"
                            and "startup" in status["reason"]
                        )

                    await wait_until_async(startup_failed, timeout=15)
                    assert running_server.process.poll() is None
                finally:
                    configuration_path.write_bytes(configuration)
                assert (
                    httpx2.post(
                        f"{robot}/controller/reconnect",
                        json={"supported": True},
                    ).status_code
                    == 200
                )

                async def online() -> bool:
                    return httpx2.get(f"{robot}/controller").json()["phase"] == "online"

                await wait_until_async(online, timeout=15)

                async def disabled() -> bool:
                    return (
                        await client.control_group(CONTROL_GROUP).state()
                    ).mode == ControlGroupMode.disabled

                await wait_until_async(disabled, timeout=10)
                await asyncio.sleep(0.2)
                assert (
                    await client.control_group(CONTROL_GROUP).state()
                ).mode == ControlGroupMode.disabled

            async with RuaClient(server) as operator, operator.session(record=False):
                assert (await operator.control_group(CONTROL_GROUP).enable()).completed

        asyncio.run(asyncio.wait_for(exercise(), timeout=45))


@pytest.mark.server
def test_short_delay_recovers_but_a_stalled_controller_is_stopped(
    server_binary: Path,
) -> None:
    with server_process(server_binary) as running_server:
        server = running_server.http_server()
        wait_until_server_live(server)
        process_id = wait_for_value(lambda: controller_pid(running_server.process.pid))

        with httpx2.Client(base_url=robot_url(server)) as client:
            try:
                os.kill(process_id, signal.SIGSTOP)
                time.sleep(0.1)
                resumed_at = time.time_ns()
                os.kill(process_id, signal.SIGCONT)

                def fresh_state() -> bool:
                    control_group = client.get("/state").json()["control_groups"][0]
                    sampled_at = control_group["sampled_unix_nano"]
                    return sampled_at is not None and int(sampled_at) > resumed_at

                wait_until(fresh_state, timeout=5)
                assert controller_pid(running_server.process.pid) == process_id
                assert client.get("/controller").json()["phase"] == "online"

                os.kill(process_id, signal.SIGSTOP)

                def controller_stopped() -> bool:
                    status = client.get("/controller").json()
                    return (
                        status["phase"] == "unavailable"
                        and status["guard_released"]
                        and controller_pid(running_server.process.pid) is None
                    )

                wait_until(controller_stopped, timeout=10)
                assert running_server.process.poll() is None
                assert httpx2.get(f"{server}/health", timeout=3).status_code == 200
            finally:
                with contextlib.suppress(ProcessLookupError):
                    os.kill(process_id, signal.SIGCONT)
