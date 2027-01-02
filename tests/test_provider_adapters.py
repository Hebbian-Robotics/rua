import asyncio
import json
from typing import Literal

import pytest
from anthropic.types import Message, MessageParam
from anthropic.types.beta import BetaMessage, BetaMessageParam
from google.genai import types
from openai.types.chat import ChatCompletion
from openai.types.responses import Response

from hebbian_rua import (
    ModelContent,
    RobotOutput,
    RobotToolCall,
    RobotToolConfiguration,
    RobotToolResult,
    RobotTools,
    RuaClient,
    default_formatter,
)
from hebbian_rua.client.llm.anthropic import (
    AnthropicRobotTools,
    AnthropicThreadRobotTools,
)
from hebbian_rua.client.llm.gemini import GeminiRobotTools
from hebbian_rua.client.llm.openai import OpenAIRobotTools
from hebbian_rua.client.llm.openai_chat import OpenAIChatRobotTools
from hebbian_rua.client.llm.tool_turn import RobotToolTurn
from tests.fixture_server_http import scripted_http_server

type Provider = Literal["openai", "openai_chat", "anthropic", "gemini"]


def openai_response(*, incomplete: bool = False) -> Response:
    return Response.model_validate(
        {
            "id": "response-1",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "status": "incomplete" if incomplete else "completed",
            "parallel_tool_calls": True,
            "tool_choice": "auto",
            "tools": [],
            "output": [
                {
                    "type": "reasoning",
                    "id": "reasoning-1",
                    "summary": [{"type": "summary_text", "text": "Inspect the robot"}],
                    "encrypted_content": "reasoning-state",
                },
                {
                    "type": "function_call",
                    "call_id": "first",
                    "name": "observe_robot",
                    "arguments": "{}",
                },
                {
                    "type": "function_call",
                    "call_id": "second",
                    "name": "observe_robot",
                    "arguments": "{}",
                },
                {
                    "type": "function_call",
                    "call_id": "invalid",
                    "name": "run_job",
                    "arguments": "{",
                },
            ],
        }
    )


def openai_chat_completion(
    *,
    finish_reason: str = "tool_calls",
    refusal: str | None = None,
    choices: int = 1,
) -> ChatCompletion:
    def call(call_id: str, name: str, arguments: str) -> dict[str, object]:
        return {
            "id": call_id,
            "type": "function",
            "function": {"name": name, "arguments": arguments},
        }

    choice = {
        "index": 0,
        "finish_reason": finish_reason,
        "message": {
            "role": "assistant",
            "content": "Inspect the robot",
            "refusal": refusal,
            "tool_calls": [
                call("first", "observe_robot", "{}"),
                call("second", "observe_robot", "{}"),
                call("invalid", "run_job", "{"),
            ],
        },
    }
    return ChatCompletion.model_validate(
        {
            "id": "completion-1",
            "object": "chat.completion",
            "created": 0,
            "model": "test-model",
            "choices": [{**choice, "index": index} for index in range(choices)],
        }
    )


def anthropic_response(*, incomplete: bool = False) -> Message:
    return Message.model_validate(
        {
            "id": "message-1",
            "type": "message",
            "role": "assistant",
            "model": "test-model",
            "stop_reason": "max_tokens" if incomplete else "tool_use",
            "usage": {"input_tokens": 1, "output_tokens": 1},
            "content": [
                {
                    "type": "thinking",
                    "thinking": "Inspect the robot",
                    "signature": "thinking-signature",
                },
                {
                    "type": "tool_use",
                    "id": "first",
                    "name": "observe_robot",
                    "input": {},
                },
                {
                    "type": "tool_use",
                    "id": "second",
                    "name": "observe_robot",
                    "input": {},
                },
                {
                    "type": "tool_use",
                    "id": "invalid",
                    "name": "run_job",
                    "input": {},
                },
            ],
        }
    )


