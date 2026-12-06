import asyncio
import json
import os
import subprocess
import sys
from collections.abc import Awaitable, Callable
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
from hebbian_rua import ModelContent, RobotOutput, RobotToolCall, RuaClient
from hebbian_rua.client.contract.server_api import HistoryQuery
from hebbian_rua.client.server_types import LeaseHeldElsewhere
from tests.fixture_server import ARM, running_server
from tests.fixture_server_http import scripted_http_server


@pytest.mark.server
def test_python_agent_records_a_task_that_cannot_acquire_control(
    server_binary: Path,
) -> None:
    task = "hold the workspace pose"

    async def exercise(url: str) -> None:
        async with (
            RuaClient(url) as owner,
            owner.holding_lease("occupied") as _,
            RuaClient(url) as client,
        ):
            with pytest.raises(LeaseHeldElsewhere):
                await run_task(
                    client,
                    "openai",
                    "fixture-model",
                    task,
                    ARM,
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
    ("arguments", "required_flag"),
    [
        (["--model", "gpt-6.2-astra"], "--provider"),
        (["--provider", "openai"], "--model"),
    ],
)
def test_agent_cli_requires_provider_and_model(
    arguments: list[str], required_flag: str
) -> None:
    script = Path(__file__).resolve().parents[1] / "examples/python/agent_quickstart.py"
    result = subprocess.run(
        [sys.executable, str(script), "Describe the server", *arguments],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode != 0
    assert required_flag in result.stderr


def test_agent_cli_requires_provider_key_before_connecting(tmp_path: Path) -> None:
    quickstart = (
        Path(__file__).resolve().parents[1] / "examples/python/agent_quickstart.py"
    )
    result = subprocess.run(
        [
            sys.executable,
            str(quickstart),
            "Describe the robot state.",
            "--provider",
            "openai",
            "--model",
            "gpt-6.2-astra",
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
    assert "Set OPENAI_API_KEY" in result.stderr


@pytest.mark.server
def test_finish_reports_completion_and_rejects_combined_robot_actions(
    server_binary: Path,
) -> None:
    with running_server(server_binary) as server:

        async def exercise() -> None:
            async with (
                RuaClient(server.server) as client,
                client.holding_lease("example finish") as lease,
            ):
                robot = AgentRobotTools(client, lease, ARM)
                before = await client.arm(ARM).state()
                finish = RobotToolCall(
                    "finish",
                    "finish",
                    {"outcome": "failed", "reason": "Could not complete the task"},
                )
                rejected = await robot.execute(
                    [
                        RobotToolCall(
                            "motion",
                            "run_job",
                            {
                                "purpose": "Check gripper motion",
                                "steps": [{"gripper_opening": 0.5}],
                            },
                        ),
                        finish,
                    ]
                )
                assert all(result.is_error for result in rejected)
                assert robot.finish is None
                after = await client.arm(ARM).state()
                assert after.gripper_opening == before.gripper_opening
                assert after.last_command == before.last_command

                malformed = await robot.execute(
                    [RobotToolCall("malformed", "finish", {})]
                )
                assert malformed[0].is_error
                assert robot.finish is None

                completed = await robot.execute([finish])
                assert not completed[0].is_error
                assert robot.finish is not None
                assert robot.finish.outcome == "failed"
                assert completed[0].data == {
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

    def format_observation(output: RobotOutput) -> ModelContent:
        if output.kind == "observation":
            return ModelContent("initial server state", {"table": b"initial frame"})
        return ModelContent("fresh server state", {"table": b"fresh frame"})

    model_id = {
        "openai": "gpt-6.2-astra",
        "gemini": "gemini-4-neon",
        "anthropic": "claude-fable-5-2",
    }[provider]

    async def exercise() -> None:
        async with (
            asyncio.timeout(10),
            await asyncio.start_server(respond, "127.0.0.1", 0) as provider_server,
            scripted_http_server() as server,
        ):
            port = provider_server.sockets[0].getsockname()[1]
            monkeypatch.setenv(base_url_variable, f"http://127.0.0.1:{port}")
            monkeypatch.setenv(f"{provider.upper()}_API_KEY", "local-test-key")
            monkeypatch.setenv("GOOGLE_GENAI_USE_VERTEXAI", "false")
            monkeypatch.delenv("GOOGLE_API_KEY", raising=False)
            server.grant_lease.set()
            async with (
                RuaClient(server.url) as client,
                client.holding_lease("model loop test") as lease,
            ):
                robot = AgentRobotTools(
                    client, lease, "follower"
                ).with_output_formatter(format_observation)
                robot.task_id = "provider-fixture-task"
                await run_agent(robot, "initial task", model_id, "instructions")
                assert all(
                    event["task_id"] == robot.task_id for event in server.history_events
                )
                first_turn, result, second_turn = [
                    event["event"] for event in server.history_events
                ]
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
    assert "aW5pdGlhbCBmcmFtZQ==" in first
    assert "initial task" not in second
    assert "initial server state" not in second
    assert "aW5pdGlhbCBmcmFtZQ==" not in second
    assert "ZnJlc2ggZnJhbWU=" in second

    follow_up = json.loads(second)
    match provider:
        case "openai":
            assert follow_up["previous_response_id"] == "resp_first"
            assert follow_up["input"][0] == {
                "type": "function_call_output",
                "call_id": "observe-1",
                "output": "fresh server state",
            }
        case "anthropic":
            assert follow_up["thread"] == {
                "type": "continue",
                "previous_message_id": "msg_first",
            }
            assert follow_up["messages"][0]["content"][0] == {
                "type": "tool_result",
                "tool_use_id": "observe-1",
                "content": "fresh server state",
                "is_error": False,
            }
        case "gemini":
            assert follow_up["previous_interaction_id"] == "interaction_first"
            assert follow_up["input"][0] == {
                "type": "function_result",
                "name": "observe_robot",
                "call_id": "observe-1",
                "result": [{"type": "text", "text": "fresh server state"}],
                "is_error": False,
            }
