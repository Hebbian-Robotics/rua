import asyncio
import json
import os
import sys
from base64 import b64encode
from collections.abc import (
    AsyncGenerator,
    Awaitable,
    Callable,
    Generator,
    Mapping,
    Sequence,
)
from contextlib import asynccontextmanager, contextmanager, nullcontext, suppress
from dataclasses import dataclass
from functools import partial
from itertools import count
from typing import TYPE_CHECKING, Annotated, Literal, TypedDict, cast
from uuid import uuid4

from cyclopts import App, Parameter
from opentelemetry import trace
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor
from opentelemetry.trace.propagation.tracecontext import TraceContextTextMapPropagator
from pydantic import BaseModel, ConfigDict, ValidationError, model_validator

from hebbian_rua import (
    AgentTask,
    JobTarget,
    RobotToolCall,
    RobotToolConfiguration,
    RobotToolResult,
    RobotTools,
    RobotToolSpec,
    RuaClient,
    SingleControlGroupJob,
    TaskOutcome,
    agent_task,
)
from hebbian_rua.client.contract.server_api import (
    CommandRefused,
    ControlGroupMode,
    JobTraceContext,
    PlantAccess,
    RejectionReason,
    RobotDescription,
)
from hebbian_rua.client.environment import load_environment
from hebbian_rua.client.llm.robot_tools import CallWrapper
from hebbian_rua.client.llm.tool_catalog import JobAction, RobotToolName
from hebbian_rua.client.rua_client import commands_parented_to
from hebbian_rua.client.server_types import jobs_traced_with

if TYPE_CHECKING:
    from openai.types.chat import (
        ChatCompletionContentPartParam,
        ChatCompletionMessageParam,
        ChatCompletionUserMessageParam,
    )

CLI_HELP = """Build a robot-use agent with OpenAI, Anthropic or Gemini.

Set a model-provider key (OPENAI_API_KEY, ANTHROPIC_API_KEY or GEMINI_API_KEY).
Select one commandable group with --control-group. The agent enables it
before handing the model its motion tools.
Connect to a server with a physical robot whenever available. Reserve simulation
for testing without hardware.
Select available views with --camera wrist --camera overhead.
Use the invite label as the camera name.
Configure LiveKit on the server to watch in Room
viewer at https://hebbian-robotics.github.io/livekit-cameras/.
If LiveKit Cloud is unavailable, run a local LiveKit server or restart the
server with --local-only-no-remote-cameras, then open the RUA example viewer.

The provider stores conversation history. The loop executes the robot tools.
"""

type Provider = Literal["openai", "openai_chat", "anthropic", "gemini"]

command_line = App(help=CLI_HELP, version_flags=())


