import asyncio
import io
import json
import time
from pathlib import Path

from hebbian_rua.client.contract.station_api import (
    AgentHistoryEvent,
    Job,
    JobJointsGoal,
    JobMove,
    JobStep,
    JobTraceContext,
    LeaseHolder,
)
from hebbian_rua.client.rua_client import RuaClient
from hebbian_rua.history_archive import export_history, merge_history, query_history
from tests.fixture_station import ARM, station_process, wait_until_station_live


def test_archives_merge_two_robots_and_reconstruct_a_model_decision(
    server_binary: Path, tmp_path: Path
) -> None:
    async def capture_run(server: str, *, manual: bool) -> str:
        async with RuaClient(server) as client:
            assert (await client.arm(ARM).enable()).completed
            trace = JobTraceContext(task_id="pick", turn_id="turn", tool_call_id="tool")

            async def save_event(event_id: str, event: dict[str, object]) -> None:
                await client.record_agent_history_event(
                    AgentHistoryEvent.model_validate(
                        {
                            "event_id": event_id,
                            "task_id": trace.task_id,
                            "occurred_unix_nano": str(time.time_ns()),
                            "event": event,
                        }
                    )
                )

            joints = (await client.arm(ARM).state()).measured_joints
            if not manual:
                await save_event(
                    "turn-event",
                    {
                        "kind": "model_turn",
                        "provider": "example",
                        "model": "robot-model",
                        "turn_id": trace.turn_id,
                        "input": {"observed_joints": joints},
                        "settings": {},
                        "output": {},
                        "reasoning_summary": "Hold the inspected pose",
                        "tool_calls": [
                            {
                                "tool_call_id": trace.tool_call_id,
                                "name": "run_job",
                                "arguments": {"joints": joints},
                            }
                        ],
                    },
                )

            async with client.holding_lease(
                "archive test",
                holder=LeaseHolder.manual if manual else LeaseHolder.agent,
            ) as lease:
                execution = await lease.start_job_execution(
                    Job(
                        steps=[
                            JobStep(
                                arms={ARM: JobMove(goal=JobJointsGoal(joints=joints))}
                            )
                        ]
                    ),
                    demonstration_label="hold pose demonstration" if manual else None,
                    trace_context=None if manual else trace,
                )
                run = await execution.wait()
                assert run.phase.state == "completed"

            if not manual:
                await save_event(
                    "tool-event",
                    {
                        "kind": "tool_result",
                        "tool_call_id": trace.tool_call_id,
                        "turn_id": trace.turn_id,
                        "result": {"run_id": run.id},
                    },
                )
                await save_event(
                    "finished-event", {"kind": "task_finished", "outcome": "succeeded"}
                )
            return run.id

    archives: list[Path] = []
    run_ids: list[str] = []
    for robot in ("agent", "manual"):
        recordings = tmp_path / f"{robot}-recordings"
        archive = tmp_path / f"{robot}-archive"
        with station_process(server_binary, recordings_directory=recordings) as station:
            server = station.http_server()
            wait_until_station_live(server)
            run_ids.append(asyncio.run(capture_run(server, manual=robot == "manual")))
            export_history(recordings, archive)
        archives.append(archive)

    merged = tmp_path / "merged"
    merge_history([*archives, archives[0]], merged)

    def records(statement: str) -> list[dict[str, object]]:
        output = io.StringIO()
        query_history(merged, statement, output)
        return [json.loads(line) for line in output.getvalue().splitlines()]

    sources = records("SELECT DISTINCT server_instance_id FROM job_submissions")
    assert len(sources) == 2
    (decision,) = records(
        """
        SELECT trace.run_id, trace.capture, turn.payload -> '$.event.input' AS observation,
               state.payload ->> '$.phase.state' AS job_outcome,
               result.payload ->> '$.event.result.run_id' AS tool_run_id,
               outcome.payload ->> '$.event.outcome' AS task_outcome
        FROM history_archive_job_trace trace
        JOIN agent_events turn ON turn.event_id = trace.model_event_id
        JOIN agent_events result ON result.event_id = trace.tool_result_event_id
        JOIN agent_events outcome ON outcome.event_id = trace.task_outcome_event_id
        JOIN job_events state ON state.run_id = trace.run_id
        WHERE state.kind = 'run_state' AND state.payload ->> '$.phase.state' = 'completed'
        """
    )
    assert decision["run_id"] == decision["tool_run_id"] == run_ids[0]
    assert decision["job_outcome"] == "completed"
    assert decision["task_outcome"] == "succeeded"
    assert decision["capture"] == "linked"
    observation = decision["observation"]
    assert isinstance(observation, str)
    assert json.loads(observation)["observed_joints"]
    assert records(
        "SELECT run_id, capture FROM history_archive_job_trace WHERE operator = 'manual'"
    ) == [{"run_id": run_ids[1], "capture": "manual"}]
    assert records(
        """
        SELECT events.run_id FROM job_event_text
        JOIN job_events events ON events.sequence = job_event_text.rowid
        WHERE job_event_text MATCH '"hold pose demonstration"'
        """
    ) == [{"run_id": run_ids[1]}]
    assert records("SELECT count(*) AS events FROM agent_events") == [{"events": 3}]
