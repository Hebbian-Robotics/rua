"""Robot tools for the OpenAI Chat Completions API. Install the openai extra.

Use this for servers that speak Chat Completions but not Responses, such as
Ollama, vLLM, LM Studio, OpenRouter or Groq. Point the OpenAI client at them
with base_url (or OPENAI_BASE_URL). The model must support tool calls, and
image input for camera views.
"""

from collections.abc import Mapping

from openai.types.chat import (
    ChatCompletion,
    ChatCompletionAssistantMessageParam,
    ChatCompletionContentPartParam,
    ChatCompletionFunctionToolParam,
    ChatCompletionMessageFunctionToolCallParam,
    ChatCompletionMessageParam,
)
from openai.types.chat.chat_completion import Choice

from hebbian_rua.client.llm.recovery import observe_when_ready
from hebbian_rua.client.llm.robot_tools import RobotTools
from hebbian_rua.client.llm.tool_turn import (
    ModelObservation,
    RobotToolTurn,
    decode_arguments,
    encode_camera,
)
from hebbian_rua.client.llm.types import RobotToolCall

# WHY: Many compatible servers report "stop" even when the reply has tool calls.
_COMPLETE_FINISH_REASONS = frozenset({"tool_calls", "stop"})


class OpenAIChatRobotTools:
    """Translate robot tools and complete, non-streaming Chat Completions replies.

    Chat Completions keeps no history on the server, so append every turn's
    messages to your own list and send the whole list on the next request.
    This adapter owns the function calls in the supplied completion. For mixed
    toolsets, route calls yourself using the provider-neutral RobotTools API.
    """

    def __init__(self, robot: RobotTools) -> None:
        self.robot = robot

    @property
    def tools(self) -> list[ChatCompletionFunctionToolParam]:
        return [
            {
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": dict[str, object](tool.parameters_schema),
                },
            }
            for tool in self.robot.tools
        ]

    async def observe(
        self, *, wait_for_recovery: bool = False
    ) -> ModelObservation[ChatCompletionMessageParam]:
        observation = await observe_when_ready(
            self.robot, wait_for_recovery=wait_for_recovery
        )
        return ModelObservation(
            _image_message(observation.text, observation.cameras), observation.revisions
        )

    @staticmethod
    def tool_calls(completion: ChatCompletion) -> list[RobotToolCall]:
        return [
            RobotToolCall(
                call_id=call.id,
                name=call.function.name,
                arguments=decode_arguments(call.function.arguments),
            )
            for call in _only_choice(completion).message.tool_calls or ()
            if call.type == "function"
        ]

    async def execute(
        self, completion: ChatCompletion, *, expected_revisions: Mapping[str, int]
    ) -> RobotToolTurn[ChatCompletionMessageParam]:
        choice = _only_choice(completion)
        # WHY: A refusal is a complete reply. Run none of its tool calls and return an
        # empty turn so callers stop the loop, like the other adapters.
        if choice.finish_reason == "content_filter" or choice.message.refusal:
            return RobotToolTurn([], [])
        if choice.finish_reason not in _COMPLETE_FINISH_REASONS:
            raise ValueError(
                f"Cannot execute an incomplete model response: {choice.finish_reason}"
            )
        calls = self.tool_calls(completion)
        messages: list[ChatCompletionMessageParam] = [_assistant_message(completion)]
        results = await self.robot.execute(calls, expected_revisions=expected_revisions)
        messages.extend(
            {
                "role": "tool",
                "tool_call_id": result.call.call_id,
                "content": f"Error: {result.text}" if result.is_error else result.text,
            }
            for result in results
        )
        # CONSTRAINT: Tool messages carry text only, so images follow as user
        # messages after every tool result has answered its call.
        messages.extend(
            _image_message(
                f"Images requested by tool call {result.call.call_id}.\n{result.text}",
                result.cameras,
            )
            for result in results
            if result.cameras
        )
        return RobotToolTurn(messages, results)


def _only_choice(completion: ChatCompletion) -> Choice:
    if len(completion.choices) != 1:
        raise ValueError(
            f"Expected one completion choice, got {len(completion.choices)}; request n=1"
        )
    return completion.choices[0]


def _assistant_message(
    completion: ChatCompletion,
) -> ChatCompletionAssistantMessageParam:
    message = _only_choice(completion).message
    replay: ChatCompletionAssistantMessageParam = {
        "role": "assistant",
        "content": message.content,
    }
    tool_calls: list[ChatCompletionMessageFunctionToolCallParam] = [
        {
            "id": call.id,
            "type": "function",
            "function": {
                "name": call.function.name,
                "arguments": call.function.arguments,
            },
        }
        for call in message.tool_calls or ()
        if call.type == "function"
    ]
    if tool_calls:
        replay["tool_calls"] = tool_calls
    return replay


def _image_message(
    text: str, cameras: Mapping[str, bytes]
) -> ChatCompletionMessageParam:
    content: list[ChatCompletionContentPartParam] = [{"type": "text", "text": text}]
    for name, jpeg in cameras.items():
        content.append({"type": "text", "text": f"Camera: {name}"})
        content.append(
            {
                "type": "image_url",
                "image_url": {
                    "url": f"data:image/jpeg;base64,{encode_camera(jpeg)}",
                    "detail": "auto",
                },
            }
        )
    return {"role": "user", "content": content}
