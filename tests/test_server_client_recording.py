import asyncio
import os
import shutil
import subprocess
from collections.abc import Generator
from pathlib import Path

import pytest

from hebbian_rua import (
    ExecutionTrace,
    HistoryTool,
    HttpError,
    RobotToolCall,
    RobotToolResult,
)
from hebbian_rua.client.contract.server_api import (
    ArmMode,
    CommandAccepted,
    DisableCommand,
    HistoryMatches,
    Job,
    JobJointsGoal,
    JobMove,
    JobStep,
    LeaseHolder,
)
from hebbian_rua.client.rua_client import RuaClient
from tests.fixture_server import (
    ARM,
    MUJOCO_PROFILE,
    RunningServer,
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
    result = subprocess.run(
        [
            server_binary,
            "serve",
            "--config",
            str(
                write_server_config(
                    tmp_path / "server.json", MUJOCO_PROFILE, "stand_in"
                )
            ),
            *(["--no-recording"] if disable_recording else []),
        ],
        cwd=tmp_path,
        env=os.environ
        | dict.fromkeys(LIVEKIT_CREDENTIALS, "")
        | {"HOME": str(tmp_path), "XDG_CONFIG_HOME": str(tmp_path)},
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
        env=os.environ | LIVEKIT_CREDENTIALS | {"PATH": str(tmp_path)},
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
        server = RunningServer(process.http_server())
        assert server.get("/recording/enabled").json() is False
        if not local_cameras_only:
            access = server.get("/media/access-token").json()
            assert access["server_url"] == LIVEKIT_CREDENTIALS["LIVEKIT_URL"]


async def recording_has_stopped(client: RuaClient) -> bool:
    return (await client.recording_status()).root.state != "stopping"


@pytest.fixture(scope="module")
def server(
    tmp_path_factory: pytest.TempPathFactory, server_binary: Path
) -> Generator[RunningServer]:
    if shutil.which("ffmpeg") is None:
        pytest.skip("ffmpeg is required to enable recording")
    recorder = tmp_path_factory.mktemp("recorder") / "recorder"
    recorder.write_text("#!/bin/sh\nexec sleep 30\n")
    recorder.chmod(0o755)
    with pytest.MonkeyPatch.context() as environment:
        for name, value in LIVEKIT_CREDENTIALS.items():
            environment.setenv(name, value)
        with server_process(
            server_binary, "--media-executable", str(recorder), local_cameras_only=False
        ) as process:
            server = process.http_server()
            wait_until_server_live(server)
            server = RunningServer(server)
            assert server.get("/recording/enabled").json() is True
            yield server


def test_recording_context_starts_and_stops_recording(server: RunningServer) -> None:
    async def record() -> None:
        async with RuaClient(server.server) as client:
            async with client.recording() as name:
                assert server.get("/recordings").json()["active"] == name
                assert await client.ensure_recording() == name

            async def recording_is_inactive() -> bool:
                status = (await client.recording_status()).root
                return status.state not in {"recording", "stopping"}

            await wait_until_async(recording_is_inactive)
            assert server.get("/recordings").json()["active"] is None

    asyncio.run(record())


def test_recording_continues_during_a_job(server: RunningServer) -> None:
    async def exercise() -> None:
        async with RuaClient(server.server) as client:
            state = await client.wait_for_state(
                lambda state: all(
                    arm.sampled_unix_nano is not None for arm in state.arms
                )
            )
            if state.arms[0].mode is ArmMode.disabled:
                assert (await client.arm(ARM).enable()).completed
            async with (
                client.holding_lease(
                    "manual recording", holder=LeaseHolder.manual
                ) as lease,
                client.recording() as name,
            ):
                joints = (await client.arm(ARM).state()).measured_joints
                execution = await lease.start_job_execution(
                    Job(
                        steps=[
                            JobStep(
                                arms={ARM: JobMove(goal=JobJointsGoal(joints=joints))}
                            )
                        ],
                    ),
                    demonstration_label="recorded manual move",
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
                assert saved.submission is not None
                assert saved.submission.operator is not None
                assert saved.submission.operator.holder is LeaseHolder.manual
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

    asyncio.run(asyncio.wait_for(exercise(), timeout=30))


def test_previous_holder_cannot_stop_recording_after_the_lease_is_taken(
    server: RunningServer,
) -> None:
    async def handover() -> None:
        async with (
            RuaClient(server.server) as first,
            RuaClient(server.server) as second,
        ):
            state = await first.wait_for_state(
                lambda state: all(
                    arm.sampled_unix_nano is not None for arm in state.arms
                )
            )
            if state.arms[0].mode is ArmMode.disabled:
                assert (await first.arm(ARM).enable()).completed
            await wait_until_async(lambda: recording_has_stopped(first))
            recording = await first.start_recording()
            async with (
                first.holding_lease("first") as first_lease,
                second.holding_lease("second", take=True) as second_lease,
            ):
                with pytest.raises(HttpError) as refusal:
                    await first_lease.stop_recording()
                assert refusal.value.status == 409
                status = (await second.recording_status()).root
                assert status.state == "recording"
                assert status.name == recording
                await second_lease.stop_recording()
                stopped = (await second.recording_status()).root
                assert stopped.state != "recording"
                assert stopped.state != "idle"
                assert stopped.name == recording

    asyncio.run(asyncio.wait_for(handover(), timeout=30))


def test_disabling_the_arm_leaves_the_lease_and_recording_running(
    server: RunningServer,
) -> None:
    async def disable() -> None:
        async with RuaClient(server.server) as client:
            state = await client.wait_for_state(
                lambda state: all(
                    arm.sampled_unix_nano is not None for arm in state.arms
                )
            )
            if state.arms[0].mode is ArmMode.disabled:
                assert (await client.arm(ARM).enable()).completed
            await wait_until_async(lambda: recording_has_stopped(client))
            recording_name = await client.start_recording()
            async with client.holding_lease("holder") as lease:
                assert isinstance(
                    await lease.send(ARM, DisableCommand()), CommandAccepted
                )

                async def arm_is_disabled() -> bool:
                    return (await client.arm(ARM).state()).mode is ArmMode.disabled

                await wait_until_async(arm_is_disabled, timeout=10)
                assert not client.lease_lost.is_set()
                assert (await client.state()).lease is not None
                status = (await client.recording_status()).root
                assert status.state == "recording"
                assert status.name == recording_name
            await client.stop_recording()

    asyncio.run(asyncio.wait_for(disable(), timeout=30))
