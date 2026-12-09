import asyncio
import json
from types import SimpleNamespace

import pytest

from examples.python.agent_quickstart import (
    AgentRobotTools,
    must_stop_after_tools,
    next_observation_revisions,
)
from hebbian_rua import RobotToolCall, RobotToolResult
from hebbian_rua.client.contract.server_api import ArmMode


def test_observation_is_reused_for_read_only_turns_and_refreshed_after_motion() -> None:
    revisions = {"arm": 1}
    read_only = [
        RobotToolResult(RobotToolCall(name, name, arguments), "ok", False, data={})
        for name, arguments in [
            ("task_progress", {"plan": {"steps": []}}),
            ("preview_pose", {}),
            ("observe_robot", {"source": "last_job_run"}),
        ]
    ]
    assert next_observation_revisions(revisions, read_only) == revisions

    observed_revisions = {"arm": 2}
    observe = RobotToolResult(
        RobotToolCall("live", "observe_robot", {"source": "live"}),
        "ok",
        False,
        data={},
        observed_revisions=observed_revisions,
    )
    move = RobotToolResult(
        RobotToolCall("motion", "run_job", {}),
        "ok",
        False,
        data={},
    )
    assert (
        next_observation_revisions(revisions, [*read_only, observe])
        == observed_revisions
    )
    assert next_observation_revisions(revisions, [move, observe]) is None


def test_changed_arm_revision_rejects_the_batch_before_dispatch() -> None:
    async def state() -> SimpleNamespace:
        return SimpleNamespace(mode=ArmMode.holding, revision=2)

    robot = object.__new__(AgentRobotTools)
    robot.arm = "arm"
    robot.server = SimpleNamespace(  # ty: ignore[invalid-assignment]
        arm=lambda _name: SimpleNamespace(state=state),
        lease_lost=asyncio.Event(),
    )
    call = RobotToolCall("motion", "run_job", {})
    [result] = asyncio.run(robot.execute([call], expected_revisions={"arm": 1}))

    assert result.is_error
    assert isinstance(result.data, dict)
    assert result.data["reason"] == "stale_revision"
    assert not must_stop_after_tools([result])
    assert next_observation_revisions({"arm": 1}, [result]) is None


@pytest.mark.parametrize(
    ("data", "interrupted", "must_stop"),
    [
        ({"status": "refused", "reason": "interlocked", "detail": "Wait"}, True, False),
        (
            {"status": "refused", "reason": "lease_held_elsewhere", "detail": "Lost"},
            True,
            True,
        ),
        ("Tool call failed; its outcome may be unknown", True, True),
        (
            {
                "id": "sequence",
                "compilation_id": "compilation",
                "arms": ["arm"],
                "phase": {
                    "state": "stopped",
                    "failure": {
                        "stage": "admission_unknown",
                        "step": 0,
                        "detail": "Unknown",
                    },
                },
                "requested_steps": [],
                "steps": [],
            },
            False,
            True,
        ),
    ],
)
def test_resume_requires_a_definite_refusal(
    data: object, interrupted: bool, must_stop: bool
) -> None:
    result = RobotToolResult(
        RobotToolCall("motion", "run_job", {}),
        "Stopped",
        True,
        interrupted=interrupted,
        data=data,
    )
    assert must_stop_after_tools([result]) is must_stop


def test_task_progress_updates_each_field_alone_and_reads_both_back() -> None:
    robot = object.__new__(AgentRobotTools)
    robot.plan = None
    robot.notes = ()

    def call(arguments: dict[str, object]) -> RobotToolResult:
        return asyncio.run(
            robot.apply_progress_update(RobotToolCall("id", "task_progress", arguments))
        )

    plan = {"steps": [{"text": "reach", "status": "active"}], "note": None}
    assert call({"plan": plan}).text == "ok"
    assert call({"notes": ["block is red"]}).text == "ok"
    assert json.loads(call({}).text) == {"plan": plan, "notes": ["block is red"]}

    assert call({"notes": []}).text == "ok"
    assert json.loads(call({}).text) == {"plan": plan, "notes": []}

    two_active = {"steps": [{"text": "a", "status": "active"}] * 2}
    assert call({"plan": two_active}).is_error
