import asyncio
import json
import math
from collections.abc import Generator
from pathlib import Path

import pytest
from pydantic import ValidationError

from hebbian_rua.client.contract.server_api import (
    CompiledJob,
    Job,
    JobBinaryGoal,
    JobCompiled,
    JobGripper,
    JobJointsGoal,
    JobMove,
    JobRunCompleted,
    JobStep,
    PosePreviewCandidate,
    PreviewPose,
    RecordedGripper,
    RecordedMove,
)
from hebbian_rua.client.llm.robot_tools import RobotTools
from hebbian_rua.client.llm.tool_catalog import (
    NamedControlGroupJob,
    RobotToolConfiguration,
)
from hebbian_rua.client.llm.types import RobotToolCall
from hebbian_rua.client.rua_client import RuaClient
from tests.fixture_server import (
    CONTROL_GROUP,
    RunningServer,
    running_server,
    seed_controller,
    server_process,
    wait_until_server_live,
)


def test_binary_commands_require_an_explicit_boolean() -> None:
    assert JobBinaryGoal(binary=False).binary is False
    for value in (1, "on"):
        with pytest.raises(ValidationError, match="binary"):
            JobBinaryGoal.model_validate({"binary": value})


@pytest.fixture(scope="module")
def server(server_binary: Path) -> Generator[RunningServer]:
    with running_server(server_binary) as running:
        yield running


@pytest.mark.server
def test_model_can_return_to_the_enable_time_pose(server: RunningServer) -> None:
    async def exercise() -> None:
        async with RuaClient(server.server) as client, client.session(record=False):
            enabled = await client.control_group(CONTROL_GROUP).state()
            original = enabled.rest_pose
            assert original is not None
            displaced = list(original)
            displaced[0] += 0.15
            moved = await client.control_group(CONTROL_GROUP).run_job(
                [JobMove(goal=JobJointsGoal(joints=displaced))],
                purpose="Displace the control group for rehome",
            )
            assert isinstance(moved.phase, JobRunCompleted)
            tools = RobotTools(
                client,
                CONTROL_GROUP,
                configuration=RobotToolConfiguration(tools=("rehome",)),
            )
            revision = (await client.control_group(CONTROL_GROUP).state()).revision
            outcome = await tools.execute_one(
                RobotToolCall("rehome", "rehome", {}), expected_revision=revision
            )
            assert not outcome.is_error, outcome.text
            assert isinstance(outcome.data, dict)
            assert outcome.data["label"] == "rehome"
            assert outcome.data["phase"]["achieved"]["joints"] == pytest.approx(
                original, abs=0.02
            )

    asyncio.run(asyncio.wait_for(exercise(), timeout=30))


@pytest.mark.server
def test_job_execution_round_trips_python_models(
    server: RunningServer,
) -> None:
    async def exercise() -> None:
        async with RuaClient(server.server) as client, client.session(record=False):
            joints = list(
                (await client.control_group(CONTROL_GROUP).state()).measured_joints
            )
            request = Job(
                steps=[
                    JobStep(
                        control_groups={
                            CONTROL_GROUP: JobMove(goal=JobJointsGoal(joints=joints))
                        }
                    )
                ],
            )
            compiled = await client.compile_job(request)
            assert isinstance(compiled, JobCompiled)
            unversioned = compiled.artifact.model_dump(
                mode="json", exclude={"schema_version"}
            )
            with pytest.raises(ValidationError, match="schema_version"):
                CompiledJob.model_validate(unversioned)
            imported = await client.import_compiled_job(compiled.artifact)
            assert isinstance(imported, JobCompiled)
            execution = await client.start_compiled_job_execution(
                imported.artifact.compilation_id,
                purpose="Verify Python job execution",
            )
            result = await execution.wait()
            assert result.compilation_id == imported.artifact.compilation_id
            assert result.requested_steps == request.steps
            assert result.phase.state == "completed"

    asyncio.run(asyncio.wait_for(exercise(), timeout=30))


