import json
import os
import subprocess
from collections.abc import Generator, Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from uuid import uuid4

import httpx2
import pytest

from tests.fixture_server import REPOSITORY_ROOT, running_server
from tests.fixture_wait import wait_until

VIEWER_COMMAND = [
    "node",
    "--import",
    "tsx",
    "--conditions=development",
    "examples/typescript/viewer/server/src/main.ts",
]


@contextmanager
def viewer_backend(server_url: str, run_directory: Path) -> Generator[str]:
    environment = {
        **os.environ,
        "RUA_API_URL": server_url,
        "AGENT_HOST": "127.0.0.1",
        "AGENT_PORT": "0",
        "AGENT_RUNS_DIR": str(run_directory),
    }
    with subprocess.Popen(
        VIEWER_COMMAND,
        env=environment,
        cwd=REPOSITORY_ROOT,
        stdout=subprocess.PIPE,
        text=True,
    ) as process:
        try:
            assert process.stdout is not None
            for line in process.stdout:
                if line.startswith("Viewer on "):
                    yield line.split()[2].rstrip(",")
                    return
            pytest.fail("Viewer backend exited before announcing its address")
        finally:
            process.terminate()
            process.wait(timeout=10)


@pytest.mark.server
@pytest.mark.typescript
def test_viewer_reads_provider_keys_from_the_process_environment(
    server_binary: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("OPENAI_API_KEY", "test-openai")
    monkeypatch.setenv("GEMINI_API_KEY", "")
    monkeypatch.setenv("GOOGLE_API_KEY", "")
    monkeypatch.setenv("ANTHROPIC_API_KEY", "test-anthropic")
    with (
        running_server(server_binary, enabled=False) as server,
        viewer_backend(server.server, tmp_path) as viewer,
    ):
        response = httpx2.get(f"{viewer}/api/model-providers", timeout=10)
        response.raise_for_status()
        assert {entry["provider"]: entry["available"] for entry in response.json()} == {
            "openai": True,
            "gemini": False,
            "anthropic": True,
        }


def ready_session(lines: Iterator[str]) -> str:
    session_id = None
    for line in lines:
        if not line.startswith("data: "):
            continue
        event = json.loads(line.removeprefix("data: "))
        if event["kind"] == "session":
            session_id = event["id"]
        if event["kind"] == "state" and event["state"]["arms"]:
            assert isinstance(session_id, str)
            return session_id
    pytest.fail("Viewer stream ended before it reported server state")


@pytest.mark.typescript
def test_a_viewer_move_completes_after_its_tab_disconnects(
    server_binary: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    for variable in (
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
    ):
        monkeypatch.setenv(variable, "")
    with (
        running_server(server_binary) as server,
        viewer_backend(server.server, tmp_path) as viewer,
        httpx2.Client(base_url=viewer, timeout=10) as client,
        client.stream("GET", "/api/manual/events") as observer,
    ):
        observer_lines = observer.iter_lines()
        observer_id = ready_session(observer_lines)

        def request(session: str, **body: object) -> httpx2.Response:
            return client.post(
                "/api/manual/request", headers={"x-viewer-session": session}, json=body
            )

        with ThreadPoolExecutor(max_workers=1) as requests:
            with client.stream("GET", "/api/manual/events") as operator:
                operator_lines = operator.iter_lines()
                operator_id = ready_session(operator_lines)
                arm = server.get("/state").json()["arms"][0]
                first_joint, *remaining_joints = arm["measured_joints"]
                run_id = str(uuid4())
                move_response = requests.submit(
                    request,
                    operator_id,
                    kind="send",
                    operationId=run_id,
                    arm=arm["arm"],
                    expectedRevision=arm["revision"],
                    command={
                        "kind": "move_to_joints",
                        "joints": [first_joint + 0.2, *remaining_joints],
                        "max_joint_speed": 0.1,
                    },
                )

                def run_is_running() -> bool:
                    response = httpx2.get(
                        f"{server.robot}/job-runs/{run_id}", timeout=2
                    )
                    return (
                        response.is_success
                        and response.json()["phase"]["state"] == "running"
                    )

                wait_until(
                    run_is_running,
                    timeout=5,
                    interval=0.02,
                    message="The viewer job did not begin running",
                )
                assert not move_response.done()

            wait_until(
                lambda: request(operator_id, kind="heartbeat").status_code == 409,
                timeout=5,
                interval=0.05,
                message="The viewer backend retained a disconnected tab",
            )
            request(observer_id, kind="heartbeat").raise_for_status()
            wait_until(
                lambda: (
                    server.get(f"/job-runs/{run_id}").json()["phase"]["state"]
                    == "completed"
                ),
                timeout=10,
                interval=0.05,
                message="The admitted job did not finish after the submitting tab disconnected",
            )


@pytest.mark.typescript
def test_recording_controls_reject_cross_site_form_posts(
    server_binary: Path, tmp_path: Path
) -> None:
    with (
        running_server(server_binary, enabled=False) as server,
        viewer_backend(server.server, tmp_path) as viewer,
        httpx2.Client(base_url=viewer, timeout=10) as client,
    ):
        for route in ("/api/recording/start", "/api/recording/stop"):
            assert (
                client.post(
                    route,
                    headers={
                        "Origin": "https://example.invalid",
                        "Sec-Fetch-Site": "cross-site",
                        "Content-Type": "application/x-www-form-urlencoded",
                    },
                    content="",
                ).status_code
                == 403
            )
        assert (
            client.post("/api/recording/stop", headers={"Origin": viewer}).status_code
            == 200
        )
        assert (
            client.post(
                "/api/recording/stop",
                params={"name": "previous"},
                headers={"Origin": viewer},
            ).status_code
            == 200
        )


@pytest.mark.typescript
def test_viewer_abort_stops_an_admitted_move(
    server_binary: Path, tmp_path: Path
) -> None:
    with (
        running_server(server_binary) as server,
        viewer_backend(server.server, tmp_path) as viewer,
    ):
        subprocess.run(
            [
                "node",
                "--experimental-eventsource",
                "--import",
                "tsx",
                "--conditions=development",
                "examples/typescript/viewer/tests/simulated-viewer-cancellation.ts",
                viewer,
                server.robot,
            ],
            cwd=REPOSITORY_ROOT,
            check=True,
            timeout=20,
        )
