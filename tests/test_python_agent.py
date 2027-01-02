import asyncio
import json
import math
import multiprocessing
import os
import shutil
import subprocess
import sys
import tempfile
from base64 import b64decode, b64encode
from collections.abc import AsyncGenerator, Awaitable, Callable, Sequence
from contextlib import aclosing, asynccontextmanager
from functools import partial
from pathlib import Path

import pytest
from opentelemetry import trace

from examples.python.agent_quickstart import (
    AgentRobotTools,
    Provider,
    UnavailableControlGroup,
    agent_policy,
    next_chat_request,
    run_anthropic,
    run_gemini,
    run_openai,
    run_openai_chat,
    run_task,
    without_older_images,
)
from hebbian_rua import (
    HttpError,
    RobotToolCall,
    RobotTools,
    RuaClient,
    agent_task,
    create_robot_tool_catalog,
)
from hebbian_rua.adapters import (
    EffortUnit,
    JointAdapter,
    JointState,
    Observation,
    capture_time_ns,
)
from hebbian_rua.client.contract.server_api import (
    AgentTaskFinished,
    AgentTaskStarted,
    ControlGroupMode,
    HistoryQuery,
    JobGripper,
    JobJointsGoal,
    JobMove,
    JobRehome,
    JobRunCanceled,
    JobRunRunning,
    PlantAccess,
    RobotControlGroupCapabilities,
    RobotDescription,
)
from tests.fixture_server import (
    CONTROL_GROUP,
    REPOSITORY_ROOT,
    running_server,
    server_process,
    wait_until_server_live,
)
from tests.fixture_server_http import scripted_http_server, state_message
from tests.fixture_wait import wait_until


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
            client.session(record=False),
            aclosing(client.job_run_updates()) as updates,
        ):

            async def move() -> None:
                async with agent_task(
                    client, description, task_id=task_id, report_error=pytest.fail
                ) as task:
                    tools = task.robot_tools(RobotTools(client, CONTROL_GROUP))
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
            assert isinstance(started, AgentTaskStarted)
            assert isinstance(finished, AgentTaskFinished)
            assert finished.outcome == "abandoned"

    with running_server(server_binary) as server:
        asyncio.run(exercise(server.server))


@pytest.mark.server
def test_python_agent_records_a_task_with_an_unknown_control_group(
    server_binary: Path,
) -> None:
    task = "hold the workspace pose"

    async def exercise(url: str) -> None:
        async with RuaClient(url) as client, client.session(record=False):
            with pytest.raises(LookupError, match="no control group unknown"):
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
            assert isinstance(started, AgentTaskStarted)
            assert started.description == task
            assert isinstance(finished, AgentTaskFinished)
            assert finished.outcome == "failed"

    with running_server(server_binary) as server:
        asyncio.run(exercise(server.server))


@pytest.mark.parametrize(
    ("model_options", "expected_error"),
    [
        (["--model", "gpt-6.2-astra"], "--provider"),
        (["--provider", "gemini"], "--model"),
        (["--provider", "openai"], "Set OPENAI_API_KEY"),
        (["--provider", "openai", "--model", "gpt-6.2-astra"], "Set OPENAI_API_KEY"),
    ],
)
def test_agent_cli_validates_model_selection_and_credentials(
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
            "RUA_API_URL": "http://127.0.0.1:1",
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
                client.session(record=False),
            ):
                robot = AgentRobotTools(client, CONTROL_GROUP)
                before = await client.control_group(CONTROL_GROUP).state()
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
                after = await client.control_group(CONTROL_GROUP).state()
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


