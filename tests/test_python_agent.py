import asyncio
import json
import os
import subprocess
import sys
from base64 import b64encode
from collections.abc import Awaitable, Callable
from contextlib import aclosing
from pathlib import Path

import pytest
from opentelemetry import trace

from examples.python.agent_quickstart import (
    AgentRobotTools,
    Provider,
    run_anthropic,
    run_gemini,
    run_openai,
    run_task,
)
from hebbian_rua import (
    ModelContent,
    RobotOutput,
    RobotToolCall,
    RobotTools,
    RuaClient,
    agent_task,
)
from hebbian_rua.client.contract.server_api import (
    HistoryQuery,
    JobRunCanceled,
    JobRunRunning,
)
from tests.fixture_server import ARM, running_server
from tests.fixture_server_http import scripted_http_server, state_message


@pytest.mark.server
def test_cancelling_python_agent_task_stops_its_running_job(
    server_binary: Path,
) -> None:
    task_id = "cancel-running-agent"
    description = "Verify scoped task cancellation"

    async def exercise(url: str) -> None:
        async with (
            asyncio.timeout(10),
            RuaClient(url) as client,
            aclosing(client.job_run_updates()) as updates,
        ):

            async def move() -> None:
                async with agent_task(
                    client, description, task_id=task_id, report_error=pytest.fail
                ) as task:
                    tools = task.robot_tools(RobotTools(client, ARM))
                    await tools.execute(
                        [
                            RobotToolCall(
                                "slow-move",
                                "run_job",
                                {
                                    "purpose": description,
                                    "steps": [
                                        {
                                            "goal": {
                                                "joints_degrees": [57, -29, 29, 0, 0],
                                            },
                                            "max_joint_speed_degrees_per_second": 3,
                                        }
                                    ],
                                },
                            )
                        ]
                    )

            running = asyncio.create_task(move())
            async for snapshot in updates:
                if snapshot is not None and isinstance(snapshot.phase, JobRunRunning):
                    running.cancel()
                    with pytest.raises(asyncio.CancelledError):
                        await running
                    ended = await client.wait_for_job_run(snapshot.id)
                    assert isinstance(ended.phase, JobRunCanceled)
                    break
            page = await client.read_task_history_events(task_id)
            started, finished = [entry.event for entry in page.events]
            assert started.kind == "task_started"
            assert finished.kind == "task_finished"
            assert finished.outcome == "abandoned"

    with running_server(server_binary) as server:
        asyncio.run(exercise(server.server))


@pytest.mark.server
def test_python_agent_records_a_task_with_an_unknown_arm(
    server_binary: Path,
) -> None:
    task = "hold the workspace pose"

    async def exercise(url: str) -> None:
        async with RuaClient(url) as client:
            with pytest.raises(LookupError, match="no arm unknown"):
                await run_task(
                    client,
                    "openai",
                    "fixture-model",
                    task,
                    "unknown",
                    [],
                    tracer_provider=trace.NoOpTracerProvider(),
                )
            matches = await client.search_history(HistoryQuery(text=task))
            [saved] = matches.tasks
            page = await client.read_task_history_events(saved.task_id)
            started, finished = [item.event for item in page.events]
            assert started.kind == "task_started"
            assert started.description == task
            assert finished.kind == "task_finished"
            assert finished.outcome == "failed"

    with running_server(server_binary) as server:
        asyncio.run(exercise(server.server))