def gemini_response(
    *, incomplete: bool = False, second_id: str | None = "second"
) -> types.GenerateContentResponse:
    def call(call_id: str | None, name: str) -> types.Part:
        return types.Part(
            function_call=types.FunctionCall(id=call_id, name=name, args={})
        )

    content = types.Content(
        role="model",
        parts=[
            types.Part(
                text="Inspect the robot",
                thought=True,
                thought_signature=b"thought-signature",
            ),
            call("first", "observe_robot"),
            call(second_id, "observe_robot"),
            call("invalid", "run_job"),
        ],
    )
    reason = types.FinishReason.MAX_TOKENS if incomplete else types.FinishReason.STOP
    return types.GenerateContentResponse(
        candidates=[types.Candidate(finish_reason=reason, content=content)]
    )


@pytest.mark.parametrize("provider", ["openai", "openai_chat", "anthropic", "gemini"])
def test_provider_turn_preserves_history_correlation_and_robot_errors(
    provider: Provider,
) -> None:
    async def exercise() -> None:
        async with (
            scripted_http_server() as server,
            RuaClient(server.url) as client,
        ):
            selected_images = {
                "Job run move image 1: table, +0.250s, motion": b"first",
                "table": b"current",
            }

            def custom_formatter(output: RobotOutput) -> ModelContent:
                if isinstance(output.data, dict) and "control_groups" in output.data:
                    return ModelContent('{"arms":"selected by user"}', selected_images)
                return default_formatter(output)

            robot = RobotTools(
                client,
                "follower",
                configuration=RobotToolConfiguration(
                    tools=("observe_robot", "run_job")
                ),
            ).with_output_formatter(custom_formatter)
            match provider:
                case "openai":
                    adapter = OpenAIRobotTools(robot)
                    captured = await adapter.observe()
                    with pytest.raises(ValueError, match="incomplete"):
                        await adapter.execute(
                            openai_response(incomplete=True),
                            expected_revisions=captured.revisions,
                        )
                    turn = await adapter.execute(
                        openai_response(), expected_revisions=captured.revisions
                    )
                    observation, messages = json.loads(
                        json.dumps((captured.message, turn.messages))
                    )
                    assert messages[0]["type"] == "reasoning"
                    assert messages[0]["encrypted_content"] == "reasoning-state"
                    outputs = [
                        message
                        for message in messages
                        if message.get("type") == "function_call_output"
                    ]
                    result_ids = [output["call_id"] for output in outputs]
                    assert "Invalid input" in outputs[-1]["output"]
                    for message in (observation, messages[-1]):
                        assert message.get("role") == "user"
                        blocks = message["content"]
                        assert blocks[1] == {
                            "type": "input_text",
                            "text": "Camera: Job run move image 1: table, +0.250s, motion",
                        }
                        assert (
                            blocks[2]["image_url"] == "data:image/jpeg;base64,Zmlyc3Q="
                        )
                        assert blocks[3] == {
                            "type": "input_text",
                            "text": "Camera: table",
                        }
                        assert (
                            blocks[4]["image_url"]
                            == "data:image/jpeg;base64,Y3VycmVudA=="
                        )
                    assert (
                        json.loads(outputs[0]["output"])["arms"] == "selected by user"
                    )
                case "openai_chat":
                    adapter = OpenAIChatRobotTools(robot)
                    captured = await adapter.observe()
                    with pytest.raises(ValueError, match="incomplete"):
                        await adapter.execute(
                            openai_chat_completion(finish_reason="length"),
                            expected_revisions=captured.revisions,
                        )
                    turn = await adapter.execute(
                        openai_chat_completion(), expected_revisions=captured.revisions
                    )
                    observation, messages = json.loads(
                        json.dumps((captured.message, turn.messages))
                    )
                    assert messages[0]["role"] == "assistant"
                    assert messages[0]["content"] == "Inspect the robot"
                    assert [call["id"] for call in messages[0]["tool_calls"]] == [
                        "first",
                        "second",
                        "invalid",
                    ]
                    outputs = [
                        message for message in messages if message["role"] == "tool"
                    ]
                    # INVARIANT: Every call is answered before any image message follows.
                    assert [message["role"] for message in messages[1:4]] == [
                        "tool",
                        "tool",
                        "tool",
                    ]
                    result_ids = [output["tool_call_id"] for output in outputs]
                    assert "Invalid input" in outputs[-1]["content"]
                    for message in (observation, messages[-1]):
                        assert message.get("role") == "user"
                        blocks = message["content"]
                        assert blocks[1] == {
                            "type": "text",
                            "text": "Camera: Job run move image 1: table, +0.250s, motion",
                        }
                        assert (
                            blocks[2]["image_url"]["url"]
                            == "data:image/jpeg;base64,Zmlyc3Q="
                        )
                        assert blocks[3] == {"type": "text", "text": "Camera: table"}
                        assert (
                            blocks[4]["image_url"]["url"]
                            == "data:image/jpeg;base64,Y3VycmVudA=="
                        )
                    assert (
                        json.loads(outputs[0]["content"])["arms"] == "selected by user"
                    )
                case "anthropic":
                    adapter = AnthropicRobotTools(robot)
                    captured = await adapter.observe()
                    with pytest.raises(ValueError, match="incomplete"):
                        await adapter.execute(
                            anthropic_response(incomplete=True),
                            expected_revisions=captured.revisions,
                        )
                    turn = await adapter.execute(
                        anthropic_response(), expected_revisions=captured.revisions
                    )
                    observation, messages = json.loads(
                        json.dumps((captured.message, turn.messages))
                    )
                    assert (
                        messages[0]["content"][0]["signature"] == "thinking-signature"
                    )
                    outputs = messages[1]["content"]
                    result_ids = [output["tool_use_id"] for output in outputs]
                    assert outputs[-1]["is_error"]
                    for message in (observation, messages[-1]):
                        assert message.get("role") == "user"
                        blocks = message["content"]
                        assert blocks[1] == {
                            "type": "text",
                            "text": "Camera: Job run move image 1: table, +0.250s, motion",
                        }
                        assert blocks[2]["source"]["data"] == "Zmlyc3Q="
                        assert blocks[3] == {"type": "text", "text": "Camera: table"}
                        assert blocks[4]["source"]["data"] == "Y3VycmVudA=="
                    assert (
                        json.loads(outputs[0]["content"])["arms"] == "selected by user"
                    )
                case "gemini":
                    adapter = GeminiRobotTools(robot)
                    captured = await adapter.observe()
                    with pytest.raises(ValueError, match="incomplete"):
                        await adapter.execute(
                            gemini_response(incomplete=True),
                            expected_revisions=captured.revisions,
                        )
                    with pytest.raises(ValueError, match="ID"):
                        await adapter.execute(
                            gemini_response(second_id=None),
                            expected_revisions=captured.revisions,
                        )
                    response = gemini_response()
                    turn = await adapter.execute(
                        response, expected_revisions=captured.revisions
                    )
                    assert response.candidates
                    assert turn.messages[0] == response.candidates[0].content
                    messages = [message.model_dump() for message in turn.messages]
                    assert (
                        messages[0]["parts"][0]["thought_signature"]
                        == b"thought-signature"
                    )
                    outputs = [
                        part["function_response"] for part in messages[1]["parts"]
                    ]
                    result_ids = [output["id"] for output in outputs]
                    assert outputs[0]["name"] == outputs[1]["name"] == "observe_robot"
                    assert "error" in outputs[-1]["response"]
                    for observation in (captured.message, turn.messages[-1]):
                        assert observation.role == "user"
                        assert observation.parts is not None
                        assert (
                            observation.parts[1].text
                            == "Camera: Job run move image 1: table, +0.250s, motion"
                        )
                        assert observation.parts[2].inline_data is not None
                        assert observation.parts[2].inline_data.data == b"first"
                        assert observation.parts[3].text == "Camera: table"
                        assert observation.parts[4].inline_data is not None
                        assert observation.parts[4].inline_data.data == b"current"
                    assert (
                        outputs[0]["response"]["result"]["arms"] == "selected by user"
                    )
            assert result_ids == [
                "first",
                "second",
                "invalid",
            ]
            assert isinstance(turn.results[0].data, dict)
            assert isinstance(turn.results[0].data["control_groups"], list)
            assert [result.is_error for result in turn.results] == [
                False,
                False,
                True,
            ]
            assert not turn.should_stop

    asyncio.run(asyncio.wait_for(exercise(), timeout=10))


