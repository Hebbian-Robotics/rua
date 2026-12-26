import asyncio
import json
from dataclasses import replace
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

import pytest

from hebbian_rua.client.llm.response_format import render_output, select_output_cameras
from hebbian_rua.client.llm.robot_tools import RequiredCameraUnavailable, RobotTools
from hebbian_rua.client.llm.types import (
    ModelContent,
    RobotOutput,
    RobotToolCall,
)
from hebbian_rua.client.rua_client import RuaClient
from tests.fixture_server import CONTROL_GROUP, running_server
from tests.fixture_server_http import ROBOT_LISTING, ROBOT_PREFIX


class CameraHandler(BaseHTTPRequestHandler):
    missing_camera_available = False

    def do_GET(self) -> None:
        path = self.path.removeprefix(ROBOT_PREFIX)
        if path == "/v1/robots":
            body = json.dumps(ROBOT_LISTING).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if path == "/cameras/missing" and not self.missing_camera_available:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "image/jpeg")
        self.end_headers()
        self.wfile.write(
            b"x" * 4096
            if path == "/cameras/oversized"
            else b"[]"
            if path == "/cameras"
            else b"jpeg"
        )

    def log_message(self, format: str, *args: object) -> None:
        pass


@pytest.mark.server
def test_missing_camera_does_not_change_job_outcome_or_drop_other_images(
    server_binary: Path,
) -> None:
    class RecoveringCameraHandler(CameraHandler):
        pass

    camera_server = ThreadingHTTPServer(("127.0.0.1", 0), RecoveringCameraHandler)
    thread = Thread(target=camera_server.serve_forever, daemon=True)
    thread.start()

    async def exercise(server_url: str) -> None:
        async with (
            RuaClient(server_url) as server,
            server.session(record=False),
        ):
            robot = RobotTools(server, CONTROL_GROUP, cameras=["missing", "front"])
            observation = await robot.observe()
            assert set(observation.cameras) == {"front"}
            assert "Optional cameras unavailable: missing" in observation.text
            required = RobotTools(server, CONTROL_GROUP, required_cameras=["missing"])
            with pytest.raises(RequiredCameraUnavailable, match="missing"):
                await required.observe()
            missing = await robot.execute_one(
                RobotToolCall(
                    "missing-history", "observe_robot", {"source": "last_job_run"}
                )
            )
            assert missing.is_error
            assert missing.cameras == {}
            result = await robot.execute_one(
                RobotToolCall(
                    "move",
                    "run_job",
                    {
                        "purpose": "Check gripper motion",
                        "steps": [{"gripper_opening": 1.0}, {"gripper_opening": 0.0}],
                    },
                )
            )
            assert not result.is_error
            history = robot.job_images()
            assert history is not None
            assert history.missed_samples > 0
            assert any(image.camera == "front" for image in history.images)
            assert history.images[-1].boundary == "end"
            RecoveringCameraHandler.missing_camera_available = True
            recovered = await robot.observe()
            assert set(recovered.cameras) == {"missing", "front"}
            assert "Optional cameras unavailable" not in recovered.text
            mapped = robot.with_output_formatter(
                lambda output: render_output(select_output_cameras(output, ["front"]))
            )
            automatic = await mapped.observe()
            assert set(automatic.cameras) == {"front"}
            for attempt in range(2):
                review = await mapped.execute_one(
                    RobotToolCall(
                        f"review-{attempt}",
                        "observe_robot",
                        {"source": "last_job_run"},
                    )
                )
                assert not review.is_error
                assert isinstance(review.data, dict)
                assert review.data["source"] == "last_job_run"
                assert review.data["job_call_id"] == "move"
                assert review.cameras
                assert all(name.startswith("Job run move") for name in review.cameras)
                assert all(jpeg == b"jpeg" for jpeg in review.cameras.values())
            assert set((await mapped.observe()).cameras) == {"front"}

            def without_history_images(output: RobotOutput) -> ModelContent:
                if output.job_images is not None:
                    output = replace(
                        output,
                        job_images=replace(output.job_images, images=[]),
                    )
                return render_output(output)

            hidden = await robot.with_output_formatter(
                without_history_images
            ).execute_one(
                RobotToolCall("hidden", "observe_robot", {"source": "last_job_run"})
            )
            assert hidden.cameras == {}
            current = await mapped.execute_one(
                RobotToolCall("observe_robot", "observe_robot", {})
            )
            assert not current.is_error
            assert set(current.cameras) == {"front"}

            def broken_formatter(_output: RobotOutput) -> ModelContent:
                raise RuntimeError("presentation failed")

            with pytest.raises(RuntimeError, match="presentation failed"):
                await robot.with_output_formatter(broken_formatter).execute_one(
                    RobotToolCall("broken", "observe_robot", {})
                )

    try:
        with running_server(
            server_binary, media_address=f"127.0.0.1:{camera_server.server_port}"
        ) as server:
            asyncio.run(exercise(server.server))
    finally:
        camera_server.shutdown()
        camera_server.server_close()
        thread.join()


def test_camera_byte_limit_rejects_oversized_content_before_retaining_it() -> None:
    camera_server = ThreadingHTTPServer(("127.0.0.1", 0), CameraHandler)
    thread = Thread(target=camera_server.serve_forever, daemon=True)
    thread.start()

    async def exercise() -> None:
        async with (
            RuaClient(f"http://127.0.0.1:{camera_server.server_port}") as server,
        ):
            with pytest.raises(ValueError, match="maximum"):
                await server.camera_jpeg("oversized", maximum_bytes=1024)
            assert (await server.camera_jpeg("front", maximum_bytes=4)).jpeg == b"jpeg"

    try:
        asyncio.run(exercise())
    finally:
        camera_server.shutdown()
        camera_server.server_close()
        thread.join()
