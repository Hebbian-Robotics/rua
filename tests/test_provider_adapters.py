import asyncio
import json
from typing import Literal

import pytest
from anthropic.types import Message
from anthropic.types.beta import BetaMessage
from google.genai import types
from google.genai.interactions import Interaction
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
from hebbian_rua.client.llm.gemini import GeminiInteractionRobotTools, GeminiRobotTools
from hebbian_rua.client.llm.openai import OpenAIRobotTools
from hebbian_rua.client.llm.tool_turn import RobotToolTurn
from tests.fixture_station_http import scripted_http_station

type Provider = Literal["openai", "anthropic", "gemini"]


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
                    "name": "set_arm_gripper",
                    "arguments": "{",
                },
            ],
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
                    "name": "set_arm_gripper",
                    "input": {},
                },
            ],
        }
    )


def gemini_response(*, incomplete: bool = False) -> types.GenerateContentResponse:
    return types.GenerateContentResponse(
        candidates=[
            types.Candidate(
                finish_reason=types.FinishReason.MAX_TOKENS
                if incomplete
                else types.FinishReason.STOP,
                content=types.Content(
                    role="model",
                    parts=[
                        types.Part(
                            text="Inspect the robot",
                            thought=True,
                            thought_signature=b"thought-signature",
                        ),
                        types.Part(
                            function_call=types.FunctionCall(
                                id="first", name="observe_robot", args={}
                            )
                        ),
                        # CONSTRAINT: Older Gemini models can omit IDs, even for repeated tool names.
                        types.Part(
                            function_call=types.FunctionCall(
                                name="observe_robot", args={}
                            )
                        ),
                        types.Part(
                            function_call=types.FunctionCall(
                                id="invalid", name="set_arm_gripper", args={}
                            )
                        ),
                    ],
                ),
            )
        ]
    )


