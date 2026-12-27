"""Async server commands and jobs over HTTP."""

import asyncio
import logging
import os
import socket
import sys
import time
import uuid
from collections.abc import AsyncGenerator, Awaitable, Callable
from contextlib import asynccontextmanager
from dataclasses import dataclass
from pathlib import Path
from types import TracebackType
from typing import Self

from pydantic import TypeAdapter

from hebbian_rua.bindings import _native
from hebbian_rua.client.contract.control_group_commands import (
    ControlGroupPowerCommands,
)
from hebbian_rua.client.contract.server_api import (
    AgentHistoryEvent,
    AgentHistoryPage,
    CameraInvite,
    CameraListing,
    CommandRecord,
    CommandRefused,
    CompilationOutcome,
    CompiledJob,
    ConnectRequest,
    ControlGroupRecord,
    ControlGroupState,
    ExecutionTrace,
    HistoryMatches,
    HistoryQuery,
    Job,
    JobCompilationRejected,
    JobCompiled,
    JobGripper,
    JobMove,
    JobOperator,
    JobRehome,
    JobRun,
    JobStep,
    JobTraceContext,
    LivePose,
    ObservationAnswer,
    ObservationRequest,
    OperationStatus,
    PosePreviewBatchRequest,
    PosePreviewBatchResponse,
    PosePreviewCandidate,
    RecordingStatus,
    RejectionReason,
    Robot,
    RobotAlias,
    RobotDescription,
    RobotSession,
    RobotState,
    RunEventRecord,
    RunMessage,
    RunResync,
    RunSpanRecord,
    ServerCapabilities,
    SessionMatches,
    SessionQuery,
    TraceFile,
    WorkspaceAssignments,
    WorkspaceControlGroups,
    WorkspaceMemberships,
)
from hebbian_rua.client.contract.trace_spans import TraceSpan
from hebbian_rua.client.server_types import (
    DEFAULT_SERVER,
    CameraJpeg,
    CameraUnavailable,
    CommandResult,
    JobUnavailable,
    RobotCommand,
    active_command_trace,
    active_job_trace,
)
from hebbian_rua.client.server_types import (
    JointSpeedRadiansPerSecond as JointSpeedRadiansPerSecond,
)
from hebbian_rua.client.server_types import (
    ResultOutcome as ResultOutcome,
)
from hebbian_rua.client.server_types import (
    WorldPositionMeters as WorldPositionMeters,
)
from hebbian_rua.client.server_types import (
    command_record_was_limited as command_record_was_limited,
)
from hebbian_rua.client.server_types import (
    commands_parented_to as commands_parented_to,
)

log = logging.getLogger(__name__)


type RunUpdate = RunEventRecord | RunSpanRecord | RunResync | RunMessage
_run_update = TypeAdapter(RunUpdate)
_control_group_records = TypeAdapter(list[ControlGroupRecord])
_robot_inventory = TypeAdapter(list[Robot])
_latest_session: TypeAdapter[RobotSession | None] = TypeAdapter(RobotSession | None)


def _default_client_name() -> str:
    program = Path(sys.argv[0]).name or "python"
    return f"{program} on {socket.gethostname()}"[:100].strip()


def _job_trace_payload(explicit: JobTraceContext | None) -> dict[str, object] | None:
    context = active_job_trace(explicit)
    return context.model_dump(mode="json") if context is not None else None


def _command_options(
    expected_revisions: dict[str, int], operation_id: uuid.UUID | None = None
) -> dict[str, object]:
    trace = active_command_trace()
    job_trace = active_job_trace()
    return {
        "expected_revisions": expected_revisions,
        "trace_context": trace.model_dump(mode="json") if trace else None,
        "job_trace_context": job_trace.model_dump(mode="json") if job_trace else None,
        "operation_id": str(operation_id) if operation_id else None,
    }


def _command_refusal(error: _native.CommandRefused) -> CommandRefused:
    return CommandRefused(reason=RejectionReason(error.reason), detail=error.detail)


