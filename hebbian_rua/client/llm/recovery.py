"""Interlock recovery and revision-fenced observation for robot-use agents.

An agent observes and submits jobs carrying the arm's
`revision` from that observation, so a command planned before an interruption
is refused as `stale_revision` instead of acting on an out-of-date view. See
docs/control-model.md.
"""

from hebbian_rua.client.contract.server_api import ArmMode, ArmState
from hebbian_rua.client.llm.robot_tools import (
    ArmRecoveryEnded as ArmRecoveryEnded,
)
from hebbian_rua.client.llm.robot_tools import (
    CapturedObservation,
    ObservationWaitTimedOut,
    RobotTools,
)
from hebbian_rua.client.rua_client import RuaClient

ARM_INTERLOCKS = frozenset({"arm_disconnected", "recovery_approval_required"})


async def _arm_state(client: RuaClient, arm: str) -> ArmState:
    for snapshot in (await client.state()).arms:
        if snapshot.arm == arm:
            return snapshot
    raise ValueError(f"The server has no arm {arm}")


def _arm_interlocked(arm_state: ArmState) -> bool:
    return any(interlock.kind in ARM_INTERLOCKS for interlock in arm_state.interlocks)


async def wait_for_arm_recovery(client: RuaClient, arm: str) -> bool:
    """Wait until the arm holds with no arm interlock; false once it is disabled
    or faulted instead. The next observation replaces the old state."""
    while True:
        observed = client.change_stamp()
        arm_state = await _arm_state(client, arm)
        if arm_state.mode in {
            ArmMode.faulted,
            ArmMode.disabled,
        }:
            return False
        if arm_state.mode is ArmMode.holding and not _arm_interlocked(arm_state):
            return True
        await client.wait_for_change(observed)


async def capture_when_ready(
    robot: RobotTools, note: str = "", extra_lines: tuple[str, ...] = ()
) -> tuple[CapturedObservation, int]:
    """Wait for required resources and capture a fresh observation, returning it
    with the arm's revision it is valid for; send that as `expected_revision`."""
    while True:
        try:
            captured = await robot.capture(note, extra_lines, wait_milliseconds=5000)
        except ObservationWaitTimedOut:
            continue
        captured_revision = captured.observation.revisions[robot.arm]
        latest = await _arm_state(robot.server, robot.arm)
        # INVARIANT: Ignore captures already superseded by the live state feed.
        if latest.revision <= captured_revision:
            return captured, captured_revision