@contextmanager
def agent_tracer_provider() -> Generator[trace.TracerProvider]:
    if not (
        os.environ.get("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        or os.environ.get("OTEL_EXPORTER_OTLP_ENDPOINT")
    ):
        yield trace.NoOpTracerProvider()
        return

    provider = TracerProvider(
        resource=Resource.create(
            {
                "service.name": os.environ.get(
                    "OTEL_SERVICE_NAME", "hebbian-python-agent"
                )
            }
        )
    )
    provider.add_span_processor(BatchSpanProcessor(OTLPSpanExporter()))
    try:
        yield provider
    finally:
        provider.shutdown()


@contextmanager
def agent_span(
    tracer: trace.Tracer, name: str, attributes: Mapping[str, str | int]
) -> Generator[trace.Span]:
    with tracer.start_as_current_span(
        name,
        attributes=attributes,
        record_exception=False,
        set_status_on_exception=False,
    ) as span:
        try:
            yield span
        except BaseException:
            span.set_status(trace.StatusCode.ERROR)
            raise


class FinishArguments(BaseModel):
    model_config = ConfigDict(extra="forbid")
    outcome: Literal["succeeded", "failed", "unknown"]
    reason: str


TASK_PROGRESS_TOOL = "task_progress"


class PlanStep(BaseModel):
    model_config = ConfigDict(extra="forbid")
    text: str
    status: Literal["pending", "active", "done", "failed"]


class PlanArguments(BaseModel):
    model_config = ConfigDict(extra="forbid")
    steps: list[PlanStep]
    note: str | None = None

    @model_validator(mode="after")
    def limit_active_steps(self) -> "PlanArguments":
        if sum(step.status == "active" for step in self.steps) > 1:
            raise ValueError("A plan may have at most one active step")
        return self


class TaskProgressArguments(BaseModel):
    model_config = ConfigDict(extra="forbid")
    plan: PlanArguments | None = None
    notes: list[str] | None = None


class UnavailableControlGroup(LookupError):
    pass


@dataclass(frozen=True)
class AgentPolicy:
    configuration: RobotToolConfiguration
    instructions: str


def agent_policy(description: RobotDescription, control_group: str) -> AgentPolicy:
    capabilities = description.control_groups.get(control_group)
    if capabilities is None:
        raise UnavailableControlGroup(
            f"The server has no control group {control_group}"
        )

    actions: set[JobAction] = set()
    tools: list[RobotToolName] = ["run_job"]
    instructions = [f"Operate only control group {json.dumps(control_group)}."]
    if capabilities.command_space is not None:
        actions.add(capabilities.command_space.kind)
    elif capabilities.supports_pose_moves:
        actions.add("pose")
        tools.append("preview_pose")
        instructions.append(
            "Use the shared robot frame for Cartesian targets. It moves with the chassis. Preview answers a "
            "specific feasibility question without moving. For a limited move, "
            "pose_limited.advice, when present, describes the shortfall, where "
            "the tool went, and a reachable alternative."
        )
    elif capabilities.supports_joint_moves:
        actions.add("joints")
        instructions.append(
            "For each goal and waypoint, supply joints_degrees as an array of "
            f"length {capabilities.joint_count} in the order "
            f"{json.dumps(capabilities.joint_names)}."
        )
    if capabilities.gripper_access == PlantAccess.commandable:
        actions.add("gripper")
        instructions.append("Set gripper_opening from 0 (closed) to 1 (fully open).")
    if not actions:
        raise UnavailableControlGroup(
            f"Control group {control_group!r} is observation-only. "
            "Select a commandable group with --control-group."
        )
    return AgentPolicy(
        configuration=RobotToolConfiguration(
            job_scope=SingleControlGroupJob(JobTarget(capabilities)),
            job_actions=frozenset(actions),
            tools=(*tools, "stop", "observe_robot"),
        ),
        instructions=" ".join(instructions),
    )


def must_stop_after_tools(results: Sequence[RobotToolResult]) -> bool:
    return any(
        result.halt
        or (result.interrupted and not result.needs_fresh_observation)
        or result.motion_outcome_uncertain
        for result in results
    )


def needs_live_observation(call: RobotToolCall) -> bool:
    if call.name in {TASK_PROGRESS_TOOL, "preview_pose"}:
        return False
    return not (
        call.name == "observe_robot"
        and isinstance(call.arguments, dict)
        and call.arguments.get("source") == "last_job_run"
    )


def next_observation_revisions(
    previous: Mapping[str, int], results: Sequence[RobotToolResult]
) -> Mapping[str, int] | None:
    if any(result.needs_fresh_observation for result in results):
        return None
    live_results = [result for result in results if needs_live_observation(result.call)]
    if not live_results:
        return previous
    # CONSTRAINT: A live observe in a concurrent motion batch can precede motion.
    if len(live_results) == 1 and live_results[0].call.name == "observe_robot":
        return live_results[0].observed_revisions
    return None


class AgentRobotTools(RobotTools):
    task: AgentTask | None = None
    finish: FinishArguments | None = None
    plan: PlanArguments | None = None
    notes: tuple[str, ...] = ()
    tracer_provider: trace.TracerProvider = trace.NoOpTracerProvider()

    async def save_history(self, event: dict[str, object]) -> None:
        if self.task is not None:
            await self.task.record(event)

    @asynccontextmanager
    async def record_model_turn(
        self,
        *,
        provider: Provider,
        model: str,
        response_id: str,
        model_input: object,
        output: object,
        settings: dict[str, object],
        calls: Sequence[RobotToolCall],
        reasoning: Sequence[str],
    ) -> AsyncGenerator[str]:
        turn_id = str(uuid4())
        await self.save_history(
            {
                "kind": "model_turn",
                "turn_id": turn_id,
                "provider": provider,
                "model": model,
                "provider_response_id": response_id,
                "settings": settings,
                "input": model_input,
                "output": output,
                "reasoning_summary": "\n".join(reasoning) if reasoning else None,
                "tool_calls": [
                    {
                        "tool_call_id": call.call_id,
                        "name": call.name,
                        "arguments": call.arguments,
                    }
                    for call in calls
                ],
            }
        )
        with jobs_traced_with(
            JobTraceContext(
                task_id=self.task.id if self.task is not None else None, turn_id=turn_id
            )
        ):
            yield turn_id

    async def save_tool_results(
        self, turn_id: str, results: Sequence[RobotToolResult]
    ) -> None:
        for result in results:
            await self.save_history(
                {
                    "kind": "tool_result",
                    "turn_id": turn_id,
                    "tool_call_id": result.call.call_id,
                    "result": {
                        "text": result.text,
                        "data": result.data,
                        "is_error": result.is_error,
                        "halt": result.halt,
                        "interrupted": result.interrupted,
                        "observed_revisions": result.observed_revisions,
                        "cameras": {
                            name: b64encode(jpeg).decode("ascii")
                            for name, jpeg in result.cameras.items()
                        },
                    },
                }
            )

    @property
    def tracer(self) -> trace.Tracer:
        return self.tracer_provider.get_tracer("hebbian.agent")

    @property
    def tools(self) -> list[RobotToolSpec]:
        return [
            *super().tools,
            RobotToolSpec(
                name=TASK_PROGRESS_TOOL,
                description=(
                    "Keep the task plan and run notes. Pass plan, notes, or both; each "
                    "replaces the whole previous value, and a field you omit is left "
                    "unchanged. Plan steps have text and status (pending, active, done, "
                    "failed). Call with neither field to read back the current plan and "
                    "notes."
                ),
                parameters_schema=TaskProgressArguments.model_json_schema(),
            ),
            RobotToolSpec(
                name="finish",
                description="End the run and report the task outcome. Call alone.",
                parameters_schema=FinishArguments.model_json_schema(),
            ),
        ]

    async def observation_is_stale(self, revisions: Mapping[str, int]) -> bool:
        control_group = await self.server.control_group(self.control_group).state()
        return control_group.revision != revisions.get(
            self.control_group
        ) or control_group.mode in {
            ControlGroupMode.disconnected,
            ControlGroupMode.reconnected,
            ControlGroupMode.faulted,
            ControlGroupMode.disabled,
        }

    async def apply_progress_update(self, call: RobotToolCall) -> RobotToolResult:
        try:
            update = TaskProgressArguments.model_validate(call.arguments)
        except ValidationError as error:
            return RobotToolResult(call, str(error), is_error=True, data=str(error))
        if update.plan is None and update.notes is None:
            snapshot = json.dumps(
                {
                    "plan": self.plan.model_dump(mode="json") if self.plan else None,
                    "notes": list(self.notes),
                }
            )
            return RobotToolResult(call, snapshot, is_error=False, data=snapshot)
        if update.plan is not None:
            self.plan = update.plan
        if update.notes is not None:
            self.notes = tuple(update.notes)
        return RobotToolResult(call, "ok", is_error=False, data="ok")

    async def trace_tool_call(
        self, call: RobotToolCall, execute: Callable[[], Awaitable[RobotToolResult]]
    ) -> RobotToolResult:
        with agent_span(
            self.tracer, f"execute_tool {call.name}", {"gen_ai.tool.name": call.name}
        ) as span:
            headers: dict[str, str] = {}
            TraceContextTextMapPropagator().inject(headers)
            traceparent = headers.get("traceparent")
            parent_command = (
                commands_parented_to(traceparent, headers.get("tracestate"))
                if traceparent is not None
                else nullcontext()
            )
            with parent_command:
                result = await execute()
            if result.is_error:
                span.set_status(trace.StatusCode.ERROR)
            return result

    async def execute(
        self,
        calls: Sequence[RobotToolCall],
        wrap: CallWrapper | None = None,
        *,
        expected_revision: int | None = None,
        expected_revisions: Mapping[str, int] | None = None,
    ) -> list[RobotToolResult]:
        if (
            calls
            and expected_revisions is not None
            and await self.observation_is_stale(expected_revisions)
        ):
            detail = (
                "The control group changed before this batch ran. "
                "Re-evaluate from the fresh observation."
            )
            return [
                RobotToolResult(
                    call,
                    detail,
                    is_error=True,
                    interrupted=True,
                    data=CommandRefused(
                        reason=RejectionReason.stale_revision,
                        detail=detail,
                    ).model_dump(mode="json"),
                )
                for call in calls
            ]
        if not any(call.name == "finish" for call in calls):
            wrap_call = wrap or self.trace_tool_call
            results_by_index: dict[int, RobotToolResult] = {}
            robot_calls: list[tuple[int, RobotToolCall]] = []
            # INVARIANT: Apply progress updates in call order before the robot batch.
            for index, call in enumerate(calls):
                if call.name == TASK_PROGRESS_TOOL:
                    results_by_index[index] = await wrap_call(
                        call, partial(self.apply_progress_update, call)
                    )
                else:
                    robot_calls.append((index, call))
            robot_results = await super().execute(
                [call for _, call in robot_calls],
                wrap_call,
                expected_revision=expected_revision,
                expected_revisions=expected_revisions,
            )
            for (index, _), result in zip(robot_calls, robot_results, strict=True):
                results_by_index[index] = result
            return [results_by_index[index] for index in range(len(calls))]
        with agent_span(
            self.tracer, "execute_tool finish", {"gen_ai.tool.name": "finish"}
        ) as span:
            try:
                if len(calls) != 1:
                    raise ValueError("Call finish alone; this batch was not executed.")
                arguments = FinishArguments.model_validate(calls[0].arguments)
            except ValueError as error:
                span.set_status(trace.StatusCode.ERROR)
                return [
                    RobotToolResult(call, str(error), is_error=True, data=str(error))
                    for call in calls
                ]
            self.finish = arguments
            return [
                RobotToolResult(
                    calls[0],
                    arguments.reason,
                    is_error=False,
                    data={"finished": True, **arguments.model_dump()},
                )
            ]


DEFAULT_OPENAI_MODEL = "gpt-6.3-astra"


async def run_openai(
    robot: AgentRobotTools,
    task: str,
    model: str,
    instructions: str,
    *,
    persistent_reasoning: bool = False,
) -> None:
    from openai import AsyncOpenAI
    from openai.types.responses import ResponseInputItemParam

    from hebbian_rua.client.llm.openai import OpenAIRobotTools

    robot_tools = OpenAIRobotTools(robot)
    pending_input: list[ResponseInputItemParam] = [{"role": "user", "content": task}]
    previous_response_id: str | None = None
    prompt_cache_key = f"hebbian-agent-{uuid4()}"
    tools = robot_tools.tools
    request_tools = [*tools, {"type": "clock"}] if persistent_reasoning else tools
    persistent_settings = (
        {
            "reasoning": {
                "summary": "auto",
                "experimental": {"persistent": {"deadline": "24h"}},
            }
        }
        if persistent_reasoning
        else {}
    )
    async with AsyncOpenAI() as client:
        revisions: Mapping[str, int] | None = None
        for turn_number in count(1):
            if revisions is None or await robot.observation_is_stale(revisions):
                observation = await robot_tools.observe(wait_for_recovery=True)
                pending_input.append(observation.message)
                revisions = observation.revisions
            with agent_span(robot.tracer, "model turn", {"hebbian.turn": turn_number}):
                response = await client.responses.create(
                    model=model,
                    instructions=instructions,
                    tools=tools,
                    background=persistent_reasoning or None,
                    extra_body={"tools": request_tools, **persistent_settings}
                    if persistent_reasoning
                    else None,
                    input=pending_input,
                    previous_response_id=previous_response_id,
                    context_management=[{"type": "compaction"}],
                    store=True,
                    prompt_cache_key=prompt_cache_key,
                )
                try:
                    while response.status in ("queued", "in_progress"):
                        await asyncio.sleep(1)
                        response = await client.responses.retrieve(response.id)
                finally:
                    if response.status in ("queued", "in_progress"):
                        with suppress(Exception):
                            await client.with_options(
                                timeout=5, max_retries=0
                            ).responses.cancel(response.id)
                if response.status in ("failed", "incomplete", "cancelled"):
                    detail = response.incomplete_details or response.error
                    raise RuntimeError(f"OpenAI response {response.status}: {detail}")
            async with robot.record_model_turn(
                provider="openai",
                model=response.model,
                response_id=response.id,
                model_input={
                    "input": pending_input,
                    "instructions": instructions,
                    "tools": request_tools,
                    "previous_response_id": previous_response_id,
                },
                output=response.model_dump(mode="json"),
                settings={
                    "model": model,
                    "context_management": [{"type": "compaction"}],
                    "store": True,
                    **persistent_settings,
                    "prompt_cache_key": prompt_cache_key,
                },
                calls=robot_tools.tool_calls(response),
                reasoning=[
                    summary.text
                    for item in response.output
                    if item.type == "reasoning"
                    for summary in item.summary
                ],
            ) as turn_id:
                turn = await robot_tools.execute(
                    response, expected_revisions=revisions, include_model_output=False
                )
            await robot.save_tool_results(turn_id, turn.results)
            previous_response_id = response.id
            pending_input = turn.messages
            if robot.finish is not None:
                print(robot.finish.reason)
                return
            must_stop = must_stop_after_tools(turn.results)
            if must_stop or not turn.results:
                print(response.output_text)
                report_stop(must_stop)
                return
            revisions = next_observation_revisions(revisions, turn.results)


def next_chat_request(
    history: "Sequence[ChatCompletionMessageParam]",
    live_view: "ChatCompletionMessageParam | None" = None,
) -> "tuple[list[ChatCompletionMessageParam], list[ChatCompletionMessageParam]]":
    # INVARIANT: The request is a copy of the kept history, so appending later
    # replies to the kept history cannot change a request that was recorded.
    retained = without_older_images(history, live_view)
    return retained, list(retained)


def without_older_images(
    history: "Sequence[ChatCompletionMessageParam]",
    live_view: "ChatCompletionMessageParam | None" = None,
) -> "list[ChatCompletionMessageParam]":
    # WHY: The loop resends the whole history, so frames the model already
    # answered would grow every request. Keep the first observation and the
    # newest frames. A job replay can be newer in chat than the last live
    # view, but it cannot replace that view.
    def has_image(message: "ChatCompletionMessageParam") -> bool:
        content = message.get("content")
        return (
            message["role"] == "user"
            and isinstance(content, list)
            and any(part["type"] == "image_url" for part in content)
        )

    roles = [message["role"] for message in history]
    if "assistant" not in roles:
        return list(history)
    first = roles.index("assistant")
    images = [index for index, message in enumerate(history) if has_image(message)]
    newest_image = images[-1] if images else -1
    replies = [index for index in range(newest_image) if roles[index] == "assistant"]
    newest_frames = replies[-1] if replies else -1
    trimmed: list[ChatCompletionMessageParam] = []
    for index, message in enumerate(history):
        content = message.get("content")
        if (
            first < index < newest_frames
            and message is not live_view
            and message["role"] == "user"
            and isinstance(content, list)
        ):
            parts: list[ChatCompletionContentPartParam] = [
                {"type": "text", "text": "(Earlier camera image omitted.)"}
                if part["type"] == "image_url"
                else part
                for part in cast("list[ChatCompletionContentPartParam]", content)
            ]
            older: ChatCompletionUserMessageParam = {"role": "user", "content": parts}
            trimmed.append(older)
        else:
            trimmed.append(message)
    return trimmed


async def run_openai_chat(
    robot: AgentRobotTools, task: str, model: str, instructions: str
) -> None:
    from openai import AsyncOpenAI
    from openai.types.chat import ChatCompletionMessageParam

    from hebbian_rua.client.llm.openai_chat import OpenAIChatRobotTools

    robot_tools = OpenAIChatRobotTools(robot)
    tools = robot_tools.tools
    # Chat Completions keeps no server-side history, so the loop resends it all.
    history: list[ChatCompletionMessageParam] = [
        {"role": "system", "content": instructions},
        {"role": "user", "content": task},
    ]
    live_view: ChatCompletionMessageParam | None = None
    async with AsyncOpenAI() as client:
        revisions: Mapping[str, int] | None = None
        for turn_number in count(1):
            if revisions is None or await robot.observation_is_stale(revisions):
                observation = await robot_tools.observe(wait_for_recovery=True)
                history.append(observation.message)
                live_view = observation.message
                revisions = observation.revisions
            with agent_span(robot.tracer, "model turn", {"hebbian.turn": turn_number}):
                # WHY: Keep the trimmed history, so superseded frames are released
                # instead of only being left out of the request.
                history, sent = next_chat_request(history, live_view)
                completion = await client.chat.completions.create(
                    model=model, messages=sent, tools=tools
                )
            async with robot.record_model_turn(
                provider="openai_chat",
                model=completion.model,
                response_id=completion.id,
                model_input={"messages": sent, "tools": tools},
                output=completion.model_dump(mode="json"),
                settings={"model": model},
                calls=robot_tools.tool_calls(completion),
                reasoning=[],
            ) as turn_id:
                turn = await robot_tools.execute(
                    completion, expected_revisions=revisions
                )
            await robot.save_tool_results(turn_id, turn.results)
            history.extend(turn.messages)
            # INVARIANT: The adapter emits one user message per result with
            # cameras, in call order, after all the tool messages.
            views = (m for m in turn.messages if m["role"] == "user")
            pictured = (result for result in turn.results if result.cameras)
            for view, result in zip(views, pictured, strict=True):
                if result.job_images is None:
                    live_view = view
            if robot.finish is not None:
                print(robot.finish.reason)
                return
            must_stop = must_stop_after_tools(turn.results)
            if must_stop or not turn.results:
                print(completion.choices[0].message.content or "")
                report_stop(must_stop)
                return
            revisions = next_observation_revisions(revisions, turn.results)


async def run_anthropic(
    robot: AgentRobotTools, task: str, model: str, instructions: str
) -> None:
    from anthropic import AsyncAnthropic
    from anthropic.types.beta import BetaMessageParam

    from hebbian_rua.client.llm.anthropic import AnthropicThreadRobotTools

    robot_tools = AnthropicThreadRobotTools(robot)
    pending_input: list[BetaMessageParam] = []
    async with AsyncAnthropic(
        open_telemetry={
            "tracer_provider": robot.tracer_provider,
            "propagation": False,
            "traces": {"content_mode": "metadata_only"},
        }
    ) as client:
        thread = client.beta.messages.thread(
            model=model,
            max_tokens=4096,
            system=instructions,
            tools=robot_tools.tools,
            messages=[{"role": "user", "content": task}],
            cache_control={"type": "ephemeral"},
        )
        revisions: Mapping[str, int] | None = None
        while True:
            if revisions is None or await robot.observation_is_stale(revisions):
                observation = await robot_tools.observe(wait_for_recovery=True)
                pending_input.append(observation.message)
                revisions = observation.revisions
            model_input = {
                **thread.params,
                "messages": [*thread.messages, *pending_input],
                "previous_message_id": thread.previous_message_id,
            }
            response = await thread.send(*pending_input)
            async with robot.record_model_turn(
                provider="anthropic",
                model=response.model,
                response_id=response.id,
                model_input=model_input,
                output=response.model_dump(mode="json"),
                settings={"model": model, "max_tokens": 4096},
                calls=robot_tools.tool_calls(response),
                reasoning=[
                    part.thinking
                    for part in response.content
                    if part.type == "thinking" and part.thinking
                ],
            ) as turn_id:
                turn = await robot_tools.execute(response, expected_revisions=revisions)
            await robot.save_tool_results(turn_id, turn.results)
            pending_input = turn.messages
            if robot.finish is not None:
                print(robot.finish.reason)
                return
            must_stop = must_stop_after_tools(turn.results)
            if must_stop or not turn.results:
                print(
                    "\n".join(
                        block.text for block in response.content if block.type == "text"
                    )
                )
                report_stop(must_stop)
                return
            revisions = next_observation_revisions(revisions, turn.results)


async def run_gemini(
    robot: AgentRobotTools, task: str, model: str, instructions: str
) -> None:
    from google import genai
    from google.genai.interactions import Interaction, ModelParam, StepParam

    from hebbian_rua.client.llm.gemini import GeminiInteractionRobotTools

    class Continuation(TypedDict, total=False):
        previous_interaction_id: str

    robot_tools = GeminiInteractionRobotTools(robot)
    tools = robot_tools.tools
    pending_input: list[StepParam] = [
        {"type": "user_input", "content": [{"type": "text", "text": task}]}
    ]
    continuation: Continuation = {}
    async with genai.Client().aio as client:
        revisions: Mapping[str, int] | None = None
        for turn_number in count(1):
            if revisions is None or await robot.observation_is_stale(revisions):
                observation = await robot_tools.observe(wait_for_recovery=True)
                pending_input.append(observation.message)
                revisions = observation.revisions
            with agent_span(robot.tracer, "model turn", {"hebbian.turn": turn_number}):
                response = await client.interactions.create(
                    model=cast(ModelParam, model),
                    stream=False,
                    system_instruction=instructions,
                    tools=tools,
                    store=True,
                    input=pending_input,
                    **continuation,
                )
            if not isinstance(response, Interaction) or not response.id:
                raise ValueError("Expected a stored, non-streaming Gemini interaction")
            async with robot.record_model_turn(
                provider="gemini",
                model=response.model or model,
                response_id=response.id,
                model_input={
                    "input": pending_input,
                    "system_instruction": instructions,
                    "tools": tools,
                    **continuation,
                },
                output=response.model_dump(mode="json", by_alias=True),
                settings={"model": model, "stream": False, "store": True},
                calls=robot_tools.tool_calls(response),
                reasoning=[
                    summary.text
                    for step in response.steps or ()
                    if step.type == "thought"
                    for summary in step.summary or ()
                    if summary.type == "text" and summary.text
                ],
            ) as turn_id:
                turn = await robot_tools.execute(response, expected_revisions=revisions)
            await robot.save_tool_results(turn_id, turn.results)
            continuation = {"previous_interaction_id": response.id}
            pending_input = turn.messages
            if robot.finish is not None:
                print(robot.finish.reason)
                return
            must_stop = must_stop_after_tools(turn.results)
            if must_stop or not turn.results:
                print(response.output_text or "")
                report_stop(must_stop)
                return
            revisions = next_observation_revisions(revisions, turn.results)


def report_stop(should_stop: bool) -> None:
    if should_stop:
        print("Robot execution stopped after a fault or an uncertain outcome.")


async def run_task(
    server: RuaClient,
    provider: Provider,
    model: str,
    task: str,
    control_group_name: str,
    cameras: list[str],
    *,
    tracer_provider: trace.TracerProvider,
    persistent_reasoning: bool = False,
) -> None:
    async with agent_task(
        server, task, report_error=lambda message: print(message, file=sys.stderr)
    ) as lifecycle:
        description = await server.describe_robot()
        policy = agent_policy(description, control_group_name)
        robot = lifecycle.robot_tools(
            AgentRobotTools(
                server,
                control_group_name,
                optional_cameras=cameras,
                configuration=policy.configuration,
            )
        )
        robot.tracer_provider = tracer_provider
        robot.task = lifecycle
        selected_group = description.control_groups[control_group_name]
        context: dict[str, object] = {
            "control_group": control_group_name,
            "profile": selected_group.profile,
            "description": selected_group.description,
        }
        # WHY: Tool frames and jaw orientation apply only to Cartesian goals.
        if "pose" in policy.configuration.job_actions:
            context["conventions"] = (await robot.context())["conventions"]
        instructions = (
            "Use the robot tools to carry out the task. You are operating in a "
            f"supervised development workspace. {policy.instructions} "
            "Camera image directions depend on the camera pose. Check workspace "
            "clearance before moving. The loop supplies control group state "
            "and available camera images after action batches when "
            "the run continues. Observe can supply an additional view or wait for a "
            "scene change. A stopped_short move settled outside tolerance. Its "
            "completion detail describes the remaining error, which does not identify "
            "the cause on its own. Use the outcome and observations to decide "
            "whether to revise the target or finish. Use task_progress to keep the "
            "task plan and the run's notes. It may accompany robot tools in the "
            "same turn. Call it with no fields to read both back if earlier "
            "turns were summarized away. "
            "Call finish alone to report the task outcome. "
            "Robot context: " + json.dumps(context)
        )
        control_group = server.control_group(control_group_name)
        if (await control_group.state()).mode != ControlGroupMode.holding:
            enabled = await control_group.enable()
            if not enabled.completed:
                raise RuntimeError(
                    f"Could not enable {control_group_name!r}: {enabled}"
                )
        match provider:
            case "openai":
                await run_openai(
                    robot,
                    task,
                    model,
                    instructions,
                    persistent_reasoning=persistent_reasoning,
                )
            case "openai_chat":
                await run_openai_chat(robot, task, model, instructions)
            case "anthropic":
                await run_anthropic(robot, task, model, instructions)
            case "gemini":
                await run_gemini(robot, task, model, instructions)
        if robot.finish is not None:
            lifecycle.outcome = TaskOutcome(robot.finish.outcome)
            lifecycle.detail = robot.finish.reason


def api_key_provider(provider: Provider) -> str:
    # The Chat Completions provider reuses the OpenAI client and its variables.
    return "openai" if provider == "openai_chat" else provider


def configured_api_key(
    provider: Provider, environment: Mapping[str, str]
) -> str | None:
    primary_key = environment.get(f"{api_key_provider(provider).upper()}_API_KEY")
    if primary_key and primary_key.strip():
        return primary_key
    google_key = environment.get("GOOGLE_API_KEY")
    return (
        google_key
        if provider == "gemini" and google_key and google_key.strip()
        else None
    )


@command_line.default
async def main(
    task: str,
    /,
    *,
    provider: Annotated[
        Provider,
        Parameter(
            help="Model provider. openai_chat speaks Chat Completions to "
            "OPENAI_BASE_URL, for Ollama, vLLM or OpenRouter."
        ),
    ],
    model: Annotated[
        str | None, Parameter(help="Model ID. OpenAI defaults to GPT-6.3 Astra.")
    ] = None,
    persistent_reasoning: Annotated[
        bool, Parameter(help="Use GPT-6.3 Astra persistent reasoning.", negative=False)
    ] = False,
    control_group: Annotated[
        str | None,
        Parameter(help="Control group name. Defaults to the server's sole group."),
    ] = None,
    camera: Annotated[
        tuple[str, ...],
        Parameter(
            help="Server camera to show when available. Repeat for multiple cameras.",
            negative=False,
        ),
    ] = (),
    server: Annotated[
        str | None, Parameter(help="RUA API URL. Overrides RUA_API_URL.")
    ] = None,
    record: Annotated[
        bool, Parameter(help="Record the robot session that this run starts.")
    ] = True,
) -> int | None:
    print(
        "Example agent. This script runs a simple agent loop. Extend the example "
        "or use it as a reference for building your own app with the RUA SDK.",
        file=sys.stderr,
        flush=True,
    )
    load_environment()
    model = (
        model.strip()
        if model is not None
        else (DEFAULT_OPENAI_MODEL if provider == "openai" else None)
    )
    if not model:
        command_line.error_console.print("Pass a nonempty model ID with --model")
        return 2
    if persistent_reasoning and (provider != "openai" or model != DEFAULT_OPENAI_MODEL):
        command_line.error_console.print(
            "Persistent reasoning requires GPT-6.3 Astra on OpenAI"
        )
        return 2
    if configured_api_key(provider, os.environ) is None:
        command_line.error_console.print(
            f"Set {api_key_provider(provider).upper()}_API_KEY before running the agent"
        )
        return 2

    with (
        agent_tracer_provider() as tracer_provider,
        agent_span(
            tracer_provider.get_tracer("hebbian.agent"),
            "agent run",
            {
                "gen_ai.provider.name": provider,
                "gen_ai.request.model": model,
            },
        ) as span,
    ):
        span_context = span.get_span_context()
        if span_context.is_valid:
            print(f"Trace ID: {span_context.trace_id:032x}", file=sys.stderr)
        async with RuaClient(
            server,
            bearer_token=os.environ.get("RUA_API_TOKEN"),
        ) as client:
            try:
                control_group_name = await client.resolve_control_group_name(
                    control_group
                )
            except ValueError as error:
                command_line.error_console.print(str(error), markup=False)
                return 2
            try:
                async with client.session(record=record):
                    await run_task(
                        client,
                        provider,
                        model,
                        task,
                        control_group_name,
                        list(camera),
                        tracer_provider=tracer_provider,
                        persistent_reasoning=persistent_reasoning,
                    )
            except UnavailableControlGroup as error:
                command_line.error_console.print(str(error), markup=False)
                return 2
    return None


if __name__ == "__main__":
    command_line()
