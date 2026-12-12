"""Async server commands and jobs over HTTP."""

import asyncio
import logging
import os
import time
import uuid
from collections.abc import AsyncGenerator, Awaitable, Callable
from contextlib import asynccontextmanager
from dataclasses import dataclass
from types import TracebackType
from typing import Self

from pydantic import TypeAdapter

from hebbian_rua.bindings import _native
from hebbian_rua.client.contract.arm_commands import (
    ArmMotionCommands,
    ArmPowerCommands,
)
from hebbian_rua.client.contract.server_api import (
    AgentHistoryEvent,
    AgentHistoryEventReceipt,
    AgentHistoryPage,
    ArmDescriptor,
    ArmRecord,
    ArmState,
    CameraListing,
    CommandRecord,
    CommandRefused,
    CompilationOutcome,
    CompiledJob,
    ControllerDescriptor,
    ExecutionTrace,
    GraspOrientation,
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
    ObservationAnswer,
    ObservationRequest,
    OperationStatus,
    PhoneInvite,
    PosePreviewBatchRequest,
    PosePreviewBatchResponse,
    PosePreviewCandidate,
    PoseProjection,
    PreviewPose,
    PreviewProjected,
    PreviewRefused,
    QuaternionOrientation,
    RecordingStatus,
    RejectionReason,
    RobotDescription,
    RobotState,
    RunEventRecord,
    RunMessage,
    RunResync,
    RunSpanRecord,
    TraceFile,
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
_arm_records = TypeAdapter(list[ArmRecord])
_arm_inventory = TypeAdapter(list[ArmDescriptor])
_controller_inventory = TypeAdapter(list[ControllerDescriptor])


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


class Arm(ArmPowerCommands, ArmMotionCommands):
    """Observations, jobs, power and stop controls for one server arm."""

    def __init__(
        self, client: "RuaClient", name: str, required_cameras: tuple[str, ...] = ()
    ) -> None:
        self._client = client
        self.name = name
        self._required_cameras = required_cameras

    async def state(self) -> ArmState:
        server = await self._client.state()
        for arm in server.arms:
            if arm.arm == self.name:
                return arm
        raise LookupError(f"The server has no arm {self.name}")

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

    async def preview_pose(
        self,
        position: list[float],
        orientation: GraspOrientation | QuaternionOrientation | None = None,
        *,
        max_joint_speed: float | None = None,
        max_joint_acceleration: float | None = None,
        max_joint_jerk: float | None = None,
    ) -> PoseProjection | PreviewRefused:
        return await self._client.preview_pose(
            self.name,
            PreviewPose(
                position=position,
                orientation=orientation,
                max_joint_speed=max_joint_speed,
                max_joint_acceleration=max_joint_acceleration,
                max_joint_jerk=max_joint_jerk,
            ),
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

        The server reserves the arm for the run and stops it on a safety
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
        """Submit arm steps and return a handle for inspecting, waiting, or cancelling."""
        return await self._client.start_job_execution(
            Job(
                steps=[JobStep(arms={self.name: action}) for action in steps],
            ),
            purpose=purpose,
            expected_revisions={self.name: expected_revision}
            if expected_revision is not None
            else None,
            required_cameras=self._required_cameras,
        )

    async def move_to_pose(
        self,
        position: list[float],
        orientation: GraspOrientation | QuaternionOrientation | None = None,
        *,
        max_joint_speed: float | None = None,
        max_joint_acceleration: float | None = None,
        max_joint_jerk: float | None = None,
        expected_revision: int | None = None,
    ) -> CommandResult:
        """As the generated command, but `None` keeps the tool's current orientation."""
        if orientation is None:
            tool = (await self.state()).tool
            if tool is None:
                raise ValueError(f"{self.name} has no pose yet; is it enabled?")
            orientation = QuaternionOrientation(quaternion=tool.quaternion)
        return await super().move_to_pose(
            position,
            orientation,
            max_joint_speed=max_joint_speed,
            max_joint_acceleration=max_joint_acceleration,
            max_joint_jerk=max_joint_jerk,
            expected_revision=expected_revision,
        )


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


class RuaClient:
    """Server command client whose lifetime belongs to the calling event loop."""

    def __init__(
        self,
        server: str | None = None,
        *,
        run_after: int | None = None,
        bearer_token: str | None = None,
    ) -> None:
        """Create a client. Live reads and connect() start a shared event stream.

        `run_after` starts buffering `run_telemetry` after that sequence number immediately.
        `bearer_token` authenticates requests and reconnects to the server origin.
        """
        if server is None:
            server = os.environ.get("HEBBIAN_RUA_SERVER_URL") or DEFAULT_SERVER
        self._native = _native.NativeRuaClient(server, run_after, bearer_token)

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

    async def list_arms(self) -> list[ArmDescriptor]:
        """List arms and their controllers at the server API root."""
        return _arm_inventory.validate_python(await self._native.list_arms())

    async def list_controllers(self) -> list[ControllerDescriptor]:
        """List controllers and their arm membership at the server API root."""
        return _controller_inventory.validate_python(
            await self._native.list_controllers()
        )

    async def get_arm_state(self, arm_id: str) -> ArmState:
        """Read the state of one arm by its API ID."""
        return ArmState.model_validate(await self._native.get_arm_state(arm_id))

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

    async def run_telemetry(self) -> AsyncGenerator[RunUpdate]:
        telemetry = self._native.telemetry()
        while (message := await telemetry.receive()) is not None:
            yield _run_update.validate_python(message)

    def change_stamp(self) -> tuple[int, int]:
        return self._native.observation_cursor()

    async def wait_for_change(self, observed: tuple[int, int]) -> None:
        await self._native.wait_for_observation(observed)

    def arm(self, name: str, *, required_cameras: tuple[str, ...] = ()) -> Arm:
        """Select an arm and the cameras required by its motion jobs."""
        return Arm(self, name, required_cameras)

    async def resolve_arm_name(self, name: str | None = None) -> str:
        """Select a named arm, or the server's sole arm when no name is given."""
        arm_names = [arm.arm for arm in (await self.state()).arms]
        if name is not None and name in arm_names:
            return name
        if name is None and len(arm_names) == 1:
            return arm_names[0]
        if not arm_names:
            raise ValueError("The server reports no arms")
        available = ", ".join(arm_names)
        if name is None:
            raise ValueError(f"Select an arm from: {available}")
        raise ValueError(f"Unknown arm {name!r}. Available arms: {available}")

    async def camera_names(self) -> list[str]:
        return await self._native.camera_names()

    async def capture_observation(
        self, selection: ObservationRequest
    ) -> ObservationAnswer:
        """Capture selected arm state and camera frames through the server."""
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
        """Wait for an admitted command's outcome and the corresponding arm state."""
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

    async def start_recording(self) -> str:
        return await self._native.start_recording()

    async def ensure_recording(self) -> str:
        return await self._native.ensure_recording()

    async def recording_status(self) -> RecordingStatus:
        return RecordingStatus.model_validate(await self._native.recording_status())

    async def stop_recording(self, name: str | None = None) -> None:
        """Wait for local finalization. Omit the name to stop the active recording."""
        await self._native.stop_recording(name)

    @asynccontextmanager
    async def recording(self) -> AsyncGenerator[str]:
        """Start a new recording and await its finalization on exit, including on failure."""
        name = await self.start_recording()
        try:
            yield name
        finally:
            await self.stop_recording(name)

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

    async def preview_pose(
        self, arm: str, pose: PreviewPose
    ) -> PoseProjection | PreviewRefused:
        response = await self.preview_poses(
            arm, [PosePreviewCandidate(id=str(uuid.uuid4()), pose=pose)]
        )
        [result] = response.results
        match result.answer:
            case PreviewProjected(projection=projection):
                return projection
            case PreviewRefused() as refusal:
                return refusal

    async def preview_poses(
        self, arm: str, poses: list[PosePreviewCandidate]
    ) -> PosePreviewBatchResponse:
        """Preview independent candidates and return their answers in input order."""
        return PosePreviewBatchResponse.model_validate(
            await self._native.preview_poses(
                PosePreviewBatchRequest(arm=arm, poses=poses).model_dump(mode="json")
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

    async def record_agent_history_event(
        self, event: AgentHistoryEvent
    ) -> AgentHistoryEventReceipt:
        """Persist a harness event and return its recording warning, if any."""
        return AgentHistoryEventReceipt.model_validate(
            await self._native.record_agent_history_event(event.model_dump(mode="json"))
        )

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

    async def phone_invite(self, label: str) -> PhoneInvite:
        return PhoneInvite.model_validate(
            await self._native.phone_invite({"label": label})
        )

    async def list_traces(self) -> list[TraceFile]:
        return TypeAdapter(list[TraceFile]).validate_python(
            await self._native.list_traces()
        )

    async def download_trace(self, trace_id: str) -> bytes:
        """Download gzip bytes by ID from the server trace listing."""
        return await self._native.download_trace(trace_id)
