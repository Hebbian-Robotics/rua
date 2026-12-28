import asyncio
import json
import math
from collections.abc import Iterator
from contextlib import AsyncExitStack
from pathlib import Path

import pytest

from hebbian_rua import angular_degrees, angular_radians, joint_radians, position_metres
from hebbian_rua.client.llm.robot_tools import RobotTools
from hebbian_rua.client.llm.tool_catalog import (
    RobotToolConfiguration,
    all_robot_tool_capabilities,
    create_robot_tool_catalog,
)
from hebbian_rua.client.llm.types import RobotToolCall, RobotToolResult, RobotToolSpec
from hebbian_rua.client.rua_client import RuaClient
from tests.fixture_server import CONTROL_GROUP
from tests.fixture_server_http import command_record, scripted_http_server

# CONSTRAINT: The JSON Schema keywords the tools use today, all accepted by the Anthropic,
# OpenAI and Gemini APIs. A new keyword fails here, so someone checks it against
# all three providers before a model ever sees it.
PROVIDER_COMPATIBLE_KEYWORDS = {
    "$defs",
    "$ref",
    "additionalProperties",
    "anyOf",
    "const",
    "default",
    "description",
    "discriminator",
    "enum",
    "exclusiveMinimum",
    "items",
    "maxItems",
    "maximum",
    "minItems",
    "minProperties",
    "minimum",
    "oneOf",
    "properties",
    "required",
    "title",
    "type",
}


def schema_keywords(schema: object) -> set[str]:
    if isinstance(schema, list):
        return set().union(*(schema_keywords(item) for item in schema))
    if not isinstance(schema, dict):
        return set()
    keywords = set(schema)
    for keyword, value in schema.items():
        if keyword in {"properties", "$defs"}:
            keywords |= set().union(*(schema_keywords(v) for v in value.values()))
        elif keyword not in {"discriminator", "default", "const", "enum"}:
            keywords |= schema_keywords(value)
    return keywords


@pytest.mark.parametrize(
    "tool",
    create_robot_tool_catalog(all_robot_tool_capabilities()),
    ids=lambda tool: tool.name,
)
def test_every_tool_schema_stays_within_what_all_providers_accept(
    tool: RobotToolSpec,
) -> None:
    properties = tool.parameters_schema["properties"]
    assert isinstance(properties, dict)
    assert "kind" not in properties
    assert schema_keywords(tool.parameters_schema) <= PROVIDER_COMPATIBLE_KEYWORDS


@pytest.fixture
def robot() -> Iterator[RobotTools]:
    runner = asyncio.Runner()
    stack = AsyncExitStack()

    async def connect() -> RuaClient:
        server = await stack.enter_async_context(scripted_http_server())
        return await stack.enter_async_context(RuaClient(server.url))

    client = runner.run(connect())
    yield RobotTools(
        client,
        CONTROL_GROUP,
        configuration=RobotToolConfiguration(
            tools=(
                "run_job",
                "preview_pose",
                "rehome",
                "stop",
                "observe_robot",
            )
        ),
    )
    runner.run(stack.aclose())
    runner.close()


def test_mistakes_come_back_as_errors_the_model_can_fix(robot: RobotTools) -> None:
    results = asyncio.run(
        robot.execute(
            [
                RobotToolCall("unknown", "fly", {}),
                RobotToolCall(
                    "invalid",
                    "run_job",
                    {
                        "purpose": "Check gripper motion",
                        "steps": [
                            {"goal": {"kind": "pose", "position_mm": [200, 0, 50]}}
                        ],
                    },
                ),
                RobotToolCall(
                    "invalid-opening",
                    "run_job",
                    {
                        "purpose": "Check jaw motion",
                        "steps": [{"gripper_opening": "half"}],
                    },
                ),
            ]
        )
    )
    assert all(result.is_error for result in results)
    assert "fly" in results[0].text
    assert "orientation" in results[1].text
    assert "half" in results[2].text
    ambiguous_units = asyncio.run(
        robot.execute(
            [
                RobotToolCall(
                    "old-position",
                    "preview_pose",
                    {"poses": [{"pose": {"position": [0.2, 0, 0.05]}}]},
                ),
                RobotToolCall(
                    "old-joints",
                    "run_job",
                    {
                        "purpose": "Check joints",
                        "steps": [{"goal": {"joints": [0, 0, 0, 0, 0]}}],
                    },
                ),
                RobotToolCall(
                    "old-speed",
                    "run_job",
                    {
                        "purpose": "Check jaw speed",
                        "steps": [{"gripper_opening": 0.5, "max_joint_speed": 1}],
                    },
                ),
            ]
        )
    )
    assert all(
        result.is_error and "explicit model units" in result.text
        for result in ambiguous_units
    )
    kind = asyncio.run(robot.execute([RobotToolCall("kind", "stop", {"kind": "stop"})]))
    assert kind[0].is_error
    assert "kind" in kind[0].text