@pytest.mark.server
def test_unresponsive_optional_camera_does_not_stall_observation(
    server_binary: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # WHY: The fixture serves media itself, including when a real media binary is installed.
    monkeypatch.setenv("HEBBIAN_MEDIA", str(tmp_path / "external-camera-fixture"))

    async def exercise() -> None:
        requested = asyncio.Event()

        async def stalled_camera(
            reader: asyncio.StreamReader, writer: asyncio.StreamWriter
        ) -> None:
            requested.set()
            try:
                await reader.read()
            finally:
                writer.close()
                await writer.wait_closed()

        camera = await asyncio.start_server(stalled_camera, "127.0.0.1", 0)
        async with camera:
            port = camera.sockets[0].getsockname()[1]
            with running_server(
                server_binary, enabled=False, media_address=f"127.0.0.1:{port}"
            ) as server:
                async with (
                    RuaClient(server.server) as client,
                    client.session(record=False),
                ):
                    assert (
                        await client.control_group(CONTROL_GROUP).enable()
                    ).completed
                    robot = RobotTools(client, CONTROL_GROUP, cameras=["front"])
                    observation = await asyncio.wait_for(robot.observe(), timeout=3)
                    assert requested.is_set()
                    assert "Control group state:" in observation.text
                    assert "Optional cameras unavailable: front" in observation.text

    asyncio.run(asyncio.wait_for(exercise(), timeout=10))


@pytest.mark.server
def test_gripper_uses_shared_arm_speed_for_direct_and_combined_commands(
    server: RunningServer,
) -> None:
    async def exercise() -> None:
        async with RuaClient(server.server) as client, client.session(record=False):
            control_group = client.control_group(CONTROL_GROUP)
            direct = await control_group.run_job(
                [JobGripper(gripper_opening=0.005, max_joint_speed=0.04)],
                purpose="Verify the standalone gripper step",
            )
            assert isinstance(direct.phase, JobRunCompleted)
            record = direct.steps[0][0].record
            assert record.command.kind == "gripper"
            assert record.command.joint_speed == pytest.approx(0.04)
            joints = (await client.control_group(CONTROL_GROUP).state()).measured_joints
            combined = await control_group.run_job(
                [
                    JobMove(
                        goal=JobJointsGoal(joints=joints),
                        gripper_opening=0.0,
                        max_joint_speed=0.02,
                    )
                ],
                purpose="Verify job execution",
            )
            assert combined.phase.state == "completed"
            assert len(combined.steps[0]) == 2
            assert {record.record.command.kind for record in combined.steps[0]} == {
                "move",
                "gripper",
            }
            for entry in combined.steps[0]:
                command = entry.record.command
                assert isinstance(command, (RecordedMove, RecordedGripper))
                assert command.joint_speed == pytest.approx(0.02)

    asyncio.run(asyncio.wait_for(exercise(), timeout=30))


@pytest.mark.server
def test_preview_preserves_the_python_candidates_id(server: RunningServer) -> None:
    async def exercise() -> None:
        async with RuaClient(server.server) as client, client.session(record=False):
            control_group = client.control_group(CONTROL_GROUP)
            pose = (await control_group.state()).tool
            assert pose is not None
            candidate_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
            previews = await control_group.preview_poses(
                [
                    PosePreviewCandidate(
                        id=candidate_id,
                        pose=PreviewPose(position=pose.position),
                    )
                ]
            )
            assert previews.results[0].id == candidate_id

    asyncio.run(asyncio.wait_for(exercise(), timeout=30))


@pytest.mark.server
def test_mobile_step_turns_then_drives_with_mounted_arms(
    server_binary: Path, tmp_path: Path
) -> None:
    example = Path(__file__).resolve().parents[1] / "examples/mobile_manipulator"

    async def exercise(url: str) -> None:
        async with RuaClient(url) as client, client.session(record=False):
            groups = (await client.describe_robot()).control_groups
            for name in groups:
                assert (await client.control_group(name).enable()).completed
            tools = RobotTools(
                client,
                "base",
                configuration=RobotToolConfiguration(
                    job_scope=NamedControlGroupJob.from_capabilities(groups)
                ),
            )
            job = json.loads((example / "move.json").read_text())
            result = await tools.execute_one(
                RobotToolCall(
                    "drive",
                    "run_job",
                    {"purpose": "Turn and drive with the grippers open", **job},
                )
            )
            assert not result.is_error, result.text
            left = await client.control_group("left").state()
            right = await client.control_group("right").state()
            assert left.measured_joints[0] == pytest.approx(math.radians(5), abs=0.01)
            assert left.gripper_opening == pytest.approx(0.5, abs=0.03)
            assert right.gripper_opening == pytest.approx(0.7, abs=0.03)
            assert left.odometry_base_pose is not None
            assert left.odometry_base_pose.position_meters == pytest.approx(
                [-0.4, 0.1, 0.14], abs=0.01
            )
            base = client.control_group("base")
            assert (await base.disable()).completed
            pose = (await base.state()).measured_planar_pose
            assert pose is not None
            assert pose.position_meters == pytest.approx([0.1, 0.1, 0], abs=0.01)

    database_path = tmp_path / "rua.sqlite3"
    seed_controller(
        database_path,
        json.loads((example / "configuration/controllers/main.json").read_text()),
    )
    with server_process(
        server_binary,
        "--config",
        str(example / "server.json"),
        database_path=database_path,
        profile=None,
    ) as server:
        url = server.http_server()
        wait_until_server_live(url)
        asyncio.run(asyncio.wait_for(exercise(url), timeout=30))
