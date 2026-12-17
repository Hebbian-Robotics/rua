import asyncio
import json
import socket
import threading
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import pytest

from hebbian_rua.client.contract.server_api import (
    ArmMode,
    CommandCompletion,
    CommandOutcomeUnknown,
    CommandRecord,
    CommandRefused,
    ControlAction,
    FinishedCommand,
    IkFailure,
    JobJointsGoal,
    JobMove,
    JobRunCompleted,
    KnownCommandOutcome,
    PathLimited,
    PendingCommand,
    PoseLimited,
    RecordedControl,
    RecordedMove,
    RejectionReason,
)
from hebbian_rua.client.rotations import quaternion_from_roll_pitch_yaw
from hebbian_rua.client.rua_client import (
    CommandResult,
    ResultOutcome,
    RuaClient,
)
from hebbian_rua.client.server_types import CameraUnavailable
from tests.fixture_server import ARM, running_server
from tests.fixture_server_http import ROBOT_LISTING, ROBOT_PREFIX


def test_closing_a_client_ends_its_telemetry_stream() -> None:
    async def exercise() -> None:
        client = RuaClient("http://127.0.0.1:9")
        telemetry = client.run_telemetry()
        pending = asyncio.create_task(anext(telemetry, None))
        await asyncio.sleep(0)
        await client.close()
        assert await asyncio.wait_for(pending, 2) is None
        with pytest.raises(ConnectionError):
            await client.state()

    asyncio.run(exercise())


@pytest.mark.server
def test_enable_move_and_stop_round_trip(server_binary: Path) -> None:
    with running_server(server_binary, enabled=False) as running:

        async def exercise() -> None:
            async with (
                RuaClient(running.server) as client,
                client.session(record=False),
            ):
                arm = client.arm(ARM)
                assert (await arm.enable()).completed
                state = await arm.state()
                assert state.mode == ArmMode.holding
                joints = list(state.measured_joints)
                joints[0] += 0.02
                moved = await arm.run_job(
                    [JobMove(goal=JobJointsGoal(joints=joints))],
                    purpose="Verify joint motion",
                )
                assert isinstance(moved.phase, JobRunCompleted), moved
                record = moved.steps[0][0].record
                assert record.phase.kind == "finished"
                assert record.phase.completion.outcome is KnownCommandOutcome.completed
                assert (await arm.stop()).completed

        asyncio.run(exercise())


def test_an_unreachable_server_fails_on_the_first_call() -> None:
    async def exercise() -> None:
        with socket.socket() as unavailable_listener:
            unavailable_listener.bind(("127.0.0.1", 0))
            port = unavailable_listener.getsockname()[1]
            async with RuaClient(f"http://127.0.0.1:{port}") as client:
                with pytest.raises(ConnectionError, match=rf"127\.0\.0\.1:{port}\b"):
                    await client.state()

    asyncio.run(exercise())


def test_rpy_quaternion_matches_known_rotations() -> None:
    half = 2**-0.5
    for angles, expected in [
        ((0, 0, 0), [0, 0, 0, 1]),
        ((3.141592653589793 / 2, 0, 0), [half, 0, 0, half]),
        ((0, 0, 3.141592653589793 / 2), [0, 0, half, half]),
        # INVARIANT: Roll then yaw about the world axes: fixes the composition order.
        ((3.141592653589793 / 2, 0, 3.141592653589793 / 2), [0.5, 0.5, 0.5, 0.5]),
    ]:
        assert quaternion_from_roll_pitch_yaw(*angles) == pytest.approx(expected)


