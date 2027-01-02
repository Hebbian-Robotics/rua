import asyncio
import json
from collections.abc import AsyncGenerator, Awaitable, Callable
from contextlib import asynccontextmanager
from typing import Any

SERVER_ID = "11111111-1111-4111-8111-111111111111"
ROBOT_ID = "22222222-2222-4222-8222-222222222222"
ROBOT_PREFIX = f"/v1/robots/{ROBOT_ID}"
ROBOT_LISTING = [
    {
        "id": ROBOT_ID,
        "workspace_id": "33333333-3333-4333-8333-333333333333",
        "alias": None,
        "location_name": None,
        "control_groups": [],
        "cameras": None,
        "readiness": "ready",
        "reservation": "available",
        "can_control": True,
    }
]


def command_record(
    command_id: str, finished_unix_nano: str | None = None
) -> dict[str, Any]:
    return {
        "command_id": command_id,
        "label": "enable",
        "accepted_unix_nano": "1000000000",
        "command": {"kind": "control", "action": "enable"},
        "phase": {"kind": "pending"}
        if finished_unix_nano is None
        else {
            "kind": "finished",
            "completion": {
                "outcome": "completed",
                "finished_unix_nano": finished_unix_nano,
                "detail": None,
            },
        },
        "checkpoints": [],
        "trace_context": None,
    }


def record_frame(
    control_group: str, seq: int, record: dict[str, Any]
) -> dict[str, Any]:
    return {
        "kind": "frame",
        "control_group": control_group,
        "frame": {
            "seq": seq,
            "emitted_unix_nano": "1",
            "event": {**record, "kind": "record"},
        },
    }


def state_message(
    *,
    control_group: str = "follower",
    mode: str = "holding",
    sampled_at: float | None = None,
    active: str | None = None,
    last: str | None = None,
    revision: int = 0,
) -> dict[str, Any]:
    return {
        "kind": "state",
        "state": {
            "control_groups": [
                {
                    "active_command": None
                    if active is None
                    else command_record(active),
                    "control_group": control_group,
                    "commanded_joints": None,
                    "controller": "ik",
                    "fault": None,
                    "gripper_opening": None,
                    "last_command": None
                    if last is None
                    else command_record(last, "2000000000"),
                    "fixed_joint_origins": [],
                    "measured_joint_efforts": [],
                    "measured_joint_velocities": [],
                    "description": None,
                    "jaw_closing_axis": "x",
                    "joint_names": [],
                    "max_joint_speed": 1,
                    "profile": None,
                    "surface_guard": None,
                    "measured_joints": [],
                    "mode": mode,
                    "recovery_issue": None,
                    "rest_pose": None,
                    "sampled_unix_nano": None
                    if sampled_at is None
                    else str(round(sampled_at * 1_000_000_000)),
                    "segment": None,
                    "tool": None,
                    "interlocks": [],
                    "revision": revision,
                }
            ],
        },
    }


