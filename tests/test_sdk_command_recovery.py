import asyncio
import json
import socket
import sqlite3
import subprocess
from contextlib import closing
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Lock, Thread
from typing import Literal
from urllib.parse import urlsplit
from uuid import UUID, uuid4

import pytest
from opentelemetry import trace

from hebbian_rua import HttpError, RobotToolCall, RobotTools
from hebbian_rua.client.contract.server_api import (
    AgentHistoryEvent,
    CommandRecord,
    HistoryQuery,
    Job,
    JobCompiled,
    JobGripper,
    JobOperator,
    JobRun,
    JobRunCompleted,
    JobStep,
    JobTraceContext,
    OperatorRole,
)
from hebbian_rua.client.rua_client import RuaClient
from hebbian_rua.client.server_types import jobs_traced_with
from tests.fixture_server import (
    CONTROL_GROUP,
    REPOSITORY_ROOT,
    robot_history_database,
    robot_url,
    running_server,
    server_process,
    wait_until_server_live,
)


async def run_python_operation(
    server_url: str, operation: Literal["command", "run_job", "history"]
) -> str:
    if operation == "history":
        event = AgentHistoryEvent.model_validate(
            {
                "event_id": str(uuid4()),
                "task_id": str(uuid4()),
                "occurred_unix_nano": "1",
                "event": {
                    "kind": "task_started",
                    "description": "Check lost acknowledgement",
                },
            }
        )
        async with RuaClient(server_url) as client, client.session(record=False):
            await client.record_agent_history_event(event)
            page = await client.read_task_history_events(event.task_id)
            assert [stored.model_dump(mode="json") for stored in page.events] == [
                event.model_dump(mode="json")
            ]
        return event.event_id
    async with RuaClient(server_url) as client, client.session(record=False):
        control_group = client.control_group(CONTROL_GROUP)
        if operation == "run_job":
            sequence = await control_group.run_job(
                [JobGripper(gripper_opening=1)], purpose="Verify job execution"
            )
            assert isinstance(sequence.phase, JobRunCompleted)
            assert len(sequence.steps) == 1
            return sequence.id
        result = await control_group.stop()
        assert result.completed, result
        assert isinstance(result.record, CommandRecord)
        state = await client.control_group(CONTROL_GROUP).state()
        assert state.last_command is not None
        assert state.last_command.command_id == result.record.command_id
        return result.record.command_id