def test_custom_description_is_scoped_to_one_model_tool_view(robot: RobotTools) -> None:
    customized = RobotTools(
        robot.server,
        CONTROL_GROUP,
        descriptions={"rehome": "Return to the inspection pose"},
        configuration=robot.configuration,
    )
    assert {tool.name: tool.description for tool in customized.tools} == {
        **{tool.name: tool.description for tool in robot.tools},
        "rehome": "Return to the inspection pose",
    }
    assert "Return to the inspection pose" not in {
        tool.description for tool in robot.tools
    }


@pytest.mark.parametrize(
    ("failure", "interrupted", "completed_record"),
    [
        (
            {
                "stage": "admission_unknown",
                "step": 0,
                "detail": "No dispatch receipt",
            },
            True,
            False,
        ),
        (
            {"stage": "authority", "step": 0, "detail": "Authority was lost"},
            True,
            True,
        ),
        ({"stage": "runtime", "step": 0, "detail": "Runtime stopped"}, True, False),
        (
            {
                "stage": "admission",
                "step": 0,
                "reason": "control_group_busy",
                "detail": "The control group is busy",
            },
            False,
            False,
        ),
    ],
    ids=(
        "uncertain-admission",
        "authority-loss-with-completed-record",
        "runtime-failure",
        "real-refusal",
    ),
)
def test_rehome_preserves_terminal_job_failures(
    failure: dict[str, object], interrupted: bool, completed_record: bool
) -> None:
    steps = (
        [
            [
                {
                    "control_group": CONTROL_GROUP,
                    "record": command_record("rehome-command", "2000000000"),
                }
            ]
        ]
        if completed_record
        else []
    )
    run = {
        "continuation": None,
        "id": "scripted-job-run",
        "compilation_id": None,
        "control_groups": [CONTROL_GROUP],
        "requested_steps": [{"control_groups": {CONTROL_GROUP: {"kind": "rehome"}}}],
        "phase": {"state": "stopped", "failure": failure},
        "steps": steps,
    }

    async def exercise() -> RobotToolResult:
        async with (
            scripted_http_server(job_run=run) as server,
            RuaClient(server.url) as client,
        ):
            tools = RobotTools(
                client,
                CONTROL_GROUP,
                configuration=RobotToolConfiguration(tools=("rehome",)),
            )
            return await tools.execute_one(RobotToolCall("rehome", "rehome", {}))

    result = asyncio.run(exercise())
    assert result.interrupted is interrupted
    if interrupted:
        data = result.data
        assert isinstance(data, dict)
        assert data["id"] == "scripted-job-run"
        phase = data["phase"]
        assert isinstance(phase, dict)
        assert phase["failure"] == failure
        recorded_steps = data["steps"]
        assert isinstance(recorded_steps, list)
        if completed_record:
            assert len(recorded_steps) == 1
            group_records = recorded_steps[0]
            assert isinstance(group_records, list)
            assert len(group_records) == 1
            control_group_record = group_records[0]
            assert isinstance(control_group_record, dict)
            record_data = control_group_record["record"]
            assert isinstance(record_data, dict)
            assert record_data["command_id"] == "rehome-command"
            record_phase = record_data["phase"]
            assert isinstance(record_phase, dict)
            completion = record_phase["completion"]
            assert isinstance(completion, dict)
            assert completion["outcome"] == "completed"
        else:
            assert recorded_steps == []
    else:
        assert result.data == {
            "status": "refused",
            "reason": "control_group_busy",
            "detail": "The control group is busy",
        }


