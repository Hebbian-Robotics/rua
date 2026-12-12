import asyncio
import math
from collections.abc import Generator
from pathlib import Path

import pytest
from pydantic import ValidationError

from hebbian_rua.client.contract.server_api import (
    CompiledJob,
    Job,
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
from hebbian_rua.client.llm.tool_catalog import RobotToolConfiguration
from hebbian_rua.client.llm.types import RobotToolCall
from hebbian_rua.client.rua_client import RuaClient
from tests.fixture_server import (
    ARM,
    RunningServer,
    running_server,
)


@pytest.fixture(scope="module")
def server(server_binary: Path) -> Generator[RunningServer]:
    with running_server(server_binary) as running:
        yield running


@pytest.mark.server
def test_model_can_return_to_the_enable_time_pose(server: RunningServer) -> None:
    async def exercise() -> None:
        async with RuaClient(server.server) as client:
            enabled = await client.arm(ARM).state()
            original = enabled.rest_pose
            assert original is not None
            displaced = list(original)
            displaced[0] += 0.15
            moved = await client.arm(ARM).run_job(
                [JobMove(goal=JobJointsGoal(joints=displaced))],
                purpose="Displace the arm for rehome",
            )
            assert isinstance(moved.phase, JobRunCompleted)
            tools = RobotTools(
                client,
                ARM,
                configuration=RobotToolConfiguration(tools=("rehome",)),
            )
            revision = (await client.arm(ARM).state()).revision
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
        async with RuaClient(server.server) as client:
            joints = list((await client.arm(ARM).state()).measured_joints)
            request = Job(
                steps=[JobStep(arms={ARM: JobMove(goal=JobJointsGoal(joints=joints))})],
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
                ):
                    assert (await client.arm(ARM).enable()).completed
                    robot = RobotTools(client, ARM, optional_cameras=["front"])
                    observation = await asyncio.wait_for(robot.observe(), timeout=3)
                    assert requested.is_set()
                    assert "Arm state:" in observation.text
                    assert "Optional cameras unavailable: front" in observation.text

    asyncio.run(asyncio.wait_for(exercise(), timeout=10))


@pytest.mark.server
def test_gripper_uses_shared_arm_speed_for_direct_and_combined_commands(
    server: RunningServer,
) -> None:
    async def exercise() -> None:
        async with RuaClient(server.server) as client:
            arm = client.arm(ARM)
            direct = await arm.run_job(
                [JobGripper(gripper_opening=0.005, max_joint_speed=0.04)],
                purpose="Verify the standalone gripper step",
            )
            assert isinstance(direct.phase, JobRunCompleted)
            record = direct.steps[0][0].record
            assert record.command.kind == "gripper"
            assert record.command.joint_speed == pytest.approx(0.04)
            joints = (await client.arm(ARM).state()).measured_joints
            combined = await arm.run_job(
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
        async with RuaClient(server.server) as client:
            arm = client.arm(ARM)
            pose = (await arm.state()).tool
            assert pose is not None
            candidate_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
            previews = await arm.preview_poses(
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
def test_python_gripper_tool_exposes_server_and_model_speed(
    server: RunningServer,
) -> None:
    async def exercise() -> None:
        async with (
            RuaClient(server.server) as client,
        ):
            tools = RobotTools(
                client,
                ARM,
                configuration=RobotToolConfiguration(tools=("set_arm_gripper",)),
            )
            result = await tools.execute_one(
                RobotToolCall(
                    "gripper",
                    "set_arm_gripper",
                    {
                        "arm": ARM,
                        "opening": 0.5,
                        "max_joint_speed_degrees_per_second": math.degrees(999),
                    },
                )
            )
            assert not result.is_error, result.text
            assert isinstance(result.data, dict)
            profile_speed = (await client.state()).max_joint_speed
            assert result.data["command"]["joint_speed"] == pytest.approx(profile_speed)
            assert isinstance(result.model_data, dict)
            assert result.model_data["joint_speed_degrees_per_second"] == pytest.approx(
                round(math.degrees(profile_speed), 1)
            )

    asyncio.run(asyncio.wait_for(exercise(), timeout=30))
