import asyncio
import json
import os
import signal
import subprocess
import sys
import tempfile
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from pathlib import Path
from uuid import uuid4

import pytest

from hebbian_rua import RuaClient
from hebbian_rua.client.contract.server_api import (
    ControlGroupMode,
    ControlGroupState,
    EffortUnit,
    PosePreviewCandidate,
    PreviewPose,
    RejectionReason,
    RobotReadiness,
)
from tests.fixture_server import (
    REPOSITORY_ROOT,
    ServerProcess,
    seed_controller,
    wait_until_server_live,
)
from tests.fixture_wait import wait_until_async

EXAMPLE_SOURCE = REPOSITORY_ROOT / "examples/external_observation/src"
DRIVER = [sys.executable, "-m", "rua_head_example"]


@asynccontextmanager
async def external_driver(
    directory: Path,
) -> AsyncGenerator[asyncio.subprocess.Process]:
    process = await asyncio.create_subprocess_exec(
        *DRIVER, "serve", str(directory), cwd=EXAMPLE_SOURCE
    )
    try:

        async def ready() -> bool:
            assert process.returncode is None
            return (directory / "head.sock").is_socket()

        await wait_until_async(ready, timeout=15)
        yield process
    finally:
        if process.returncode is None:
            process.send_signal(signal.SIGINT)
            await asyncio.wait_for(process.wait(), timeout=5)


async def verify_observations(
    server: ServerProcess,
    directory: Path,
    driver: asyncio.subprocess.Process,
) -> None:
    origin = server.http_server()
    wait_until_server_live(origin)
    controller = server.controller_pid()
    assert controller is not None
    async with RuaClient(origin) as client, client.session(record=False) as session:
        group = client.control_group("bench")
        # WHY: Both virtual joints rotate about the head's center. The same
        # position-only preview exposes which measured angles seeded the solver.
        candidate = PosePreviewCandidate(
            id=str(uuid4()), pose=PreviewPose(position=[0.0, 0.0, 0.125])
        )

        async def verify_preview(expected_joints: list[float]) -> None:
            [result] = (await group.preview_poses([candidate])).results
            assert result.answer.status == "projected"
            outcome = result.answer.projection.outcome
            assert outcome.kind == "projected"
            assert outcome.pose.joints == pytest.approx(expected_joints)

        async def same_session() -> None:
            current = await client.get_session()
            assert current is not None
            assert current.id == session.id
            assert current.phase.state == "active"

        async def lost_feedback() -> bool:
            [robot] = await client.list_robots()
            [observed] = robot.control_groups
            return not observed.feedback_fresh

        async def restored() -> bool:
            [robot] = await client.list_robots()
            [observed] = robot.control_groups
            return (
                observed.feedback_fresh
                and observed.mode == ControlGroupMode.reconnected
                and robot.readiness == RobotReadiness.ready
            )

        # WHY: Inventory and the SDK state stream update independently.
        async def live_measurement() -> ControlGroupState:
            state = await client.wait_for_state(
                lambda state: state.control_groups[0].sampled_unix_nano is not None
            )
            [measurement] = state.control_groups
            assert measurement.source_frame_id is None
            return measurement

        async def wait_for_outage() -> ControlGroupState:
            await wait_until_async(lost_feedback)
            state = await client.wait_for_state(
                lambda state: (
                    state.control_groups[0].mode == ControlGroupMode.disconnected
                )
            )
            [disconnected] = state.control_groups
            assert disconnected.sampled_unix_nano is None
            assert disconnected.tool is None
            return disconnected

        async def wait_for_reconnection() -> ControlGroupState:
            await wait_until_async(restored)
            measurement = await live_measurement()
            assert measurement.mode == ControlGroupMode.reconnected
            return measurement

        description = (await client.describe_robot()).control_groups["bench"]
        assert description.profile == "two-axis-head"
        assert description.joint_names == ["pan", "tilt"]
        assert description.effort_unit == EffortUnit.newton_metres
        assert not description.supports_joint_moves
        assert not description.supports_pose_moves
        assert description.gripper_access is None
        [robot] = await client.list_robots()
        assert robot.readiness == RobotReadiness.ready
        [observed] = robot.control_groups
        assert observed.feedback_fresh
        assert observed.capabilities == description
        initial = await live_measurement()
        assert initial.measured_joints == [0.125, -0.25]
        assert initial.effort_unit == description.effort_unit
        assert initial.tool is not None
        await verify_preview([0.125, -0.25])
        refused = await group.enable()
        assert not refused.completed
        assert refused.detail is not None
        assert "observation-only" in refused.detail

        # WHY: A driver that is still running can stop producing feedback.
        driver.send_signal(signal.SIGSTOP)
        try:
            disconnected = await wait_for_outage()
            assert disconnected.effort_unit == initial.effort_unit
            [offline] = await client.list_robots()
            assert offline.readiness == RobotReadiness.offline
            assert server.controller_pid() == controller
            await same_session()
            [stale] = (await group.preview_poses([candidate])).results
            assert stale.answer.status == "refused"
            assert stale.answer.reason == RejectionReason.control_group_busy
            assert "No fresh feedback" in stale.answer.detail
            (directory / "angles.json").write_text("[-0.5, 0.25]")
        finally:
            driver.send_signal(signal.SIGCONT)
        measured = await wait_for_reconnection()
        assert measured.tool is not None
        assert measured.measured_joints == [-0.5, 0.25]
        assert measured.commanded_joints is None
        await verify_preview([-0.5, 0.25])

        driver.terminate()
        assert await asyncio.wait_for(driver.wait(), timeout=5) == 0
        assert not (directory / "head.sock").exists()
        await wait_for_outage()
        assert server.controller_pid() == controller
        await same_session()
        (directory / "angles.json").write_text("[0.25, -0.125]")
        async with external_driver(directory) as replacement:
            replacement_measurement = await wait_for_reconnection()
            assert replacement_measurement.measured_joints == [0.25, -0.125]
            await same_session()
            assert server.controller_pid() == controller
            os.kill(controller, signal.SIGKILL)
            await wait_until_async(lost_feedback)
            assert replacement.returncode is None
            assert server.process.poll() is None
            await same_session()