@pytest.mark.server
@pytest.mark.parametrize(
    ("client", "operation"),
    [
        ("python", "command"),
        ("python", "run_job"),
        ("python", "history"),
        pytest.param("typescript", "command", marks=pytest.mark.typescript),
        pytest.param("typescript", "run_job", marks=pytest.mark.typescript),
        pytest.param("typescript", "compiled_sequence", marks=pytest.mark.typescript),
    ],
)
def test_sdk_recovers_the_original_operation_after_losing_its_reply(
    server_binary: Path,
    client: str,
    operation: Literal["command", "run_job", "compiled_sequence", "history"],
) -> None:
    submission_path = {
        "command": "/commands",
        "run_job": "/job-runs",
        "compiled_sequence": "/job-runs",
        "history": "/history/events",
    }[operation]
    success_status = 200
    with running_server(server_binary) as server:
        upstream_address = urlsplit(server.server)
        robot_path = urlsplit(server.robot).path
        submissions: list[tuple[str, str]] = []
        submissions_lock = Lock()

        class LoseFirstOperationReply(BaseHTTPRequestHandler):
            def forward(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                headers = {
                    name: self.headers[name]
                    for name in (
                        "Content-Type",
                        "Last-Event-ID",
                        "X-RUA-Connection",
                        "X-RUA-Run-Cursor",
                    )
                    if name in self.headers
                }
                upstream = HTTPConnection(
                    upstream_address.hostname or "127.0.0.1",
                    upstream_address.port,
                    timeout=30,
                )
                try:
                    upstream.request(
                        self.command, self.path, body=body, headers=headers
                    )
                    response = upstream.getresponse()
                    if (
                        self.command == "POST"
                        and self.path == robot_path + submission_path
                        and response.status == success_status
                    ):
                        answer_body = response.read()
                        request = json.loads(body)
                        if operation == "command":
                            answer = json.loads(answer_body)
                            operation_id = request["operation_id"]
                            result_id = answer["records"][0]["record"]["command_id"]
                        elif operation == "history":
                            operation_id = result_id = request["event_id"]
                        else:
                            operation_id = request["request_id"]
                            result_id = json.loads(answer_body)
                        with submissions_lock:
                            drop_reply = not submissions
                            submissions.append((operation_id, result_id))
                        if drop_reply:
                            self.connection.shutdown(socket.SHUT_RDWR)
                            return
                        self.send_response(response.status)
                        self.send_header("Content-Type", "application/json")
                        self.end_headers()
                        self.wfile.write(answer_body)
                        return

                    self.send_response(response.status)
                    for name in ("Content-Type", "X-RUA-Run-Cursor"):
                        if value := response.getheader(name):
                            self.send_header(name, value)
                    self.end_headers()
                    while chunk := response.read1(64 * 1024):
                        self.wfile.write(chunk)
                except (BrokenPipeError, ConnectionResetError):
                    pass
                finally:
                    upstream.close()

            do_GET = forward
            do_POST = forward

        with ThreadingHTTPServer(("127.0.0.1", 0), LoseFirstOperationReply) as proxy:
            proxy_thread = Thread(target=proxy.serve_forever)
            proxy_thread.start()
            try:
                proxy_url = f"http://127.0.0.1:{proxy.server_port}"
                if client == "python":
                    assert operation != "compiled_sequence"
                    result_id = asyncio.run(
                        asyncio.wait_for(
                            run_python_operation(proxy_url, operation), timeout=15
                        )
                    )
                else:
                    run = subprocess.run(
                        [
                            "pnpm",
                            "exec",
                            "tsx",
                            "--conditions=development",
                            "typescript-client/tests/simulated-command-recovery.ts",
                            proxy_url + robot_path,
                            CONTROL_GROUP,
                            operation,
                        ],
                        cwd=REPOSITORY_ROOT,
                        stdout=subprocess.PIPE,
                        text=True,
                        check=True,
                        timeout=15,
                    )
                    result_id = run.stdout
            finally:
                proxy.shutdown()
                proxy_thread.join()

        assert len(submissions) >= 2
        assert set(submissions) == {(submissions[0][0], result_id)}
        if operation != "command":
            assert result_id == submissions[0][0]


@pytest.mark.server
def test_execution_handle_recovers_after_server_restart_at_same_url(
    server_binary: Path,
    tmp_path: Path,
) -> None:
    recordings = tmp_path / "recordings"
    # WHY: A restarted server on the same machine keeps its robot IDs.
    workspace_database = tmp_path / "workspaces.sqlite3"
    turn = AgentHistoryEvent.model_validate(
        {
            "event_id": str(uuid4()),
            "task_id": "restart-recovery-task",
            "occurred_unix_nano": "1730000000000000000",
            "event": {
                "kind": "model_turn",
                "turn_id": "turn-1",
                "provider": "example",
                "model": "fixture",
                "provider_response_id": "response-1",
                "settings": {"temperature": 0},
                "input": [{"role": "user", "content": "Open the gripper"}],
                "output": {},
                "reasoning_summary": "The control group is ready.",
            },
        }
    )
    context = JobTraceContext.model_validate(
        {
            "task_id": turn.task_id,
            "turn_id": "turn-1",
            "tool_call_id": "gripper-1",
            "trace": {
                "traceparent": "00-11223344556677889900aabbccddeeff-1122334455667788-01"
            },
        }
    )

    async def check() -> None:
        with server_process(
            server_binary,
            recordings_directory=recordings,
            workspace_database=workspace_database,
        ) as original:
            url = original.http_server()
            wait_until_server_live(url)
            async with RuaClient(url) as client, client.session(record=False):
                await client.record_agent_history_event(turn)
                await client.record_agent_history_event(turn)
                await client.control_group(CONTROL_GROUP).enable()
                job = Job(
                    steps=[
                        JobStep(
                            control_groups={
                                CONTROL_GROUP: JobGripper(gripper_opening=1)
                            }
                        )
                    ]
                )
                operator = JobOperator(
                    holder=OperatorRole.agent, label="restart recovery"
                )
                execution = await client.start_job_execution(
                    job,
                    trace_context=context,
                    operator=operator,
                    purpose="Verify job execution",
                )
                completed = await execution.wait()
                assert isinstance(completed.phase, JobRunCompleted)
                assert completed.steps[0][0].record.trace_context == context.trace
                original.stop()
                with server_process(
                    server_binary,
                    recordings_directory=recordings,
                    workspace_database=workspace_database,
                    http_address=urlsplit(url).netloc,
                ) as replacement:
                    assert replacement.http_server() == url
                    await asyncio.to_thread(wait_until_server_live, url)
                    async with (
                        RuaClient(url) as replacement_client,
                        replacement_client.session(record=False),
                    ):
                        assert (
                            await replacement_client.inspect_run(execution.id)
                            == completed
                        )
                        events = await replacement_client.read_task_history_events(
                            turn.task_id
                        )
                        assert [
                            stored.model_dump(mode="json") for stored in events.events
                        ] == [turn.model_dump(mode="json")]
                        saved = await replacement_client.inspect_execution_trace(
                            execution.id
                        )
                        assert saved.submission.trace_context == context
                        matches = await replacement_client.search_history(
                            HistoryQuery(
                                text="ARM ready",
                                model="fixture",
                                operator=OperatorRole.agent,
                            )
                        )
                        assert [task.task_id for task in matches.tasks] == [
                            turn.task_id
                        ]
                        assert [job.run_id for job in matches.jobs] == [execution.id]
                        unmatched = await replacement_client.search_history(
                            HistoryQuery(
                                text="ARM ready",
                                model="fixture",
                                operator=OperatorRole.manual,
                            )
                        )
                        assert not unmatched.tasks
                        assert not unmatched.jobs
                        assert (
                            await replacement_client.control_group(
                                CONTROL_GROUP
                            ).enable()
                        ).completed
                        replayed = await replacement_client.start_job_execution(
                            job,
                            operation_id=UUID(execution.id),
                            trace_context=context,
                            operator=operator,
                            purpose="Verify job execution",
                        )
                        assert replayed.id == execution.id
                        assert await replayed.wait() == completed
                        with pytest.raises(HttpError) as conflict:
                            await replacement_client.start_job_execution(
                                job,
                                operation_id=UUID(execution.id),
                                purpose="Different work",
                            )
                        assert conflict.value.status == 409
                    assert await execution.status() == completed
                    assert await execution.wait() == completed
                    await execution.cancel()

    asyncio.run(check())


@pytest.mark.server
def test_retry_explains_a_restart_before_job_acceptance(
    server_binary: Path, tmp_path: Path
) -> None:
    recordings = tmp_path / "recordings"
    job = Job(
        steps=[JobStep(control_groups={CONTROL_GROUP: JobGripper(gripper_opening=0.4)})]
    )
    request_id = uuid4()
    purpose = "Verify interrupted submission recovery"

    async def check() -> None:
        with server_process(server_binary, recordings_directory=recordings) as original:
            await asyncio.to_thread(wait_until_server_live, original.http_server())
            with closing(
                sqlite3.connect(robot_history_database(recordings))
            ) as journal:
                journal.execute("""
                    CREATE TRIGGER fail_acceptance_checkpoint BEFORE INSERT ON job_events
                    WHEN NEW.kind IN ('run_state', 'rejected')
                    BEGIN
                        SELECT RAISE(ABORT, 'simulated interruption before acceptance');
                    END
                """)
                journal.commit()
            async with (
                RuaClient(original.http_server()) as client,
                client.session(record=False),
            ):
                assert (await client.control_group(CONTROL_GROUP).enable()).completed
                with pytest.raises(HttpError) as unconfirmed:
                    await client.start_job_execution(
                        job, purpose=purpose, operation_id=request_id
                    )
                assert unconfirmed.value.status == 503
            original.crash()

        with server_process(
            server_binary, recordings_directory=recordings
        ) as replacement:
            await asyncio.to_thread(wait_until_server_live, replacement.http_server())
            async with (
                RuaClient(replacement.http_server()) as client,
                client.session(record=False),
            ):
                with pytest.raises(
                    HttpError, match="restarted before the first job step"
                ) as interrupted:
                    await client.start_job_execution(
                        job, purpose=purpose, operation_id=request_id
                    )
                assert interrupted.value.status == 409
                trace = await client.inspect_execution_trace(str(request_id))
                assert trace.run is None
                assert trace.rejection is not None

    asyncio.run(asyncio.wait_for(check(), timeout=30))


@pytest.mark.server
def test_job_recovers_as_unattempted_when_dispatch_checkpoint_cannot_commit(
    server_binary: Path, tmp_path: Path
) -> None:
    recordings = tmp_path / "recordings"
    job = Job(
        steps=[JobStep(control_groups={CONTROL_GROUP: JobGripper(gripper_opening=0.4)})]
    )
    request_id = uuid4()

    async def check() -> None:
        with server_process(server_binary, recordings_directory=recordings) as server:
            url = server.http_server()
            await asyncio.to_thread(wait_until_server_live, url)
            with closing(
                sqlite3.connect(robot_history_database(recordings))
            ) as journal:
                journal.execute("""
                    CREATE TRIGGER fail_dispatch_checkpoint BEFORE INSERT ON job_events
                    WHEN NEW.kind = 'run_state'
                      AND json_extract(NEW.payload, '$.phase.state') <> 'preparing'
                    BEGIN
                        SELECT RAISE(ABORT, 'simulated checkpoint write failure');
                    END
                """)
                journal.commit()
            async with RuaClient(url) as client, client.session(record=False):
                assert (await client.control_group(CONTROL_GROUP).enable()).completed
                initial = await client.control_group(CONTROL_GROUP).state()
                execution = await client.start_job_execution(
                    job, operation_id=request_id, purpose="Verify dispatch gate"
                )
                assert execution.id == str(request_id)
                result = await execution.wait()
                assert result.phase.state == "stopped"
                assert result.phase.failure.stage == "dispatch_not_started"
                assert result.steps == []
                assert (
                    await client.control_group(CONTROL_GROUP).state()
                ).gripper_opening == initial.gripper_opening
            server.crash()

        with closing(sqlite3.connect(robot_history_database(recordings))) as journal:
            journal.execute("DROP TRIGGER fail_dispatch_checkpoint")
            journal.commit()
        with server_process(
            server_binary, recordings_directory=recordings
        ) as replacement:
            url = replacement.http_server()
            await asyncio.to_thread(wait_until_server_live, url)
            async with RuaClient(url) as client, client.session(record=False):
                stopped = await client.wait_for_job_run(str(request_id))
                assert stopped.phase.state == "stopped"
                assert stopped.phase.failure.stage == "dispatch_not_started"
                assert (await client.control_group(CONTROL_GROUP).enable()).completed
                continuation = await client.continue_job_execution(
                    str(request_id), job, purpose="Run the step that was not sent"
                )
                result = await continuation.wait()
                assert result.phase.state == "completed"
                assert result.continuation is not None
                assert result.continuation.parent_attempted_steps == 0
                assert [
                    control_group.control_group for control_group in result.steps[0]
                ] == [CONTROL_GROUP]

    asyncio.run(asyncio.wait_for(check(), timeout=35))


@pytest.mark.server
def test_two_arm_job_recovers_by_id_after_losing_reply_and_server(
    server_binary: Path, tmp_path: Path
) -> None:
    request_id = str(uuid4())
    profile = REPOSITORY_ROOT / "examples/mujoco_sim/profiles/bimanual.toml"
    recordings = tmp_path / "recordings"
    control_groups = ("left", "right")
    submission = {
        "request_id": request_id,
        "purpose": "Verify interrupted coordinated motion is never replayed",
        "program": {
            "kind": "source",
            "job": {
                "steps": [
                    {
                        "control_groups": {
                            control_group: {
                                "kind": "move",
                                "max_joint_speed": 0.05,
                                "goal": {
                                    "kind": "joints",
                                    "joints": [pan, -0.5, 0.5, 0, 0],
                                },
                            }
                            for control_group, pan in zip(
                                control_groups, [0.3, -0.3], strict=True
                            )
                        }
                    },
                    {
                        "control_groups": {
                            "left": {"kind": "gripper", "gripper_opening": 0.2}
                        }
                    },
                ],
            },
        },
    }

    def submit(url: str, *, discard_response: bool) -> str | None:
        robot_path = urlsplit(robot_url(url)).path
        with closing(HTTPConnection(urlsplit(url).netloc, timeout=10)) as http:
            http.request("GET", f"{robot_path}/instance")
            instance = json.loads(http.getresponse().read())["id"]
            http.request(
                "POST",
                f"{robot_path}/session/connect",
                json.dumps({"client": "Raw HTTP client", "record": False}),
                {"Content-Type": "application/json"},
            )
            connection_id = json.loads(http.getresponse().read())["connection_id"]
            http.request(
                "POST",
                f"{robot_path}/job-runs",
                json.dumps({**submission, "server_instance_id": instance}),
                {
                    "Content-Type": "application/json",
                    "X-RUA-Connection": connection_id,
                },
            )
            response = http.getresponse()
            assert response.status == 200, response.reason
            return None if discard_response else json.loads(response.read())

    async def enable_control_groups(client: RuaClient) -> None:
        for control_group in control_groups:
            result = await client.control_group(control_group).enable()
            assert result.completed, result

    async def check() -> None:
        with server_process(
            server_binary,
            profile=profile,
            control_groups=control_groups,
            recordings_directory=recordings,
        ) as original:
            url = original.http_server()
            await asyncio.to_thread(wait_until_server_live, url)
            async with RuaClient(url) as client, client.session(record=False):
                await enable_control_groups(client)
                await asyncio.to_thread(submit, url, discard_response=True)
                async with asyncio.timeout(5):
                    while True:
                        checkpoint = await client.inspect_execution_trace(request_id)
                        if (
                            checkpoint.run is not None
                            and checkpoint.run.phase.state == "running"
                            and checkpoint.run.steps
                        ):
                            break
                        await asyncio.sleep(0.025)

                original.crash()

        with server_process(
            server_binary,
            profile=profile,
            control_groups=control_groups,
            recordings_directory=recordings,
            http_address=urlsplit(url).netloc,
        ) as replacement:
            assert replacement.http_server() == url
            await asyncio.to_thread(wait_until_server_live, url)
            async with RuaClient(url) as client, client.session(record=False):
                await enable_control_groups(client)
                before = await client.state()
                await client.cancel_job_run(request_id)
                unknown_id = str(uuid4())
                await client.cancel_job_run(unknown_id)
                with pytest.raises(HttpError) as unknown:
                    await client.inspect_execution_trace(unknown_id)
                assert unknown.value.status == 404
                assert (
                    await asyncio.to_thread(submit, url, discard_response=False)
                    == request_id
                )
                recovered = await client.wait_for_job_run(request_id)
                assert recovered.phase.state == "stopped"
                assert recovered.phase.failure.stage == "admission_unknown"
                assert [
                    (entry.control_group, entry.record.phase.kind)
                    for entry in recovered.steps[0]
                ] == [("left", "outcome_unknown"), ("right", "outcome_unknown")]
                after = await client.state()
                assert [
                    control_group.last_command
                    for control_group in before.control_groups
                ] == [
                    control_group.last_command for control_group in after.control_groups
                ]
                assert await client.inspect_run(request_id) == recovered
                remaining = Job(
                    steps=[
                        JobStep(
                            control_groups={"left": JobGripper(gripper_opening=0.2)}
                        )
                    ]
                )
                with pytest.raises(
                    HttpError, match="Observe every control group"
                ) as stale:
                    await client.continue_job_execution(
                        request_id,
                        remaining,
                        purpose="Continue after observing the scene",
                    )
                assert stale.value.status == 409
                left = next(
                    control_group
                    for control_group in after.control_groups
                    if control_group.control_group == "left"
                )
                continued = await client.continue_job_execution(
                    request_id,
                    remaining,
                    expected_revisions={"left": left.revision},
                    purpose="Continue after observing the scene",
                )
                finished = await continued.wait()
                assert finished.id != request_id
                assert finished.phase.state == "completed"
                assert finished.continuation is not None
                assert finished.continuation.prior_job_run_id == request_id
                assert finished.continuation.parent_attempted_steps == 1
                assert [
                    [entry.control_group for entry in step] for step in finished.steps
                ] == [["left"]]

    asyncio.run(check())


@pytest.mark.server
def test_python_jobs_inherit_trace_at_each_dispatch(server_binary: Path) -> None:
    trace_id = int("11223344556677889900aabbccddeeff", 16)
    span_id = int("1122334455667788", 16)
    parent = trace.NonRecordingSpan(
        trace.SpanContext(
            trace_id=trace_id,
            span_id=span_id,
            is_remote=False,
            trace_flags=trace.TraceFlags(trace.TraceFlags.SAMPLED),
        )
    )
    expected_parent = f"00-{trace_id:032x}-{span_id:016x}-01"
    context = JobTraceContext(task_id="task-a", turn_id="turn-b")
    explicit_metadata = JobTraceContext(
        task_id="explicit-task", turn_id="explicit-turn", tool_call_id="compile-tool"
    )

    async def exercise(url: str) -> None:
        async with RuaClient(url) as client, client.session(record=False):
            robot = RobotTools(client, CONTROL_GROUP)
            with jobs_traced_with(context), trace.use_span(parent):
                [result] = await robot.execute(
                    [
                        RobotToolCall(
                            "tool-c",
                            "run_job",
                            {
                                "purpose": "Check gripper motion",
                                "steps": [{"gripper_opening": 0.8}],
                            },
                        ),
                    ]
                )
                assert not result.is_error
                source_run = JobRun.model_validate(result.data)
                replacement = Job(
                    steps=[
                        JobStep(
                            control_groups={
                                CONTROL_GROUP: JobGripper(gripper_opening=0.6)
                            }
                        ),
                    ]
                )
                continuation = await client.continue_job_execution(
                    source_run.id,
                    replacement,
                    purpose="Verify job execution",
                )
                continued = await continuation.wait()
                compiled = await client.compile_job(replacement)
                assert isinstance(compiled, JobCompiled)
                execution = await client.start_compiled_job_execution(
                    compiled.artifact.compilation_id,
                    purpose="Verify job execution",
                )
                compiled_run = await execution.wait()
                explicit_execution = await client.start_compiled_job_execution(
                    compiled.artifact.compilation_id,
                    trace_context=explicit_metadata,
                    purpose="Verify job execution",
                )
                explicit_run = await explicit_execution.wait()
            for run, expected_context in (
                (source_run, context.model_copy(update={"tool_call_id": "tool-c"})),
                (continued, context),
                (compiled_run, context),
                (explicit_run, explicit_metadata),
            ):
                assert run.phase.state == "completed"
                saved = await client.inspect_execution_trace(run.id)
                metadata = saved.submission.trace_context
                assert metadata is not None
                assert metadata.task_id == expected_context.task_id
                assert metadata.turn_id == expected_context.turn_id
                assert metadata.tool_call_id == expected_context.tool_call_id
                assert metadata.trace is not None
                assert metadata.trace.traceparent == expected_parent
                assert run.steps[0][0].record.trace_context == metadata.trace

    with running_server(server_binary) as server:
        asyncio.run(exercise(server.server))