def test_sdk_motion_units_produce_the_same_native_target() -> None:
    assert position_metres([200, -100, 50], unit="mm") == [0.2, -0.1, 0.05]
    assert position_metres([0.2, -0.1, 0.05], unit="m") == [0.2, -0.1, 0.05]
    assert angular_radians(90, unit="deg") == pytest.approx(math.pi / 2)
    assert angular_degrees(math.pi / 2, unit="rad") == pytest.approx(90)
    assert joint_radians([90, -180], unit="deg") == pytest.approx(
        [math.pi / 2, -math.pi]
    )
    with pytest.raises(ValueError, match="three coordinates"):
        position_metres([200, 50], unit="mm")


def test_model_response_uses_readable_units_and_preserves_copyable_orientation() -> (
    None
):
    from hebbian_rua import model_response

    fixtures = json.loads(
        (Path(__file__).parent / "fixtures/model-response.json").read_text()
    )
    for fixture in fixtures:
        assert model_response(fixture["input"]) == fixture["expected"]


def test_concise_views_match_the_shared_examples() -> None:
    from hebbian_rua import (
        concise_output,
        concise_response,
    )

    fixtures = json.loads(
        (Path(__file__).parent / "fixtures/model-concise.json").read_text()
    )
    for fixture in fixtures:
        keep_server_context = fixture["keep_server_context"]
        assert (
            concise_output(fixture["input"], keep_server_context=keep_server_context)
            == fixture["concise"]
        ), fixture["name"]
        assert (
            concise_response(fixture["input"], keep_server_context=keep_server_context)
            == fixture["expected"]
        ), fixture["name"]


def test_calls_run_concurrently_and_results_keep_input_order(robot: RobotTools) -> None:
    async def exercise() -> None:
        from collections.abc import Awaitable, Callable

        calls = [RobotToolCall(str(index), "unknown", {}) for index in range(3)]
        started = {call.call_id: asyncio.Event() for call in calls}
        release = {call.call_id: asyncio.Event() for call in calls}
        completed = {call.call_id: asyncio.Event() for call in calls}

        async def wrap(
            call: RobotToolCall, run: Callable[[], Awaitable[RobotToolResult]]
        ) -> RobotToolResult:
            started[call.call_id].set()
            await release[call.call_id].wait()
            result = await run()
            completed[call.call_id].set()
            return result

        async with asyncio.timeout(2), asyncio.TaskGroup() as tasks:
            batch = tasks.create_task(robot.execute(calls, wrap))
            await asyncio.gather(*(event.wait() for event in started.values()))
            submitted_calls = calls.copy()
            calls.clear()
            for call in reversed(submitted_calls):
                release[call.call_id].set()
                await completed[call.call_id].wait()

        results = batch.result()
        assert [result.call.call_id for result in results] == ["0", "1", "2"]
        assert all(result.is_error for result in results)

    asyncio.run(exercise())


def test_output_mapping_preserves_original_error_and_leaves_source_view_unchanged(
    robot: RobotTools,
) -> None:
    from hebbian_rua import ModelContent, RobotOutput, full_formatter

    def custom_formatter(output: RobotOutput) -> ModelContent:
        assert output.kind == "result"
        assert output.call is not None
        assert output.call.name == "fly"
        return ModelContent("User-selected explanation")

    async def exercise() -> None:
        call = RobotToolCall("unknown", "fly", {})
        mapped = robot.with_output_formatter(custom_formatter).map_tools(reversed)
        result = await mapped.execute_one(call)
        assert result.text == "User-selected explanation"
        assert result.data == "Invalid input: Tool fly is not available"
        assert result.is_error
        assert not result.halt
        assert not result.interrupted
        assert (
            await robot.execute_one(call)
        ).text == "Invalid input: Tool fly is not available"
        assert (
            await mapped.with_output_formatter(full_formatter).execute_one(call)
        ).text == "Invalid input: Tool fly is not available"

    asyncio.run(exercise())