@pytest.mark.parametrize("provider", ["openai", "anthropic", "gemini"])
def test_provider_turn_preserves_history_correlation_and_robot_errors(
    provider: Provider,
) -> None:
    async def exercise() -> None:
        async with scripted_http_station() as station:
            station.grant_lease.set()
            async with (
                RuaClient(station.url) as client,
                client.holding_lease("provider adapter test") as lease,
            ):
                selected_images = {
                    "Sequence move image 1: table, +0.250s, motion": b"first",
                    "table": b"current",
                }

                def custom_formatter(output: RobotOutput) -> ModelContent:
                    content = default_formatter(output)
                    if (
                        output.kind == "result"
                        and isinstance(output.data, dict)
                        and "arms" in output.data
                    ):
                        return ModelContent(
                            json.dumps({"arms": "selected by user"}),
                            dict(selected_images),
                        )
                    if output.kind == "observation":
                        return ModelContent(
                            content.text,
                            dict(selected_images),
                        )
                    return content

                robot = RobotTools(
                    client,
                    lease,
                    "follower",
                    configuration=RobotToolConfiguration(
                        tools=(
                            "run_job",
                            "preview_pose",
                            "move_arms",
                            "set_arm_gripper",
                            "rehome",
                            "stop",
                            "observe_robot",
                        )
                    ),
                ).with_output_formatter(custom_formatter)
                match provider:
                    case "openai":
                        adapter = OpenAIRobotTools(robot)
                        captured = await adapter.observe()
                        observation = captured.message
                        assert observation.get("role") == "user"
                        blocks = json.loads(json.dumps(observation))["content"]
                        assert blocks[1] == {
                            "type": "input_text",
                            "text": "Camera: Sequence move image 1: table, +0.250s, motion",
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
                        with pytest.raises(ValueError, match="incomplete"):
                            await adapter.execute(
                                openai_response(incomplete=True),
                                expected_revisions=captured.revisions,
                            )
                        turn = await adapter.execute(
                            openai_response(), expected_revisions=captured.revisions
                        )
                        messages = json.loads(json.dumps(turn.messages))
                        assert messages[0]["type"] == "reasoning"
                        assert messages[0]["encrypted_content"] == "reasoning-state"
                        outputs = [
                            message
                            for message in messages
                            if message.get("type") == "function_call_output"
                        ]
                        assert [output["call_id"] for output in outputs] == [
                            "first",
                            "second",
                            "invalid",
                        ]
                        assert "Invalid input" in outputs[-1]["output"]
                        assert (
                            messages[-1]["content"][1]["text"]
                            == "Camera: Sequence move image 1: table, +0.250s, motion"
                        )
                        assert (
                            messages[-1]["content"][2]["image_url"]
                            == "data:image/jpeg;base64,Zmlyc3Q="
                        )
                        assert (
                            json.loads(outputs[0]["output"])["arms"]
                            == "selected by user"
                        )
                    case "anthropic":
                        adapter = AnthropicRobotTools(robot)
                        captured = await adapter.observe()
                        observation = captured.message
                        assert observation.get("role") == "user"
                        blocks = json.loads(json.dumps(observation))["content"]
                        assert blocks[1] == {
                            "type": "text",
                            "text": "Camera: Sequence move image 1: table, +0.250s, motion",
                        }
                        assert blocks[2]["source"]["data"] == "Zmlyc3Q="
                        assert blocks[3] == {"type": "text", "text": "Camera: table"}
                        assert blocks[4]["source"]["data"] == "Y3VycmVudA=="
                        with pytest.raises(ValueError, match="incomplete"):
                            await adapter.execute(
                                anthropic_response(incomplete=True),
                                expected_revisions=captured.revisions,
                            )
                        turn = await adapter.execute(
                            anthropic_response(), expected_revisions=captured.revisions
                        )
                        messages = json.loads(json.dumps(turn.messages))
                        assistant_blocks = list(messages[0]["content"])
                        assert assistant_blocks[0]["signature"] == "thinking-signature"
                        outputs = list(messages[1]["content"])
                        assert [output["tool_use_id"] for output in outputs] == [
                            "first",
                            "second",
                            "invalid",
                        ]
                        assert outputs[-1]["is_error"]
                        assert (
                            messages[-1]["content"][1]["text"]
                            == "Camera: Sequence move image 1: table, +0.250s, motion"
                        )
                        assert (
                            messages[-1]["content"][2]["source"]["data"] == "Zmlyc3Q="
                        )
                        assert (
                            json.loads(outputs[0]["content"])["arms"]
                            == "selected by user"
                        )
                    case "gemini":
                        adapter = GeminiRobotTools(robot)
                        captured = await adapter.observe()
                        observation = captured.message
                        assert observation.role == "user"
                        assert observation.parts is not None
                        assert (
                            observation.parts[1].text
                            == "Camera: Sequence move image 1: table, +0.250s, motion"
                        )
                        assert observation.parts[2].inline_data is not None
                        assert observation.parts[2].inline_data.data == b"first"
                        assert observation.parts[3].text == "Camera: table"
                        assert observation.parts[4].inline_data is not None
                        assert observation.parts[4].inline_data.data == b"current"
                        with pytest.raises(ValueError, match="incomplete"):
                            await adapter.execute(
                                gemini_response(incomplete=True),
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
                        assert [output["id"] for output in outputs] == [
                            "first",
                            None,
                            "invalid",
                        ]
                        assert (
                            outputs[0]["name"] == outputs[1]["name"] == "observe_robot"
                        )
                        assert "error" in outputs[-1]["response"]
                        assert (
                            messages[-1]["parts"][1]["text"]
                            == "Camera: Sequence move image 1: table, +0.250s, motion"
                        )
                        assert (
                            messages[-1]["parts"][2]["inline_data"]["data"] == b"first"
                        )
                        assert (
                            outputs[0]["response"]["result"]["arms"]
                            == "selected by user"
                        )
                assert isinstance(turn.results[0].data, dict)
                assert isinstance(turn.results[0].data["arms"], list)
                assert len(turn.results) == 3
                assert [result.is_error for result in turn.results] == [
                    False,
                    False,
                    True,
                ]
                assert not turn.should_stop

    asyncio.run(asyncio.wait_for(exercise(), timeout=10))


@pytest.mark.parametrize("provider", ["openai", "anthropic", "gemini"])
def test_stored_provider_turn_sends_only_new_results_and_camera_frames(
    provider: Provider,
) -> None:
    async def exercise() -> None:
        async with scripted_http_station() as station:
            station.grant_lease.set()
            async with (
                RuaClient(station.url) as client,
                client.holding_lease("stored provider adapter test") as lease,
            ):

                def format_observation(output: RobotOutput) -> ModelContent:
                    if (
                        output.kind == "result"
                        and isinstance(output.data, dict)
                        and "arms" in output.data
                    ):
                        return ModelContent(
                            "fresh robot state", {"table": b"fresh frame"}
                        )
                    return default_formatter(output)

                robot = RobotTools(client, lease, "follower").with_output_formatter(
                    format_observation
                )
                revisions = (await robot.observe()).revisions
                match provider:
                    case "openai":
                        turn = await OpenAIRobotTools(robot).execute(
                            openai_response(),
                            expected_revisions=revisions,
                            include_model_output=False,
                        )
                        messages = json.loads(json.dumps(turn.messages))
                        assert all(
                            message.get("type") == "function_call_output"
                            or message.get("role") == "user"
                            for message in messages
                        )
                        result_ids = [
                            message["call_id"]
                            for message in messages
                            if message.get("type") == "function_call_output"
                        ]
                    case "anthropic":
                        turn = await AnthropicThreadRobotTools(robot).execute(
                            BetaMessage.model_validate(
                                anthropic_response().model_dump()
                            ),
                            expected_revisions=revisions,
                        )
                        messages = json.loads(json.dumps(turn.messages))
                        assert [message["role"] for message in messages] == ["user"]
                        result_ids = [
                            block["tool_use_id"]
                            for block in messages[0]["content"]
                            if block["type"] == "tool_result"
                        ]
                    case "gemini":
                        turn = await GeminiInteractionRobotTools(robot).execute(
                            Interaction.model_validate(
                                {
                                    "id": "interaction-1",
                                    "status": "requires_action",
                                    "steps": [
                                        {
                                            "type": "function_call",
                                            "id": call_id,
                                            "name": name,
                                            "arguments": {},
                                        }
                                        for call_id, name in (
                                            ("first", "observe_robot"),
                                            ("second", "observe_robot"),
                                            ("invalid", "set_arm_gripper"),
                                        )
                                    ],
                                }
                            ),
                            expected_revisions=revisions,
                        )
                        messages = json.loads(json.dumps(turn.messages))
                        assert all(
                            message["type"] in {"function_result", "user_input"}
                            for message in messages
                        )
                        result_ids = [
                            message["call_id"]
                            for message in messages
                            if message["type"] == "function_result"
                        ]
                assert result_ids == ["first", "second", "invalid"]
                assert [result.is_error for result in turn.results] == [
                    False,
                    False,
                    True,
                ]
                serialized_messages = json.dumps(messages)
                assert "fresh robot state" in serialized_messages
                assert "ZnJlc2ggZnJhbWU=" in serialized_messages

    asyncio.run(asyncio.wait_for(exercise(), timeout=10))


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
