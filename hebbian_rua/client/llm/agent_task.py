"""Provider-independent agent task history and scoped job cancellation."""

import asyncio
from collections.abc import AsyncGenerator, Callable
from contextlib import asynccontextmanager
from dataclasses import dataclass, field
from time import time_ns
from uuid import uuid4

from hebbian_rua.client.contract.server_api import (
    AgentHistoryEvent,
    JobTraceContext,
    TaskOutcome,
)
from hebbian_rua.client.llm.robot_tools import RobotTools
from hebbian_rua.client.rua_client import RuaClient
from hebbian_rua.client.server_types import jobs_traced_with


@dataclass
class AgentTask:
    """The history and robot tools associated with one agent task."""

    id: str
    _client: RuaClient
    _report_error: Callable[[str], None]
    _tools: list[RobotTools] = field(default_factory=list, init=False)
    outcome: TaskOutcome = TaskOutcome.unknown
    detail: str | None = None

    def robot_tools[Tools: RobotTools](self, tools: Tools) -> Tools:
        """Associate tools created for this task with its cancellation scope."""
        if tools.server is not self._client:
            raise ValueError("Agent tools must use the task's RUA client")
        self._tools.append(tools)
        return tools

    async def record(self, event: dict[str, object]) -> None:
        """Record a model turn or tool result under this task."""
        envelope = AgentHistoryEvent.model_validate(
            {
                "event_id": str(uuid4()),
                "task_id": self.id,
                "occurred_unix_nano": str(time_ns()),
                "event": event,
            }
        )
        try:
            receipt = await self._client.record_agent_history_event(envelope)
            if receipt.recording_warning:
                phase = (
                    "finalization" if event.get("kind") == "task_finished" else "start"
                )
                self._report_error(
                    f"Recording {phase} failed: {receipt.recording_warning}"
                )
        except Exception as error:
            self._report_error(
                f"Could not save history event {envelope.event_id}: {error}"
            )

    async def cancel_jobs(self) -> None:
        """Request cancellation of the task's active jobs and surface unconfirmed requests."""
        results = await asyncio.gather(
            *(tools.cancel_active_jobs() for tools in self._tools),
            return_exceptions=True,
        )
        errors = [result for result in results if isinstance(result, BaseException)]
        if errors:
            raise BaseExceptionGroup("Could not confirm job cancellation", errors)


@asynccontextmanager
async def agent_task(
    client: RuaClient,
    description: str,
    *,
    report_error: Callable[[str], None],
    task_id: str | None = None,
) -> AsyncGenerator[AgentTask]:
    """Record an agent task and cancel its tools' jobs if the task is cancelled."""
    task = AgentTask(task_id or str(uuid4()), client, report_error)
    try:
        await task.record({"kind": "task_started", "description": description})
        with jobs_traced_with(JobTraceContext(task_id=task.id)):
            yield task
    except asyncio.CancelledError:
        task.outcome = TaskOutcome.abandoned
        try:
            await task.cancel_jobs()
        except Exception as error:
            report_error(f"Could not confirm job cancellation: {error}")
        raise
    except Exception as error:
        task.outcome = TaskOutcome.failed
        task.detail = str(error)
        raise
    finally:
        await task.record(
            {"kind": "task_finished", "outcome": task.outcome, "detail": task.detail}
        )
