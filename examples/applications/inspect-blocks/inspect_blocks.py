import base64
import json
import re
import time
from collections.abc import Awaitable, Mapping
from pathlib import Path
from typing import Annotated, Any

from cyclopts import App, Parameter
from openai import AsyncOpenAI

from hebbian_rua import RobotTools, RuaClient
from hebbian_rua.client.contract.server_api import (
    ControlGroupMode,
    JobJointsGoal,
    JobMove,
    JobRun,
    JobRunCompleted,
)
from hebbian_rua.client.environment import load_environment
from hebbian_rua.client.llm.openai import OpenAIRobotTools
from hebbian_rua.client.rua_client import ControlGroup
from hebbian_rua.client.server_types import CommandResult

CLI_HELP = """Inspect Blocks: yes/no questions about blocks on the table.

Arrange some blocks, then type a yes/no question. The model drives the control_group to
inspect the scene with the wrist camera, decides, and the control_group nods (yes) or
shakes its head (no) with fixed gestures. The control_group rehomes and disables between
questions, so start it resting on the table.

    uv run --project examples/python examples/applications/inspect-blocks/inspect_blocks.py --camera wrist
"""

GESTURE_SPEED = 0.8  # rad/s; the profile caps all motion anyway
# Gripper 22 cm forward, 14 cm up, tilted ~30 degrees below horizontal, facing the
# user. Chosen so the nod keeps 0.77 rad from the wrist limit on this control_group.
PRESENT_JOINTS = [0.0, -1.341, 0.926, 0.955, 0.049]
NOD_RADIANS = 0.3  # wrist_flex swing
SHAKE_RADIANS = 0.35  # shoulder_pan swing
RUNS = Path(__file__).with_name("runs")  # frames and moves per question
ANSWER = re.compile(r"ANSWER:\s*(YES|NO)\b", re.IGNORECASE)

DEFAULT_WORKSPACE = (
    "the bluish-green Seeed Studio mat directly in front of the control group"
)

INSTRUCTIONS = """You are a yes/no oracle. The user has arranged blocks on the
workspace and asked a question about them. The workspace is {workspace}. Every
question is only about objects resting on the workspace: ignore everything else the
camera sees, such as the desk beyond the workspace, the floor, furniture, devices,
cables and the robot itself. An object counts only if it rests on the workspace.

Inspect before answering: move the control_group so the wrist camera covers the whole
workspace, for example lift to about 15-20 cm above it and look from the left, centre
and right of the reachable area. Find the workspace edges in the images and look
closer wherever you are unsure. From above, blocks stacked on each other look like
a single block, so also look at every block from a low, side-on angle (camera about
5-8 cm above the table, pointing roughly horizontally) to judge heights and stacking
before counting. Rules: pass max_joint_speed_degrees_per_second of 34 or less on every
move, keep the gripper at least 5 cm above the table, never touch or move the blocks,
and do not use the gripper.

When you are confident, stop calling tools. Reply with one sentence stating how many
blocks are on the workspace, where, and which are stacked, then a final line that is exactly
'ANSWER: YES' or 'ANSWER: NO'. Robot context: """


async def inspect_and_decide(
    client: AsyncOpenAI, robot: RobotTools, model: str, workspace: str, question: str
) -> tuple[str | None, str]:

    robot_tools = OpenAIRobotTools(robot)
    instructions = INSTRUCTIONS.format(workspace=workspace) + json.dumps(
        await robot.context()
    )
    messages: list = [{"role": "user", "content": question}]
    previous_response_id: str | None = None
    run = RUNS / time.strftime("%Y%m%d-%H%M%S")
    run.mkdir(parents=True)
    (run / "question.txt").write_text(question + "\n")
    turn_number = 0
    while True:
        observation = await robot_tools.observe()
        messages.append(observation.message)
        save_frames(observation.message, run / f"turn{turn_number:02d}")
        response = await client.responses.create(
            model=model,
            instructions=instructions,
            tools=robot_tools.tools,
            input=messages,
            previous_response_id=previous_response_id,
            context_management=[{"type": "compaction"}],
            store=True,
        )
        with (run / "log.txt").open("a") as log:
            for output in response.output:
                if output.type == "function_call":
                    log.write(
                        f"turn{turn_number:02d} {output.name} {output.arguments}\n"
                    )
            log.write(f"turn{turn_number:02d} text: {response.output_text}\n")
        turn = await robot_tools.execute(
            response,
            expected_revisions=observation.revisions,
            include_model_output=False,
        )
        previous_response_id = response.id
        messages = turn.messages
        if turn.should_stop:
            return None, "Robot execution stopped after a fault or uncertain outcome."
        if not turn.results:
            match = ANSWER.search(response.output_text)
            return (match.group(1).upper() if match else None), response.output_text
        turn_number += 1