@pytest.mark.parametrize(
    ("model_options", "expected_error"),
    [
        (["--model", "gpt-6.2-astra"], "--provider"),
        (["--provider", "openai"], "--model"),
        (["--provider", "openai", "--model", "gpt-6.2-astra"], "Set OPENAI_API_KEY"),
    ],
)
def test_agent_cli_requires_explicit_model_selection_and_credentials(
    tmp_path: Path, model_options: list[str], expected_error: str
) -> None:
    quickstart = (
        Path(__file__).resolve().parents[1] / "examples/python/agent_quickstart.py"
    )
    result = subprocess.run(
        [
            sys.executable,
            str(quickstart),
            "Describe the robot state.",
            *model_options,
        ],
        cwd=tmp_path,
        env={
            **os.environ,
            "OPENAI_API_KEY": "",
            "ANTHROPIC_API_KEY": "",
            "GEMINI_API_KEY": "",
            "GOOGLE_API_KEY": "",
            "LIVEKIT_URL": "",
            "LIVEKIT_API_KEY": "",
            "LIVEKIT_API_SECRET": "",
            "HEBBIAN_RUA_SERVER_URL": "http://127.0.0.1:1",
        },
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert result.returncode == 2, result.stderr
    assert expected_error in result.stderr


@pytest.mark.server
def test_finish_reports_completion_and_rejects_combined_robot_actions(
    server_binary: Path,
) -> None:
    with running_server(server_binary) as server:

        async def exercise() -> None:
            async with (
                RuaClient(server.server) as client,
            ):
                robot = AgentRobotTools(client, ARM)
                before = await client.arm(ARM).state()
                finish = RobotToolCall(
                    "finish",
                    "finish",
                    {"outcome": "failed", "reason": "Could not complete the task"},
                )
                motion = RobotToolCall(
                    "motion",
                    "run_job",
                    {
                        "purpose": "Check gripper motion",
                        "steps": [{"gripper_opening": 0.5}],
                    },
                )
                rejected = await robot.execute([motion, finish])
                assert [result.call for result in rejected] == [motion, finish]
                for result in rejected:
                    assert result.is_error
                    assert "Call finish alone" in result.text
                assert robot.finish is None
                after = await client.arm(ARM).state()
                assert after.gripper_opening == before.gripper_opening
                assert after.last_command == before.last_command

                malformed = await robot.execute_one(
                    RobotToolCall("malformed", "finish", {})
                )
                assert malformed.is_error
                assert robot.finish is None

                completed = await robot.execute_one(finish)
                assert not completed.is_error
                assert robot.finish is not None
                assert robot.finish.outcome == "failed"
                assert completed.data == {
                    "finished": True,
                    "outcome": "failed",
                    "reason": "Could not complete the task",
                }

        asyncio.run(exercise())


def provider_reply(provider: Provider, first_turn: bool) -> dict[str, object]:
    match provider:
        case "openai":
            output = (
                [
                    {
                        "type": "function_call",
                        "call_id": "observe-1",
                        "name": "observe_robot",
                        "arguments": "{}",
                    }
                ]
                if first_turn
                else []
            )
            return {
                "id": "resp_first" if first_turn else "resp_second",
                "object": "response",
                "model": "gpt-6.2-astra",
                "status": "completed",
                "output": output,
            }
        case "anthropic":
            content = (
                [
                    {
                        "type": "tool_use",
                        "id": "observe-1",
                        "name": "observe_robot",
                        "input": {},
                    }
                ]
                if first_turn
                else [{"type": "text", "text": "Done"}]
            )
            return {
                "id": "msg_first" if first_turn else "msg_second",
                "type": "message",
                "role": "assistant",
                "model": "claude-fable-5-2",
                "stop_reason": "tool_use" if first_turn else "end_turn",
                "content": content,
                "usage": {"input_tokens": 10, "output_tokens": 1},
            }
        case "gemini":
            return {
                "id": "interaction_first" if first_turn else "interaction_second",
                "status": "requires_action" if first_turn else "completed",
                "steps": [
                    {
                        "type": "function_call",
                        "id": "observe-1",
                        "name": "observe_robot",
                        "arguments": {},
                    }
                ]
                if first_turn
                else [],
            }


@pytest.mark.parametrize(
    ("provider", "run_agent", "base_url_variable"),
    [
        ("openai", run_openai, "OPENAI_BASE_URL"),
        ("anthropic", run_anthropic, "ANTHROPIC_BASE_URL"),
        ("gemini", run_gemini, "GOOGLE_GEMINI_BASE_URL"),
    ],
)
def test_python_agent_continues_with_new_tool_results_and_observations(
    provider: Provider,
    run_agent: Callable[[AgentRobotTools, str, str, str], Awaitable[None]],
    base_url_variable: str,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    requests: list[str] = []

    async def respond(
        reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        try:
            headers = (await reader.readuntil(b"\r\n\r\n")).decode().splitlines()
            lengths = [
                int(line.split(":", 1)[1])
                for line in headers
                if line.lower().startswith("content-length:")
            ]
            requests.append((await reader.readexactly(lengths[0])).decode())
            payload = json.dumps(provider_reply(provider, len(requests) == 1)).encode()
            writer.write(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n"
                + f"Content-Length: {len(payload)}\r\n\r\n".encode()
                + payload
            )
            await writer.drain()
        finally:
            writer.close()
            await writer.wait_closed()

    async def capture_observation() -> object:
        sampled_at, frame = (
            (2.0, b"fresh frame") if requests else (1.0, b"initial frame")
        )
        return {
            "status": "observation_captured",
            "state": state_message(sampled_at=sampled_at)["state"],
            "cameras": {
                "table": {
                    "jpeg_base64": b64encode(frame).decode(),
                    "retrieved_between_unix_seconds": [sampled_at, sampled_at + 0.1],
                }
            },
            "missing_optional_cameras": [],
        }

    def format_observation(output: RobotOutput) -> ModelContent:
        assert isinstance(output.data, dict)
        sample = output.data["arms"][0]["sampled_unix_nano"]
        return ModelContent(f"{output.kind} at {sample}", output.cameras)

    model_id = {
        "openai": "gpt-6.2-astra",
        "gemini": "gemini-4-neon",
        "anthropic": "claude-fable-5-2",
    }[provider]

    async def exercise() -> None:
        async with (
            asyncio.timeout(10),
            await asyncio.start_server(respond, "127.0.0.1", 0) as provider_server,
            scripted_http_server(capture_observation=capture_observation) as server,
        ):
            port = provider_server.sockets[0].getsockname()[1]
            monkeypatch.setenv(base_url_variable, f"http://127.0.0.1:{port}")
            monkeypatch.setenv(f"{provider.upper()}_API_KEY", "local-test-key")
            monkeypatch.setenv("GOOGLE_GENAI_USE_VERTEXAI", "false")
            monkeypatch.delenv("GOOGLE_API_KEY", raising=False)
            async with RuaClient(server.url) as client:
                async with agent_task(
                    client,
                    "initial task",
                    report_error=pytest.fail,
                    task_id="provider-fixture-task",
                ) as task:
                    robot = task.robot_tools(
                        AgentRobotTools(
                            client, "follower", cameras=["table"]
                        ).with_output_formatter(format_observation)
                    )
                    robot.task = task
                    await run_agent(robot, "initial task", model_id, "instructions")
                assert all(
                    event["task_id"] == task.id for event in server.history_events
                )
                started, first_turn, result, second_turn, finished = [
                    event["event"] for event in server.history_events
                ]
                assert started["kind"] == "task_started"
                assert finished["kind"] == "task_finished"
                assert first_turn["kind"] == second_turn["kind"] == "model_turn"
                assert first_turn["provider"] == second_turn["provider"] == provider
                assert (
                    first_turn["provider_response_id"]
                    == provider_reply(provider, True)["id"]
                )
                assert (
                    second_turn["provider_response_id"]
                    == provider_reply(provider, False)["id"]
                )
                assert (
                    first_turn["input"][
                        "messages" if provider == "anthropic" else "input"
                    ]
                    == json.loads(requests[0])[
                        "messages" if provider == "anthropic" else "input"
                    ]
                )
                assert first_turn["tool_calls"][0]["tool_call_id"] == "observe-1"
                assert result["tool_call_id"] == "observe-1"
                assert result["turn_id"] == first_turn["turn_id"]
                assert result["result"]["cameras"] == {"table": "ZnJlc2ggZnJhbWU="}
                assert second_turn["tool_calls"] == []
                assert "ZnJlc2ggZnJhbWU=" in json.dumps(second_turn["input"])

    asyncio.run(exercise())

    first, second = requests
    assert "initial task" in first
    assert "observation at 1000000000" in first
    assert "aW5pdGlhbCBmcmFtZQ==" in first
    assert "initial task" not in second
    assert "observation at" not in second
    assert "aW5pdGlhbCBmcmFtZQ==" not in second
    assert "ZnJlc2ggZnJhbWU=" in second

    follow_up = json.loads(second)
    match provider:
        case "openai":
            assert follow_up["previous_response_id"] == "resp_first"
            assert follow_up["input"][0] == {
                "type": "function_call_output",
                "call_id": "observe-1",
                "output": "result at 2000000000",
            }
        case "anthropic":
            assert follow_up["thread"] == {
                "type": "continue",
                "previous_message_id": "msg_first",
            }
            assert follow_up["messages"][0]["content"][0] == {
                "type": "tool_result",
                "tool_use_id": "observe-1",
                "content": "result at 2000000000",
                "is_error": False,
            }
        case "gemini":
            assert follow_up["previous_interaction_id"] == "interaction_first"
            assert follow_up["input"][0] == {
                "type": "function_result",
                "name": "observe_robot",
                "call_id": "observe-1",
                "result": [{"type": "text", "text": "result at 2000000000"}],
                "is_error": False,
            }
