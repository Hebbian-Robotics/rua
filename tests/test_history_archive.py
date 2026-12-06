import asyncio
import io
import json
import sqlite3
import time
from contextlib import closing
from pathlib import Path

import pytest

from hebbian_rua.client.contract.server_api import (
    AgentHistoryEvent,
    Job,
    JobGripper,
    JobJointsGoal,
    JobMove,
    JobStep,
    JobTraceContext,
    LeaseHolder,
    RuntimeFailure,
)
from hebbian_rua.client.rua_client import RuaClient
from hebbian_rua.history_archive import export_history, merge_history, query_history
from tests.fixture_server import ARM, server_process, wait_until_server_live


@pytest.mark.parametrize("first_archive", ["legacy", "current", "stale"])
def test_archive_merge_indexes_job_purpose(tmp_path: Path, first_archive: str) -> None:
    archives = []
    for run_id in ("legacy", "current"):
        source = tmp_path / f"{run_id}-recordings"
        source.mkdir()
        with closing(sqlite3.connect(source / "history.sqlite3")) as database:
            database.executescript(
                """
                CREATE TABLE job_submissions (
                    run_id TEXT PRIMARY KEY, server_instance_id TEXT, submitted_unix_nano TEXT
                );
                CREATE TABLE job_events (
                    sequence INTEGER PRIMARY KEY, run_id TEXT, received_unix_nano TEXT,
                    kind TEXT, payload TEXT
                );
                CREATE TABLE agent_events (
                    sequence INTEGER PRIMARY KEY, event_id TEXT, task_id TEXT,
                    received_unix_nano TEXT, payload TEXT
                );
                CREATE VIRTUAL TABLE job_event_text USING fts5(text, tokenize = 'unicode61');
                """
            )
            search_field = (
                "purpose"
                if run_id == "current" and first_archive != "stale"
                else "operator.label"
            )
            database.executescript(
                f"""
                CREATE VIEW job_event_search_documents AS
                SELECT sequence, payload ->> '$.{search_field}' AS text FROM job_events;
                CREATE TRIGGER index_job_event AFTER INSERT ON job_events BEGIN
                    INSERT INTO job_event_text(rowid, text)
                    SELECT sequence, text FROM job_event_search_documents
                    WHERE sequence = NEW.sequence;
                END;
                """
            )
            with database:
                payload: dict[str, object] = {"operator": {"label": "Operator"}}
                if run_id == "current":
                    payload["purpose"] = "Inspect quartzneedle"
                database.execute(
                    "INSERT INTO job_submissions VALUES (?, 'test', '1')", (run_id,)
                )
                database.execute(
                    "INSERT INTO job_events (run_id, received_unix_nano, kind, payload) "
                    "VALUES (?, '1', 'submitted', ?)",
                    (run_id, json.dumps(payload)),
                )
        archive = tmp_path / run_id
        export_history(source, archive)
        archives.append(archive)

    merged = tmp_path / "merged"
    merge_history(archives if first_archive == "legacy" else archives[::-1], merged)
    output = io.StringIO()
    query_history(
        merged,
        """
        SELECT events.run_id, events.payload ->> '$.purpose' AS purpose
        FROM job_event_text JOIN job_events events ON events.sequence = job_event_text.rowid
        WHERE job_event_text MATCH 'quartzneedle'
        """,
        output,
    )
    assert [json.loads(line) for line in output.getvalue().splitlines()] == [
        {"run_id": "current", "purpose": "Inspect quartzneedle"}
    ]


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
                    purpose="Verify job execution",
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
        with server_process(server_binary, recordings_directory=recordings) as server:
            server = server.http_server()
            wait_until_server_live(server)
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


def test_a_history_write_failure_stops_the_job_before_its_next_step(
    server_binary: Path, tmp_path: Path
) -> None:
    recordings = tmp_path / "recordings"

    async def exercise(url: str) -> None:
        async with RuaClient(url) as client:
            assert (await client.arm(ARM).enable()).completed
            async with client.holding_lease("history failure") as lease:
                job = Job(
                    steps=[
                        JobStep(arms={ARM: JobGripper(gripper_opening=0.85)}),
                        JobStep(arms={ARM: JobGripper(gripper_opening=0.1)}),
                    ]
                )
                handle = await lease.start_job_execution(
                    job, purpose="Verify job execution"
                )
                run = await handle.wait()
                assert run.phase.state == "stopped"
                assert isinstance(run.phase.failure, RuntimeFailure)
                assert run.phase.failure.detail == "Job history is unavailable"
                assert len(run.steps) == 1
                opening = (await client.arm(ARM).state()).gripper_opening
                assert opening is not None
                assert opening > 0.5

                history = await client.inspect_execution_trace(run.id)
                assert history.run == run

    with server_process(server_binary, recordings_directory=recordings) as server:
        url = server.http_server()
        wait_until_server_live(url)
        with closing(sqlite3.connect(recordings / "history.sqlite3")) as history:
            history.executescript(
                """
                CREATE TRIGGER refuse_step_checkpoint BEFORE INSERT ON job_events
                WHEN NEW.kind = 'run_state'
                     AND NEW.payload ->> '$.phase.state' = 'running'
                     AND json_array_length(NEW.payload, '$.steps') > 0
                BEGIN
                    SELECT RAISE(ABORT, 'step checkpoint unavailable');
                END;
                """
            )
        asyncio.run(exercise(url))