def provider_reply(
    provider: Provider,
    first_turn: bool,
    *,
    initial_calls: Sequence[tuple[str, str, object]] = (
        ("live", "observe_robot", {}),
        ("progress", "task_progress", {}),
        ("missing-history", "observe_robot", {"source": "last_job_run"}),
    ),
) -> dict[str, object]:
    calls = initial_calls if first_turn else ()
    match provider:
        case "openai":
            return {
                "id": "resp_first" if first_turn else "resp_second",
                "object": "response",
                "model": "gpt-6.2-astra",
                "status": "completed",
                "output": [
                    {
                        "type": "function_call",
                        "call_id": call_id,
                        "name": name,
                        "arguments": json.dumps(arguments),
                    }
                    for call_id, name, arguments in calls
                ],
            }
        case "openai_chat":
            return {
                "id": "chat_first" if first_turn else "chat_second",
                "object": "chat.completion",
                "created": 0,
                "model": "local-model",
                "choices": [
                    {
                        "index": 0,
                        # WHY: Compatible servers often say "stop" even with tool calls.
                        "finish_reason": "stop",
                        "message": {
                            "role": "assistant",
                            "content": None if first_turn else "Done",
                            "tool_calls": [
                                {
                                    "id": call_id,
                                    "type": "function",
                                    "function": {
                                        "name": name,
                                        "arguments": json.dumps(arguments),
                                    },
                                }
                                for call_id, name, arguments in calls
                            ]
                            or None,
                        },
                    }
                ],
            }
        case "anthropic":
            return {
                "id": "msg_first" if first_turn else "msg_second",
                "type": "message",
                "role": "assistant",
                "model": "claude-fable-5-2",
                "stop_reason": "tool_use" if first_turn else "end_turn",
                "content": [
                    {
                        "type": "tool_use",
                        "id": call_id,
                        "name": name,
                        "input": arguments,
                    }
                    for call_id, name, arguments in calls
                ]
                or [{"type": "text", "text": "Done"}],
                "usage": {"input_tokens": 10, "output_tokens": 1},
            }
        case "gemini":
            return {
                "id": "interaction_first" if first_turn else "interaction_second",
                "status": "requires_action" if first_turn else "completed",
                "steps": [
                    {
                        "type": "function_call",
                        "id": call_id,
                        "name": name,
                        "arguments": arguments,
                    }
                    for call_id, name, arguments in calls
                ],
            }


@asynccontextmanager
async def scripted_provider(
    requests: list[str], reply: Callable[[bool], dict[str, object]]
) -> AsyncGenerator[str]:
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
            payload = json.dumps(reply(len(requests) == 1)).encode()
            writer.write(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n"
                + f"Content-Length: {len(payload)}\r\n\r\n".encode()
                + payload
            )
            await writer.drain()
        finally:
            writer.close()
            await writer.wait_closed()

    async with await asyncio.start_server(respond, "127.0.0.1", 0) as server:
        yield f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}"


def test_agent_prefers_pose_goals_and_scopes_gripper_access_by_group() -> None:
    def pose_group(access: PlantAccess) -> RobotControlGroupCapabilities:
        return RobotControlGroupCapabilities(
            joint_count=2,
            joint_names=["pan", "tilt"],
            supports_pose_moves=True,
            supports_joint_moves=True,
            gripper_access=access,
        )

    description = RobotDescription(
        control_groups={
            "left": pose_group(PlantAccess.commandable),
            "right": pose_group(PlantAccess.observation_only),
        }
    )
    for group_name in ("left", "right"):
        policy = agent_policy(description, group_name)
        tools = {
            tool.name: tool for tool in create_robot_tool_catalog(policy.configuration)
        }
        assert "preview_pose" in tools
        assert "rehome" not in tools
        schema = json.dumps(tools["run_job"].parameters_schema)
        assert "position_mm" in schema
        assert "joints_degrees" not in schema
        assert ("gripper_opening" in schema) == (group_name == "left")


def test_agent_uses_the_reported_command_space_for_a_non_arm_group() -> None:
    capabilities = RobotControlGroupCapabilities.model_validate(
        {
            "joint_count": 1,
            "joint_names": ["level"],
            "supports_pose_moves": False,
            "supports_joint_moves": False,
            "command_space": {
                "kind": "scalar",
                "zero_radians": -1.0,
                "one_radians": 1.0,
            },
        }
    )
    policy = agent_policy(
        RobotDescription(control_groups={"lift": capabilities}), "lift"
    )
    tools = {
        tool.name: tool for tool in create_robot_tool_catalog(policy.configuration)
    }
    assert set(tools) == {"run_job", "stop", "observe_robot"}
    schema = json.dumps(tools["run_job"].parameters_schema)
    assert '"scalar"' in schema
    assert "joints_degrees" not in schema
    assert "waypoints" not in schema
    assert "max_joint_speed" not in schema