def test_specialized_catalog_limits_both_schema_and_parsed_actions(
    robot: RobotTools,
) -> None:
    from hebbian_rua.client.llm.tool_catalog import (
        default_robot_tool_mapping,
        filter_job_actions,
    )

    specialized = (
        robot.map_tools(default_robot_tool_mapping)
        .map_tools(reversed)
        .map_tools(filter_job_actions(lambda action: action in {"pose", "gripper"}))
    )
    assert [tool.name for tool in specialized.tools] == [
        "observe_robot",
        "stop",
        "preview_pose",
        "run_job",
    ]
    original_schema = next(
        tool.parameters_schema for tool in robot.tools if tool.name == "run_job"
    )
    assert "joints_degrees" in json.dumps(original_schema)
    schema = next(
        tool.parameters_schema for tool in specialized.tools if tool.name == "run_job"
    )
    assert "joints_degrees" not in json.dumps(schema)
    for call in (
        RobotToolCall(
            "hidden",
            "run_job",
            {
                "purpose": "Check gripper motion",
                "steps": [{"goal": {"joints_degrees": [0, 0, 0, 0, 0]}}],
            },
        ),
        RobotToolCall("standalone", "rehome", {}),
    ):
        result = asyncio.run(specialized.execute_one(call))
        assert result.is_error
        assert "not available" in result.text


def test_named_targets_share_permissions_between_catalog_and_execution(
    robot: RobotTools,
) -> None:
    from hebbian_rua import (
        JobTarget,
        NamedControlGroupJob,
        RobotControlGroupCapabilities,
    )

    group = RobotControlGroupCapabilities(
        joint_count=1,
        joint_names=["rotation"],
        supports_joint_moves=True,
        supports_pose_moves=True,
    )
    scope = NamedControlGroupJob(
        {
            "arm": JobTarget(group, frozenset({"pose"})),
            "table": JobTarget(group.model_copy(update={"supports_pose_moves": False})),
            "sensor": JobTarget(
                group.model_copy(
                    update={"supports_pose_moves": False, "supports_joint_moves": False}
                )
            ),
        }
    )
    tools = RobotTools(
        robot.server,
        CONTROL_GROUP,
        configuration=RobotToolConfiguration(job_scope=scope),
    )
    catalog = {tool.name: tool.parameters_schema for tool in tools.tools}
    for name, available in (("preview_pose", ["arm"]), ("stop", ["arm", "table"])):
        properties = catalog[name]["properties"]
        assert isinstance(properties, dict)
        selector = properties["control_group"]
        assert isinstance(selector, dict)
        assert selector["enum"] == available
    stopped = tools.map_tools(
        lambda items: (item for item in items if item.name == "stop")
    )
    assert stopped.tools[0].parameters_schema == catalog["stop"]
    unavailable = asyncio.run(
        stopped.execute_one(RobotToolCall("stop", "stop", {"control_group": "sensor"}))
    )
    assert unavailable.is_error
    assert "not available" in unavailable.text
    schema = json.dumps(catalog["run_job"])
    assert "sensor" not in schema
    assert "rotation" in schema
    assert "gripper_opening" not in schema
    for name, angles, message in [
        ("arm", [0], "not available"),
        ("table", [0, 1], "one angle per joint (rotation)"),
    ]:
        call = RobotToolCall(
            "rotate",
            "run_job",
            {
                "purpose": "rotate",
                "steps": [
                    {"control_groups": {name: {"goal": {"joints_degrees": angles}}}}
                ],
            },
        )
        result = asyncio.run(tools.execute_one(call))
        assert result.is_error
        assert message in result.text


@pytest.mark.parametrize(
    ("name", "arguments"),
    [
        (
            "run_job",
            {"purpose": "Check gripper motion", "steps": [{"gripper_opening": True}]},
        ),
    ],
)
def test_model_motion_inputs_reject_booleans(
    robot: RobotTools, name: str, arguments: object
) -> None:
    result = asyncio.run(
        robot.execute_one(RobotToolCall("boolean-input", name, arguments))
    )
    assert isinstance(result, RobotToolResult)
    assert result.is_error
    assert "Invalid input" in result.text
