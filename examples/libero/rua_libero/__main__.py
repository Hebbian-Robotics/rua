import argparse
import asyncio
import json
import os
import tempfile
from collections.abc import Sequence
from pathlib import Path

from hebbian_rua import RuaClient
from hebbian_rua.client.contract.server_api import (
    ControlGroupMode,
    ControlGroupState,
    EffortUnit,
)

from .client import Motion, largest_error, move_and_rehome, observe
from .launch import private_server
from .protocol import JointSample, Mode, Sample, ToolSample


async def exercise(origin: str, mode: Mode) -> Motion | list[ControlGroupState]:
    async with asyncio.timeout(90), RuaClient(origin) as client:
        # WHY: After provisioning the listener starts before the robot joins the catalog.
        while not await client.list_robots():
            await asyncio.sleep(0.05)
        await client.connect()
        # WHY: The server can accept connections before the controller publishes its first sample.
        initial = await client.wait_for_state(
            lambda state: any(
                entry.control_group == "panda"
                and entry.mode == ControlGroupMode.disabled
                and entry.sampled_unix_nano is not None
                for entry in state.control_groups
            )
        )
        (panda,) = initial.control_groups
        (robot,) = await client.list_robots()
        (group,) = robot.control_groups
        capability = group.capabilities
        assert group.name == "panda"
        assert group.feedback_fresh
        assert capability is not None
        assert capability.profile == panda.profile == f"libero-{mode}"
        assert capability.effort_unit == panda.effort_unit == EffortUnit.newton_metres
        assert panda.joint_names == capability.joint_names
        assert capability.joint_names == [
            f"robot0_joint{index}" for index in range(1, 8)
        ]
        assert capability.gripper_access is None
        assert not capability.supports_pose_moves
        assert capability.supports_joint_moves == (mode == Mode.JOINTS)
        if mode == Mode.OBSERVE:
            return await observe(client)
        return await move_and_rehome(client)


def feedback_error(reading: ControlGroupState, row: Sample) -> float:
    state = row.reading.state
    return max(
        largest_error(reading.measured_joints, state.positions),
        largest_error(reading.measured_joint_velocities, state.velocities),
        largest_error(reading.measured_joint_efforts, state.efforts),
    )


def check_motion(motion: Motion, rows: list[JointSample]) -> dict[str, object]:
    assert not rows[0].command.powered
    assert not rows[-1].command.powered
    goals = []
    errors = []
    for row in rows:
        if row.command.powered:
            assert row.native_goal is not None
            goals.append(row.native_goal)
            errors.append(largest_error(row.native_goal, row.command.positions))
        else:
            assert row.native_goal is None
            assert row.reading.state.efforts == [0.0] * 7
    assert min(largest_error(goal, motion.target) for goal in goals) < 1e-8
    assert largest_error(goals[-1], motion.home) < 1e-8
    assert max(errors) <= 1e-10
    assert all(
        abs(start - stop) > 0.015
        for start, stop in zip(motion.home, motion.reached.measured_joints, strict=True)
    )
    return {
        "move_job": motion.move.id,
        "rehome_job": motion.rehome.id,
        "powered_steps": len(goals),
        "native_goal_error_rad": max(errors),
        "target_error_rad": largest_error(
            motion.reached.measured_joints, motion.target
        ),
        "home_error_rad": largest_error(motion.returned.measured_joints, motion.home),
        "disabled_torques_nm": motion.disabled.measured_joint_efforts,
    }


def compare(
    readings: list[ControlGroupState], rows: Sequence[Sample]
) -> tuple[dict[str, object], str]:
    assert all(
        reading.controller == "joints" and reading.control_group == "panda"
        for reading in readings
    )
    matched = [
        min(rows, key=lambda row: feedback_error(reading, row)) for reading in readings
    ]
    pairs = list(zip(readings, matched, strict=True))
    residual = max(feedback_error(reading, row) for reading, row in pairs)
    assert residual < 1e-10
    steps = [row.step for row in matched]
    assert steps == sorted(set(steps))
    comparisons = [
        {"rua": reading.model_dump(mode="json"), "libero": row.model_dump(mode="json")}
        for reading, row in pairs
    ]
    return {"matched_steps": steps, "maximum_feedback_error": residual}, json.dumps(
        comparisons, indent=2
    )


def verify(run: Path, mode: Mode, result: Motion | list[ControlGroupState]) -> None:
    lines = (run / "physics.jsonl").read_text().splitlines()
    report: dict[str, object] = {"mode": mode}
    rows: Sequence[Sample]
    if isinstance(result, Motion):
        rows = [JointSample.model_validate_json(line) for line in lines]
        report.update(check_motion(result, rows))
        readings = [result.reached, result.returned, result.disabled]
        (run / "move.json").write_text(result.move.model_dump_json(indent=2))
        (run / "rehome.json").write_text(result.rehome.model_dump_json(indent=2))
    else:
        rows = [ToolSample.model_validate_json(line) for line in lines]
        readings = result
        assert all(reading.commanded_joints is None for reading in readings)
        assert all(
            len(set(values)) > 1
            for values in zip(
                *(state.measured_joints for state in readings), strict=True
            )
        )
    feedback, comparisons = compare(readings, rows)
    (run / "comparison.json").write_text(comparisons + "\n")
    summary = json.dumps(report | feedback, indent=2)
    (run / "report.json").write_text(summary + "\n")
    print(summary)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Verify a local LIBERO demo with a private RUA server"
    )
    parser.add_argument("mode", type=Mode, choices=list(Mode))
    parser.add_argument("server", type=Path, help="Path to hebbian-rua-server")
    options = parser.parse_args()
    if not __debug__ or not options.server.is_file():
        parser.error("Use a local server executable and run Python without -O")
    os.environ.pop("RUA_ROBOT", None)
    run = Path(tempfile.mkdtemp(prefix="panda-"))
    print(f"Evidence in {run}", flush=True)
    with private_server(run, options.mode, options.server.absolute()) as origin:
        result = asyncio.run(exercise(origin, options.mode))
    verify(run, options.mode, result)


if __name__ == "__main__":
    main()