def serve_observed_arm(socket_path: Path) -> None:
    JointAdapter(
        control_group="arm",
        joint_names=(
            "shoulder_pan",
            "shoulder_lift",
            "elbow_flex",
            "wrist_flex",
            "wrist_roll",
        ),
        effort_unit=EffortUnit.percent_of_rated_load,
        gripper_joint="gripper",
    ).serve_observations(
        socket_path,
        read=lambda: Observation(
            captured_monotonic_ns=capture_time_ns(),
            state=JointState(
                positions=[0.1, -0.4, 0.5, 0.0, 0.0],
                velocities=[0.0] * 5,
                efforts=[0.0] * 5,
                gripper_angle=0.75,
            ),
        ),
    )


@pytest.mark.server
def test_agent_rejects_read_only_feedback_before_enable_or_model_call(
    server_binary: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    requests: list[str] = []

    async def exercise(address: str) -> None:
        async with (
            scripted_provider(requests, partial(provider_reply, "openai")) as origin,
            RuaClient(address) as client,
            client.session(record=False),
        ):
            monkeypatch.setenv("OPENAI_BASE_URL", origin)
            monkeypatch.setenv("OPENAI_API_KEY", "local-test-key")
            with pytest.raises(UnavailableControlGroup, match="observation-only"):
                await run_task(
                    client,
                    "openai",
                    "fixture-model",
                    "Open the gripper",
                    "arm",
                    [],
                    tracer_provider=trace.NoOpTracerProvider(),
                )
            group = client.control_group("arm")
            robot = await client.wait_for_state(
                lambda snapshot: (
                    snapshot.control_groups[0].sampled_unix_nano is not None
                )
            )
            [state] = robot.control_groups
            assert state.mode == ControlGroupMode.disabled, state.fault
            assert state.last_command is None
            assert requests == []
            description = (await client.describe_robot()).control_groups["arm"]
            assert description.gripper_access == PlantAccess.observation_only
            assert state.gripper_opening == pytest.approx(0.5)
            assert state.tool is not None
            for command in (
                JobMove(goal=JobJointsGoal(joints=[0.2, -0.4, 0.5, 0.0, 0.0])),
                JobGripper(gripper_opening=1.0),
                JobRehome(),
            ):
                with pytest.raises(HttpError, match="observation-only"):
                    await group.run_job([command], purpose="Verify read-only access")
            assert (await group.state()).mode == ControlGroupMode.disabled

    profile = tmp_path / "arm.toml"
    profile.write_text(
        """extends = "so101-sim-only-no-real-arm"
driver = "backend"
[backends.arm]
name = "external_observation"
settings = { endpoint = "SENSOR" }
[control]
frequency_hertz = 10
"""
    )
    with tempfile.TemporaryDirectory(dir="/tmp") as directory:
        socket_path = Path(directory) / "arm.sock"
        monkeypatch.setenv("RUA_OBSERVATION_SOCKET_SENSOR", str(socket_path))
        driver = multiprocessing.get_context("spawn").Process(
            target=serve_observed_arm, args=(socket_path,)
        )
        driver.start()
        try:
            wait_until(socket_path.is_socket)
            with server_process(
                server_binary, profile=profile, mode="hardware"
            ) as server:
                address = server.http_server()
                wait_until_server_live(address)
                asyncio.run(exercise(address))
        finally:
            driver.terminate()
            driver.join(timeout=5)


@pytest.mark.server
def test_agent_turns_a_joint_only_group_and_rejects_unadvertised_calls(
    server_binary: Path,
    rotary_driver_binary: Path,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    requests: list[str] = []
    reply = partial(
        provider_reply,
        "openai",
        initial_calls=(
            ("preview", "preview_pose", {}),
            ("grip", "run_job", {"purpose": "Open", "steps": [{"gripper_opening": 1}]}),
            (
                "rotate",
                "run_job",
                {
                    "purpose": "Turn 30 degrees",
                    "steps": [{"goal": {"joints_degrees": [30]}}],
                },
            ),
        ),
    )

    async def exercise(address: str) -> None:
        async with (
            asyncio.timeout(30),
            scripted_provider(requests, reply) as origin,
            RuaClient(address) as client,
            client.session(record=False),
        ):
            monkeypatch.setenv("OPENAI_BASE_URL", origin)
            monkeypatch.setenv("OPENAI_API_KEY", "local-test-key")
            await run_task(
                client,
                "openai",
                "fixture-model",
                "Rotate",
                "turntable",
                [],
                tracer_provider=trace.NoOpTracerProvider(),
            )
            turntable = client.control_group("turntable")
            state = await turntable.state()
            assert state.measured_joints == pytest.approx([math.pi / 6], abs=0.01)
            assert (await turntable.disable()).completed

    # WHY: Enabling requires the external registration to survive both the
    # controller and guard launches. The stock server has no turntable driver.
    profiles = REPOSITORY_ROOT / "examples/rotary_joint"
    (tmp_path / "bin").mkdir()
    (tmp_path / "bin/rua-adapter").symlink_to(rotary_driver_binary)
    package_profiles = shutil.copytree(profiles, tmp_path / "robots")
    driver_profile = package_profiles / "driver.toml"
    driver_profile.write_text(
        driver_profile.read_text().replace('device = "turntable"', "")
    )
    adapter = (server_binary, "adapter", tmp_path)
    driver = ["--driver", "software_turntable"]
    [device] = json.loads(subprocess.check_output([*adapter, "discover", *driver]))
    resolved = json.loads(
        subprocess.check_output(
            [
                *adapter,
                "config",
                "--profile",
                "auto",
                *driver,
                "--device",
                device,
                "--control-group",
                "turntable",
            ]
        )
    )
    assert resolved["backend"]["settings"]["device"] == "turntable"
    assert resolved["lower_limits"] == pytest.approx([math.radians(-75)])
    assert resolved["upper_limits"] == pytest.approx([math.radians(75)])
    assert resolved["backend"]["settings"]["initial_radians"] == pytest.approx(
        math.radians(10)
    )
    with server_process(
        adapter,
        *driver,
        "--device",
        device,
        profile=None,
    ) as server:
        address = server.http_server()
        wait_until_server_live(address)
        asyncio.run(exercise(address))
    first, second = map(json.loads, requests)
    tools = {tool["name"]: tool for tool in first["tools"]}
    assert set(tools) == {"run_job", "stop", "observe_robot", "task_progress", "finish"}
    assert '["rotation"]' in first["instructions"]
    assert "rotary-joint" in first["instructions"]
    assert "counterclockwise" in first["instructions"]
    assert "SO-101" not in first["instructions"]
    schema = json.dumps(tools["run_job"]["parameters"])
    assert "joints_degrees" in schema
    assert "position_mm" not in schema
    assert "gripper_opening" not in schema
    preview, grip, rotate, observation = second["input"]
    assert "not available" in preview["output"]
    assert "not available" in grip["output"]
    assert json.loads(rotate["output"])["phase"]["state"] == "completed"
    assert "measured_joints_degrees" in observation["content"][0]["text"]


@pytest.mark.parametrize(
    ("provider", "run_agent", "base_url_variable"),
    [
        ("openai", run_openai, "OPENAI_BASE_URL"),
        ("openai_chat", run_openai_chat, "OPENAI_BASE_URL"),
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
    expected_ids = ["live", "progress", "missing-history"]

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

    model_id = {
        "openai": "gpt-6.2-astra",
        "openai_chat": "local-model",
        "gemini": "gemini-4-neon",
        "anthropic": "claude-fable-5-2",
    }[provider]

    async def exercise() -> None:
        async with (
            asyncio.timeout(10),
            scripted_provider(requests, partial(provider_reply, provider)) as origin,
            scripted_http_server(capture_observation=capture_observation) as server,
        ):
            monkeypatch.setenv(base_url_variable, origin)
            monkeypatch.setenv("OPENAI_API_KEY", "local-test-key")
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
                        AgentRobotTools(client, "follower", cameras=["table"])
                    )
                    robot.task = task
                    await run_agent(robot, "initial task", model_id, "instructions")
                assert all(
                    event["task_id"] == task.id for event in server.history_events
                )
                started, first_turn, *results, second_turn, finished = [
                    event["event"] for event in server.history_events
                ]
                assert started["kind"] == "task_started"
                assert finished["kind"] == "task_finished"
                input_key = (
                    "messages" if provider in ("anthropic", "openai_chat") else "input"
                )
                for turn, first in ((first_turn, True), (second_turn, False)):
                    assert turn["kind"] == "model_turn"
                    assert turn["provider"] == provider
                    assert (
                        turn["provider_response_id"]
                        == provider_reply(provider, first)["id"]
                    )
                assert (
                    first_turn["input"][input_key] == json.loads(requests[0])[input_key]
                )
                assert (
                    second_turn["input"][input_key][-1]
                    == json.loads(requests[1])[input_key][-1]
                )
                assert [
                    call["tool_call_id"] for call in first_turn["tool_calls"]
                ] == expected_ids
                assert second_turn["tool_calls"] == []
                assert [result["tool_call_id"] for result in results] == expected_ids
                assert all(
                    result["turn_id"] == first_turn["turn_id"] for result in results
                )
                assert [result["result"]["is_error"] for result in results] == [
                    False,
                    False,
                    True,
                ]
                assert results[0]["result"]["cameras"] == {"table": "ZnJlc2ggZnJhbWU="}

    asyncio.run(exercise())

    first, second = requests
    assert "initial task" in first
    assert "1000000000" in first
    assert "aW5pdGlhbCBmcmFtZQ==" in first
    # WHY: Chat Completions keeps no server-side history, so the loop resends it.
    resends_history = provider == "openai_chat"
    assert ("initial task" in second) == resends_history
    assert ("1000000000" in second) == resends_history
    assert ("aW5pdGlhbCBmcmFtZQ==" in second) == resends_history
    assert second.count("ZnJlc2ggZnJhbWU=") == 1

    follow_up = json.loads(second)
    match provider:
        case "openai_chat":
            assert [message["role"] for message in follow_up["messages"][:3]] == [
                "system",
                "user",
                "user",
            ]
            assistant, *outputs, images = follow_up["messages"][3:]
            assert assistant["role"] == "assistant"
            assert [call["id"] for call in assistant["tool_calls"]] == expected_ids
            assert images["role"] == "user"
            assert all(output["role"] == "tool" for output in outputs)
            assert [output["tool_call_id"] for output in outputs] == expected_ids
            observation = outputs[0]["content"]
            assert outputs[-1]["content"].startswith("Error:")
        case "openai":
            assert follow_up["previous_response_id"] == "resp_first"
            *outputs, images = follow_up["input"]
            assert images["role"] == "user"
            assert all(output["type"] == "function_call_output" for output in outputs)
            assert [output["call_id"] for output in outputs] == expected_ids
            observation = outputs[0]["output"]
            assert outputs[-1]["output"].startswith("Error:")
        case "anthropic":
            assert follow_up["thread"] == {
                "type": "continue",
                "previous_message_id": "msg_first",
            }
            [message] = follow_up["messages"]
            assert message["role"] == "user"
            outputs = [
                block for block in message["content"] if block["type"] == "tool_result"
            ]
            assert [output["tool_use_id"] for output in outputs] == expected_ids
            observation = outputs[0]["content"]
            assert [output["is_error"] for output in outputs] == [False, False, True]
        case "gemini":
            assert follow_up["previous_interaction_id"] == "interaction_first"
            *outputs, images = follow_up["input"]
            assert images["type"] == "user_input"
            assert all(output["type"] == "function_result" for output in outputs)
            assert [output["call_id"] for output in outputs] == expected_ids
            assert outputs[0]["name"] == "observe_robot"
            [block] = outputs[0]["result"]
            assert block["type"] == "text"
            observation = block["text"]
            assert [output["is_error"] for output in outputs] == [False, False, True]
    assert (
        json.loads(observation)["control_groups"][0]["sampled_unix_nano"]
        == "2000000000"
    )


def test_chat_replays_job_images_alongside_the_last_live_view(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    requests: list[str] = []
    calls = [
        ("move", "run_job", {"purpose": "Close", "steps": [{"gripper_opening": 0.0}]}),
        ("review", "observe_robot", {"source": "last_job_run"}),
        ("refresh", "observe_robot", {}),
    ]

    def reply(_first: bool) -> dict[str, object]:
        index = len(requests) - 1
        return provider_reply(
            "openai_chat", index < len(calls), initial_calls=calls[index : index + 1]
        )

    frames = iter([(1.0, b"initial"), (3.0, b"live"), (4.0, b"fresh")])

    async def capture() -> object:
        stamp, frame = next(frames)
        return {
            "status": "observation_captured",
            "state": state_message(sampled_at=stamp)["state"],
            "cameras": {
                "table": {
                    "jpeg_base64": b64encode(frame).decode(),
                    "retrieved_between_unix_seconds": [stamp, stamp + 0.1],
                }
            },
            "missing_optional_cameras": [],
        }

    async def exercise() -> None:
        async with (
            asyncio.timeout(10),
            scripted_provider(requests, reply) as origin,
            scripted_http_server(capture_observation=capture) as server,
            RuaClient(server.url) as client,
        ):
            server.job_run = {
                "id": server.job_run_id,
                "compilation_id": None,
                "continuation": None,
                "control_groups": ["follower"],
                "requested_steps": [
                    {
                        "control_groups": {
                            "follower": {"kind": "gripper", "gripper_opening": 0.0}
                        }
                    }
                ],
                "phase": {"state": "completed"},
                "steps": [],
            }
            server.job_images = {
                "expires_in_seconds": 60.0,
                "images": [
                    {
                        "camera": "table",
                        "frame": {
                            "jpeg_base64": b64encode(b"during").decode(),
                            "retrieved_between_unix_seconds": [2.0, 2.1],
                        },
                        "elapsed_seconds": 0.1,
                        "boundary": "motion",
                    }
                ],
                "missed_samples": 0,
                "truncated": False,
            }
            monkeypatch.setenv("OPENAI_BASE_URL", origin)
            monkeypatch.setenv("OPENAI_API_KEY", "local-test-key")
            robot = AgentRobotTools(client, "follower", cameras=["table"])
            await run_openai_chat(robot, "Inspect the grip", "local-model", "Inspect")

    asyncio.run(exercise())
    assert [
        [
            b64decode(part["image_url"]["url"].split(",")[1])
            for message in json.loads(request)["messages"]
            if isinstance(message["content"], list)
            for part in message["content"]
            if part["type"] == "image_url"
        ]
        for request in requests
    ] == [
        [b"initial"],
        [b"initial", b"live"],
        [b"initial", b"live", b"during"],
        [b"initial", b"fresh"],
    ]


def test_chat_history_drops_frames_the_model_already_answered() -> None:
    def frame(data: str) -> dict[str, object]:
        return {
            "type": "image_url",
            "image_url": {"url": f"data:image/jpeg;base64,{data}"},
        }

    history = [
        {"role": "system", "content": "instructions"},
        {"role": "user", "content": [frame("Zmlyc3Q=")]},
        {"role": "assistant", "content": "one"},
        {"role": "user", "content": [frame("b2xk")]},
        {"role": "assistant", "content": "two"},
        {"role": "user", "content": [frame("bmV3")]},
    ]
    sent = json.dumps(without_older_images(history))  # ty: ignore[invalid-argument-type]
    # WHY: The first observation and the newest frames must still reach the model.
    assert "Zmlyc3Q=" in sent
    assert "bmV3" in sent
    assert "b2xk" not in sent
    assert "Earlier camera image omitted" in sent

    # WHY: A turn that adds no frame must not hide the newest camera view.
    progress_only = [*history, {"role": "assistant", "content": "three"}]
    sent = json.dumps(without_older_images(progress_only))  # ty: ignore[invalid-argument-type]
    assert "bmV3" in sent
    assert "b2xk" not in sent


def test_next_chat_request_drops_superseded_frames_from_the_kept_history() -> None:
    def frame(data: str) -> dict[str, object]:
        url = f"data:image/jpeg;base64,{data}"
        return {
            "role": "user",
            "content": [{"type": "image_url", "image_url": {"url": url}}],
        }

    def reply(call_id: str) -> dict[str, object]:
        call = {"id": call_id, "type": "function"}
        return {"role": "assistant", "content": None, "tool_calls": [call]}

    def tool_reply(call_id: str) -> dict[str, object]:
        return {"role": "tool", "tool_call_id": call_id, "content": "ok"}

    history = [
        {"role": "system", "content": "instructions"},
        frame("Zmlyc3Q="),
        reply("first"),
        tool_reply("first"),
        frame("bWlkZGxl"),
        reply("middle"),
        tool_reply("middle"),
        frame("bGF0ZXN0"),
        reply("text-only"),
        tool_reply("text-only"),
    ]
    retained, request = next_chat_request(history)  # ty: ignore[invalid-argument-type]
    sent = json.dumps(request)
    retained.append({"role": "assistant", "content": "Done"})

    kept = json.dumps(retained)
    assert "Zmlyc3Q=" in kept
    assert "bGF0ZXN0" in kept
    assert "bWlkZGxl" not in kept
    # WHY: Appending to the kept history leaves the request unchanged.
    assert json.dumps(request) == sent