class ScriptedHttpServer:
    def __init__(
        self,
        capture_observation: Callable[[], Awaitable[object]] | None = None,
        job_run: dict[str, Any] | None = None,
    ) -> None:
        self.url = ""
        self.streams: list[asyncio.StreamWriter] = []
        self.stream_arrived = asyncio.Condition()
        self.sequence = 0
        self.last_event_ids: list[str | None] = []
        self.event_authorizations: list[str | None] = []
        self.retained_run_records: list[dict[str, object]] = []
        self.history_events: list[dict[str, Any]] = []
        self.capture_observation = capture_observation
        self.job_run = job_run
        self.job_run_id = "scripted-job-run"
        self.job_images: dict[str, object] | None = None

    async def handle(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        try:
            header = await reader.readuntil(b"\r\n\r\n")
            lines = header.decode().split("\r\n")
            method, path, _ = lines[0].split(" ", 2)
            headers = {
                name.lower(): value
                for line in lines[1:]
                if ": " in line
                for name, value in [line.split(": ", 1)]
            }
            content_length = int(headers.get("content-length", "0"))
            request_body = await reader.readexactly(content_length)
            path = path.removeprefix(ROBOT_PREFIX) if path != "/v1/robots" else path
            if path == "/events":
                writer.write(
                    (
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"
                        f"X-RUA-Run-Cursor: {SERVER_ID}\r\nCache-Control: no-cache\r\n\r\n"
                    ).encode()
                )
                await writer.drain()
                async with self.stream_arrived:
                    self.streams.append(writer)
                    self.last_event_ids.append(headers.get("last-event-id"))
                    self.event_authorizations.append(headers.get("authorization"))
                    self.stream_arrived.notify_all()
                if len(self.streams) == 1:
                    await self.event(
                        "snapshot",
                        {
                            "server_instance_id": SERVER_ID,
                            "sequence": 0,
                            "run_sequence": 0,
                            "items": [state_message()],
                        },
                        writer,
                    )
                run_cursor = headers.get("x-rua-run-cursor", "latest")
                if run_cursor != "latest":
                    after = int(run_cursor.rsplit(":", 1)[-1])
                    for record in self.retained_run_records:
                        sequence = record.get("seq")
                        if isinstance(sequence, int) and sequence > after:
                            writer.write(
                                f"event: run\ndata: {json.dumps(record)}\n\n".encode()
                            )
                    await writer.drain()
                await reader.read()
                return
            if path == "/v1/robots":
                result: object = ROBOT_LISTING
            elif path == "/instance":
                result = {"id": SERVER_ID}
            elif path == "/state":
                result = state_message()["state"]
            elif method == "POST" and path == "/job-runs" and self.job_run is not None:
                result = self.job_run_id
            elif (
                method == "GET"
                and path == f"/job-runs/{self.job_run_id}/completion"
                and self.job_run is not None
            ):
                result = self.job_run
            elif (
                method == "GET"
                and path == f"/job-runs/{self.job_run_id}/images"
                and self.job_images is not None
            ):
                result = self.job_images
            elif method == "POST" and path == "/observations":
                if self.capture_observation is not None:
                    result = await self.capture_observation()
                else:
                    result = {
                        "status": "observation_captured",
                        "state": state_message()["state"],
                        "cameras": {},
                        "missing_optional_cameras": [],
                    }
            elif method == "POST" and path == "/history/events":
                self.history_events.append(json.loads(request_body))
                result = None
            else:
                raise AssertionError(f"Unexpected HTTP request {method} {path}")
            payload = json.dumps(result).encode() if result is not None else b""
            status = b"200 OK" if result is not None else b"204 No Content"
            writer.write(
                b"HTTP/1.1 "
                + status
                + b"\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: "
                + str(len(payload)).encode()
                + b"\r\n\r\n"
                + payload
            )
            await writer.drain()
        finally:
            writer.close()
            await writer.wait_closed()

    async def event(
        self,
        kind: str,
        data: dict[str, Any],
        writer: asyncio.StreamWriter | None = None,
    ) -> None:
        self.sequence += 1
        target = writer or self.streams[-1]
        target.write(
            f"id: {SERVER_ID}:{self.sequence}\nevent: {kind}\ndata: {json.dumps(data)}\n\n".encode()
        )
        await target.drain()

    async def wait_for_stream(self, count: int) -> None:
        async with self.stream_arrived:
            await self.stream_arrived.wait_for(lambda: len(self.streams) >= count)

    async def drop_stream(self) -> None:
        self.streams[-1].close()
        await self.streams[-1].wait_closed()


@asynccontextmanager
async def scripted_http_server(
    *,
    capture_observation: Callable[[], Awaitable[object]] | None = None,
    job_run: dict[str, Any] | None = None,
) -> AsyncGenerator[ScriptedHttpServer]:
    server = ScriptedHttpServer(capture_observation, job_run)
    listener = await asyncio.start_server(server.handle, "127.0.0.1", 0)
    server.url = f"http://127.0.0.1:{listener.sockets[0].getsockname()[1]}"
    try:
        yield server
    finally:
        for stream in server.streams:
            stream.close()
        listener.close()
        await listener.wait_closed()