async def _command_result(result: Awaitable[object]) -> CommandResult:
    try:
        record = await result
    except _native.CommandRefused as error:
        return CommandResult(_command_refusal(error))
    except _native.CommandIncomplete as error:
        record = error.record
    return CommandResult(CommandRecord.model_validate(record))


def _source_readings(
    state: RobotState, control_groups: tuple[str, ...]
) -> dict[uuid.UUID, dict[str, ControlGroupState]]:
    groups = {group.control_group: group for group in state.control_groups}
    readings: dict[uuid.UUID, dict[str, ControlGroupState]] = {}
    for name in control_groups:
        group = groups.get(name)
        if group is None or group.source_frame_id is None:
            return {}
        readings.setdefault(group.source_frame_id, {})[name] = group
    return readings


@dataclass(frozen=True)
class JobRunHandle:
    """An accepted execution identified by a durable job ID."""

    client: "RuaClient"
    id: str

    async def status(self) -> JobRun:
        return await self.client.inspect_run(self.id)

    async def wait(self) -> JobRun:
        return await self.client.wait_for_job_run(self.id)

    async def cancel(self) -> None:
        await self.client.cancel_job_run(self.id)


@dataclass(frozen=True)
class InteractiveJob(JobRunHandle):
    """Replace the tool target without waiting for the control group to arrive."""

    _motion: _native.NativeInteractiveJob

    async def hold(self) -> None:
        """Brake and retain this job's control group."""
        await self._motion.hold()

    async def update(self, target: LivePose) -> None:
        await self._motion.update(target.model_dump(mode="json"))


class ControlGroup(ControlGroupPowerCommands):
    """Observations, jobs, power and stop controls for one server control group."""

    def __init__(
        self, client: "RuaClient", name: str, required_cameras: tuple[str, ...] = ()
    ) -> None:
        self._client = client
        self.name = name
        self._required_cameras = required_cameras

    @asynccontextmanager
    async def interactive_job(
        self, *, max_joint_speed: float | None = None
    ) -> AsyncGenerator[InteractiveJob]:
        """Hold control during live input and release it on context exit."""
        control_group = await self.state()
        startup = asyncio.ensure_future(
            self._client._native.start_interactive_job(
                self.name,
                control_group.revision,
                max_joint_speed,
                self._required_cameras,
            )
        )
        try:
            motion = await asyncio.shield(startup)
        except asyncio.CancelledError as original:
            try:
                accepted = await startup
                await accepted.finish()
            except Exception as cleanup_error:
                original.add_note(f"Interactive job startup cleanup: {cleanup_error}")
            raise
        try:
            yield InteractiveJob(self._client, motion.id, motion)
        except BaseException as original:
            try:
                await motion.finish()
            except Exception as cleanup_error:
                original.add_note(f"Interactive job cleanup: {cleanup_error}")
            raise
        else:
            await motion.finish()

    async def state(self) -> ControlGroupState:
        server = await self._client.state()
        for sample in server.control_groups:
            if sample.control_group == self.name:
                return sample
        raise LookupError(f"The server has no control group {self.name}")

    async def _run_command(
        self,
        command: RobotCommand,
        *,
        expected_revision: int | None = None,
    ) -> CommandResult:
        options = _command_options(
            {self.name: expected_revision} if expected_revision is not None else {}
        )
        options["required_cameras"] = list(self._required_cameras)
        return await _command_result(
            self._client._native.run_command(
                self.name, command.model_dump(mode="json"), options
            )
        )

    async def preview_poses(
        self, poses: list[PosePreviewCandidate]
    ) -> PosePreviewBatchResponse:
        """Preview independent candidates and return answers in input order."""
        return await self._client.preview_poses(self.name, poses)

    async def run_job(
        self,
        steps: list[JobMove | JobGripper | JobRehome],
        *,
        expected_revision: int | None = None,
        purpose: str,
    ) -> JobRun:
        """Execute ordered steps and return their final state.

        The server reserves the control group for the run and stops it on a safety
        interruption. An accepted run continues if this connection closes.
        """
        execution = await self.start_job(
            steps, expected_revision=expected_revision, purpose=purpose
        )
        return await execution.wait()

    async def start_job(
        self,
        steps: list[JobMove | JobGripper | JobRehome],
        *,
        expected_revision: int | None = None,
        purpose: str,
    ) -> "JobRunHandle":
        """Submit control group steps and return a handle for inspecting, waiting, or cancelling."""
        return await self._client.start_job_execution(
            Job(
                steps=[JobStep(control_groups={self.name: action}) for action in steps],
            ),
            purpose=purpose,
            expected_revisions={self.name: expected_revision}
            if expected_revision is not None
            else None,
            required_cameras=self._required_cameras,
        )


