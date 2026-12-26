import asyncio
from collections.abc import Callable
from dataclasses import dataclass

from hebbian_rua import JobRun, RuaClient
from hebbian_rua.client.contract.server_api import (
    ControlGroupMode,
    ControlGroupState,
    JobJointsGoal,
    JobMove,
    JobRehome,
)
from hebbian_rua.client.rua_client import ControlGroup


async def observe(client: RuaClient) -> list[ControlGroupState]:
    panda = client.control_group("panda")
    readings: list[ControlGroupState] = []
    while len(readings) < 6:
        state = await wait_for(
            panda,
            lambda current: (
                not readings or current.measured_joints != readings[-1].measured_joints
            ),
        )
        readings.append(state)
    return readings


def largest_error(measured: list[float], expected: list[float]) -> float:
    return max(
        abs(value - goal) for value, goal in zip(measured, expected, strict=True)
    )


@dataclass(frozen=True)
class Motion:
    home: list[float]
    target: list[float]
    move: JobRun
    rehome: JobRun
    reached: ControlGroupState
    returned: ControlGroupState
    disabled: ControlGroupState


async def wait_for(
    panda: ControlGroup, ready: Callable[[ControlGroupState], bool]
) -> ControlGroupState:
    async with asyncio.timeout(30):
        while True:
            state = await panda.state()
            if state.active_trip or state.fault:
                raise RuntimeError(state.active_trip or state.fault)
            if state.sampled_unix_nano is not None and ready(state):
                return state
            await asyncio.sleep(0.05)


async def move_and_rehome(client: RuaClient) -> Motion:
    panda = client.control_group("panda")

    async def settled(target: list[float]) -> ControlGroupState:
        return await wait_for(
            panda,
            lambda state: (
                state.mode == ControlGroupMode.holding
                and state.active_command is None
                and largest_error(state.measured_joints, target) <= 0.0035
            ),
        )

    async with client.session(record=False):
        enabled = await panda.enable()
        if not enabled.completed:
            raise RuntimeError(enabled.detail)
        holding = await wait_for(
            panda,
            lambda state: (
                state.mode == ControlGroupMode.holding and state.rest_pose is not None
            ),
        )
        home = holding.rest_pose
        assert home is not None
        offsets = [0.035, -0.040, 0.030, 0.025, -0.032, 0.028, 0.033]
        target = [angle + offset for angle, offset in zip(home, offsets, strict=True)]
        move = await panda.run_job(
            [JobMove(goal=JobJointsGoal(joints=target))],
            purpose="Move seven simulated Panda joints",
        )
        if move.phase.state != "completed":
            raise RuntimeError(move.phase)
        reached = await settled(target)
        rehome = await panda.run_job(
            [JobRehome()], purpose="Return the simulated Panda to the saved rest pose"
        )
        if rehome.phase.state != "completed":
            raise RuntimeError(rehome.phase)
        returned = await settled(home)
        released = await panda.disable()
        if not released.completed:
            raise RuntimeError(released.detail)
        # WHY: The power transition can arrive before the first unpowered sample.
        disabled = await wait_for(
            panda,
            lambda state: (
                state.mode == ControlGroupMode.disabled
                and state.measured_joint_efforts == [0.0] * 7
            ),
        )
        return Motion(home, target, move, rehome, reached, returned, disabled)
