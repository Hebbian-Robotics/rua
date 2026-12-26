import asyncio
from base64 import b64encode
from pathlib import Path

import pytest

from hebbian_rua import RobotTools, RuaClient
from hebbian_rua.client.contract.server_api import ObservationRequest, ObservationWait
from hebbian_rua.client.llm.recovery import capture_when_ready
from tests.fixture_server import CONTROL_GROUP, running_server
from tests.fixture_server_http import scripted_http_server, state_message


@pytest.mark.parametrize("revision_changes_during_capture", [True, False])
def test_recovery_discards_a_capture_from_an_old_arm_revision(
    revision_changes_during_capture: bool,
) -> None:
    async def exercise() -> None:
        first_capture_started = asyncio.Event()
        release_first_capture = asyncio.Event()

        async def capture_observation() -> object:
            if first_capture_started.is_set():
                revision, image = 1, b"fresh frame"
            else:
                revision, image = 0, b"stale frame"
                first_capture_started.set()
                await release_first_capture.wait()
            return {
                "status": "observation_captured",
                "state": state_message(revision=revision)["state"],
                "cameras": {
                    "wrist": {
                        "jpeg_base64": b64encode(image).decode(),
                        "retrieved_between_unix_seconds": [10.0, 10.1],
                    }
                },
                "missing_optional_cameras": [],
            }

        async with (
            scripted_http_server(capture_observation=capture_observation) as server,
            RuaClient(server.url) as client,
            asyncio.timeout(5),
            asyncio.TaskGroup() as tasks,
        ):
            await client.connect()
            robot = RobotTools(client, "follower", cameras=["wrist"])

            async def publish_current_revision() -> None:
                await server.event("server", state_message(revision=1))
                await client.wait_for_state(
                    lambda state: state.control_groups[0].revision == 1
                )

            if not revision_changes_during_capture:
                await publish_current_revision()
            capture = tasks.create_task(capture_when_ready(robot))
            try:
                await first_capture_started.wait()
                # WHY: Synchronize both transports so the stale response arrives last.
                if revision_changes_during_capture:
                    await publish_current_revision()
            finally:
                release_first_capture.set()
            captured, revision = await capture
            assert revision == 1
            assert captured.observation.revisions == {"follower": 1}
            assert captured.captures["wrist"].jpeg == b"fresh frame"

    asyncio.run(exercise())


def test_recovery_rejects_capture_for_arm_missing_from_live_state() -> None:
    async def exercise() -> None:
        async def capture_observation() -> object:
            return {
                "status": "observation_captured",
                "state": state_message(control_group="former_control_group")["state"],
                "cameras": {},
                "missing_optional_cameras": [],
            }

        async with (
            scripted_http_server(capture_observation=capture_observation) as server,
            RuaClient(server.url) as client,
            asyncio.timeout(5),
        ):
            robot = RobotTools(client, "former_control_group")
            with pytest.raises(
                ValueError, match="The server has no control group former_control_group"
            ):
                await capture_when_ready(robot)

    asyncio.run(exercise())


@pytest.mark.server
def test_waiting_for_observation_times_out_and_can_be_cancelled(
    server_binary: Path,
) -> None:
    async def exercise() -> None:
        capture_requested = asyncio.Event()

        async def stalled_camera(
            reader: asyncio.StreamReader, writer: asyncio.StreamWriter
        ) -> None:
            try:
                request = await reader.readuntil(b"\r\n\r\n")
                if request.startswith(b"GET /cameras/waiting "):
                    capture_requested.set()
                    await reader.read()
            finally:
                writer.close()
                await writer.wait_closed()

        camera = await asyncio.start_server(stalled_camera, "127.0.0.1", 0)
        async with camera:
            port = camera.sockets[0].getsockname()[1]
            with running_server(
                server_binary, enabled=False, media_address=f"127.0.0.1:{port}"
            ) as server:
                async with (
                    RuaClient(server.server) as client,
                    client.session(record=False),
                ):
                    assert (
                        await client.control_group(CONTROL_GROUP).enable()
                    ).completed
                    missing_camera = ObservationRequest(
                        control_groups=[CONTROL_GROUP], required_cameras=["missing"]
                    )
                    timed_out = await client.capture_observation(
                        missing_camera.model_copy(
                            update={
                                "wait": ObservationWait(
                                    control_group=CONTROL_GROUP,
                                    timeout_milliseconds=100,
                                )
                            }
                        )
                    )
                    assert timed_out.root.status == "observation_wait_timed_out"

                    waiting_camera = ObservationRequest(
                        control_groups=[CONTROL_GROUP],
                        required_cameras=["waiting"],
                        wait=ObservationWait(
                            control_group=CONTROL_GROUP, timeout_milliseconds=5000
                        ),
                    )
                    async with asyncio.TaskGroup() as tasks:
                        pending = tasks.create_task(
                            client.capture_observation(waiting_camera)
                        )
                        await capture_requested.wait()
                        assert not pending.done()
                        pending.cancel()
                        with pytest.raises(asyncio.CancelledError):
                            await pending

    asyncio.run(asyncio.wait_for(exercise(), timeout=10))
