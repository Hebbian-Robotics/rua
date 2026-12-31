import asyncio
import os
import subprocess
from collections.abc import Generator
from pathlib import Path

import httpx2
import pytest

from hebbian_rua import (
    ExecutionTrace,
    HistoryTool,
    RobotToolCall,
    RobotToolResult,
)
from hebbian_rua.client.contract.server_api import (
    ControlGroupMode,
    HistoryMatches,
    HistoryQuery,
    Job,
    JobJointsGoal,
    JobMove,
    JobOperator,
    JobStep,
    OperatorRole,
    RobotSession,
)
from hebbian_rua.client.rua_client import RuaClient
from tests.fixture_server import (
    CONTROL_GROUP,
    MUJOCO_PROFILE,
    RunningServer,
    robot_url,
    server_process,
    wait_until_server_live,
    write_server_config,
)
from tests.fixture_wait import wait_until_async

pytestmark = pytest.mark.server
LIVEKIT_CREDENTIALS = {
    "LIVEKIT_URL": "ws://127.0.0.1:1",
    "LIVEKIT_API_KEY": "test-key",
    "LIVEKIT_API_SECRET": "test-secret",
}


@pytest.mark.parametrize("disable_recording", [False, True])
def test_server_requires_livekit_credentials(
    server_binary: Path, tmp_path: Path, disable_recording: bool
) -> None:
    database_path = tmp_path / "rua.sqlite3"
    write_server_config(
        tmp_path / "server.json", database_path, MUJOCO_PROFILE, "stand_in"
    )
    result = subprocess.run(
        [
            server_binary,
            "serve",
            "--config",
            str(tmp_path / "server.json"),
            *(["--no-recording"] if disable_recording else []),
        ],
        cwd=tmp_path,
        env=os.environ
        | dict.fromkeys(LIVEKIT_CREDENTIALS, "")
        | {
            "HOME": str(tmp_path),
            "XDG_CONFIG_HOME": str(tmp_path),
            "RUA_DATABASE_URL": f"sqlite://{database_path}",
        },
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode != 0
    assert "LiveKit is required for server startup" in result.stderr
    assert "--local-only-no-remote-cameras" in result.stderr


@pytest.mark.parametrize("ffmpeg_on_path", [False, True], ids=["missing", "fails"])
def test_default_server_requires_working_ffmpeg(
    server_binary: Path, tmp_path: Path, ffmpeg_on_path: bool
) -> None:
    if ffmpeg_on_path:
        ffmpeg = tmp_path / "ffmpeg"
        ffmpeg.write_text("#!/bin/sh\nexit 1\n")
        ffmpeg.chmod(0o755)
    result = subprocess.run(
        [server_binary, "serve"],
        cwd=tmp_path,
        env=os.environ
        | LIVEKIT_CREDENTIALS
        | {
            "PATH": str(tmp_path),
            "RUA_DATABASE_URL": f"sqlite://{tmp_path}/rua.sqlite3",
        },
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode != 0
    assert "Recording requires FFmpeg on PATH" in result.stderr
    assert "--no-recording" in result.stderr


@pytest.mark.parametrize("local_cameras_only", [False, True], ids=["livekit", "local"])
def test_server_can_start_without_ffmpeg(
    server_binary: Path,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    local_cameras_only: bool,
) -> None:
    monkeypatch.setenv("PATH", str(tmp_path))
    for name, value in LIVEKIT_CREDENTIALS.items():
        monkeypatch.setenv(name, "" if local_cameras_only else value)
    arguments = () if local_cameras_only else ("--no-recording",)
    with server_process(
        server_binary, *arguments, local_cameras_only=local_cameras_only
    ) as process:
        server = RunningServer(process.http_server(), robot_url(process.http_server()))
        assert server.get("/recording/enabled").json() is False
        if not local_cameras_only:
            access = server.get("/media/access-token").json()
            assert access["server_url"] == LIVEKIT_CREDENTIALS["LIVEKIT_URL"]


def test_server_status_with_minimum_client_version(
    server_binary: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("RUA_MIN_CLIENT_VERSION", "0.1.0")
    monkeypatch.delenv("RUA_ROBOT", raising=False)
    with server_process(server_binary) as process:
        wait_until_server_live(
            process.http_server(), headers={"X-Rua-Client-Version": "0.1.0"}
        )
        result = subprocess.run(
            [server_binary, "status", "--api-url", process.http_server()],
            capture_output=True,
            text=True,
            timeout=10,
        )
        assert result.returncode == 0, result.stdout + result.stderr


def test_required_recording_and_minimum_client_version(
    server_binary: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("RUA_RECORDING_POLICY", "required")
    monkeypatch.setenv("RUA_MIN_CLIENT_VERSION", "0.1.0")
    for name, value in LIVEKIT_CREDENTIALS.items():
        monkeypatch.setenv(name, value)
    ffmpeg = tmp_path / "ffmpeg"
    ffmpeg.write_text("#!/bin/sh\nexit 0\n")
    ffmpeg.chmod(0o755)
    monkeypatch.setenv("PATH", str(tmp_path), prepend=os.pathsep)
    recorder = Path(__file__).parents[1] / "server/tests/fixtures/offline-recorder.sh"
    with server_process(
        server_binary, "--media-executable", str(recorder), local_cameras_only=False
    ) as process:
        origin = process.http_server()
        robots = f"{origin}/v1/robots"
        assert httpx2.get(robots).status_code == 400
        assert (
            httpx2.get(robots, headers={"X-Rua-Client-Version": "0.0.9"}).status_code
            == 400
        )
        headers = {"X-Rua-Client-Version": "0.1.0"}
        [robot] = httpx2.get(robots, headers=headers).json()
        endpoint = f"{robots}/{robot['id']}"
        assert httpx2.get(f"{endpoint}/capabilities").status_code == 400
        assert httpx2.get(f"{endpoint}/capabilities", headers=headers).json()[
            "recording_required"
        ]
        denied = httpx2.post(
            f"{endpoint}/session/connect",
            headers=headers,
            json={"client": "observer", "record": False},
        )
        assert denied.status_code == 409
        assert "requires recording" in denied.json()["detail"]
        assert httpx2.get(f"{endpoint}/session", headers=headers).json() is None

        async def connect_with_sdk() -> None:
            async with (
                RuaClient(origin) as client,
                client.session("operator") as session,
            ):
                assert (await client.get_server_capabilities()).recording_required
                assert session.recording is not None

        asyncio.run(connect_with_sdk())


@pytest.fixture(scope="module")
def server(
    tmp_path_factory: pytest.TempPathFactory, server_binary: Path
) -> Generator[RunningServer]:
    directory = tmp_path_factory.mktemp("recorder")
    ffmpeg = directory / "ffmpeg"
    ffmpeg.write_text("#!/bin/sh\nexit 0\n")
    ffmpeg.chmod(0o755)
    recorder = Path(__file__).parents[1] / "server/tests/fixtures/offline-recorder.sh"
    with pytest.MonkeyPatch.context() as environment:
        environment.setenv("PATH", str(directory), prepend=os.pathsep)
        for name, value in LIVEKIT_CREDENTIALS.items():
            environment.setenv(name, value)
        with server_process(
            server_binary, "--media-executable", str(recorder), local_cameras_only=False
        ) as process:
            server = process.http_server()
            wait_until_server_live(server)
            server = RunningServer(server, robot_url(server))
            assert server.get("/recording/enabled").json() is True
            yield server


def test_a_session_is_recorded_until_it_ends(server: RunningServer) -> None:
    async def record() -> None:
        async with RuaClient(server.server) as client:
            async with client.session("operator") as session:
                assert session.recording is not None
                assert server.get("/recordings").json()["active"] == session.recording
                async with (
                    RuaClient(server.server) as other,
                    other.session("observer", record=False) as joined,
                ):
                    assert joined.id == session.id
                    assert joined.recording == session.recording
                current = await client.get_session()
                assert current is not None
                assert current.phase.state == "active"

            ended = await closed_session(client)
            assert [person.client for person in ended.clients] == [
                "operator",
                "observer",
            ]
            status = (await client.recording_status()).root
            assert status.state == "finished"
            assert status.name == session.recording
            assert ended in (await client.search_sessions()).sessions

    asyncio.run(record())


async def closed_session(client: RuaClient) -> RobotSession:
    async def is_closed() -> bool:
        session = await client.get_session()
        return session is not None and session.phase.state == "ended"

    await wait_until_async(is_closed, timeout=10)
    session = await client.get_session()
    assert session is not None
    return session


def test_recording_continues_during_a_job(server: RunningServer) -> None:
    async def exercise() -> None:
        async with RuaClient(server.server) as client:
            state = await client.wait_for_state(
                lambda state: all(
                    control_group.sampled_unix_nano is not None
                    for control_group in state.control_groups
                )
            )
            async with client.session() as session:
                name = session.recording
                if state.control_groups[0].mode is ControlGroupMode.disabled:
                    assert (
                        await client.control_group(CONTROL_GROUP).enable()
                    ).completed
                joints = (
                    await client.control_group(CONTROL_GROUP).state()
                ).measured_joints
                execution = await client.start_job_execution(
                    Job(
                        steps=[
                            JobStep(
                                control_groups={
                                    CONTROL_GROUP: JobMove(
                                        goal=JobJointsGoal(joints=joints)
                                    )
                                }
                            )
                        ],
                    ),
                    demonstration_label="recorded manual move",
                    operator=JobOperator(
                        holder=OperatorRole.manual, label="manual recording"
                    ),
                    purpose="Hold position for inspection. Keep the gripper still.",
                )
                run = await execution.wait()
                assert run.phase.state == "completed", run
                history = HistoryTool(client)

                async def query_history(arguments: object) -> RobotToolResult:
                    return await history.execute(
                        RobotToolCall("lookup", history.spec.name, arguments)
                    )

                schema = history.spec.parameters_schema
                assert "$defs" not in schema
                trace = await query_history({"run_id": run.id})
                assert not trace.is_error, trace.text
                saved = ExecutionTrace.model_validate_json(trace.text)
                assert saved.submission.operator is not None
                assert saved.submission.operator.holder is OperatorRole.manual
                assert saved.submission.operator.label == "manual recording"
                assert saved.submission.demonstration_label == "recorded manual move"
                assert (
                    saved.submission.purpose
                    == "Hold position for inspection. Keep the gripper still."
                )
                assert {sample.name for sample in saved.recordings} == {name}
                assert saved.run == run
                search = await query_history(
                    {"search": {"text": "inspection", "operator": "manual"}}
                )
                assert not search.is_error, search.text
                matches = HistoryMatches.model_validate_json(search.text)
                assert [job.run_id for job in matches.jobs] == [run.id]
                assert matches.jobs[0].demonstration_label == "recorded manual move"
                for arguments in ({}, {"search": {}, "run_id": run.id}, {"run_id": ""}):
                    invalid = await query_history(arguments)
                    assert invalid.is_error
                    assert not invalid.halt
                    assert not invalid.interrupted
                    assert "run_id" in invalid.text
                missing = await query_history({"run_id": "missing-run"})
                assert missing.is_error
                assert "404" in missing.text
                status = (await client.recording_status()).root
                assert status.state == "recording"
                assert status.name == name
                in_session = await client.search_history(
                    HistoryQuery(session_ids=[session.id])
                )
                assert [job.run_id for job in in_session.jobs] == [run.id]
            await closed_session(client)

    asyncio.run(asyncio.wait_for(exercise(), timeout=30))


def test_disabling_the_arm_leaves_the_session_open(server: RunningServer) -> None:
    async def disable() -> None:
        async with RuaClient(server.server) as client:
            state = await client.wait_for_state(
                lambda state: all(
                    control_group.sampled_unix_nano is not None
                    for control_group in state.control_groups
                )
            )
            async with client.session() as session:
                if state.control_groups[0].mode is ControlGroupMode.disabled:
                    assert (
                        await client.control_group(CONTROL_GROUP).enable()
                    ).completed
                assert (await client.control_group(CONTROL_GROUP).disable()).completed
                assert (
                    await client.control_group(CONTROL_GROUP).state()
                ).mode is ControlGroupMode.disabled
                status = (await client.recording_status()).root
                assert status.state == "recording"
                assert status.name == session.recording
            await closed_session(client)

    asyncio.run(asyncio.wait_for(disable(), timeout=30))
