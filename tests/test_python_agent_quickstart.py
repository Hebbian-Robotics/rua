import asyncio
import json

import pytest

from examples.python.agent_quickstart import (
    AgentRobotTools,
    must_stop_after_tools,
    next_observation_revisions,
)
from hebbian_rua import RobotToolCall, RobotToolResult, RuaClient
from tests.fixture_server_http import scripted_http_server, state_message


def test_observation_is_reused_for_read_only_turns_and_refreshed_after_motion() -> None:
    revisions = {"control_group": 1}
    read_only = [
        RobotToolResult(RobotToolCall(name, name, arguments), "ok", False, data={})
        for name, arguments in [
            ("task_progress", {"plan": {"steps": []}}),
            ("preview_pose", {}),
            ("observe_robot", {"source": "last_job_run"}),
        ]
    ]
    assert next_observation_revisions(revisions, read_only) == revisions

    observed_revisions = {"control_group": 2}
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


def test_changed_arm_revision_rejects_the_entire_batch() -> None:
    async def exercise() -> None:
        async with (
            asyncio.timeout(5),
            scripted_http_server() as server,
            RuaClient(server.url) as client,
        ):
            robot = AgentRobotTools(client, "follower")
            revisions = (await robot.observe()).revisions
            await client.connect()
            await server.event("server", state_message(revision=1))
            await client.wait_for_state(
                lambda state: state.control_groups[0].revision == 1
            )

            update = RobotToolCall("update", "task_progress", {"notes": ["ready"]})
            motion = RobotToolCall(
                "motion",
                "run_job",
                {
                    "purpose": "Check gripper motion",
                    "steps": [{"gripper_opening": 0.5}],
                },
            )
            rejected = await robot.execute(
                [update, motion], expected_revisions=revisions
            )
            assert [result.call for result in rejected] == [update, motion]
            for result in rejected:
                assert result.is_error
                assert result.interrupted
                assert result.refusal is not None
                assert result.refusal.reason == "stale_revision"
                assert next_observation_revisions(revisions, [result]) is None
            assert not must_stop_after_tools(rejected)
            snapshot = await robot.execute_one(
                RobotToolCall("read", "task_progress", {})
            )
            assert json.loads(snapshot.text)["notes"] == []

    asyncio.run(exercise())


@pytest.mark.parametrize(
    ("data", "interrupted", "must_stop"),
    [
        ({"status": "refused", "reason": "interlocked", "detail": "Wait"}, True, False),
        ("Tool call failed; its outcome may be unknown", True, True),
        pytest.param({"phase": {"state": "stopped"}}, False, True, id="malformed-job"),
    ],
)
def test_agent_distinguishes_a_refusal_from_a_lost_or_unreadable_job_result(
    data: object, interrupted: bool, must_stop: bool
) -> None:
    result = RobotToolResult(
        RobotToolCall("motion", "run_job", {}),
        "Stopped",
        is_error=True,
        interrupted=interrupted,
        data=data,
    )
    assert must_stop_after_tools([result]) is must_stop


@pytest.mark.parametrize(
    ("stage", "must_stop"),
    [("dispatch_not_started", False), ("admission_unknown", True)],
)
def test_job_admission_uncertainty_stops_the_agent_even_without_an_interruption(
    stage: str, must_stop: bool
) -> None:
    result = RobotToolResult(
        RobotToolCall("motion", "run_job", {}),
        "Stopped",
        is_error=True,
        data={
            "id": "run",
            "compilation_id": "compilation",
            "continuation": None,
            "control_groups": ["arm"],
            "phase": {
                "state": "stopped",
                "failure": {"stage": stage, "step": 0, "detail": "Dispatch failed"},
            },
            "requested_steps": [
                {"control_groups": {"arm": {"kind": "gripper", "gripper_opening": 0.5}}}
            ],
            "steps": [],
        },
    )
    assert result.job_run is not None
    assert must_stop_after_tools([result]) is must_stop


def test_task_progress_updates_each_field_in_call_order_and_reads_both_back() -> None:
    async def exercise() -> None:
        async with scripted_http_server() as server, RuaClient(server.url) as client:
            robot = AgentRobotTools(client, "follower")
            plan = {"steps": [{"text": "reach", "status": "active"}], "note": None}
            two_active = {"steps": [{"text": "a", "status": "active"}] * 2}
            calls = [
                RobotToolCall("plan", "task_progress", {"plan": plan}),
                RobotToolCall("notes", "task_progress", {"notes": ["block is red"]}),
                RobotToolCall("read", "task_progress", {}),
                RobotToolCall("clear", "task_progress", {"notes": []}),
                RobotToolCall("invalid", "task_progress", {"plan": two_active}),
            ]
            results = await robot.execute(calls, expected_revisions={"follower": 0})
            assert [result.call for result in results] == calls
            planned, noted, snapshot, cleared, invalid = results
            assert planned.text == noted.text == cleared.text == "ok"
            assert json.loads(snapshot.text) == {
                "plan": plan,
                "notes": ["block is red"],
            }
            assert invalid.is_error
            assert "at most one active step" in invalid.text
            final = await robot.execute_one(
                RobotToolCall("reread", "task_progress", {})
            )
            assert json.loads(final.text) == {"plan": plan, "notes": []}

    asyncio.run(exercise())
