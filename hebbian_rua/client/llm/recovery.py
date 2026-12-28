"""Interlock recovery and revision-fenced observation for robot-use agents.

An agent observes and submits jobs carrying the control group's
`revision` from that observation, so a command planned before an interruption
is refused as `stale_revision` instead of acting on an out-of-date view. See
docs/control-model.md.
"""

from hebbian_rua.client.contract.server_api import ControlGroupMode, ControlGroupState
from hebbian_rua.client.llm.robot_tools import (
    CapturedObservation,
    ObservationWaitTimedOut,
    RobotTools,
)
from hebbian_rua.client.llm.robot_tools import (
    ControlGroupRecoveryEnded as ControlGroupRecoveryEnded,
)
from hebbian_rua.client.llm.types import RobotObservation
from hebbian_rua.client.rua_client import RuaClient

CONTROL_GROUP_INTERLOCKS = frozenset(
    {"control_group_disconnected", "recovery_approval_required"}
)


async def _control_group_state(
    client: RuaClient, control_group: str
) -> ControlGroupState:
    for snapshot in (await client.state()).control_groups:
        if snapshot.control_group == control_group:
            return snapshot
    raise ValueError(f"The server has no control group {control_group}")


def _control_group_interlocked(control_group_state: ControlGroupState) -> bool:
    return any(
        interlock.kind in CONTROL_GROUP_INTERLOCKS
        for interlock in control_group_state.interlocks
    )


async def wait_for_control_group_recovery(
    client: RuaClient, control_group: str
) -> bool:
    """Wait until the control group holds with no control group interlock; false once it is disabled
    or faulted instead. The next observation replaces the old state."""
    while True:
        observed = client.change_stamp()
        control_group_state = await _control_group_state(client, control_group)
        if control_group_state.mode in {
            ControlGroupMode.faulted,
            ControlGroupMode.disabled,
        }:
            return False
        if (
            control_group_state.mode is ControlGroupMode.holding
            and not _control_group_interlocked(control_group_state)
        ):
            return True
        await client.wait_for_change(observed)


async def capture_when_ready(
    robot: RobotTools, note: str = "", extra_lines: tuple[str, ...] = ()
) -> tuple[CapturedObservation, int]:
    """Wait for required resources and capture a fresh observation, returning it
    with the control group's revision it is valid for; send that as `expected_revision`."""
    while True:
        try:
            captured = await robot.capture(note, extra_lines, wait_milliseconds=5000)
        except ObservationWaitTimedOut:
            continue
        captured_revision = captured.observation.revisions[robot.control_group]
        latest = await _control_group_state(robot.server, robot.control_group)
        # INVARIANT: Ignore captures already superseded by the live state feed.
        if latest.revision <= captured_revision:
            return captured, captured_revision


async def observe_when_ready(
    robot: RobotTools, *, wait_for_recovery: bool = False
) -> RobotObservation:
    """Return an immediate observation, or wait for recovery and return a fresh one."""
    if wait_for_recovery:
        captured, _ = await capture_when_ready(robot)
        return captured.observation
    return await robot.observe()
