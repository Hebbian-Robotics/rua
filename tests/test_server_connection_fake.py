import asyncio
from collections.abc import Awaitable, Callable
from contextlib import aclosing

import pytest

from hebbian_rua.client.contract.server_api import RunEventRecord
from hebbian_rua.client.rua_client import LeaseHeldElsewhere, RuaClient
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
                    state.arms[0].sampled_unix_nano is not None
                    and state.arms[0].sampled_unix_nano.root == "1000000000"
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
                    state.arms[0].sampled_unix_nano is not None
                    and state.arms[0].sampled_unix_nano.root == "2000000000"
                )
            )
            assert not pending.done()
            await server.event("server", state_message(sampled_at=3, last="c"))
            assert (await pending).command_id == "c"

    run(exercise)


def test_overlapping_acquisitions_are_rejected_and_disconnect_loses_the_lease() -> None:
    async def exercise() -> None:
        async with (
            scripted_http_server() as server,
            RuaClient(server.url) as client,
        ):
            acquired = asyncio.Event()

            async def acquire() -> None:
                async with client.holding_lease("test"):
                    acquired.set()
                    await client.lease_lost.wait()

            first = asyncio.create_task(acquire())
            await server.lease_requested.wait()
            with pytest.raises(ConnectionError, match="acquiring"):
                async with client.holding_lease("other"):
                    pass
            server.grant_lease.set()
            await acquired.wait()
            with pytest.raises(ConnectionError, match="acquiring"):
                async with client.holding_lease("while-held"):
                    pytest.fail("a held lease cannot be acquired again")
            await server.drop_stream()
            await first
            assert server.lease_released.is_set()

    run(exercise)


def test_lease_granted_after_stream_disconnect_is_released() -> None:
    async def exercise() -> None:
        async with (
            scripted_http_server() as server,
            RuaClient(server.url) as client,
        ):

            async def acquire() -> None:
                async with client.holding_lease("test"):
                    pytest.fail(
                        "a lease cannot be handed out after losing its event stream"
                    )

            acquiring = asyncio.create_task(acquire())
            await server.lease_requested.wait()
            await server.drop_stream()
            await server.wait_for_stream(2)
            server.grant_lease.set()
            with pytest.raises(ConnectionError, match="lost while acquiring"):
                await acquiring
            assert server.lease_released.is_set()

    run(exercise)


def test_refused_lease_reports_the_holder_at_refusal() -> None:
    async def exercise() -> None:
        async with (
            scripted_http_server() as server,
            RuaClient(server.url) as client,
        ):
            server.refuse_lease = True
            with pytest.raises(LeaseHeldElsewhere, match="agent 'x'"):
                async with client.holding_lease("test"):
                    pytest.fail("the server refused the lease")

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