@pytest.mark.parametrize("adapter_kind", ["messages", "thread"])
def test_anthropic_refusal_runs_no_tools_and_ends_the_turn(
    adapter_kind: Literal["messages", "thread"],
) -> None:
    async def exercise() -> None:
        async with (
            scripted_http_server() as server,
            RuaClient(server.url) as client,
        ):
            robot = RobotTools(
                client,
                "follower",
                configuration=RobotToolConfiguration(
                    tools=("observe_robot", "run_job")
                ),
            )
            adapter = (
                AnthropicRobotTools(robot)
                if adapter_kind == "messages"
                else AnthropicThreadRobotTools(robot)
            )
            captured = await adapter.observe()

            async def execute(
                stop_reason: str,
            ) -> RobotToolTurn[MessageParam] | RobotToolTurn[BetaMessageParam]:
                fields = anthropic_response().model_dump()
                fields["stop_reason"] = stop_reason
                if isinstance(adapter, AnthropicRobotTools):
                    return await adapter.execute(
                        Message.model_validate(fields),
                        expected_revisions=captured.revisions,
                    )
                return await adapter.execute(
                    BetaMessage.model_validate(fields),
                    expected_revisions=captured.revisions,
                )

            # WHY: The same tool_use blocks must run when the reply is not a refusal.
            control = await execute("tool_use")
            assert [result.call.call_id for result in control.results] == [
                "first",
                "second",
                "invalid",
            ]

            refused = await execute("refusal")
            assert refused.results == []
            assert refused.messages == []
            assert not refused.should_stop

    asyncio.run(asyncio.wait_for(exercise(), timeout=10))


