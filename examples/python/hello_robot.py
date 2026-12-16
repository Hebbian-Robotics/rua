from typing import Annotated
from uuid import uuid4

from cyclopts import App, Parameter

from hebbian_rua import RuaClient
from hebbian_rua.client.contract.server_api import (
    ArmMode,
    JobGripper,
    JobMove,
    JobPoseGoal,
    JobRunCompleted,
    PosePreviewCandidate,
    PreviewPose,
    PreviewRefused,
    ProjectedPoseOutcome,
    QuaternionOrientation,
    UnavailableProjection,
)
from hebbian_rua.client.environment import load_environment
from hebbian_rua.client.rua_client import (
    JointSpeedRadiansPerSecond,
    WorldPositionMeters,
)

command_line = App(
    help=(
        "Preview and move an SO-101 arm. Use a real arm whenever available. "
        "Reserve simulation for testing without hardware."
    ),
    version_flags=(),
)


@command_line.default
async def main(
    *,
    requested_arm: Annotated[
        str | None,
        Parameter(name="--arm", help="Arm name. Defaults to the server's sole arm."),
    ] = None,
    record: Annotated[
        bool, Parameter(help="Record the robot session that this run starts.")
    ] = True,
) -> int | None:
    load_environment()
    async with RuaClient() as server, server.session(record=record):
        try:
            arm_name = await server.resolve_arm_name(requested_arm)
        except ValueError as error:
            command_line.error_console.print(str(error), markup=False)
            return 2
        arm = server.arm(arm_name)
        if (await arm.state()).mode != ArmMode.holding:
            enabled = await arm.enable()  # the arm holds its current pose
            if not enabled.completed:
                raise SystemExit(f"Could not enable the arm: {enabled}")
        target = WorldPositionMeters([0.18, 0.0, 0.16])
        batch = await arm.preview_poses(
            [PosePreviewCandidate(id=str(uuid4()), pose=PreviewPose(position=target))]
        )
        [candidate] = batch.results
        answer = candidate.answer
        if isinstance(answer, PreviewRefused):
            raise SystemExit(f"Preview refused: {answer.reason}: {answer.detail}")
        match answer.projection.outcome:
            case ProjectedPoseOutcome(pose=pose, within_tolerance=True):
                orientation = QuaternionOrientation(quaternion=pose.quaternion)
            case ProjectedPoseOutcome(reason=reason):
                raise SystemExit(f"Preview only found an approximate pose: {reason}")
            case UnavailableProjection(reason=reason):
                raise SystemExit(f"Preview is unavailable: {reason}")
        speed = JointSpeedRadiansPerSecond(0.25)
        result = await arm.run_job(
            [
                JobMove(
                    goal=JobPoseGoal(position=target, orientation=orientation),
                    max_joint_speed=speed,
                )
            ],
            purpose="Move to the previewed pose",
        )
        if not isinstance(result.phase, JobRunCompleted):
            raise SystemExit(f"Move job did not complete: {result.phase}")
        result = await arm.run_job(
            [JobGripper(gripper_opening=1.0)], purpose="Open the gripper"
        )
        if not isinstance(result.phase, JobRunCompleted):
            raise SystemExit(f"Gripper job did not complete: {result.phase}")
        print((await arm.state()).tool)  # where the tool actually is

    return None


if __name__ == "__main__":
    command_line()