class RuaClient:
    """Server command client whose lifetime belongs to the calling event loop."""

    def __init__(
        self,
        server: str | None = None,
        *,
        robot: str | None = None,
        run_after: int | None = None,
        bearer_token: str | None = None,
    ) -> None:
        """Create a client for one robot. Live reads and connect() start a shared event stream.

        `server` is the RUA API URL; it defaults to `RUA_API_URL`, else the local server.
        `robot` is the robot's ID, your alias for it, or its location; it defaults to
        `RUA_ROBOT`, else the API's only robot. An alias is resolved once, here.
        `run_after` starts buffering `run_telemetry` after that sequence number immediately.
        `bearer_token` authenticates requests and reconnects to the API origin.
        """
        if server is None:
            server = os.environ.get("RUA_API_URL") or DEFAULT_SERVER
        if robot is None:
            robot = os.environ.get("RUA_ROBOT") or None
        self._native = _native.NativeRuaClient(server, robot, run_after, bearer_token)

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(
        self,
        exception_type: type[BaseException] | None,
        exception: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        await self.close()

    async def close(self) -> None:
        self._native.close()

    async def connect(self) -> None:
        await self._native.wait_until_connected()

    async def state(self) -> RobotState:
        return RobotState.model_validate(await self._native.state())

    async def list_workspaces(self) -> WorkspaceMemberships:
        """List the workspaces available at the API."""
        return WorkspaceMemberships.model_validate(await self._native.list_workspaces())

    async def list_workspace_assignments(self) -> WorkspaceAssignments:
        """Read visible workspace memberships and assigned control groups together."""
        return WorkspaceAssignments.model_validate(
            await self._native.list_workspace_assignments()
        )

    async def list_robots(self) -> list[Robot]:
        """Observe every robot you can use at the API."""
        return _robot_inventory.validate_python(await self._native.list_robots())

    async def list_workspace_control_groups(
        self, workspace_id: str
    ) -> WorkspaceControlGroups:
        """List a workspace's control groups and the robots that serve them."""
        return WorkspaceControlGroups.model_validate(
            await self._native.list_workspace_control_groups(workspace_id)
        )

    async def set_robot_alias(self, robot_id: str, alias: str) -> RobotAlias:
        """Give a robot a name personal to this account, within its workspace."""
        return RobotAlias.model_validate(
            await self._native.set_robot_alias(robot_id, alias)
        )

    async def describe_robot(self) -> RobotDescription:
        """Report configured robot capabilities."""
        return RobotDescription.model_validate(await self._native.describe_robot())

    async def wait_for_state(
        self, predicate: Callable[[RobotState], bool]
    ) -> RobotState:
        async with asyncio.timeout(30):
            while True:
                cursor = self.change_stamp()
                state = await self.state()
                if predicate(state):
                    return state
                await self.wait_for_change(cursor)

    async def wait_for_source_frame(
        self, *control_groups: str, previous: uuid.UUID | None = None
    ) -> tuple[ControlGroupState, ...]:
        """Wait up to 30 seconds for readings with one shared source frame ID.

        Return groups in argument order, skipping the optional previous ID.
        Measurements can span adjacent updates. Use state() for current interlocks.
        """
        requested = set(control_groups)
        if not requested or len(requested) != len(control_groups) or "" in requested:
            raise ValueError("Provide one or more distinct control group names")

        prior: dict[uuid.UUID, dict[str, ControlGroupState]] = {}
        next_cursor = None
        async with asyncio.timeout(30):
            while True:
                cursor = self.change_stamp()
                state = await self.state()
                # WHY: A concurrent update leaves the snapshot's cursor ambiguous.
                if cursor != self.change_stamp():
                    continue
                state_count, generation = cursor
                if cursor != next_cursor:
                    prior = {}
                next_cursor = (state_count + 1, generation)

                current = _source_readings(state, control_groups)
                for frame, readings in current.items():
                    if frame == previous:
                        continue
                    matched = prior.get(frame, {}) | readings
                    if len(matched) == len(requested):
                        return tuple(matched[name] for name in control_groups)
                prior = current
                await self.wait_for_change(cursor)

    async def run_telemetry(self) -> AsyncGenerator[RunUpdate]:
        telemetry = self._native.telemetry()
        while (message := await telemetry.receive()) is not None:
            yield _run_update.validate_python(message)

    def change_stamp(self) -> tuple[int, int]:
        return self._native.observation_cursor()

    async def wait_for_change(self, observed: tuple[int, int]) -> None:
        await self._native.wait_for_observation(observed)

    def control_group(
        self, name: str, *, required_cameras: tuple[str, ...] = ()
    ) -> ControlGroup:
        """Select a control group and the cameras required by its motion jobs."""
        return ControlGroup(self, name, required_cameras)

    async def resolve_control_group_name(self, name: str | None = None) -> str:
        """Select a named control group, or the server's sole control group when no name is given."""
        control_group_names = [
            sample.control_group for sample in (await self.state()).control_groups
        ]
        if name is not None and name in control_group_names:
            return name
        if name is None and len(control_group_names) == 1:
            return control_group_names[0]
        if not control_group_names:
            raise ValueError("The server reports no control groups")
        available = ", ".join(control_group_names)
        if name is None:
            raise ValueError(f"Select a control group from: {available}")
        raise ValueError(
            f"Unknown control group {name!r}. Available control groups: {available}"
        )

    async def camera_names(self) -> list[str]:
        return await self._native.camera_names()

    async def capture_observation(
        self, selection: ObservationRequest
    ) -> ObservationAnswer:
        """Capture selected control group state and camera frames through the server."""
        return ObservationAnswer.model_validate(
            await self._native.capture_observation_http(
                selection.model_dump(mode="json", exclude_none=True)
            )
        )

    async def get_operation(self, operation_id: uuid.UUID) -> OperationStatus:
        """Look up a motion operation using the ID that submitted it."""
        return OperationStatus.model_validate(
            await self._native.get_operation(str(operation_id))
        )

    async def wait_for_command(self, command_id: str) -> CommandRecord:
        """Wait for an admitted command's outcome and the corresponding control group state."""
        return CommandRecord.model_validate(
            await self._native.wait_for_outcome(command_id)
        )

    async def camera_jpeg(
        self, name: str, *, maximum_bytes: int | None = None
    ) -> CameraJpeg:
        started = time.time()
        try:
            jpeg, captured = await self._native.camera_jpeg(name, maximum_bytes)
        except _native.MissingCamera as error:
            raise CameraUnavailable(
                name,
                TypeAdapter(list[CameraListing]).validate_python(error.listed),
                error.last_error,
            ) from error
        return CameraJpeg(jpeg, (started, time.time()), captured)

    async def connect_to_robot(
        self, client: str | None = None, *, record: bool = True
    ) -> RobotSession:
        """Connect to the robot, starting a session if none is active.

        Enabling control_groups and running jobs need a connection. It stays up until
        `disconnect_from_robot` or `close`. Sessions are recorded by default:
        starting one fails when recording is unavailable, unless `record` is false.
        An active session keeps the choice it started with. `client` is how you
        appear to others; it defaults to this program and computer.
        The session also ends after 30 minutes without use.
        """
        request = ConnectRequest(client=client or _default_client_name(), record=record)
        return RobotSession.model_validate(
            await self._native.connect_to_robot(request.model_dump(mode="json"))
        )

    async def disconnect_from_robot(self) -> RobotSession | None:
        """Disconnect this client. The session ends when the last client disconnects.

        A running job finishes first, and control_groups keep their power.
        """
        return _latest_session.validate_python(
            await self._native.disconnect_from_robot()
        )

    async def disconnect_everyone(self) -> RobotSession | None:
        """Disconnect every client and end the active session."""
        return _latest_session.validate_python(await self._native.disconnect_everyone())

    @asynccontextmanager
    async def session(
        self, client: str | None = None, *, record: bool = True
    ) -> AsyncGenerator[RobotSession]:
        """Connect for the duration of a block. See `connect_to_robot`."""
        session = await self.connect_to_robot(client, record=record)
        try:
            yield session
        finally:
            # WHY: The server disconnects an unreachable client by itself, so a
            # failure here must not hide how the block ended.
            try:
                await self.disconnect_from_robot()
            except (ConnectionError, _native.HttpError) as error:
                log.warning("Could not disconnect from the robot: %s", error)

    async def get_session(self) -> RobotSession | None:
        """Report the active session and its clients, else the most recent one."""
        return _latest_session.validate_python(await self._native.get_session())

    async def search_sessions(
        self, query: SessionQuery | None = None
    ) -> SessionMatches:
        """List saved sessions in a time range, newest first."""
        return SessionMatches.model_validate(
            await self._native.search_sessions(
                (query or SessionQuery()).model_dump(mode="json", exclude_none=True)
            )
        )

    async def get_server_capabilities(self) -> ServerCapabilities:
        """Read camera availability and session recording policy."""
        return ServerCapabilities.model_validate(
            await self._native.get_server_capabilities()
        )

    async def recording_status(self) -> RecordingStatus:
        return RecordingStatus.model_validate(await self._native.recording_status())

    async def record_run_event(self, event: dict[str, object]) -> None:
        try:
            await self._native.record_run_event(event)
        except (ConnectionError, _native.HttpError) as error:
            log.warning("Run telemetry unavailable: %s", error)

    async def record_run_spans(self, spans: list[TraceSpan]) -> None:
        try:
            await self._native.record_run_spans(
                [span.model_dump(mode="json") for span in spans]
            )
        except (ConnectionError, _native.HttpError) as error:
            log.warning("Run telemetry unavailable: %s", error)

    async def preview_poses(
        self, control_group: str, poses: list[PosePreviewCandidate]
    ) -> PosePreviewBatchResponse:
        """Preview independent candidates and return their answers in input order."""
        return PosePreviewBatchResponse.model_validate(
            await self._native.preview_poses(
                PosePreviewBatchRequest(
                    control_group=control_group, poses=poses
                ).model_dump(mode="json")
            )
        )

    async def compile_job(self, source: Job) -> JobCompiled | JobCompilationRejected:
        """Compile a job without acquiring control or moving hardware."""
        return CompilationOutcome.model_validate(
            await self._native.compile_job(source.model_dump(mode="json"))
        ).root

    async def import_compiled_job(
        self, artifact: CompiledJob
    ) -> JobCompiled | JobCompilationRejected:
        """Load an export by recompiling its source; saved plans grant no authority."""
        return CompilationOutcome.model_validate(
            await self._native.import_compiled_job(artifact.model_dump(mode="json"))
        ).root

    async def start_job_execution(
        self,
        job: Job,
        *,
        expected_revisions: dict[str, int] | None = None,
        demonstration_label: str | None = None,
        operation_id: uuid.UUID | None = None,
        required_cameras: tuple[str, ...] = (),
        operator: JobOperator | None = None,
        trace_context: JobTraceContext | None = None,
        purpose: str,
    ) -> JobRunHandle:
        """Submit a sequence and return its durable job handle."""
        identity = await self._native.start_job_execution(
            job.model_dump(mode="json"),
            purpose,
            {
                "expected_revisions": expected_revisions or {},
                "demonstration_label": demonstration_label,
                "required_cameras": list(required_cameras),
                "trace_context": _job_trace_payload(trace_context),
                "operation_id": str(operation_id) if operation_id is not None else None,
                "operator": operator.model_dump(mode="json") if operator else None,
            },
        )
        return JobRunHandle(self, identity)

    async def continue_job_execution(
        self,
        prior_job_run_id: str,
        remaining: Job,
        *,
        operation_id: uuid.UUID | None = None,
        expected_revisions: dict[str, int] | None = None,
        required_cameras: tuple[str, ...] = (),
        trace_context: JobTraceContext | None = None,
        purpose: str,
    ) -> JobRunHandle:
        """Start new work linked to a retained terminal execution."""
        identity = await self._native.continue_job_execution(
            prior_job_run_id,
            remaining.model_dump(mode="json"),
            purpose,
            {
                "operation_id": str(operation_id) if operation_id is not None else None,
                "expected_revisions": expected_revisions or {},
                "required_cameras": list(required_cameras),
                "trace_context": _job_trace_payload(trace_context),
            },
        )
        return JobRunHandle(self, identity)

    async def start_compiled_job_execution(
        self,
        compilation_id: str,
        *,
        expected_revisions: dict[str, int] | None = None,
        prior_job_run_id: str | None = None,
        operation_id: uuid.UUID | None = None,
        required_cameras: tuple[str, ...] = (),
        trace_context: JobTraceContext | None = None,
        purpose: str,
    ) -> JobRunHandle:
        """Submit a retained compilation and return its durable job handle."""
        identity = await self._native.start_compiled_job_execution(
            compilation_id,
            expected_revisions or {},
            prior_job_run_id,
            purpose,
            {
                "operation_id": str(operation_id) if operation_id is not None else None,
                "required_cameras": list(required_cameras),
                "trace_context": _job_trace_payload(trace_context),
            },
        )
        return JobRunHandle(self, identity)

    async def inspect_compiled_job(self, compilation_id: str) -> CompiledJob:
        """Inspect a retained compilation; missing or expired artifacts return HTTP 404."""
        return CompiledJob.model_validate(
            await self._native.inspect_compiled_job(compilation_id)
        )

    async def job_run_updates(
        self,
    ) -> AsyncGenerator[JobRun | None]:
        revision = 0
        while True:
            revision, snapshot = await self._native.next_job_run(revision)
            yield (JobRun.model_validate(snapshot) if snapshot is not None else None)

    async def inspect_execution_trace(self, run_id: str) -> ExecutionTrace:
        """Read the saved submission, compilation, outcome, and recording references."""
        return ExecutionTrace.model_validate(
            await self._native.inspect_execution_trace(run_id)
        )

    async def record_agent_history_event(self, event: AgentHistoryEvent) -> None:
        """Persist a harness event under its task and the active session."""
        await self._native.record_agent_history_event(event.model_dump(mode="json"))

    async def read_task_history_events(
        self, task_id: str, after: str = "0"
    ) -> AgentHistoryPage:
        """Read one page of recorded events for a task."""
        return AgentHistoryPage.model_validate(
            await self._native.read_task_history_events(task_id, after)
        )

    async def search_history(self, query: HistoryQuery) -> HistoryMatches:
        """Search recorded tasks and robot jobs."""
        return HistoryMatches.model_validate(
            await self._native.search_history(query.model_dump(mode="json"))
        )

    async def inspect_run(self, job_run_id: str) -> JobRun:
        try:
            return JobRun.model_validate(await self._native.inspect_run(job_run_id))
        except _native.HttpError as error:
            if error.status == 404:
                raise JobUnavailable(job_run_id) from error
            raise

    async def wait_for_job_run(self, job_run_id: str) -> JobRun:
        try:
            return JobRun.model_validate(
                await self._native.wait_for_job_run(job_run_id)
            )
        except _native.HttpError as error:
            if error.status == 404:
                raise JobUnavailable(job_run_id) from error
            raise

    async def cancel_job_run(self, job_run_id: str) -> None:
        await self._native.cancel_job_run(job_run_id)

    async def camera_invite(self, label: str) -> CameraInvite:
        return CameraInvite.model_validate(
            await self._native.camera_invite({"label": label})
        )

    async def list_traces(self) -> list[TraceFile]:
        return TypeAdapter(list[TraceFile]).validate_python(
            await self._native.list_traces()
        )

    async def download_trace(self, trace_id: str) -> bytes:
        """Download gzip bytes by ID from the server trace listing."""
        return await self._native.download_trace(trace_id)