def test_external_feedback_is_read_only_and_worker_loss_preserves_the_session(
    server_binary: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def run(directory: Path) -> None:
        async with external_driver(directory) as driver:
            database_path = directory / "rua.sqlite3"
            seed_controller(
                database_path,
                json.loads(
                    (directory / "configuration/controllers/main.json").read_text()
                ),
            )
            server = ServerProcess(
                [
                    "--work-directory",
                    str(directory / "work"),
                    "--config",
                    str(directory / "server.json"),
                    "--profile-directory",
                    str(directory),
                    "--local-only-no-remote-cameras",
                    "--http-address",
                    "127.0.0.1:0",
                    "--media-address",
                    "127.0.0.1:0",
                    "--trace-directory",
                    str(directory / "traces"),
                    "--recordings-directory",
                    str(directory / "recordings"),
                ],
                executable=server_binary,
                database_path=database_path,
            )
            try:
                server.start_controller(directory / "work")
                await verify_observations(server, directory, driver)
            finally:
                server.stop()

    # CONSTRAINT: Keep Unix socket names short even when pytest uses a deep temporary root.
    with tempfile.TemporaryDirectory(
        prefix="rua-observation-", dir="/tmp"
    ) as temporary:
        directory = Path(temporary) / "bench"
        subprocess.run([*DRIVER, "init", directory], cwd=EXAMPLE_SOURCE, check=True)
        monkeypatch.setenv("RUA_OBSERVATION_SOCKET_HEAD", str(directory / "head.sock"))
        asyncio.run(asyncio.wait_for(run(directory), timeout=60))
