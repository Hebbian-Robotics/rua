import asyncio
import base64
import re
import time
from collections.abc import Awaitable
from pathlib import Path
from typing import Annotated

from cyclopts import App, Parameter
from openai import AsyncOpenAI

from hebbian_rua import RuaClient
from hebbian_rua.client.contract.server_api import (
    JobJointsGoal,
    JobMove,
    JobRun,
    JobRunCompleted,
)
from hebbian_rua.client.environment import load_environment
from hebbian_rua.client.rua_client import ControlGroup
from hebbian_rua.client.server_types import CommandResult

CLI_HELP = """Image Q&A: yes/no questions about whatever is on a display in front of the control_group.

The control_group rises from rest to face the display and holds there. Show an image on the
display and type a yes/no question. The model looks through the wrist camera,
searches the web when it needs facts, and the control_group nods (yes) or shakes its head
(no). Leaving the session rehomes the control_group and turns torque off, so start it resting
on the table.

    uv run --project examples/python examples/applications/image-qa/image_qa.py --camera wrist
"""

RISE_SPEED = 0.5  # rad/s from rest to the viewing pose
GESTURE_SPEED = 0.8  # rad/s; the profile caps all motion anyway
EXPOSURE_SETTLE_SECONDS = 2.0
# Gripper 18 cm forward, 31 cm up, camera tilted ~17 degrees above horizontal so the
# display sits above the jaws. Tuned on our arm and desk; check the view on yours.
VIEW_JOINTS = [0.0, -1.440, 0.364, 0.776, 0.12]
NOD_RADIANS = 0.3  # wrist_flex swing
SHAKE_RADIANS = 0.35  # shoulder_pan swing
RUNS = Path(__file__).with_name("runs")  # frame, question and answer per question
ANSWER = re.compile(r"ANSWER:\s*(YES|NO)\b", re.IGNORECASE)

INSTRUCTIONS = """You are a yes/no oracle. The attached photo is from a robot's
wrist camera pointed at a display. The user is asking about the image shown on the
display: ignore the display's frame, the desk, the room and the robot. The photo
may be slightly blurred, angled or show screen glare; read it as well as you can.

Work it out like a careful researcher: describe what the display shows and identify
people, places or objects. Never answer from memory alone: always validate both
your identification and the facts the question depends on with web search, and for
anything that changes over time (whether someone is alive, a current record or
title) search for the latest information. Then reply with two or
three sentences giving what you see and your reasoning, then a final line that is
exactly 'ANSWER: YES' or 'ANSWER: NO'."""


async def decide(
    client: AsyncOpenAI, model: str, jpeg: bytes, question: str
) -> tuple[str | None, str]:

    image = f"data:image/jpeg;base64,{base64.standard_b64encode(jpeg).decode()}"
    response = await client.responses.create(
        model=model,
        instructions=INSTRUCTIONS,
        tools=[{"type": "web_search"}],
        tool_choice="required",  # at least one search: no answers from memory alone
        input=[
            {
                "role": "user",
                "content": [
                    {"type": "input_text", "text": question},
                    {"type": "input_image", "image_url": image, "detail": "high"},
                ],
            }
        ],
    )
    searches = sum(output.type == "web_search_call" for output in response.output)
    text = f"{response.output_text}\n(web searches: {searches})"
    match = ANSWER.search(response.output_text)
    return (match.group(1).upper() if match else None), text


async def gesture(moving: ControlGroup, answer: str) -> None:
    joint, swing = (3, NOD_RADIANS) if answer == "YES" else (0, SHAKE_RADIANS)
    poses = []
    for _ in range(3):
        for offset in (swing, -swing):
            pose = list(VIEW_JOINTS)
            pose[joint] += offset
            poses.append(pose)
    poses.append(VIEW_JOINTS)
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


command_line = App(help=CLI_HELP, version_flags=())


@command_line.default
async def main(
    *,
    camera: Annotated[str, Parameter(help="Name of the server's wrist camera.")],
    model: Annotated[str, Parameter(help="OpenAI model ID.")] = "gpt-6.3-astra",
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
        control_group_name = await server.resolve_control_group_name()
        control_group = server.control_group(
            control_group_name, required_cameras=(camera,)
        )
        await expect(control_group.enable())  # the rest pose becomes the rehome target
        try:
            await expect_job(
                control_group.run_job(
                    [
                        JobMove(
                            goal=JobJointsGoal(joints=VIEW_JOINTS),
                            max_joint_speed=RISE_SPEED,
                        )
                    ],
                    purpose="Move the camera to its viewing position",
                )
            )
            while True:
                # Keep the event loop responsive while waiting for terminal input.
                question = await asyncio.to_thread(
                    input, "Ask a yes/no question about the display (blank to quit): "
                )
                if not question.strip():
                    break
                # Auto-exposure lags after a move; the first frames come out washed out.
                await asyncio.sleep(EXPOSURE_SETTLE_SECONDS)
                jpeg = (await server.camera_jpeg(camera)).jpeg
                answer, text = await decide(client, model, jpeg, question)
                run = RUNS / time.strftime("%Y%m%d-%H%M%S")
                run.mkdir(parents=True)
                (run / "frame.jpg").write_bytes(jpeg)
                (run / "log.txt").write_text(f"Q: {question}\n\n{text}\n")
                print(f"\n{text.strip()}\n")
                if answer:
                    await gesture(control_group, answer)
        finally:
            await expect(
                control_group.disable()
            )  # returns to the rest pose on the table first


if __name__ == "__main__":
    command_line()
