import asyncio
from collections.abc import Awaitable, Callable
from contextlib import aclosing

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
