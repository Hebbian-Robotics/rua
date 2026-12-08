import asyncio
from base64 import b64encode
from pathlib import Path

import pytest

from hebbian_rua import RobotTools, RuaClient
from hebbian_rua.client.contract.server_api import ObservationRequest
from hebbian_rua.client.llm.recovery import capture_when_ready
from hebbian_rua.client.server_types import LeaseLost
from tests.fixture_server import ARM, running_server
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
                "state": state_message(holder="agent", revision=revision)["state"],
                "cameras": {
                    "wrist": {
                        "jpeg_base64": b64encode(image).decode(),
                        "retrieved_between_unix_seconds": [10.0, 10.1],
                    }
                },
                "missing_optional_cameras": [],
            }

        async with scripted_http_server(
            capture_observation=capture_observation
        ) as server:
            server.grant_lease.set()
            async with (
                RuaClient(server.url) as client,
                client.holding_lease("recovery test") as lease,
                asyncio.timeout(5),
                asyncio.TaskGroup() as tasks,
            ):
                robot = RobotTools(client, lease, "follower", cameras=["wrist"])

                async def publish_current_revision() -> None:
                    await server.event("server", state_message(revision=1))
                    await client.wait_for_state(
                        lambda state: state.arms[0].revision == 1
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
                "state": state_message(arm="former_arm")["state"],
                "cameras": {},
                "missing_optional_cameras": [],
            }

        async with scripted_http_server(
            capture_observation=capture_observation
        ) as server:
            server.grant_lease.set()
            async with (
                RuaClient(server.url) as client,
                client.holding_lease("recovery test") as lease,
                asyncio.timeout(5),
            ):
                robot = RobotTools(client, lease, "former_arm")
                with pytest.raises(
                    ValueError, match="The server has no arm former_arm"
                ):
                    await capture_when_ready(robot)

    asyncio.run(exercise())


@pytest.mark.server
def test_waiting_for_observation_times_out_and_detects_lease_takeover(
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
                    RuaClient(server.server) as replacement,
                    client.holding_lease("observation wait") as lease,
                ):
                    assert (await client.arm(ARM).enable()).completed
                    missing_camera = ObservationRequest(
                        arms=[ARM], required_cameras=["missing"]
                    )
                    timed_out = await lease.wait_for_observation(
                        missing_camera, ARM, 100
                    )
                    assert timed_out.root.status == "observation_wait_timed_out"

                    async def wait_until_lease_lost() -> None:
                        waiting_camera = ObservationRequest(
                            arms=[ARM], required_cameras=["waiting"]
                        )
                        with pytest.raises(LeaseLost):
                            await lease.wait_for_observation(waiting_camera, ARM, 5000)

                    async with asyncio.TaskGroup() as tasks:
                        pending_observation = tasks.create_task(wait_until_lease_lost())
                        await capture_requested.wait()
                        assert not pending_observation.done()
                        async with replacement.holding_lease("replacement", take=True):
                            await pending_observation

    asyncio.run(asyncio.wait_for(exercise(), timeout=10))