@pytest.mark.parametrize(
    "refused",
    [
        openai_chat_completion(finish_reason="content_filter"),
        openai_chat_completion(refusal="I can't help with that."),
    ],
)
def test_openai_chat_refusal_runs_no_tools_and_ends_the_turn(
    refused: ChatCompletion,
) -> None:
    async def exercise() -> None:
        async with (
            scripted_http_server() as server,
            RuaClient(server.url) as client,
        ):
            adapter = OpenAIChatRobotTools(
                RobotTools(
                    client,
                    "follower",
                    configuration=RobotToolConfiguration(
                        tools=("observe_robot", "run_job")
                    ),
                )
            )
            captured = await adapter.observe()
            # WHY: The same tool calls must run when the reply is not a refusal.
            control = await adapter.execute(
                openai_chat_completion(), expected_revisions=captured.revisions
            )
            assert len(control.results) == 3

            turn = await adapter.execute(refused, expected_revisions=captured.revisions)
            assert turn.results == []
            assert turn.messages == []

    asyncio.run(asyncio.wait_for(exercise(), timeout=10))


def test_openai_chat_accepts_tool_calls_with_a_stop_finish_reason() -> None:
    completion = openai_chat_completion(finish_reason="stop")
    assert [call.call_id for call in OpenAIChatRobotTools.tool_calls(completion)] == [
        "first",
        "second",
        "invalid",
    ]


def test_openai_chat_rejects_more_than_one_choice() -> None:
    with pytest.raises(ValueError, match="n=1"):
        OpenAIChatRobotTools.tool_calls(openai_chat_completion(choices=2))


@pytest.mark.parametrize(
    ("halt", "interrupted", "should_stop"),
    [
        (False, False, False),
        (True, False, True),
        (False, True, True),
    ],
)
def test_turn_stops_for_faults_and_uncertain_execution(
    halt: bool, interrupted: bool, should_stop: bool
) -> None:
    result = RobotToolResult(
        RobotToolCall("call", "observe_robot", {}),
        "error",
        data="error",
        is_error=True,
        halt=halt,
        interrupted=interrupted,
    )
    turn: RobotToolTurn[str] = RobotToolTurn([], [result])
    assert turn.should_stop is should_stop
