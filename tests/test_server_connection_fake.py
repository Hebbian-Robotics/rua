import asyncio
from collections.abc import Awaitable, Callable
from contextlib import aclosing
from itertools import cycle
from uuid import uuid4

from hebbian_rua.client.contract.server_api import RunEventRecord
from hebbian_rua.client.rua_client import RuaClient
from tests.fixture_server_http import (
    SERVER_ID,
    command_record,
    record_frame,
    scripted_http_server,
    state_message,
)

TEST_DEADLINE_SECONDS = 10


def run(test: Callable[[], Awaitable[None]]) -> None:
    asyncio.run(asyncio.wait_for(test(), timeout=TEST_DEADLINE_SECONDS))


def test_http_stream_resumes_and_command_outcome_waits_for_state() -> None:
    async def exercise() -> None:
        bearer_token = "test-team-token"
        async with (
            scripted_http_server() as server,
            RuaClient(server.url, bearer_token=bearer_token) as client,
        ):
            await client.connect()
            await server.event(
                "server", record_frame("follower", 1, command_record("c"))
            )
            await server.event("server", state_message(sampled_at=1))
            await client.wait_for_state(
                lambda state: (
                    state.control_groups[0].sampled_unix_nano is not None
                    and state.control_groups[0].sampled_unix_nano.root == "1000000000"
                )
            )
            pending = asyncio.create_task(client.wait_for_command("c"))
            await server.drop_stream()
            await server.wait_for_stream(2)
            assert server.last_event_ids[-1] == f"{SERVER_ID}:3"
            assert server.event_authorizations == [f"Bearer {bearer_token}"] * 2
            await server.event(
                "server",
                record_frame("follower", 2, command_record("c", "5000000000")),
            )
            await server.event("server", state_message(sampled_at=2, active="c"))
            await client.wait_for_state(
                lambda state: (
                    state.control_groups[0].sampled_unix_nano is not None
                    and state.control_groups[0].sampled_unix_nano.root == "2000000000"
                )
            )
            assert not pending.done()
            await server.event("server", state_message(sampled_at=3, last="c"))
            assert (await pending).command_id == "c"

    run(exercise)


def test_source_frame_matches_staggered_readings_in_requested_order() -> None:
    async def exercise() -> None:
        async with scripted_http_server() as server, RuaClient(server.url) as client:
            await client.connect()
            previous, stale, shared = uuid4(), uuid4(), uuid4()
            pending = asyncio.create_task(
                client.wait_for_source_frame("right", "left", previous=previous)
            )
            message = state_message(control_group="left", sampled_at=1)
            second = state_message(control_group="right", sampled_at=2)
            groups = message["state"]["control_groups"]
            groups.extend(second["state"]["control_groups"])
            updates = [
                (previous, previous),
                (stale, previous),
                (None, stale),
                (shared, previous),
                (previous, shared),
            ]
            for revision, (left_id, right_id) in enumerate(cycle(updates), start=1):
                groups[0]["revision"] = revision
                groups[0]["source_frame_id"] = str(left_id) if left_id else None
                groups[1]["source_frame_id"] = str(right_id)
                await server.event("server", message)
                await client.wait_for_state(
                    lambda state, expected=revision: (
                        state.control_groups[0].revision == expected
                    )
                )
                if pending.done():
                    break
            right, left = await pending
            assert (right.control_group, left.control_group) == ("right", "left")
            assert right.source_frame_id == left.source_frame_id == shared

    run(exercise)


def test_resumed_telemetry_delivers_retained_records_after_connect() -> None:
    async def exercise() -> None:
        async with (
            scripted_http_server() as server,
            RuaClient(server.url, run_after=0) as client,
        ):
            expected_sequences = list(range(1, 4097))
            server.retained_run_records = [
                {
                    "kind": "run_event",
                    "seq": sequence,
                    "received_unix_nano": "1000000000",
                    "event": {"type": "example"},
                }
                for sequence in expected_sequences
            ]
            await client.connect()
            received_sequences: list[int] = []
            async with aclosing(client.run_telemetry()) as telemetry:
                for _ in expected_sequences:
                    record = await anext(telemetry)
                    assert isinstance(record, RunEventRecord)
                    received_sequences.append(record.seq)
            assert received_sequences == expected_sequences

    run(exercise)
