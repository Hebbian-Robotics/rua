"""Robot tools for Anthropic Messages. Install the anthropic extra."""

from collections.abc import Mapping

from anthropic.types import (
    ImageBlockParam,
    Message,
    MessageParam,
    TextBlockParam,
    ToolParam,
    ToolResultBlockParam,
)
from anthropic.types.beta import (
    BetaContentBlockParam,
    BetaMessage,
    BetaMessageParam,
    BetaToolParam,
)
from anthropic.types.content_block_param import ContentBlockParam
from pydantic import TypeAdapter

from hebbian_rua.client.llm.recovery import observe_when_ready
from hebbian_rua.client.llm.robot_tools import RobotTools
from hebbian_rua.client.llm.tool_turn import (
    ModelObservation,
    RobotToolTurn,
    encode_camera,
)
from hebbian_rua.client.llm.types import RobotToolCall

_ASSISTANT_CONTENT = TypeAdapter(list[ContentBlockParam])


class AnthropicRobotTools:
    """Translate robot tools and complete, non-streaming Messages API replies.

    This adapter owns tool_use blocks in the supplied response. For mixed
    toolsets, route calls yourself using the provider-neutral RobotTools API.
    """

    def __init__(self, robot: RobotTools) -> None:
        self.robot = robot

    @property
    def tools(self) -> list[ToolParam]:
        return [
            {
                "name": tool.name,
                "description": tool.description,
                "input_schema": dict[str, object](tool.parameters_schema),
            }
            for tool in self.robot.tools
        ]

    async def observe(
        self, *, wait_for_recovery: bool = False
    ) -> ModelObservation[MessageParam]:
        observation = await observe_when_ready(
            self.robot, wait_for_recovery=wait_for_recovery
        )
        return ModelObservation(
            _image_message(observation.text, observation.cameras), observation.revisions
        )

    async def execute(
        self, response: Message, *, expected_revisions: Mapping[str, int]
    ) -> RobotToolTurn[MessageParam]:
        # WHY: A refusal is a complete reply. Like the thread adapter, run none of its
        # tool calls and return an empty turn so callers stop the loop.
        if response.stop_reason == "refusal":
            return RobotToolTurn([], [])
        if response.stop_reason not in {"tool_use", "end_turn", "stop_sequence"}:
            raise ValueError(
                f"Cannot execute an incomplete model response: {response.stop_reason}"
            )
        calls = [
            RobotToolCall(call_id=block.id, name=block.name, arguments=block.input)
            for block in response.content
            if block.type == "tool_use"
        ]
        # CONSTRAINT: Materialize SDK Iterable fields so history can be reused on later turns.
        content: list[ContentBlockParam] = _ASSISTANT_CONTENT.dump_python(
            _ASSISTANT_CONTENT.validate_python(
                [block.model_dump(exclude_none=True) for block in response.content]
            ),
            mode="json",
        )
        messages: list[MessageParam] = [{"role": "assistant", "content": content}]
        results = await self.robot.execute(calls, expected_revisions=expected_revisions)
        if results:
            outputs: list[ToolResultBlockParam] = [
                {
                    "type": "tool_result",
                    "tool_use_id": result.call.call_id,
                    "content": result.text,
                    "is_error": result.is_error,
                }
                for result in results
            ]
            messages.append({"role": "user", "content": outputs})
        messages.extend(
            _image_message(
                f"Images requested by tool call {result.call.call_id}.\n{result.text}",
                result.cameras,
            )
            for result in results
            if result.cameras
        )
        return RobotToolTurn(messages, results)


class AnthropicThreadRobotTools:
    """Translate robot tools and new inputs for the SDK's Messages thread helper."""

    def __init__(self, robot: RobotTools) -> None:
        self.robot = robot

    @property
    def tools(self) -> list[BetaToolParam]:
        return [
            {
                "name": tool.name,
                "description": tool.description,
                "input_schema": dict[str, object](tool.parameters_schema),
            }
            for tool in self.robot.tools
        ]

    async def observe(
        self, *, wait_for_recovery: bool = False
    ) -> ModelObservation[BetaMessageParam]:
        observation = await observe_when_ready(
            self.robot, wait_for_recovery=wait_for_recovery
        )
        message: BetaMessageParam = {
            "role": "user",
            "content": _observation_blocks(observation.text, observation.cameras),
        }
        return ModelObservation(message, observation.revisions)

    @staticmethod
    def tool_calls(response: BetaMessage) -> list[RobotToolCall]:
        return [
            RobotToolCall(call_id=block.id, name=block.name, arguments=block.input)
            for block in response.content
            if block.type == "tool_use"
        ]

    async def execute(
        self, response: BetaMessage, *, expected_revisions: Mapping[str, int]
    ) -> RobotToolTurn[BetaMessageParam]:
        """Execute a completed reply and return new messages for thread.send()."""
        if response.stop_reason == "refusal":
            return RobotToolTurn([], [])
        if response.stop_reason not in {"tool_use", "end_turn", "stop_sequence"}:
            raise ValueError(
                f"Cannot execute an incomplete model response: {response.stop_reason}"
            )
        calls = self.tool_calls(response)
        results = await self.robot.execute(calls, expected_revisions=expected_revisions)
        content: list[BetaContentBlockParam] = [
            {
                "type": "tool_result",
                "tool_use_id": result.call.call_id,
                "content": result.text,
                "is_error": result.is_error,
            }
            for result in results
        ]
        for result in results:
            if result.cameras:
                content.extend(
                    _observation_blocks(
                        f"Images requested by tool call {result.call.call_id}.\n{result.text}",
                        result.cameras,
                    )
                )
        messages: list[BetaMessageParam] = (
            [{"role": "user", "content": content}] if content else []
        )
        return RobotToolTurn(messages, results)


def _image_message(text: str, cameras: Mapping[str, bytes]) -> MessageParam:
    return {"role": "user", "content": _observation_blocks(text, cameras)}


def _observation_blocks(
    text: str, cameras: Mapping[str, bytes]
) -> list[TextBlockParam | ImageBlockParam]:
    content: list[TextBlockParam | ImageBlockParam] = [{"type": "text", "text": text}]
    for name, jpeg in cameras.items():
        content.append({"type": "text", "text": f"Camera: {name}"})
        content.append(
            {
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/jpeg",
                    "data": encode_camera(jpeg),
                },
            }
        )
    return content