def test_a_command_result_reports_how_its_record_or_refusal_ended() -> None:
    unfinished = CommandRecord(
        command_id="c",
        label="enable",
        accepted_unix_nano="0",
        checkpoints=[],
        command=RecordedControl(action=ControlAction.enable),
        phase=PendingCommand(),
        trace_context=None,
    )
    assert CommandResult(unfinished).outcome is ResultOutcome.UNFINISHED
    refused = CommandRefused(
        reason=RejectionReason.not_enabled, detail="enable it first"
    )
    rejected = CommandResult(refused)
    assert rejected.outcome is ResultOutcome.REJECTED
    assert not rejected.completed
    assert "not_enabled" in (rejected.detail or "")
    for outcome, expected in [
        (KnownCommandOutcome.tripped, ResultOutcome.TRIPPED),
        (KnownCommandOutcome.completed, ResultOutcome.COMPLETED),
    ]:
        terminal = unfinished.model_copy(
            update={
                "phase": FinishedCommand(
                    completion=CommandCompletion(
                        finished_unix_nano="1000000000",
                        outcome=outcome,
                        detail=None,
                        gripper=None,
                    ),
                    achieved=None,
                )
            }
        )
        result = CommandResult(terminal)
        assert result.outcome is expected
        assert result.completed == (expected is ResultOutcome.COMPLETED)
    interrupted = unfinished.model_copy(
        update={
            "phase": CommandOutcomeUnknown(
                finished_unix_nano="1000000000", detail="Controller connection lost"
            ),
        }
    )
    result = CommandResult(interrupted)
    assert result.outcome.value == "interrupted"
    assert not result.completed
    assert result.detail == "Controller connection lost"


def test_command_result_reports_plan_limits_independently_of_completion() -> None:
    completed = CommandRecord(
        command_id="move",
        label="move_to_pose",
        accepted_unix_nano="0",
        checkpoints=[],
        command=RecordedMove(
            destination_joints=[0.2],
            destination_position=None,
            destination_quaternion=None,
            joint_speed=1.0,
            group_id=None,
            path_limited=None,
            pose_limited=None,
        ),
        phase=FinishedCommand(
            completion=CommandCompletion(
                finished_unix_nano="1000000000",
                outcome=KnownCommandOutcome.completed,
                detail=None,
                gripper=None,
            ),
            achieved=None,
        ),
        trace_context=None,
    )
    assert not CommandResult(completed).was_limited
    limits = [
        {"path_limited": PathLimited(reason="self-collision")},
        {
            "pose_limited": PoseLimited(
                advice="adjust the target",
                orientation_shortfall_radians=0.0,
                position_shortfall_meters=0.01,
                reason=IkFailure.out_of_reach,
                waypoint=0,
            )
        },
    ]
    for limit in limits:
        assert isinstance(completed.command, RecordedMove)
        record = completed.model_copy(
            update={"command": completed.command.model_copy(update=limit)}
        )
        result = CommandResult(record)
        assert result.completed
        assert result.was_limited
    refused = CommandResult(
        CommandRefused(reason=RejectionReason.not_enabled, detail="enable it first")
    )
    assert not refused.was_limited


class _MediaWithOneStalledCamera(BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        path = self.path.removeprefix(ROBOT_PREFIX)
        if path == "/v1/robots":
            body = json.dumps(ROBOT_LISTING).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
        elif path == "/cameras":
            body = b'[{"name": "wrist", "available": false}]'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
        elif path == "/media/status":
            body = (
                b'{"service":{"state":"running"},"cameras":{"wrist":{"state":"stalled"},'
                b'"front":{"state":"capturing","publication":{"state":"publishing"}}}}'
            )
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
        else:
            body = b""
            self.send_response(404)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        pass


@pytest.fixture
def media_url() -> Iterator[str]:
    server = HTTPServer(("127.0.0.1", 0), _MediaWithOneStalledCamera)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield f"http://127.0.0.1:{server.server_port}"
    server.shutdown()
    server.server_close()


def test_a_camera_without_a_frame_names_the_cameras_the_media_service_lists(
    media_url: str,
) -> None:
    async def exercise() -> None:
        # WHY: One stub plays both the server (media status) and the media service.
        async with RuaClient(media_url) as client:
            with pytest.raises(CameraUnavailable) as failure:
                await client.camera_jpeg("wrist")
            assert failure.value.name == "wrist"
            assert [camera.name for camera in failure.value.listed] == ["wrist"]
            assert "wrist (unavailable)" in str(failure.value)
            assert failure.value.last_error == "Local camera capture stalled. Retrying"
            assert "last error: Local camera capture stalled. Retrying" in str(
                failure.value
            )

    asyncio.run(exercise())
