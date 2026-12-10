import asyncio
import math
from pathlib import Path

import pytest

from hebbian_rua.client.contract.server_api import (
    CommandRefused,
    Job,
    JobCompiled,
    JobContinuation,
    JobJointsGoal,
    JobMove,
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
    running_server,
)


async def arm_interlocks(client: RuaClient) -> set[str]:
    return {interlock.kind for interlock in (await client.arm(ARM).state()).interlocks}


@pytest.mark.server
def test_model_can_return_to_the_enable_time_pose(server_binary: Path) -> None:
    with running_server(server_binary) as server:

        async def exercise() -> None:
            async with RuaClient(server.server) as client:
                enabled = await client.arm(ARM).state()
                original = enabled.rest_pose
                assert original is not None
                assert enabled.gripper_opening is not None
                displaced = list(original)
                displaced[0] += 0.15
                assert (await client.arm(ARM).move_to_joints(displaced)).completed
                assert (await client.arm(ARM).set_gripper(1.0)).completed
                opened = (await client.arm(ARM).state()).gripper_opening
                assert opened == pytest.approx(1.0, abs=0.02)
                assert opened != pytest.approx(enabled.gripper_opening, abs=0.02)
                tools = RobotTools(
                    client,
                    ARM,
                    configuration=RobotToolConfiguration(
                        tools=(
                            "run_job",
                            "preview_pose",
                            "move_arms",
                            "set_arm_gripper",
                            "rehome",
                            "stop",
                            "observe_robot",
                        )
                    ),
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
                rehomed = await client.arm(ARM).state()
                assert rehomed.gripper_opening == pytest.approx(
                    enabled.gripper_opening, abs=0.02
                )
                assert rehomed.measured_joints == pytest.approx(original, abs=0.02)

        asyncio.run(asyncio.wait_for(exercise(), timeout=30))


@pytest.mark.server
def test_job_results_remain_available_after_a_new_job(
    server_binary: Path,
) -> None:
    with running_server(server_binary) as server:

        async def exercise() -> None:
            async with RuaClient(server.server) as client:
                joints = list((await client.arm(ARM).state()).measured_joints)
                request = Job(
                    steps=[
                        JobStep(arms={ARM: JobMove(goal=JobJointsGoal(joints=joints))})
                    ],
                )
                first = await client.start_job_execution(
                    request, purpose="Verify job execution"
                )
                assert (await first.wait()).phase.state == "completed"
                second = await client.arm(ARM).run_job(
                    [step.arms[ARM] for step in request.steps],
                    purpose="Verify job execution",
                )
                assert second.phase.state == "completed", second.phase
                compiled = await client.compile_job(request)
                assert isinstance(compiled, JobCompiled)
                imported = await client.import_compiled_job(compiled.artifact)
                assert isinstance(imported, JobCompiled)
                explicit_execution = await client.start_compiled_job_execution(
                    imported.artifact.compilation_id,
                    purpose="Verify job execution",
                )
                explicit = await explicit_execution.wait()
                assert explicit.compilation_id == imported.artifact.compilation_id
                assert explicit.phase.state == "completed"
                revised = await client.compile_job(
                    request.model_copy(update={"steps": request.steps * 2})
                )
                assert isinstance(revised, JobCompiled)
                continued_execution = await client.start_compiled_job_execution(
                    revised.artifact.compilation_id,
                    continuation=JobContinuation(
                        prior_job_run_id=explicit_execution.id, next_step=1
                    ),
                    purpose="Verify job execution",
                )
                continued = await continued_execution.wait()
                assert continued.phase.state == "completed"
                assert len(continued.steps) == 1
                assert continued.continuation is not None
                assert continued.continuation.prior_job_run_id == explicit_execution.id
                retained = await first.status()
                assert retained.phase.state == "completed"
                assert retained.requested_steps == request.steps
                assert (await first.wait()).id == first.id

        asyncio.run(asyncio.wait_for(exercise(), timeout=30))


@pytest.mark.server
def test_canceled_sequence_releases_the_arm_for_the_next_sequence(
    server_binary: Path,
) -> None:
    with running_server(server_binary) as server:

        async def exercise() -> None:
            async with RuaClient(server.server) as client:
                initial_joints = list((await client.arm(ARM).state()).measured_joints)
                target_joints = initial_joints.copy()
                target_joints[0] += 0.5

                def sequence(joints: list[float]) -> Job:
                    return Job(
                        steps=[
                            JobStep(
                                arms={
                                    ARM: JobMove(
                                        goal=JobJointsGoal(
                                            joints=joints, max_joint_speed=0.1
                                        )
                                    )
                                }
                            )
                        ]
                    )

                execution = await client.start_job_execution(
                    sequence(target_joints), purpose="Verify job execution"
                )
                await execution.cancel()
                canceled = await execution.wait()
                assert canceled.phase.state == "stopped"
                assert canceled.phase.failure.stage == "cancellation"

                next_execution = await client.start_job_execution(
                    sequence(initial_joints), purpose="Verify job execution"
                )
                next_result = await next_execution.wait()
                assert next_result.phase.state == "completed", next_result.phase

        asyncio.run(asyncio.wait_for(exercise(), timeout=15))


@pytest.mark.server
def test_another_client_can_cancel_an_accepted_job(server_binary: Path) -> None:
    with running_server(server_binary) as server:

        async def exercise() -> None:
            async with (
                RuaClient(server.server) as client,
                RuaClient(server.server) as operator,
            ):
                joints = list((await client.arm(ARM).state()).measured_joints)
                joints[0] += 0.5
                request = Job(
                    steps=[
                        JobStep(
                            arms={
                                ARM: JobMove(
                                    goal=JobJointsGoal(
                                        joints=joints, max_joint_speed=0.1
                                    )
                                )
                            }
                        ),
                        JobStep(arms={ARM: JobMove(goal=JobJointsGoal(joints=joints))}),
                    ],
                )
                execution = await client.start_job_execution(
                    request, purpose="Verify job execution"
                )
                job_run_id = execution.id
                await operator.cancel_job_run(job_run_id)
                result = await client.wait_for_job_run(job_run_id)
                assert result.phase.state == "stopped"
                assert len(result.steps) < 2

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
    server_binary: Path,
) -> None:
    with running_server(server_binary) as server:

        async def exercise() -> None:
            async with RuaClient(server.server) as client:
                arm = client.arm(ARM)
                direct = await arm.set_gripper(0.005, max_joint_speed=0.04)
                assert direct.completed
                assert not isinstance(direct.record, CommandRefused)
                assert direct.record.command.kind == "gripper"
                assert direct.record.command.joint_speed == pytest.approx(0.04)
                joints = (await client.arm(ARM).state()).measured_joints
                combined = await arm.run_job(
                    [
                        JobMove(
                            goal=JobJointsGoal(joints=joints, max_joint_speed=0.03),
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
def test_preview_preserves_the_python_candidates_id(server_binary: Path) -> None:
    with running_server(server_binary) as server:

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
    server_binary: Path,
) -> None:
    with running_server(server_binary) as server:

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
                assert result.data["command"]["joint_speed"] == pytest.approx(
                    profile_speed
                )
                assert isinstance(result.model_data, dict)
                assert result.model_data[
                    "joint_speed_degrees_per_second"
                ] == pytest.approx(round(math.degrees(profile_speed), 1))

        asyncio.run(asyncio.wait_for(exercise(), timeout=30))