def save_frames(observation: Mapping[str, Any], prefix: Path) -> None:

    images = [
        item["image_url"]
        for item in observation["content"]
        if item["type"] == "input_image"
    ]
    for index, url in enumerate(images):
        jpeg = base64.b64decode(url.split(",", 1)[1])
        prefix.with_name(f"{prefix.name}-{index}.jpg").write_bytes(jpeg)


async def gesture(moving: ControlGroup, answer: str) -> None:
    joint, swing = (3, NOD_RADIANS) if answer == "YES" else (0, SHAKE_RADIANS)
    poses = [PRESENT_JOINTS]
    for _ in range(3):
        for offset in (swing, -swing):
            pose = list(PRESENT_JOINTS)
            pose[joint] += offset
            poses.append(pose)
    poses.append(PRESENT_JOINTS)
    await expect_job(
        moving.run_job(
            [
                JobMove(goal=JobJointsGoal(joints=pose), max_joint_speed=GESTURE_SPEED)
                for pose in poses
            ],
            purpose="Gesture the answer",
        )
    )


async def expect_job(job: Awaitable[JobRun]) -> None:
    result = await job
    if not isinstance(result.phase, JobRunCompleted):
        raise SystemExit(f"Job {result.id} did not complete: {result.phase}")


async def expect(command: Awaitable[CommandResult]) -> None:
    result = await command
    if not result.completed:
        raise SystemExit(f"Move did not complete: {result.outcome} {result.detail}")


async def ask(
    server: RuaClient,
    client: AsyncOpenAI,
    model: str,
    workspace: str,
    question: str,
    camera_name: str,
) -> None:
    control_group_name = await server.resolve_control_group_name()
    control_group = server.control_group(
        control_group_name, required_cameras=(camera_name,)
    )
    if (await control_group.state()).mode != ControlGroupMode.holding:
        await expect(control_group.enable())  # the rest pose becomes the rehome target
    try:
        robot = RobotTools(server, control_group_name, [camera_name])
        answer, text = await inspect_and_decide(
            client, robot, model, workspace, question
        )
        print(f"\n{text.strip()}\n")
        if answer:
            await gesture(control_group, answer)
    finally:
        await expect(
            control_group.disable()
        )  # returns to the rest pose on the table first


command_line = App(help=CLI_HELP, version_flags=())


@command_line.default
async def main(
    *,
    camera: Annotated[str, Parameter(help="Name of the server's wrist camera.")],
    model: Annotated[str, Parameter(help="OpenAI model ID.")] = "gpt-6.3-astra",
    workspace: Annotated[
        str, Parameter(help="Where questions apply. Objects elsewhere are ignored.")
    ] = DEFAULT_WORKSPACE,
    record: Annotated[
        bool, Parameter(help="Record the robot session that this run starts.")
    ] = True,
) -> None:
    load_environment()
    async with (
        RuaClient() as server,
        AsyncOpenAI() as client,
        server.session(record=record),
    ):
        await server.camera_jpeg(camera)
        while True:
            # Main-thread stdin lets Ctrl-C exit promptly.
            question = input(  # noqa: ASYNC250
                "Ask a yes/no question about the blocks (blank to quit): "
            )
            if not question.strip():
                break
            await ask(
                server,
                client,
                model,
                workspace,
                question,
                camera,
            )


if __name__ == "__main__":
    command_line()
